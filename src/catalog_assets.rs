//! Materialize only the fixed, generated Kadrs Originals v1 sounds. The
//! project path is a location anchor, never a source of filename choices.
//! Existing assets are reused only after a bounded complete byte check.

use crate::catalog_synth::{sound_info, wav_bytes, SoundId};
use anyhow::{ensure, Context, Result};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

#[path = "catalog_sha.rs"]
mod sha;
pub use sha::{sha256_hex, Sha256};

pub const ORIGINALS_DIR: &str = "Kadrs Originals v1";
pub const MAX_BUILTIN_SOUND_BYTES: u64 = 1024 * 1024;

const SIGNAL: &str = "kadrs-originals-v1-signal.wav";
const PULSE: &str = "kadrs-originals-v1-pulse-loop.wav";
const AIR: &str = "kadrs-originals-v1-air-rise.wav";

pub fn known_sound_name(name: &str) -> Option<SoundId> {
    match name {
        SIGNAL => Some(SoundId::Signal),
        PULSE => Some(SoundId::PulseLoop),
        AIR => Some(SoundId::AirRise),
        _ => None,
    }
}

fn filename(id: SoundId) -> &'static str {
    match id {
        SoundId::Signal => SIGNAL,
        SoundId::PulseLoop => PULSE,
        SoundId::AirRise => AIR,
    }
}

pub const fn builtin_sound_sha256(id: SoundId) -> &'static str {
    // v1 deterministic recipe output, independently pinned using SHA-256
    // on actual Rust generator PCM/WAV bytes. A recipe change must not
    // silently replace the assets of existing projects.
    match id {
        SoundId::Signal => "e60fa1546f2e97a24b7cef24f608d670cc7f62f4c60a1d3eddf98317195c5e33",
        SoundId::PulseLoop => "01d3764d2fd513a82c573cb2070cca6fcf35142565640707d3e6b27b82e71322",
        SoundId::AirRise => "711d74375b4e6ab5e0b109da57a47298e4e378636962030359abded7be2d4c6d",
    }
}

fn expected_sound(id: SoundId) -> Result<Vec<u8>> {
    ensure!(
        sound_info(id).filename == filename(id),
        "Kadrs sound recipe has a different v1 filename"
    );
    let bytes = wav_bytes(id)?;
    ensure!(
        (44..=MAX_BUILTIN_SOUND_BYTES).contains(&(bytes.len() as u64))
            && sha256_hex(&bytes) == builtin_sound_sha256(id),
        "Kadrs sound recipe does not match the pinned Originals v1 bytes"
    );
    Ok(bytes)
}

/// Compare the entire existing regular, unlinked local file against its
/// canonical built-in WAV. Never trusts a filename, digest string or size by
/// itself. No writes or metadata changes are made to the file.
pub fn check_builtin_sound(path: &Path, id: SoundId) -> Result<()> {
    check_local(path)?;
    let parent = path.parent().context("Catalog sound has no parent")?;
    let dir = Directory::open(parent)?;
    let file = path.file_name().context("Catalog sound has no filename")?;
    let expected = expected_sound(id)?;
    verify_file(&dir.anchored().join(file), &expected)?;
    dir.verify_named(parent)?;
    Ok(())
}

/// Materialize a built-in sound beside an existing saved .kadrs project.
/// No substitutions to arbitrary names or locations, no target replace,
/// and no removal of competing files on failure.
pub fn ensure_sound(project_file: &Path, id: SoundId) -> Result<PathBuf> {
    check_local(project_file)?;
    ensure!(
        project_file
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kadrs")),
        "Save a named .kadrs project before adding a catalog sound"
    );
    let parent_path = project_file
        .parent()
        .context("Saved project has no parent directory")?;
    let project_name = project_file
        .file_name()
        .context("No saved project filename")?;
    let parent = Directory::open(parent_path)?;
    let project_side = parent.anchored().join(project_name);
    let (_project, prior_project) = checked_file(&project_side)
        .context("Save the existing project before adding a catalog sound")?;
    let bytes = expected_sound(id)?;

    let dir_side = parent.anchored().join(ORIGINALS_DIR);
    match create_private_dir(&dir_side) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).context("Could not create the local Kadrs Originals directory")
        }
    }
    // The local path and the anchored path must refer to the current
    // parent and directory. Keep their directory handles across publish.
    let directory = Directory::open_pinned(&dir_side)?;
    let dir_named = parent_path.join(ORIGINALS_DIR);
    let check_destination = || -> Result<()> {
        parent.verify_named(parent_path)?;
        directory.verify_named(&dir_named)?;
        let (_, current_project) = checked_file(&project_side)
            .context("Saved project changed while preparing the catalog sound")?;
        ensure!(
            prior_project == current_project,
            "Saved project changed while preparing the catalog sound"
        );
        Ok(())
    };
    check_destination()?;
    let dir_anchor = directory.anchored();
    let target = dir_anchor.join(filename(id));
    match fs::symlink_metadata(&target) {
        Ok(_) => verify_file(&target, &bytes)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut staged = tempfile::Builder::new()
                .prefix(".kadrs-original-")
                .tempfile_in(&dir_anchor)
                .context("Could not stage a local Kadrs sound")?;
            staged
                .write_all(&bytes)
                .context("Could not write complete Kadrs sound")?;
            staged
                .as_file()
                .sync_all()
                .context("Could not flush the staged Kadrs sound")?;
            check_destination()?;
            match staged.persist_noclobber(&target) {
                Ok(_) => {}
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    // A concurrent request (or an unrelated creator) won.
                    // Never overwrite the winner or delete the destination.
                }
                Err(error) => {
                    return Err(error.error)
                        .context("Could not publish a local Kadrs sound without replacement")
                }
            }
            verify_file(&target, &bytes)?;
        }
        Err(error) => return Err(error).context("Could not inspect the existing catalog target"),
    }
    check_destination()?;
    Ok(dir_named.join(filename(id)))
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn check_local(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && !path.to_string_lossy().contains("://")
            && path
                .components()
                .all(|c| !matches!(c, Component::ParentDir)),
        "An absolute local catalog path without parent traversal is required"
    );
    #[cfg(windows)]
    {
        use std::path::Prefix;
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "Catalog files must be on a local disk, not a UNC/device path"
        );
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity(u64, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    identity: Identity,
    length: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

struct Directory {
    path: PathBuf,
    file: File,
    identity: Identity,
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        // A caller-supplied path cannot come through directory aliases.
        // Our internal descriptor path below is the only intentional alias.
        for ancestor in path.ancestors() {
            let meta = fs::symlink_metadata(ancestor)
                .context("Catalog parent directory does not exist")?;
            ensure!(
                meta.is_dir() && !is_alias(&meta),
                "Catalog path contains a symlink or non-directory parent"
            );
        }
        Self::open_pinned(path)
    }

    fn open_pinned(path: &Path) -> Result<Self> {
        let before = fs::symlink_metadata(path).context("Could not inspect catalog directory")?;
        ensure!(
            before.is_dir() && !is_alias(&before),
            "Catalog directory is not a real local directory"
        );
        let file = open_no_follow(path, true).context("Could not open catalog directory")?;
        let after = file.metadata()?;
        ensure!(
            after.is_dir() && !is_alias(&after),
            "Catalog directory was replaced"
        );
        let (identity, _) = identity_of(&file, &after)?;
        check_inode(&before, identity)?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            identity,
        })
    }

    fn anchored(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // Do not reopen an actor-swappable pathname for creation,
            // staging or publication in the held Linux directory.
            PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Windows directory handle excludes delete sharing, so a held
            // object cannot be renamed underneath these normal operations.
            self.path.clone()
        }
    }

    fn verify_named(&self, path: &Path) -> Result<()> {
        // Holding the file is part of the guard even on platforms that
        // cannot use it to derive a procfs descriptor pathname.
        let _held = &self.file;
        ensure!(
            Self::open(path)?.identity == self.identity,
            "Catalog directory {} changed while preparing the sound",
            self.path.display()
        );
        Ok(())
    }
}

fn checked_file(path: &Path) -> Result<(File, Stamp)> {
    let before =
        fs::symlink_metadata(path).with_context(|| format!("Cannot inspect {}", path.display()))?;
    ensure!(
        before.is_file() && !is_alias(&before),
        "Catalog file is a symlink or not a regular file"
    );
    let file = open_no_follow(path, false).context("Could not open the local catalog file")?;
    let stamp = file_stamp(&file)?;
    check_inode(&before, stamp.identity)?;
    Ok((file, stamp))
}

fn file_stamp(file: &File) -> Result<Stamp> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !is_alias(&meta),
        "Catalog file was replaced by a symlink or non-regular file"
    );
    let (identity, links) = identity_of(file, &meta)?;
    ensure!(
        links == 1,
        "Catalog assets and saved project must not be hard-linked"
    );
    Ok(Stamp {
        identity,
        length: meta.len(),
        modified: meta.modified()?,
        #[cfg(unix)]
        changed: {
            use std::os::unix::fs::MetadataExt;
            (meta.ctime(), meta.ctime_nsec())
        },
    })
}

fn verify_file(path: &Path, expected: &[u8]) -> Result<()> {
    let (mut file, original) = checked_file(path)?;
    ensure!(
        original.length == expected.len() as u64 && original.length <= MAX_BUILTIN_SOUND_BYTES,
        "Existing catalog sound does not match Originals v1; it was not overwritten"
    );
    let mut block = [0; 16 * 1024];
    for want in expected.chunks(block.len()) {
        let actual = &mut block[..want.len()];
        file.read_exact(actual)
            .context("Catalog sound changed while checking complete bytes")?;
        ensure!(
            actual == want,
            "Existing catalog sound does not match Originals v1; it was not overwritten"
        );
    }
    ensure!(
        file.read(&mut block[..1])? == 0,
        "Catalog sound grew while checking complete bytes"
    );
    let (_, named) = checked_file(path)?;
    ensure!(
        file_stamp(&file)? == original && named == original,
        "Catalog sound changed while it was being verified"
    );
    Ok(())
}

fn is_alias(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Reject Windows junctions and other reparse points as well.
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

fn open_no_follow(path: &Path, directory: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Linux O_NOFOLLOW + O_NONBLOCK prevents following a swapped
        // final link or blocking on a FIFO changed after lstat.
        const O_NOFOLLOW: i32 = 0x2_0000;
        const O_NONBLOCK: i32 = 0x800;
        const O_DIRECTORY: i32 = 0x1_0000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK | if directory { O_DIRECTORY } else { 0 });
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const SHARE_READ: u32 = 1;
        const SHARE_WRITE: u32 = 2;
        options.custom_flags(
            FILE_FLAG_OPEN_REPARSE_POINT
                | if directory {
                    FILE_FLAG_BACKUP_SEMANTICS
                } else {
                    0
                },
        );
        // Permit reading back a verified NamedTempFile whose own writer
        // is still open; checking metadata before/after detects edits.
        // FILE_SHARE_DELETE stays off for both file and directory handles.
        options.share_mode(SHARE_READ | SHARE_WRITE);
    }
    let _ = directory;
    options.open(path)
}

#[cfg(unix)]
fn identity_of(_file: &File, meta: &Metadata) -> Result<(Identity, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((Identity(meta.dev(), meta.ino()), meta.nlink()))
}

#[cfg(windows)]
fn identity_of(file: &File, _meta: &Metadata) -> Result<(Identity, u64)> {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;

    // BY_HANDLE_FILE_INFORMATION has 13 DWORDs (FILETIMEs are pairs).
    #[repr(C)]
    struct Information {
        attributes: u32,
        creation: [u32; 2],
        accessed: [u32; 2],
        written: [u32; 2],
        serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(handle: *mut c_void, information: *mut Information) -> i32;
    }
    let mut out = MaybeUninit::<Information>::uninit();
    // Both arguments are valid for the duration of this synchronous call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), out.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error())
            .context("Could not check Windows catalog file identity");
    }
    let out = unsafe { out.assume_init() };
    Ok((
        Identity(
            u64::from(out.serial),
            (u64::from(out.index_high) << 32) | u64::from(out.index_low),
        ),
        u64::from(out.links),
    ))
}

#[cfg(not(any(unix, windows)))]
fn identity_of(_file: &File, _meta: &Metadata) -> Result<(Identity, u64)> {
    anyhow::bail!("This platform cannot verify a local catalog file identity")
}

fn check_inode(before: &Metadata, identity: Identity) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            Identity(before.dev(), before.ino()) == identity,
            "Catalog path changed between inspection and open"
        );
    }
    let _ = (before, identity);
    Ok(())
}
