//! A live local-media identity receipt, not a content hash or a file lease.
//! Keep the observed file open and recheck the names at trust boundaries;
//! this does not make a later independent decoder open atomic with the check.

use crate::media::is_local;
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use std::{
    fs::{self, Metadata, OpenOptions},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// Held evidence of the original file behind one exact authored locator.
/// Share a live witness using `Arc`; do not recreate or persist its evidence.
#[derive(Debug)]
pub struct MediaSourceWitness {
    requested: PathBuf,
    canonical: PathBuf,
    held: Handle,
    stamp: FileStamp,
}

impl MediaSourceWitness {
    /// Capture an existing nonempty regular file under an absolute local
    /// name. The leaf itself cannot be a symbolic link. Directory aliases
    /// use their ordinary canonical resolution and must remain unchanged.
    pub fn capture(path: &Path) -> Result<Self> {
        require_local(path)?;
        let stamp = FileStamp::named(path)?;
        let canonical = resolve_local(path)?;
        let held = open_matching(path, &stamp)?;
        let witness = Self {
            requested: path.to_path_buf(),
            canonical,
            held,
            stamp,
        };
        // A fresh safe open must still agree with the first open and the
        // checked canonical name before issuing a usable receipt.
        witness.revalidate()?;
        Ok(witness)
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical
    }

    /// Recheck both the authored and canonical locators against the same
    /// retained file, including its current descriptor metadata.
    pub fn revalidate(&self) -> Result<()> {
        self.check_names()?;
        let current = open_matching(&self.requested, &self.stamp)?;
        ensure!(
            current == self.held,
            "Media original was replaced at its authored path"
        );
        if self.requested.as_os_str() != self.canonical.as_os_str() {
            let canonical = open_matching(&self.canonical, &self.stamp)?;
            ensure!(
                canonical == self.held,
                "Media original was replaced at its canonical path"
            );
        }
        self.check_names()?;
        ensure!(
            FileStamp::of(&self.held.as_file().metadata()?)? == self.stamp,
            "Held media original changed on disk"
        );
        Ok(())
    }

    /// A differently spelled pathname is not the captured project locator,
    /// even if it happens to name the same inode or normalizes identically.
    pub fn revalidate_at(&self, path: &Path) -> Result<()> {
        ensure!(
            path.as_os_str() == self.requested.as_os_str(),
            "Media original path changed; analyze the source again"
        );
        self.revalidate()
    }

    fn check_names(&self) -> Result<()> {
        require_local(&self.requested)?;
        require_local(&self.canonical)?;
        ensure!(
            FileStamp::named(&self.requested)? == self.stamp
                && resolve_local(&self.requested)?.as_os_str() == self.canonical.as_os_str()
                && FileStamp::named(&self.canonical)? == self.stamp,
            "Media original name, location or metadata changed on disk"
        );
        Ok(())
    }
}

fn require_local(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && is_local(path),
        "Media original needs an absolute local file path"
    );
    Ok(())
}

fn resolve_local(path: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("Cannot resolve media original {}", path.display()))?;
    require_local(&canonical)?;
    Ok(canonical)
}

fn open_matching(path: &Path, stamp: &FileStamp) -> Result<Handle> {
    require_local(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        const O_PATH: i32 = 0o10000000;
        // O_PATH is metadata-only on Linux: opening a swapped FIFO or
        // device does not activate it. With NOFOLLOW a swapped symlink can
        // only produce a descriptor to the link itself, rejected by fstat.
        options.custom_flags(O_PATH | O_NOFOLLOW | O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .with_context(|| format!("Cannot hold media original {}", path.display()))?;
    ensure!(
        FileStamp::of(&file.metadata()?)? == *stamp,
        "Opened media original differs from the checked file"
    );
    Handle::from_file(file).context("Cannot identify the held media original")
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
}

impl FileStamp {
    fn named(path: &Path) -> Result<Self> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("Cannot inspect media original {}", path.display()))?;
        Self::of(&metadata)
    }

    fn of(metadata: &Metadata) -> Result<Self> {
        ensure!(
            metadata.is_file() && metadata.len() > 0,
            "Media original must be a nonempty regular file, not a link or device"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            ensure!(
                metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "Media original cannot be a reparse point"
            );
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            bytes: metadata.len(),
            modified: metadata
                .modified()
                .context("Cannot read media modification time")?,
            #[cfg(unix)]
            unix: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_file_exact_authored_spelling_and_local_gate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("Ordinary audio.wav");
        let alias = dir.path().join(".").join("Ordinary audio.wav");
        fs::write(&source, b"owned source")?;
        let witness = MediaSourceWitness::capture(&source)?;
        witness.revalidate()?;
        witness.revalidate_at(&source)?;
        assert_eq!(witness.canonical_path(), source.canonicalize()?);
        assert_eq!(alias, source);
        assert_ne!(alias.as_os_str(), source.as_os_str());
        assert!(witness.revalidate_at(&alias).is_err());
        let alias_witness = MediaSourceWitness::capture(&alias)?;
        alias_witness.revalidate_at(&alias)?;
        assert!(alias_witness.revalidate_at(&source).is_err());
        assert_eq!(alias_witness.canonical_path(), witness.canonical_path());
        assert!(require_local(Path::new("relative/a.wav")).is_err());
        #[cfg(unix)]
        assert!(require_local(Path::new("/prefix/https://local/a.wav")).is_err());
        #[cfg(windows)]
        {
            assert!(require_local(Path::new(r"\\example\share\input.wav")).is_err());
            assert!(require_local(Path::new(r"\\.\PhysicalDrive0")).is_err());
        }
        for path in [
            dir.path().to_path_buf(),
            dir.path().join("missing.wav"),
            dir.path().join("empty.wav"),
        ] {
            if path.ends_with("empty.wav") {
                fs::write(&path, [])?;
            }
            assert!(MediaSourceWitness::capture(&path).is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    mod unix_tests {
        use super::*;
        use std::{
            fs::{File, FileTimes},
            os::unix::fs::{symlink, MetadataExt},
            time::{Duration, UNIX_EPOCH},
        };

        fn time() -> SystemTime {
            UNIX_EPOCH + Duration::new(1_700_000_000, 112_233_445)
        }

        fn set_mtime(path: &Path, modified: SystemTime) -> Result<()> {
            File::open(path)?.set_times(FileTimes::new().set_modified(modified))?;
            Ok(())
        }

        #[test]
        fn refuses_equal_size_equal_mtime_atomic_replacement_and_admits_fresh_capture() -> Result<()>
        {
            let dir = tempfile::tempdir()?;
            let original = dir.path().join("source.wav");
            let fresh = dir.path().join("replacement.wav");
            fs::write(&original, b"Wave A")?;
            set_mtime(&original, time())?;
            let before = fs::metadata(&original)?;
            let retained = MediaSourceWitness::capture(&original)?;
            fs::write(&fresh, b"Wave B")?;
            set_mtime(&fresh, before.modified()?)?;
            fs::rename(&fresh, &original)?;
            let after = fs::metadata(&original)?;
            assert_eq!(before.len(), after.len());
            assert_eq!(before.modified()?, after.modified()?);
            assert_ne!((before.dev(), before.ino()), (after.dev(), after.ino()));
            assert!(retained.revalidate_at(&original).is_err());
            // Old object remains pinned even after unlink; the fresh pathname
            // is then eligible to generate its own independent receipt.
            assert_eq!(retained.held.as_file().metadata()?.ino(), before.ino());
            let next = MediaSourceWitness::capture(&original)?;
            next.revalidate_at(&original)?;
            assert_ne!(retained.held, next.held);
            Ok(())
        }

        #[test]
        fn detects_same_inode_in_place_change_despite_restored_mtime() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("same inode.wav");
            fs::write(&file, b"sample A")?;
            set_mtime(&file, time())?;
            let before = fs::metadata(&file)?;
            let retained = MediaSourceWitness::capture(&file)?;
            // Give slower filesystem timestamp resolutions a chance to
            // visibly advance ctime, without relying on wall-clock ordering.
            let ctime = |m: &Metadata| (m.ctime(), m.ctime_nsec());
            let mut after = None;
            for delay in [1, 25, 1_050].map(Duration::from_millis) {
                std::thread::sleep(delay);
                fs::write(&file, b"sample B")?;
                set_mtime(&file, before.modified()?)?;
                let m = fs::metadata(&file)?;
                if ctime(&m) != ctime(&before) {
                    after = Some(m);
                    break;
                }
            }
            let after = after.context("Fixture filesystem must expose the changed ctime")?;
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
            assert_eq!(before.len(), after.len());
            assert_eq!(before.modified()?, after.modified()?);
            assert!(retained.revalidate().is_err());
            Ok(())
        }

        #[test]
        fn leaf_repoint_and_parent_alias_are_not_equivalent_to_the_original_name() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let a = dir.path().join("a");
            let b = dir.path().join("b");
            fs::create_dir(&a)?;
            fs::create_dir(&b)?;
            let source = a.join("source.wav");
            let second_spelling = b.join("source.wav");
            let alias = dir.path().join("parent alias");
            fs::write(&source, b"samples")?;
            fs::hard_link(&source, &second_spelling)?;
            symlink(&a, &alias)?;
            let authored = alias.join("source.wav");
            let aliased = MediaSourceWitness::capture(&authored)?;
            aliased.revalidate_at(&authored)?;
            assert_eq!(aliased.canonical_path(), source.canonicalize()?);
            assert!(aliased.revalidate_at(&source).is_err());
            fs::remove_file(&alias)?;
            symlink(&a, &alias)?;
            aliased.revalidate()?;
            // Both paths retain the identical object/metadata, but the
            // authored parent now resolves to a different canonical name.
            fs::remove_file(&alias)?;
            symlink(&b, &alias)?;
            assert_eq!(fs::metadata(&authored)?.ino(), aliased.stamp.unix.1);
            assert!(aliased.revalidate().is_err());

            let plain = MediaSourceWitness::capture(&source)?;
            fs::remove_file(&source)?;
            assert!(plain.revalidate().is_err());
            symlink(&second_spelling, &source)?;
            assert!(plain.revalidate().is_err());
            assert!(MediaSourceWitness::capture(&source).is_err());
            Ok(())
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn swapped_fifo_and_device_refuse_even_at_the_final_open() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("source.wav");
            fs::write(&path, b"original")?;
            let witness = MediaSourceWitness::capture(&path)?;
            fs::remove_file(&path)?;
            let status = std::process::Command::new("mkfifo").arg(&path).status()?;
            assert!(status.success());
            let (send, receive) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                // The direct call emulates replacement after a successful
                // regular precheck. No writer connects to this FIFO.
                let decisive = open_matching(&path, &witness.stamp).is_err();
                let checked =
                    witness.revalidate().is_err() && MediaSourceWitness::capture(&path).is_err();
                let device = MediaSourceWitness::capture(Path::new("/dev/null")).is_err();
                let _ = send.send((decisive, checked, device));
            });
            assert_eq!(
                receive.recv_timeout(Duration::from_secs(3))?,
                (true, true, true)
            );
            Ok(())
        }
    }
}
