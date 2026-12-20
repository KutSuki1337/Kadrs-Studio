//! Live bounded whole-file proof for the deliberate missing-original repair.
//! This reads one named local locator, not a fuzzy media match or history.
//! The held original binds the Review/Apply or render publication to the
//! same file; a cheap late check does not claim an unchangeable file lock.

use crate::{
    catalog_assets::Sha256,
    media_relink_identity::{RelinkFingerprint, MAX_RELINK_BYTES},
};
use anyhow::{bail, ensure, Context, Result};
use same_file::Handle;
use std::{
    fmt,
    fs::{self, Metadata, OpenOptions},
    io::{ErrorKind, Read},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

const CHUNK_BYTES: usize = 64 * 1024;
const LIMIT: Duration = Duration::from_secs(20);
const MAX_COMPONENTS: usize = 256;

pub struct RelinkWitness {
    requested: PathBuf,
    path: PathBuf,
    held: Handle,
    stamp: Stamp,
    fingerprint: RelinkFingerprint,
}

impl fmt::Debug for RelinkWitness {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("RelinkWitness")
            .field("bytes", &self.fingerprint.bytes)
            .finish_non_exhaustive()
    }
}

impl RelinkWitness {
    /// The canonical runtime locator, not a replacement copy.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Use the same readable handle that was measured, not a fresh path open.
    pub(crate) fn held_source(&self) -> &fs::File {
        self.held.as_file()
    }

    pub fn fingerprint(&self) -> &RelinkFingerprint {
        &self.fingerprint
    }

    /// Revalidate original identity and metadata without reading media bytes.
    pub fn revalidate(&self) -> Result<()> {
        let observed = || -> Result<()> {
            require_parents(&self.requested, false)?;
            let direct = named_file(&self.requested)?;
            let current_path = self.requested.canonicalize()?;
            ensure!(current_path == self.path, "Путь к файлу изменился");
            let canonical = named_file(&self.path)?;
            ensure!(
                direct == self.stamp
                    && canonical == self.stamp
                    && Stamp::of(&self.held.as_file().metadata()?)? == self.stamp,
                "Изменились файл или его метаданные"
            );
            #[cfg(not(unix))]
            ensure!(
                Handle::from_path(&self.requested)? == self.held
                    && Handle::from_path(&self.path)? == self.held,
                "Изменилось системное удостоверение файла"
            );
            Ok(())
        };
        observed().context("Исходник изменился после проверки; выберите и проверьте его заново")
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}

impl Stamp {
    fn of(metadata: &Metadata) -> Result<Self> {
        ensure!(
            metadata.is_file() && (1..=MAX_RELINK_BYTES).contains(&metadata.len()),
            "Нужен обычный непустой файл не больше 256 МиБ"
        );
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                metadata.nlink() == 1,
                "Не принимаются файлы с несколькими жёсткими ссылками"
            );
            (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        };
        Ok(Self {
            bytes: metadata.len(),
            modified: metadata
                .modified()
                .context("Не удалось определить время изменения файла")?,
            #[cfg(unix)]
            inode,
        })
    }
}

/// Require actual absence of the exact old, absolute locator. A missing
/// regular parent directory is acceptable; an alias, dangling symlink,
/// permission error or path through a non-directory is not proof of absence.
pub fn require_missing_original(path: &Path) -> Result<()> {
    safe_locator(path)?;
    absent_endpoint(path)?;
    require_parents(path, true)?;
    absent_endpoint(path)
}

fn absent_endpoint(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => bail!("Старый путь существует. Нельзя заменять доступный исходник или ссылку"),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).context("Не удалось доказать, что старый путь действительно отсутствует")
        }
    }
}

/// Stream SHA-256 using one reusable 64 KiB buffer, over the full
/// observed extent including the original physical EOF. It performs
/// no writes, probing, copying, or network resolution.
pub fn measure_relink_source(path: &Path, cancel: &AtomicBool) -> Result<RelinkWitness> {
    measure_relink_source_limited(path, cancel, MAX_RELINK_BYTES)
}

/// An internal narrower profile must cap the same named-file stamp that
/// subsequent canonical, opened-handle and EOF checks actually witness.
/// An external metadata precheck alone would allow a swapped larger file.
pub(crate) fn measure_relink_source_limited(
    path: &Path,
    cancel: &AtomicBool,
    max_bytes: u64,
) -> Result<RelinkWitness> {
    let deadline = Instant::now() + LIMIT;
    let check = || check_budget(deadline, cancel);

    check()?;
    ensure!(
        (1..=MAX_RELINK_BYTES).contains(&max_bytes),
        "Недопустимый предел проверки исходника"
    );
    safe_locator(path)?;
    require_parents(path, false)?;
    let before = named_file(path)?;
    ensure!(
        before.bytes <= max_bytes,
        "Размер исходника превышает предел проверки {max_bytes} байт"
    );
    let verified = path
        .canonicalize()
        .context("Не удалось определить точное расположение исходника")?;
    safe_locator(&verified)?;
    require_parents(&verified, false)?;
    ensure!(
        named_file(&verified)? == before,
        "Исходник изменился при проверке пути"
    );
    check()?;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not follow a replaced final symlink or block on a replaced FIFO.
        options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    let mut file = options
        .open(&verified)
        .context("Не удалось открыть обычный исходник")?;
    ensure!(
        Stamp::of(&file.metadata()?)? == before,
        "Исходник изменился при открытии"
    );
    let hash = hash_extent(&mut file, before.bytes, check)?;
    let fingerprint = RelinkFingerprint {
        bytes: before.bytes,
        sha256: hash,
    };
    fingerprint.validate()?;
    let witness = RelinkWitness {
        requested: path.to_path_buf(),
        path: verified,
        held: Handle::from_file(file)?,
        stamp: before,
        fingerprint,
    };
    check()?;
    witness.revalidate()?;
    check()?;
    Ok(witness)
}

fn check_budget(deadline: Instant, cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходника отменена"
    );
    ensure!(
        Instant::now() < deadline,
        "Проверка исходника не завершилась за 20 секунд"
    );
    Ok(())
}

fn hash_extent(
    mut input: impl Read,
    bytes: u64,
    mut check: impl FnMut() -> Result<()>,
) -> Result<String> {
    ensure!(
        (1..=MAX_RELINK_BYTES).contains(&bytes),
        "Недопустимый размер исходника"
    );
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut left = bytes;
    loop {
        check()?;
        // After the expected extent, a one-byte EOF probe detects growth.
        let wanted = left.min(CHUNK_BYTES as u64).max(1) as usize;
        let count = match input.read(&mut buffer[..wanted]) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => result.context("Ошибка чтения байтов исходника")?,
        };
        check()?;
        if left == 0 {
            ensure!(count == 0, "Файл вырос во время проверки");
            return Ok(hash.finish_hex());
        }
        ensure!(count != 0, "Файл обрезан во время проверки");
        hash.update(&buffer[..count]);
        left -= count as u64;
    }
}

fn named_file(path: &Path) -> Result<Stamp> {
    let metadata = fs::symlink_metadata(path).context("Не удалось проверить файл исходника")?;
    ensure!(
        !is_alias(&metadata),
        "Символические ссылки не принимаются за исходник"
    );
    Stamp::of(&metadata)
}

fn is_alias(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Includes junctions, placeholders, and other reparse-backed endpoints.
        metadata.file_attributes() & 0x0400 != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn safe_locator(path: &Path) -> Result<()> {
    let raw = path.as_os_str().as_encoded_bytes();
    let is_separator = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && !raw.windows(3).any(|p| p == b"://")
            && !raw.starts_with(b"//")
            && !raw.last().is_some_and(|&b| is_separator(b))
            && raw
                .split(|&b| is_separator(b))
                .all(|part| part != b"." && part != b".."),
        "Нужен абсолютный локальный путь к файлу, не сетевой адрес или папка"
    );
    let mut count = 0;
    for component in path.components() {
        count += 1;
        ensure!(
            count <= MAX_COMPONENTS
                && !matches!(component, Component::ParentDir | Component::CurDir),
            "Путь исходника неоднозначен"
        );
        #[cfg(windows)]
        match component {
            Component::Prefix(p) => ensure!(
                matches!(
                    p.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                ),
                "Сетевые пути и имена устройств не принимаются"
            ),
            Component::Normal(p) => ensure!(
                !p.as_encoded_bytes().contains(&b':')
                    && !p
                        .as_encoded_bytes()
                        .last()
                        .is_some_and(|b| matches!(b, b'.' | b' ')),
                "Неоднозначный путь или альтернативный поток Windows"
            ),
            _ => {}
        }
    }
    Ok(())
}

fn require_parents(path: &Path, missing_is_ok: bool) -> Result<()> {
    let parents: Vec<_> = path.ancestors().skip(1).collect();
    for parent in parents.into_iter().rev() {
        match fs::symlink_metadata(parent) {
            Ok(meta) => ensure!(
                meta.is_dir() && !is_alias(&meta),
                "Путь проходит через ссылку или объект, который не является папкой"
            ),
            Err(error) if missing_is_ok && error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("Не удалось проверить папку исходника"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_unicode_copy_and_same_size_wrong_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Исходник #1.mov");
        let copy = root.path().join("Перемещённое 📽.mov");
        let wrong = root.path().join("Другой файл.mov");
        let mut data: Vec<_> = (0..(2 * CHUNK_BYTES + 17))
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&path, &data).unwrap();
        let run = AtomicBool::new(false);
        let original = measure_relink_source(&path, &run).unwrap();
        assert_eq!(original.path(), path.canonicalize().unwrap());
        assert_eq!(original.fingerprint().bytes, data.len() as u64);
        assert_eq!(
            original.fingerprint().sha256,
            crate::catalog_assets::sha256_hex(&data)
        );
        assert!(require_missing_original(&path).is_err());
        fs::rename(&path, &copy).unwrap();
        require_missing_original(&path).unwrap();
        assert!(original.revalidate().is_err());
        let replacement = measure_relink_source(&copy, &run).unwrap();
        assert_eq!(original.fingerprint(), replacement.fingerprint());
        data[CHUNK_BYTES + 6] ^= 0x80;
        fs::write(&wrong, &data).unwrap();
        let wrong = measure_relink_source(&wrong, &run).unwrap();
        assert_eq!(wrong.fingerprint().bytes, replacement.fingerprint().bytes);
        assert_ne!(wrong.fingerprint(), replacement.fingerprint());
        replacement.revalidate().unwrap();
    }

    #[test]
    fn same_bytes_path_swap_and_empty_cancel_oversize_are_handled() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("selected.mov");
        let another = root.path().join("other.mov");
        let initial = root.path().join("original-held.mov");
        fs::write(&path, b"video proof bytes").unwrap();
        fs::write(&another, b"video proof bytes").unwrap();
        let run = AtomicBool::new(false);
        let witness = measure_relink_source(&path, &run).unwrap();
        fs::rename(&path, &initial).unwrap();
        fs::rename(&another, &path).unwrap();
        assert!(witness.revalidate().is_err());
        assert_eq!(
            witness.fingerprint(),
            measure_relink_source(&path, &run).unwrap().fingerprint()
        );

        let empty = root.path().join("zero.mov");
        let too_large = root.path().join("too-large.mov");
        fs::File::create(&empty).unwrap();
        fs::File::create(&too_large)
            .unwrap()
            .set_len(MAX_RELINK_BYTES + 1)
            .unwrap();
        assert!(measure_relink_source(&empty, &run).is_err());
        assert!(measure_relink_source(&too_large, &run).is_err());
        assert!(measure_relink_source(root.path(), &run).is_err());
        assert!(measure_relink_source(Path::new("relative.mov"), &run).is_err());
        assert!(measure_relink_source(&path, &AtomicBool::new(true))
            .unwrap_err()
            .to_string()
            .contains("отменена"));
        require_missing_original(&root.path().join("moved").join("deeper.mov")).unwrap();
        assert!(require_missing_original(&path.join("non-directory.mov")).is_err());
        let dot = root.path().join("moved/./deeper.mov");
        assert!(require_missing_original(&dot).is_err());
        assert!(require_missing_original(&root.path().join("moved/")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_living_or_broken_symlink_hardlinks_and_aliased_parents() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("source.mov");
        let linked = root.path().join("hardlink.mov");
        let alias = root.path().join("alias.mov");
        let missing = root.path().join("moved-away.mov");
        let broken = root.path().join("broken");
        let neighbor = root.path().join("other");
        let aliased_parent = root.path().join("aliased-folder");
        fs::write(&real, b"video proof bytes").unwrap();
        symlink(&real, &alias).unwrap();
        symlink(&missing, &broken).unwrap();
        fs::create_dir(&neighbor).unwrap();
        symlink(&neighbor, &aliased_parent).unwrap();
        fs::hard_link(&real, &linked).unwrap();
        let run = AtomicBool::new(false);
        for path in [&real, &linked, &alias, &broken] {
            assert!(measure_relink_source(path, &run).is_err());
            assert!(require_missing_original(path).is_err());
        }
        assert!(require_missing_original(&broken.join("nested.mov")).is_err());
        assert!(require_missing_original(&aliased_parent.join("nested.mov")).is_err());
    }

    #[test]
    fn narrower_profile_bounds_the_named_stamp_before_hashing() {
        let root = tempfile::tempdir().unwrap();
        let beyond = root.path().join("oversize sparse.mov");
        let cap = 64 * 1024 * 1024;
        fs::File::create(&beyond).unwrap().set_len(cap + 1).unwrap();
        let run = AtomicBool::new(false);
        let err = measure_relink_source_limited(&beyond, &run, cap).unwrap_err();
        assert!(err.to_string().contains("67108864 байт"), "{err:#}");

        let path = root.path().join("exact at cap.mov");
        let bytes = b"small original bytes";
        fs::write(&path, bytes).unwrap();
        let exact = measure_relink_source_limited(&path, &run, bytes.len() as u64).unwrap();
        let legacy = measure_relink_source(&path, &run).unwrap();
        assert_eq!(exact.fingerprint(), legacy.fingerprint());
        assert!(measure_relink_source_limited(&path, &run, bytes.len() as u64 - 1).is_err());
    }

    #[test]
    fn physical_extent_loop_detects_early_eof_growth_or_mid_read_cancel() {
        let content = vec![37; 2 * CHUNK_BYTES + 2];
        let count = content.len() as u64;
        assert!(hash_extent(&content[..], count - 1, || Ok(())).is_err());
        assert!(hash_extent(&content[..], count + 1, || Ok(())).is_err());
        let mut checks = 0;
        assert!(hash_extent(&content[..], count, || {
            checks += 1;
            ensure!(checks < 4, "cancel");
            Ok(())
        })
        .is_err());
        assert_eq!(checks, 4);
    }
}
