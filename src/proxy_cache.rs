//! Session-local proxy cache. The app never writes an original or project.
//!
//! Published copies have unique, read-only paths in a private temp directory.
//! Only the cache and live leases own their lifetime. Reuse verifies identity,
//! metadata and bounded content samples of source and proxy: it detects normal
//! edits/replacements, not every in-place or transient attack that reproduces
//! all observed bytes and metadata.

use crate::{
    media::MediaTools,
    proxy_encode::encode_proxy,
    proxy_probe::{inspect_original, inspect_proxy, ProxySource, MAX_PROXY_SOURCE_BYTES},
};
use anyhow::{bail, ensure, Context, Result};
use same_file::Handle;
use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
    time::SystemTime,
};
use tempfile::TempDir;

pub const MAX_PROXY_ENTRIES: usize = 16;
pub const MAX_PROXY_CACHE_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_PROXY_ENTRY_BYTES: u64 = 96 * 1024 * 1024;
const SAMPLE_BYTES: u64 = 8 * 1024;
const SAMPLE_COUNT: u64 = 9;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProxySize {
    #[default]
    P360,
    P540,
}

impl ProxySize {
    pub const fn short_edge(self) -> u32 {
        match self {
            Self::P360 => 360,
            Self::P540 => 540,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyStatus {
    Missing,
    Ready,
    Stale,
}

#[derive(Clone)]
pub struct ProxyEntry(Arc<Entry>);

impl fmt::Debug for ProxyEntry {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ProxyEntry")
            .field("source", &self.0.source)
            .field("path", &self.0.file.path)
            .field("size", &self.0.size)
            .finish_non_exhaustive()
    }
}

impl ProxyEntry {
    pub fn path(&self) -> &Path {
        &self.0.file.path
    }
    pub fn source(&self) -> &Path {
        &self.0.source
    }
    pub fn spec(&self) -> &ProxySource {
        &self.0.source_spec
    }
    pub fn size(&self) -> ProxySize {
        self.0.size
    }

    /// Check immediately before use and retain this lease for the consumer's
    /// lifetime. Unreadable, replaced, writable or changed files are stale.
    pub fn valid_for(&self, source: &Path) -> bool {
        let entry = &self.0;
        let Ok(path) = canonical_regular_source(source) else {
            return false;
        };
        path == entry.source
            && entry.source_seal.matches(&path, MAX_PROXY_SOURCE_BYTES)
            && entry
                .proxy_seal
                .matches(&entry.file.path, MAX_PROXY_ENTRY_BYTES)
    }
}

struct Entry {
    file: PublishedPath,
    source: PathBuf,
    source_spec: ProxySource,
    source_seal: FileSeal,
    proxy_seal: FileSeal,
    size: ProxySize,
    serial: u64,
    // This field drops last. A lease keeps the directory alive even when
    // the cache is gone. Other handles belong to the same entry.
    _workspace: Arc<TempDir>,
}

struct PublishedPath {
    path: PathBuf,
    #[cfg(windows)]
    for_cleanup: Option<File>,
}

impl Drop for PublishedPath {
    fn drop(&mut self) {
        // On Windows only our owned file handle can undo read-only for
        // cleanup. Never change permissions of a substituted path.
        #[cfg(windows)]
        if let Some(file) = self.for_cleanup.take() {
            if let Ok(metadata) = file.metadata() {
                let mut permissions = metadata.permissions();
                permissions.set_readonly(false);
                let _ = file.set_permissions(permissions);
            }
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone)]
pub struct ProxyCache(Arc<Cache>);

struct Cache {
    state: Mutex<State>,
    busy: AtomicBool,
    workspace: Arc<TempDir>,
    root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    // Preserve the request's absolute spelling so a missing original can
    // still report Stale. The canonical source and handle prove identity.
    source: PathBuf,
    size: ProxySize,
}

impl Key {
    fn new(source: &Path, size: ProxySize) -> Result<Self> {
        Ok(Self {
            source: std::path::absolute(source).context("Invalid proxy source path")?,
            size,
        })
    }
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, ProxyEntry>,
    // Includes replaced/stale entries still pinned by a reader. A Weak
    // contributes no lifetime after the last actual lease releases the file.
    files: Vec<Weak<Entry>>,
    serial: u64,
}

impl State {
    fn reserve(&mut self) -> Result<(u64, u64)> {
        loop {
            self.files.retain(|entry| entry.strong_count() > 0);
            let bytes = self
                .files
                .iter()
                .filter_map(Weak::upgrade)
                .fold(0_u64, |total, entry| {
                    let declared = entry.proxy_seal.stamp.len;
                    let observed = fs::symlink_metadata(&entry.file.path)
                        .ok()
                        .filter(|m| m.is_file())
                        .map_or(0, |m| m.len());
                    total.saturating_add(declared.max(observed))
                });
            let available = MAX_PROXY_CACHE_BYTES.saturating_sub(bytes);
            let slot = self.files.len() < MAX_PROXY_ENTRIES;
            if slot && available >= MAX_PROXY_ENTRY_BYTES {
                return self.take_serial(MAX_PROXY_ENTRY_BYTES);
            }
            // Evict the oldest unleased entry. A live copy pins the file even
            // when its index row is replaced by a newly generated proxy.
            let victim = self
                .entries
                .iter()
                .filter(|(_, entry)| Arc::strong_count(&entry.0) == 1)
                .min_by_key(|(_, entry)| entry.0.serial)
                .map(|(key, _)| key.clone());
            if let Some(victim) = victim {
                self.entries.remove(&victim);
                continue;
            }
            if slot && available > 0 {
                return self.take_serial(available.min(MAX_PROXY_ENTRY_BYTES));
            }
            bail!("Proxy cache budget is occupied by live leases; close a preview or release unused proxy entries and retry");
        }
    }

    fn take_serial(&mut self, byte_limit: u64) -> Result<(u64, u64)> {
        self.serial = self
            .serial
            .checked_add(1)
            .context("Proxy generation counter exhausted")?;
        Ok((self.serial, byte_limit))
    }
}

struct Generation<'a>(&'a AtomicBool);

impl Drop for Generation<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ProxyCache {
    pub fn new() -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("kadrs-proxies-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let workspace = builder
            .tempdir()
            .context("Cannot create a private proxy workspace")?;
        let root =
            fs::canonicalize(workspace.path()).context("Cannot resolve the proxy workspace")?;
        Ok(Self(Arc::new(Cache {
            state: Mutex::new(State::default()),
            busy: AtomicBool::new(false),
            workspace: Arc::new(workspace),
            root,
        })))
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        self.0
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Proxy cache state unavailable"))
    }

    fn get(&self, key: &Key) -> Option<ProxyEntry> {
        // Briefly lock only to obtain a lease, not to verify file content.
        self.state().ok()?.entries.get(key).cloned()
    }

    pub fn lookup(&self, source: &Path, size: ProxySize) -> Option<ProxyEntry> {
        let entry = self.get(&Key::new(source, size).ok()?)?;
        entry.valid_for(source).then_some(entry)
    }

    pub fn status(&self, source: &Path, size: ProxySize) -> ProxyStatus {
        let Some(entry) = Key::new(source, size).ok().and_then(|key| self.get(&key)) else {
            return ProxyStatus::Missing;
        };
        if entry.valid_for(source) {
            ProxyStatus::Ready
        } else {
            ProxyStatus::Stale
        }
    }

    /// Drop idle entries, never a live external lease. Returns rows removed.
    pub fn clear_unused(&self) -> usize {
        let Ok(mut state) = self.state() else {
            return 0;
        };
        let before = state.entries.len();
        state
            .entries
            .retain(|_, entry| Arc::strong_count(&entry.0) > 1);
        state.files.retain(|file| file.strong_count() > 0);
        before - state.entries.len()
    }

    /// Generate, verify, then publish an immutable private proxy. A failed
    /// or canceled stage never becomes a cache entry.
    pub fn generate(
        &self,
        tools: &MediaTools,
        source: &Path,
        size: ProxySize,
        cancel: &AtomicBool,
        mut progress: impl FnMut(f32),
    ) -> Result<ProxyEntry> {
        check_cancel(cancel)?;
        let key = Key::new(source, size)?;
        let mut last = 0.0_f32;
        let mut report = |value: f32| {
            if value.is_finite() {
                last = last.max(value.clamp(0.0, 1.0));
                progress(last);
            }
        };
        report(0.0);
        check_cancel(cancel)?;
        if let Some(entry) = self.lookup(&key.source, size) {
            check_cancel(cancel)?;
            report(1.0);
            return Ok(entry);
        }
        ensure!(
            self.0
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "Another proxy is already being generated"
        );
        let _generation = Generation(&self.0.busy);
        if let Some(entry) = self.lookup(&key.source, size) {
            check_cancel(cancel)?;
            report(1.0);
            return Ok(entry);
        }

        let source = canonical_regular_source(&key.source)?;
        ensure!(
            !source.starts_with(&self.0.root),
            "A private cached proxy cannot be used as an original source"
        );
        let source_seal = FileSeal::capture(&source, MAX_PROXY_SOURCE_BYTES)
            .context("Cannot seal the proxy's original source")?;
        let spec = inspect_original(tools, &source, cancel)?;
        let dims = spec.proxy_dimensions(size.short_edge())?;
        ensure_source_unchanged(&key.source, &source, &source_seal)?;
        check_cancel(cancel)?;
        report(0.10);
        check_cancel(cancel)?;
        let (serial, byte_limit) = self.state()?.reserve()?;
        let staged = tempfile::Builder::new()
            .prefix(".encoding-")
            .suffix(".mp4")
            .tempfile_in(&self.0.root)
            .context("Cannot stage a proxy")?
            .into_temp_path();
        let staged_path: &Path = staged.as_ref();
        encode_proxy(
            tools,
            &source,
            &spec,
            dims,
            staged_path,
            byte_limit,
            cancel,
            |value| {
                if value.is_finite() {
                    report(0.10 + 0.74 * value.clamp(0.0, 1.0));
                }
            },
        )?;
        check_cancel(cancel)?;
        ensure_source_unchanged(&key.source, &source, &source_seal)?;
        let checked_proxy = FileSeal::capture(staged_path, byte_limit)
            .context("Encoded proxy is outside its size budget or cannot be read")?;
        report(0.86);
        check_cancel(cancel)?;
        inspect_proxy(tools, staged_path, &spec, dims, cancel)?;
        ensure!(
            checked_proxy.matches(staged_path, byte_limit),
            "Staged proxy changed during verification"
        );
        ensure_source_unchanged(&key.source, &source, &source_seal)?;
        check_cancel(cancel)?;
        report(0.96);
        check_cancel(cancel)?;

        let target = self.0.root.join(format!("proxy-{serial:06}.mp4"));
        if let Err(tempfile::PathPersistError { error, path }) = staged.persist_noclobber(&target) {
            // Do not retain the TempPath inside a returned error: it would
            // pin the failed staging copy until the caller drops the error.
            drop(path);
            return Err(error).context("Cannot publish proxy without replacing an existing path");
        }
        let owned = PublishedPath {
            path: target.clone(),
            #[cfg(windows)]
            for_cleanup: None,
        };
        let file = regular_open(&target, byte_limit, true)?.0;
        let handle = Handle::from_file(file.try_clone()?)?;
        ensure!(
            handle == checked_proxy.handle,
            "Verified proxy path was replaced before sealing"
        );
        file.sync_all().context("Cannot sync the verified proxy")?;
        #[cfg(windows)]
        let owned = {
            let mut owned = owned;
            owned.for_cleanup = Some(file.try_clone()?);
            owned
        };
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions)
            .context("Cannot seal proxy read-only")?;
        let proxy_seal = FileSeal::capture(&target, byte_limit)?;
        ensure!(
            proxy_seal.stamp.readonly && proxy_seal.same_payload(&checked_proxy),
            "Verified proxy changed before it could be sealed"
        );
        ensure_source_unchanged(&key.source, &source, &source_seal)?;
        check_cancel(cancel)?;
        let entry = ProxyEntry(Arc::new(Entry {
            file: owned,
            source,
            source_spec: spec,
            source_seal,
            proxy_seal,
            size,
            serial,
            _workspace: Arc::clone(&self.0.workspace),
        }));
        {
            let mut state = self.state()?;
            check_cancel(cancel)?;
            state.files.push(Arc::downgrade(&entry.0));
            state.entries.insert(key, entry.clone());
        }
        report(1.0);
        Ok(entry)
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Proxy generation canceled");
    Ok(())
}

fn canonical_regular_source(path: &Path) -> Result<PathBuf> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Proxy source must be a regular file, not a symlink"
    );
    let canonical = fs::canonicalize(path).context("Cannot resolve proxy source path")?;
    ensure!(
        fs::symlink_metadata(&canonical)?.is_file(),
        "Proxy source must resolve to a regular file"
    );
    Ok(canonical)
}

fn ensure_source_unchanged(request: &Path, canonical: &Path, seal: &FileSeal) -> Result<()> {
    ensure!(
        canonical_regular_source(request).ok().as_deref() == Some(canonical)
            && seal.matches(canonical, MAX_PROXY_SOURCE_BYTES),
        "Original source changed while generating the proxy; retry with the current source"
    );
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    readonly: bool,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn from_metadata(m: &Metadata, limit: u64) -> Result<Self> {
        ensure!(
            m.is_file() && (1..=limit).contains(&m.len()),
            "Expected a nonempty regular file within the proxy size budget"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: m.len(),
            modified: m.modified().context("Cannot read file modification time")?,
            readonly: m.permissions().readonly(),
            #[cfg(unix)]
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

fn regular_open(path: &Path, limit: u64, write: bool) -> Result<(File, FileStamp)> {
    FileStamp::from_metadata(&fs::symlink_metadata(path)?, limit)?;
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    // On Linux x86_64 the open also avoids following a swapped final symlink
    // or blocking on a swapped FIFO. All builds check the opened object and
    // stable path/handle afterward.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    let file = options.open(path)?;
    let stamp = FileStamp::from_metadata(&file.metadata()?, limit)?;
    Ok((file, stamp))
}

#[derive(PartialEq, Eq)]
struct Sample {
    offset: u64,
    bytes: Vec<u8>,
}

struct FileSeal {
    handle: Handle,
    stamp: FileStamp,
    samples: Vec<Sample>,
}

impl FileSeal {
    fn capture(path: &Path, limit: u64) -> Result<Self> {
        let (mut file, stamp) = regular_open(path, limit, false)?;
        let handle = Handle::from_file(file.try_clone()?)?;
        let mut samples = Vec::new();
        if stamp.len <= SAMPLE_BYTES * SAMPLE_COUNT {
            let mut bytes = vec![0; stamp.len as usize];
            file.read_exact(&mut bytes)?;
            samples.push(Sample { offset: 0, bytes });
        } else {
            for index in 0..SAMPLE_COUNT {
                let offset = index * (stamp.len - SAMPLE_BYTES) / (SAMPLE_COUNT - 1);
                let mut bytes = vec![0; SAMPLE_BYTES as usize];
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(&mut bytes)?;
                samples.push(Sample { offset, bytes });
            }
        }
        let seal = Self {
            handle,
            stamp,
            samples,
        };
        ensure!(
            seal.still_points_to(&file, path, limit)?,
            "File changed during fingerprinting"
        );
        Ok(seal)
    }

    fn still_points_to(&self, file: &File, path: &Path, limit: u64) -> Result<bool> {
        if FileStamp::from_metadata(&file.metadata()?, limit)? != self.stamp {
            return Ok(false);
        }
        let (named, stamp) = regular_open(path, limit, false)?;
        Ok(stamp == self.stamp && Handle::from_file(named)? == self.handle)
    }

    fn compare(&self, path: &Path, limit: u64) -> Result<bool> {
        let (mut file, stamp) = regular_open(path, limit, false)?;
        if stamp != self.stamp || Handle::from_file(file.try_clone()?)? != self.handle {
            return Ok(false);
        }
        let mut scratch = vec![
            0;
            self.samples
                .iter()
                .map(|s| s.bytes.len())
                .max()
                .unwrap_or(0)
        ];
        for sample in &self.samples {
            let live = &mut scratch[..sample.bytes.len()];
            file.seek(SeekFrom::Start(sample.offset))?;
            file.read_exact(live)?;
            if live != sample.bytes.as_slice() {
                return Ok(false);
            }
        }
        self.still_points_to(&file, path, limit)
    }

    fn matches(&self, path: &Path, limit: u64) -> bool {
        self.compare(path, limit).unwrap_or(false)
    }

    fn same_payload(&self, other: &Self) -> bool {
        // Our exclusive rename/hard link and chmod legitimately modify ctime
        // and permissions, not the object or verified content samples.
        self.handle == other.handle
            && self.stamp.len == other.stamp.len
            && self.stamp.modified == other.stamp.modified
            && self.samples == other.samples
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn install_sparse(cache: &ProxyCache, source: &Path, serial: u64, bytes: u64) -> ProxyEntry {
        let path = cache.0.root.join(format!("sparse-{serial}.mp4"));
        let file = File::create(&path).unwrap();
        file.set_len(bytes).unwrap();
        let mut permissions = file.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions).unwrap();
        let entry = ProxyEntry(Arc::new(Entry {
            file: PublishedPath { path: path.clone() },
            source: source.to_owned(),
            source_spec: ProxySource {
                video_stream: 0,
                width: 640,
                height: 480,
                fps: 24,
                frames: 48,
                timescale: 90_000,
            },
            source_seal: FileSeal::capture(source, MAX_PROXY_SOURCE_BYTES).unwrap(),
            proxy_seal: FileSeal::capture(&path, MAX_PROXY_ENTRY_BYTES).unwrap(),
            size: ProxySize::P360,
            serial,
            _workspace: Arc::clone(&cache.0.workspace),
        }));
        let key = Key::new(
            &source.with_file_name(format!("asset-{serial}.mp4")),
            ProxySize::P360,
        )
        .unwrap();
        let mut state = cache.state().unwrap();
        state.serial = serial;
        state.files.push(Arc::downgrade(&entry.0));
        state.entries.insert(key, entry.clone());
        entry
    }

    #[test]
    fn reservations_include_all_pinned_files_and_reclaim_only_idle_rows() {
        let source_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("source");
        fs::write(&source, b"immutable test source").unwrap();
        let cache = ProxyCache::new().unwrap();
        let mut pinned: Vec<_> = (1..=MAX_PROXY_ENTRIES as u64)
            .map(|id| install_sparse(&cache, &source, id, 1_024))
            .collect();
        assert_eq!(cache.clear_unused(), 0);
        assert!(cache.state().unwrap().reserve().is_err());
        let stale_path = pinned.remove(0).path().to_owned();
        assert!(stale_path.exists());
        let (serial, budget) = cache.state().unwrap().reserve().unwrap();
        assert_eq!(serial, MAX_PROXY_ENTRIES as u64 + 1);
        assert_eq!(budget, MAX_PROXY_ENTRY_BYTES);
        assert!(!stale_path.exists());
        assert!(pinned.iter().all(|e| e.path().is_file()));
        assert_eq!(fs::read(&source).unwrap(), b"immutable test source");
    }

    #[test]
    fn byte_budget_limits_staging_remaining_space_including_retired_leases() {
        let source_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("source");
        fs::write(&source, b"immutable test source").unwrap();
        let cache = ProxyCache::new().unwrap();
        let mut pinned: Vec<_> = (1..=5)
            .map(|id| install_sparse(&cache, &source, id, MAX_PROXY_ENTRY_BYTES))
            .collect();
        let left = MAX_PROXY_CACHE_BYTES - 5 * MAX_PROXY_ENTRY_BYTES;
        // A replaced key may be absent from lookup but its live path and bytes
        // still count. 5 sparse files are real and their logical sizes count.
        let key = Key::new(&source.with_file_name("asset-1.mp4"), ProxySize::P360).unwrap();
        cache.state().unwrap().entries.remove(&key);
        let orphan = pinned[0].path().to_owned();
        assert_eq!(cache.state().unwrap().reserve().unwrap().1, left);
        pinned.push(install_sparse(&cache, &source, 7, left));
        assert!(cache.state().unwrap().reserve().is_err());
        assert!(orphan.is_file());
        pinned.remove(0);
        assert!(!orphan.exists());
        assert_eq!(
            cache.state().unwrap().reserve().unwrap().1,
            MAX_PROXY_ENTRY_BYTES
        );
        assert!(pinned.iter().all(|e| e.path().is_file()));
    }
}
