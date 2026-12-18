//! Opt-in, bounded, local portable snapshot. No extraction, network, schema
//! changes, source writes, or history/autosave copying.
use crate::catalog_assets::{check_builtin_sound, known_sound_name, Sha256};
use crate::timeline::Timeline;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io::{BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_PORTABLE_ASSETS: usize = 32;
pub const MAX_PORTABLE_ASSET_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PORTABLE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PROJECT_BYTES: u64 = 16 * 1024 * 1024;
const MANIFEST_LIMIT: u64 = 64 * 1024;
const PROJECT: &str = "Project.kadrs";
const MANIFEST: &str = "KADRS-PORTABLE.json";
const MEDIA: &str = "media";
const FORMAT: &str = "kadrs.portable-directory";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableReceipt {
    pub project_file: PathBuf,
    pub manifest_file: PathBuf,
    pub assets: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    KadrsOriginalV1,
    ProjectInput,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    bytes: u64,
    sha256: String,
    origin: Origin,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: String,
    version: u32,
    project: String,
    project_sha256: String,
    assets: Vec<Entry>,
}

#[derive(Serialize)]
struct ProjectRef<'a> {
    version: u32,
    timeline: &'a Timeline,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectDoc {
    version: u32,
    timeline: Timeline,
}

fn alive(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "Portable copy canceled");
    Ok(())
}
fn local_drive(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let path = std::path::absolute(path)?;
        let first = path.components().next();
        ensure!(
            matches!(first,Some(Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))),
            "Portable copy expects a local drive path, not UNC or a device path"
        );
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

fn real_dir(path: &Path) -> Result<same_file::Handle> {
    local_drive(path)?;
    ensure!(
        fs::symlink_metadata(path)?.file_type().is_dir(),
        "Not a real folder: {}",
        path.display()
    );
    Ok(same_file::Handle::from_path(path)?)
}
fn regular(path: &Path) -> Result<Metadata> {
    local_drive(path)?;
    let m =
        fs::symlink_metadata(path).with_context(|| format!("Cannot inspect {}", path.display()))?;
    ensure!(
        m.file_type().is_file(),
        "Source is not a regular file, or is a symbolic link: {}",
        path.display()
    );
    Ok(m)
}
fn transfer(
    path: &Path,
    max: u64,
    mut output: impl Write,
    cancel: &AtomicBool,
) -> Result<(u64, String)> {
    alive(cancel)?;
    let named = regular(path)?;
    ensure!(
        named.len() <= max,
        "File exceeds portable size bound: {}",
        path.display()
    );
    let mut file = File::open(path)?;
    let before = file.metadata()?;
    ensure!(
        before.is_file() && before.len() == named.len(),
        "Portable source changed while opening"
    );
    let id = same_file::Handle::from_file(file.try_clone()?)?;
    ensure!(
        regular(path)?.len() == before.len() && same_file::Handle::from_path(path)? == id,
        "Portable source identity changed"
    );
    let mut count = 0u64;
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        alive(cancel)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        ensure!(
            count <= max && count <= before.len(),
            "Source grew during portable copy"
        );
        sha.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    let after = file.metadata()?;
    ensure!(
        count == before.len() && after.len() == count,
        "Source size changed during portable copy"
    );
    if let (Ok(a), Ok(b)) = (before.modified(), after.modified()) {
        ensure!(a == b, "Source edited during portable copy")
    }
    ensure!(
        regular(path)?.len() == count && same_file::Handle::from_path(path)? == id,
        "Source replaced during portable copy"
    );
    output.flush()?;
    alive(cancel)?;
    Ok((count, sha.finish_hex()))
}
fn data(path: &Path, limit: u64, cancel: &AtomicBool) -> Result<(Vec<u8>, String)> {
    let mut bytes = Vec::new();
    let (_, sha) = transfer(path, limit, &mut bytes, cancel)?;
    Ok((bytes, sha))
}
fn hash_name(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}
fn suffix(path: &Path) -> &'static str {
    let e = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default();
    [
        "mp4", "mov", "mkv", "webm", "avi", "mxf", "mts", "m2ts", "mpg", "mpeg", "ts", "wav",
        "aif", "aiff", "m4a", "aac", "mp3", "flac", "ogg", "opus", "png", "jpg", "jpeg", "webp",
        "gif", "bmp", "avif",
    ]
    .into_iter()
    .find(|x| e.eq_ignore_ascii_case(x))
    .unwrap_or("media")
}
fn allowed(path: &Path, origin: Origin) -> bool {
    let mut it = path.components();
    if !matches!(it.next(),Some(Component::Normal(a)) if a==MEDIA)
        || !matches!(it.next(), Some(Component::Normal(_)))
        || it.next().is_some()
    {
        return false;
    }
    let Some(n) = name(path) else { return false };
    match origin {
        Origin::KadrsOriginalV1 => known_sound_name(n).is_some(),
        Origin::ProjectInput => n.split_once('.').is_some_and(|(stem, e)| {
            let d = stem.strip_prefix("input-").unwrap_or_default();
            d.len() == 3
                && d.bytes().all(|x| x.is_ascii_digit())
                && (e == "media" || suffix(path) == e)
        }),
    }
}
fn sources(t: &Timeline) -> impl Iterator<Item = &Path> {
    t.base
        .clips
        .iter()
        .map(|x| x.media.path.as_path())
        .chain(t.overlays.iter().map(|x| x.media.path.as_path()))
        .chain(t.audio.iter().map(|x| x.path.as_path()))
}
fn sources_mut(t: &mut Timeline) -> impl Iterator<Item = &mut PathBuf> {
    t.base
        .clips
        .iter_mut()
        .map(|x| &mut x.media.path)
        .chain(t.overlays.iter_mut().map(|x| &mut x.media.path))
        .chain(t.audio.iter_mut().map(|x| &mut x.path))
}
fn total(a: u64, b: u64) -> Result<u64> {
    let s = a.checked_add(b).context("Portable byte count overflow")?;
    ensure!(
        b > 0 && b <= MAX_PORTABLE_ASSET_BYTES && s <= MAX_PORTABLE_BYTES,
        "Portable byte budget: 256 MiB/file and 512 MiB total"
    );
    Ok(s)
}
fn receipt(root: &Path, assets: usize, bytes: u64) -> PortableReceipt {
    PortableReceipt {
        project_file: root.join(PROJECT),
        manifest_file: root.join(MANIFEST),
        assets,
        bytes,
    }
}

/// Verify local bytes, an exact bounded manifest and a normally loadable
/// project. Checksums are integrity checks, not a signature or a license.
pub fn verify_portable_copy(root: &Path, cancel: &AtomicBool) -> Result<PortableReceipt> {
    alive(cancel)?;
    real_dir(root)?;
    real_dir(&root.join(MEDIA))?;
    let (b, _) = data(&root.join(MANIFEST), MANIFEST_LIMIT, cancel)?;
    let manifest: Manifest = serde_json::from_slice(&b)?;
    ensure!(
        manifest.format == FORMAT
            && manifest.version == 1
            && manifest.project == PROJECT
            && hash_name(&manifest.project_sha256),
        "Unsupported portable manifest"
    );
    ensure!(
        manifest.assets.len() <= MAX_PORTABLE_ASSETS,
        "Too many portable media assets"
    );
    let (b, sha) = data(&root.join(PROJECT), MAX_PROJECT_BYTES, cancel)?;
    ensure!(
        sha == manifest.project_sha256,
        "Portable project checksum mismatch"
    );
    let project: ProjectDoc = serde_json::from_slice(&b)?;
    ensure!(
        project.version == project.timeline.project_schema_version(),
        "Portable project schema contradicts contents"
    );
    let listed = sources(&project.timeline).collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    let mut size = 0;
    for x in &manifest.assets {
        let rel = Path::new(&x.path);
        ensure!(
            hash_name(&x.sha256) && allowed(rel, x.origin) && seen.insert(rel),
            "Invalid or repeated portable media path"
        );
        size = total(size, x.bytes)?;
        let p = root.join(rel);
        let (bytes, sha) = transfer(&p, x.bytes, std::io::sink(), cancel)?;
        ensure!(
            bytes == x.bytes && sha == x.sha256,
            "Portable media checksum mismatch: {}",
            x.path
        );
        if x.origin == Origin::KadrsOriginalV1 {
            let id = name(rel)
                .and_then(known_sound_name)
                .context("Unknown Kadrs Original")?;
            check_builtin_sound(&p, id)?;
        }
    }
    ensure!(
        listed == seen,
        "Portable manifest and project reference different sources"
    );
    Timeline::load(&root.join(PROJECT))
        .context("Portable project failed its ordinary open validation")?;
    Ok(receipt(root, manifest.assets.len(), size))
}

struct Reservation {
    root: PathBuf,
    identity: same_file::Handle,
    media: Option<same_file::Handle>,
    owned: Vec<PathBuf>,
    keep: bool,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if self.keep || real_dir(&self.root).ok().as_ref() != Some(&self.identity) {
            return;
        }
        let media = self.root.join(MEDIA);
        let has_media =
            self.media.is_some() && real_dir(&media).ok().as_ref() == self.media.as_ref();
        for f in self.owned.iter().rev() {
            if f.parent() == Some(&self.root) || (has_media && f.parent() == Some(&media)) {
                let _ = fs::remove_file(f);
            }
        }
        // Never recursive-delete anything under a user-selected parent.
        if has_media {
            let _ = fs::remove_dir(media);
        }
        let _ = fs::remove_dir(&self.root);
    }
}

/// Reserve a fresh directory, commit each file without clobbering and publish
/// the project file last. Active project/timeline and sources remain untouched.
pub fn write_portable_copy(
    cut: &Timeline,
    target: &Path,
    cancel: &AtomicBool,
) -> Result<PortableReceipt> {
    alive(cancel)?;
    cut.validate()?;
    let chosen = std::path::absolute(target)?;
    let parent = chosen
        .parent()
        .context("Portable destination has no parent")?;
    real_dir(parent)?;
    let leaf = chosen
        .file_name()
        .context("Portable copy needs a new folder name")?;
    ensure!(
        leaf.to_str()
            .is_some_and(|x| !x.is_empty() && x != "." && x != ".."),
        "Invalid portable folder name"
    );
    let dest = fs::canonicalize(parent)?.join(leaf);
    if fs::symlink_metadata(&dest).is_ok() {
        bail!("Portable copy refuses to overwrite an existing destination")
    }
    let mut rel_by_source = BTreeMap::<PathBuf, PathBuf>::new();
    let mut rel_by_canonical = BTreeMap::<PathBuf, PathBuf>::new();
    let mut jobs = Vec::new();
    let mut budget = 0;
    for source in sources(cut) {
        alive(cancel)?;
        if rel_by_source.contains_key(source) {
            continue;
        }
        let info = regular(source)?;
        let canonical = fs::canonicalize(source)?;
        if let Some(rel) = rel_by_canonical.get(&canonical) {
            rel_by_source.insert(source.to_owned(), rel.clone());
            continue;
        }
        ensure!(
            jobs.len() < MAX_PORTABLE_ASSETS,
            "Portable copy supports at most 32 source media files"
        );
        budget = total(budget, info.len())?;
        let source_name = name(source).context("Source name is invalid")?;
        let (leaf, origin) = if let Some(id) = known_sound_name(source_name) {
            check_builtin_sound(source, id)?;
            (source_name.to_owned(), Origin::KadrsOriginalV1)
        } else {
            (
                format!("input-{:03}.{}", jobs.len() + 1, suffix(source)),
                Origin::ProjectInput,
            )
        };
        let rel = PathBuf::from(MEDIA).join(leaf);
        ensure!(allowed(&rel, origin), "Invalid generated media path");
        rel_by_source.insert(source.to_owned(), rel.clone());
        rel_by_canonical.insert(canonical, rel.clone());
        jobs.push((source.to_owned(), rel, info.len(), origin));
    }
    alive(cancel)?;
    fs::create_dir(&dest).context("Could not reserve a fresh portable directory")?;
    let mut owned = Reservation {
        identity: real_dir(&dest)?,
        root: dest.clone(),
        media: None,
        owned: Vec::new(),
        keep: false,
    };
    let media = dest.join(MEDIA);
    fs::create_dir(&media)?;
    owned.media = Some(real_dir(&media)?);
    let mut entries = BTreeMap::<String, Entry>::new();
    for (from, rel, expected, origin) in jobs {
        let key = format!(
            "{MEDIA}/{}",
            name(&rel).context("Invalid generated filename")?
        );
        if let Some(previous) = entries.get(&key) {
            let id = name(&rel)
                .and_then(known_sound_name)
                .context("Portable name collision")?;
            ensure!(
                previous.origin == Origin::KadrsOriginalV1 && origin == Origin::KadrsOriginalV1,
                "Portable name collision"
            );
            check_builtin_sound(&from, id)?;
            continue;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&media)?;
        let (bytes, sha256) = transfer(&from, expected, BufWriter::new(tmp.as_file_mut()), cancel)?;
        ensure!(bytes == expected, "Source size changed after preflight");
        tmp.as_file().sync_all()?;
        if origin == Origin::KadrsOriginalV1 {
            let id = name(&rel)
                .and_then(known_sound_name)
                .context("Missing stock ID")?;
            check_builtin_sound(tmp.path(), id)?;
        }
        let to = dest.join(&rel);
        let _ = tmp
            .persist_noclobber(&to)
            .context("Portable source destination already exists")?;
        owned.owned.push(to);
        entries.insert(
            key.clone(),
            Entry {
                path: key,
                bytes,
                sha256,
                origin,
            },
        );
    }
    let mut portable = cut.clone();
    for path in sources_mut(&mut portable) {
        *path = rel_by_source
            .get(path)
            .cloned()
            .context("Unmapped portable source")?;
    }
    let mut project = tempfile::NamedTempFile::new_in(&dest)?;
    serde_json::to_writer_pretty(
        project.as_file_mut(),
        &ProjectRef {
            version: cut.project_schema_version(),
            timeline: &portable,
        },
    )?;
    project.as_file_mut().write_all(b"\n")?;
    project.as_file().sync_all()?;
    let (_, project_sha256) = transfer(project.path(), MAX_PROJECT_BYTES, std::io::sink(), cancel)?;
    let mut manifest = tempfile::NamedTempFile::new_in(&dest)?;
    serde_json::to_writer_pretty(
        manifest.as_file_mut(),
        &Manifest {
            format: FORMAT.into(),
            version: 1,
            project: PROJECT.into(),
            project_sha256,
            assets: entries.into_values().collect(),
        },
    )?;
    manifest.as_file_mut().write_all(b"\n")?;
    manifest.as_file().sync_all()?;
    let m = dest.join(MANIFEST);
    let p = dest.join(PROJECT);
    let _ = manifest
        .persist_noclobber(&m)
        .context("Portable manifest destination already exists")?;
    owned.owned.push(m);
    alive(cancel)?;
    let _ = project
        .persist_noclobber(&p)
        .context("Portable project destination already exists")?;
    owned.owned.push(p);
    let reply = verify_portable_copy(&dest, cancel)?;
    owned.keep = true;
    Ok(reply)
}
