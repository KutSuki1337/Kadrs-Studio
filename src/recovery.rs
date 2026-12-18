//! Read-only recovery review, plus an exact-anchored local two-slot journal.
//! Neither autosave nor recovery writes the ordinary project, branches or
//! media. Historical latest.json is only a deliberately requested fallback.

use crate::{
    catalog_assets::Sha256,
    timeline::{resolve_path, Timeline, PROJECT_VERSION},
};
use anyhow::{bail, ensure, Context, Result};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const FORMAT: &str = "kadrs.timeline.autosave";
const JOURNAL_VERSION: u32 = 2;
const LEGACY_NAME: &str = "latest.json";
const SLOT_NAMES: [&str; 2] = ["journal-a.json", "journal-b.json"];
const LOCK_NAME: &str = "writer.lock";
const MAX_CHECKPOINT_BYTES: u64 = 12 * 1024 * 1024;
const MAX_ANCHOR_BYTES: u64 = 16 * 1024 * 1024;

/// SHA-256 and length of the exact bytes parsed or committed as a saved
/// project. It is not a timeline serialization/fingerprint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryAnchor {
    bytes: u64,
    sha256: String,
}

impl RecoveryAnchor {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= MAX_ANCHOR_BYTES,
            "Нужны сохранённые байты проекта объёмом до 16 МиБ"
        );
        Ok(Self {
            bytes: bytes.len() as u64,
            sha256: sha(bytes),
        })
    }

    /// Hash from byte zero of this regular descriptor. On success leave its
    /// position at zero, even if the caller initially supplied it at EOF.
    pub fn from_file(file: &mut File) -> Result<Self> {
        let before = FileStamp::of(&file.metadata()?, MAX_ANCHOR_BYTES)?;
        ensure!(before.len > 0, "Обычный файл проекта пуст");
        file.seek(SeekFrom::Start(0))?;
        let mut reader = (&mut *file).take(MAX_ANCHOR_BYTES + 1);
        let mut hash = Sha256::new();
        let mut used = 0;
        let mut scratch = [0; 8192];
        loop {
            let n = reader.read(&mut scratch)?;
            if n == 0 {
                break;
            }
            used += n as u64;
            ensure!(
                used <= MAX_ANCHOR_BYTES,
                "Обычный файл проекта больше 16 МиБ"
            );
            hash.update(&scratch[..n]);
        }
        ensure!(
            used == before.len && FileStamp::of(&file.metadata()?, MAX_ANCHOR_BYTES)? == before,
            "Обычный файл проекта изменился во время чтения"
        );
        file.seek(SeekFrom::Start(0))?;
        Ok(Self {
            bytes: used,
            sha256: hash.finish_hex(),
        })
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_ANCHOR_BYTES).contains(&self.bytes) && valid_sha(&self.sha256),
            "Неверный байтовый якорь автосохранения"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySource {
    Journal,
    Prior,
    Legacy,
}

#[derive(Clone, Debug)]
pub struct RecoveryCandidate {
    pub timeline: Timeline,
    pub generation: u64,
    pub source: RecoverySource,
    project: PathBuf,
    base_at_review: RecoveryAnchor,
    origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin {
    Slot {
        index: usize,
        envelope_sha256: String,
    },
    Legacy {
        revision: RevisionToken,
        envelope_sha256: String,
    },
}

/// The editor's saved-base token is no longer the current file. Retrying
/// on the same captured bytes cannot make this snapshot safe.
#[derive(Debug)]
pub struct RecoveryStaleAnchor;

impl std::fmt::Display for RecoveryStaleAnchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Обычный файл проекта изменился. Откройте проект заново или проверьте свои правки и сохраните явно.")
    }
}
impl std::error::Error for RecoveryStaleAnchor {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionToken {
    bytes: u64,
    modified_ns: u128,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint<T> {
    format: String,
    version: u32,
    project: String,
    revision: RevisionToken,
    timeline_version: u32,
    timeline: T,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal<T> {
    format: String,
    version: u32,
    project: String,
    generation: u64,
    base: RecoveryAnchor,
    timeline_version: u32,
    checksum: String,
    // Encoded as one JSON string rather than an untyped JSON object. The
    // checksum covers the original compact UTF-8 bytes, not a parsed and
    // reserialized representation where corrupt changes might disappear.
    timeline: T,
}

impl<T: AsRef<str>> Journal<T> {
    fn check(&self, name: &str) -> Result<()> {
        ensure!(
            self.format == FORMAT
                && self.version == JOURNAL_VERSION
                && self.project == name
                && self.generation > 0,
            "Неизвестный формат журнала восстановления"
        );
        self.base.validate()?;
        ensure!(
            valid_sha(&self.checksum) && self.checksum == self.expected_checksum(),
            "Контрольная сумма журнала восстановления не совпадает"
        );
        check_schema(self.timeline_version)
    }

    fn expected_checksum(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"kadrs.timeline.autosave.v2\0");
        hash.update(&self.generation.to_le_bytes());
        hash.update(&self.base.bytes.to_le_bytes());
        hash.update(self.base.sha256.as_bytes());
        hash.update(&self.timeline_version.to_le_bytes());
        hash.update(&(self.project.len() as u64).to_le_bytes());
        hash.update(self.project.as_bytes());
        hash.update(&(self.timeline.as_ref().len() as u64).to_le_bytes());
        hash.update(self.timeline.as_ref().as_bytes());
        hash.finish_hex()
    }
}

fn sha(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hash.finish_hex()
}

fn valid_sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_schema(schema: u32) -> Result<()> {
    ensure!(
        (10..=PROJECT_VERSION).contains(&schema),
        "Версия таймлайна в автосохранении не поддерживается"
    );
    Ok(())
}

struct CappedWriter<W> {
    target: W,
    remaining: u64,
}

impl<W: Write> Write for CappedWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Recovery exceeds 12 MiB",
            ));
        }
        let count = self.target.write(data)?;
        self.remaining -= count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.target.flush()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    change: (i64, i64),
}

impl FileStamp {
    fn of(meta: &Metadata, limit: u64) -> Result<Self> {
        ensure!(
            is_regular(meta) && meta.len() <= limit,
            "Нужен обычный файл восстановления допустимого размера"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            change: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn is_reparse(_meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return _meta.file_attributes() & 0x400 != 0;
    }
    #[cfg(not(windows))]
    false
}

fn is_regular(meta: &Metadata) -> bool {
    meta.is_file() && !is_reparse(meta)
}

fn no_hard_links(_meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return _meta.nlink() == 1;
    }
    #[cfg(not(unix))]
    true
}

#[derive(Debug, PartialEq, Eq)]
struct FileSeal {
    stamp: FileStamp,
    handle: Handle,
}

impl FileSeal {
    fn from_file(file: &File, limit: u64) -> Result<Self> {
        Ok(Self {
            stamp: FileStamp::of(&file.metadata()?, limit)?,
            handle: Handle::from_file(file.try_clone()?)?,
        })
    }

    fn verify(&self, path: &Path, max: u64, private_file: bool) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            (!private_file || no_hard_links(&meta))
                && FileStamp::of(&meta, max)? == self.stamp
                && Handle::from_path(path)? == self.handle,
            "Файл журнала изменился во время операции"
        );
        Ok(())
    }
}

fn regular_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK).mode(0o600);
    }
    options
}

fn find_file(path: &Path, max: u64, private_file: bool) -> Result<Option<(File, FileSeal)>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        !private_file || no_hard_links(&meta),
        "Ссылки на файлы журнала не поддерживаются"
    );
    let before = FileStamp::of(&meta, max)?;
    let file = regular_options().open(path)?;
    let seal = FileSeal::from_file(&file, max)?;
    ensure!(seal.stamp == before, "Файл журнала изменился при открытии");
    seal.verify(path, max, private_file)?;
    Ok(Some((file, seal)))
}

fn read_record(path: &Path) -> Result<Option<(Vec<u8>, FileSeal)>> {
    let Some((file, seal)) = find_file(path, MAX_CHECKPOINT_BYTES, true)? else {
        return Ok(None);
    };
    let mut bytes = vec![];
    file.take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == seal.stamp.len && bytes.len() as u64 <= MAX_CHECKPOINT_BYTES,
        "Размер записи журнала изменился"
    );
    seal.verify(path, MAX_CHECKPOINT_BYTES, true)?;
    Ok(Some((bytes, seal)))
}

struct WriterGuard {
    file: File,
    seal: FileSeal,
}

impl WriterGuard {
    fn acquire(path: &Path) -> Result<Self> {
        let file = match regular_options().write(true).create_new(true).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let (_, seal) = find_file(path, 0, true)?.context("Блокировка журнала исчезла")?;
                let file = regular_options().write(true).open(path)?;
                ensure!(
                    FileSeal::from_file(&file, 0)? == seal,
                    "Файл блокировки был заменён"
                );
                file
            }
            Err(e) => return Err(e).context("Не удалось открыть блокировку журнала"),
        };
        let seal = FileSeal::from_file(&file, 0)?;
        seal.verify(path, 0, true)?;
        file.try_lock().map_err(|e| {
            anyhow::anyhow!("Журнал занят другим процессом или блокировка недоступна: {e}")
        })?;
        seal.verify(path, 0, true)?;
        Ok(Self { file, seal })
    }

    fn verify(&self, path: &Path) -> Result<()> {
        ensure!(
            FileSeal::from_file(&self.file, 0)? == self.seal,
            "Файл блокировки журнала изменился"
        );
        self.seal.verify(path, 0, true)
    }
    // The descriptor owns the advisory lock. Never unlink the lock path,
    // which could let a second writer acquire a different inode.
}

struct ValidSlot {
    generation: u64,
    base: RecoveryAnchor,
    timeline: Timeline,
    byte_hash: String,
    file: FileSeal,
}

enum Slot {
    Missing,
    Blocked,
    Valid(Box<ValidSlot>),
}

impl Slot {
    fn valid(&self) -> Option<&ValidSlot> {
        match self {
            Self::Valid(record) => Some(record),
            _ => None,
        }
    }

    fn verify_target(&self, path: &Path) -> Result<()> {
        match self {
            Self::Missing => {
                ensure!(
                    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound),
                    "Свободный слот журнала занят"
                );
                Ok(())
            }
            Self::Blocked => bail!("Непроверенный файл журнала не будет заменён"),
            Self::Valid(old) => {
                let (bytes, seal) = read_record(path)?.context("Проверенный слот исчез")?;
                ensure!(
                    seal == old.file && sha(&bytes) == old.byte_hash,
                    "Проверенный слот изменился во время подготовки"
                );
                Ok(())
            }
        }
    }
}

pub struct RecoveryStore {
    project: PathBuf,
    parent: PathBuf,
    name: String,
    directory: PathBuf,
}

impl RecoveryStore {
    pub fn for_project(project: &Path) -> Result<Self> {
        let abs = std::path::absolute(project).context("Неверный путь проекта")?;
        let name = abs
            .file_name()
            .and_then(|n| n.to_str())
            .context("Нужен обычный путь к проекту")?;
        let parent = fs::canonicalize(abs.parent().context("У проекта нет папки")?)
            .context("Не удалось открыть папку проекта")?;
        Ok(Self {
            project: parent.join(name),
            directory: parent.join(format!("{name}.autosave")),
            parent,
            name: name.to_owned(),
        })
    }

    pub fn anchor(&self) -> Result<RecoveryAnchor> {
        let (mut file, seal) = find_file(&self.project, MAX_ANCHOR_BYTES, false)?
            .context("Обычный файл проекта не найден")?;
        let anchor = RecoveryAnchor::from_file(&mut file)?;
        seal.verify(&self.project, MAX_ANCHOR_BYTES, false)?;
        Ok(anchor)
    }

    fn check_anchor(&self, expected: &RecoveryAnchor) -> Result<()> {
        if self.anchor()? != *expected {
            return Err(RecoveryStaleAnchor.into());
        }
        Ok(())
    }

    fn legacy_token(&self) -> Result<RevisionToken> {
        let meta = fs::symlink_metadata(&self.project).context("Обычный файл проекта не найден")?;
        ensure!(
            is_regular(&meta),
            "Для автосохранения нужен обычный файл проекта"
        );
        Ok(RevisionToken {
            bytes: meta.len(),
            modified_ns: meta.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
        })
    }

    fn directory_seal(&self, create: bool) -> Result<Option<Handle>> {
        match fs::symlink_metadata(&self.directory) {
            Ok(meta) => {
                ensure!(
                    meta.is_dir() && !is_reparse(&meta),
                    "Папка автосохранения не обычный каталог"
                );
                Ok(Some(Handle::from_path(&self.directory)?))
            }
            Err(error) if error.kind() == ErrorKind::NotFound && create => {
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&self.directory) {
                    Ok(()) => {}
                    Err(race) if race.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(error).context("Не удалось создать папку автосохранения")
                    }
                }
                self.directory_seal(false)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("Не удалось проверить папку автосохранения"),
        }
    }

    fn check_directory(&self, seal: &Handle) -> Result<()> {
        ensure!(
            self.directory_seal(false)?.as_ref() == Some(seal),
            "Папка автосохранения была заменена"
        );
        Ok(())
    }

    fn normalize(&self, mut timeline: Timeline, version: u32) -> Result<Timeline> {
        check_schema(version)?;
        timeline.check_timeline_schema(version)?;
        for clip in &mut timeline.base.clips {
            resolve_path(&self.parent, &mut clip.media.path)?;
        }
        for clip in &mut timeline.audio {
            resolve_path(&self.parent, &mut clip.path)?;
        }
        for overlay in &mut timeline.overlays {
            resolve_path(&self.parent, &mut overlay.media.path)?;
        }
        timeline.validate()?;
        Ok(timeline)
    }

    fn read_slot(&self, index: usize) -> Slot {
        let parse = || -> Result<Option<ValidSlot>> {
            let Some((bytes, file)) = read_record(&self.directory.join(SLOT_NAMES[index]))? else {
                return Ok(None);
            };
            let record: Journal<String> = serde_json::from_slice(&bytes)?;
            record.check(&self.name)?;
            let timeline = serde_json::from_str(&record.timeline)?;
            Ok(Some(ValidSlot {
                generation: record.generation,
                base: record.base,
                timeline: self.normalize(timeline, record.timeline_version)?,
                byte_hash: sha(&bytes),
                file,
            }))
        };
        match parse() {
            Ok(None) => Slot::Missing,
            Ok(Some(record)) => Slot::Valid(Box::new(record)),
            Err(_) => Slot::Blocked,
        }
    }

    fn slots(&self) -> Result<[Slot; 2]> {
        let slots = [self.read_slot(0), self.read_slot(1)];
        if let (Some(a), Some(b)) = (slots[0].valid(), slots[1].valid()) {
            ensure!(
                a.generation != b.generation,
                "Две записи журнала имеют одинаковое поколение; ни одна не заменена"
            );
        }
        Ok(slots)
    }

    fn newest(slots: &[Slot; 2], base: Option<&RecoveryAnchor>) -> Option<usize> {
        slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.valid().map(|valid| (i, valid)))
            .filter(|(_, r)| base.is_none_or(|b| b == &r.base))
            .max_by_key(|(_, r)| r.generation)
            .map(|(i, _)| i)
    }

    pub fn snapshot_anchored(&self, anchor: &RecoveryAnchor, timeline: &Timeline) -> Result<()> {
        self.snapshot_inner(anchor, timeline, || Ok(()))
    }

    fn snapshot_inner(
        &self,
        anchor: &RecoveryAnchor,
        timeline: &Timeline,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        anchor.validate()?;
        self.check_anchor(anchor)?;
        timeline.validate()?;

        let directory = self
            .directory_seal(true)?
            .context("Папка автосохранения не появилась")?;
        let lock_path = self.directory.join(LOCK_NAME);
        let guard = WriterGuard::acquire(&lock_path)?;
        self.check_directory(&directory)?;
        self.check_anchor(anchor)?;

        let slots = self.slots()?;
        let newest = Self::newest(&slots, None);
        let generation = newest
            .and_then(|i| slots[i].valid())
            .map_or(0, |r| r.generation)
            .checked_add(1)
            .context("Поколения журнала восстановления исчерпаны")?;
        // Never overwrite the newest applicable entry; it must survive
        // a stopped writer. If starting a new base, retain the freshest
        // independently verified old entry while publishing the new one.
        let target = Self::newest(&slots, Some(anchor))
            .or(newest)
            .map(|i| 1 - i)
            .or_else(|| slots.iter().position(|s| matches!(s, Slot::Missing)))
            .context("Нет безопасного свободного слота журнала")?;
        ensure!(
            !matches!(slots[target], Slot::Blocked),
            "Непроверенный слот журнала не будет заменён"
        );

        let mut payload = CappedWriter {
            target: Vec::new(),
            remaining: MAX_CHECKPOINT_BYTES,
        };
        serde_json::to_writer(&mut payload, timeline)
            .context("Не удалось записать таймлайн журнала")?;
        let payload =
            std::str::from_utf8(&payload.target).context("Неверная кодировка записи журнала")?;
        let mut entry = Journal {
            format: FORMAT.to_owned(),
            version: JOURNAL_VERSION,
            project: self.name.clone(),
            generation,
            base: anchor.clone(),
            timeline_version: timeline.project_schema_version(),
            checksum: String::new(),
            timeline: payload,
        };
        entry.checksum = entry.expected_checksum();
        let mut tmp = tempfile::Builder::new()
            .prefix(".pending-recovery-")
            .tempfile_in(&self.directory)
            .context("Не удалось создать временное автосохранение")?;
        {
            let mut writer = CappedWriter {
                target: io::BufWriter::new(tmp.as_file_mut()),
                remaining: MAX_CHECKPOINT_BYTES,
            };
            serde_json::to_writer(&mut writer, &entry)
                .context("Не удалось записать журнал до 12 МиБ")?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        tmp.as_file()
            .sync_all()
            .context("Не удалось синхронизировать временную запись")?;
        before_commit()?;

        let path = self.directory.join(SLOT_NAMES[target]);
        self.check_directory(&directory)?;
        guard.verify(&lock_path)?;
        slots[target].verify_target(&path)?;
        // Last saved-file read before publication. This does not claim
        // atomicity across the project file and journal file: if an
        // independent ordinary save wins the narrow publication race,
        // the resulting journal still has the old, inapplicable anchor.
        self.check_anchor(anchor)?;
        // Catch a local destination replacement even during the final
        // saved-file hash without doing another potentially large read.
        self.check_directory(&directory)?;
        guard.verify(&lock_path)?;
        if let Some(old) = slots[target].valid() {
            old.file.verify(&path, MAX_CHECKPOINT_BYTES, true)?;
        }
        let result = if matches!(slots[target], Slot::Missing) {
            tmp.persist_noclobber(&path)
        } else {
            tmp.persist(&path)
        };
        result
            .map_err(|e| e.error)
            .context("Не удалось опубликовать журнал")?;
        #[cfg(unix)]
        let _ = File::open(&self.directory).and_then(|f| f.sync_all());
        Ok(())
    }

    pub fn review(&self, allow_legacy: bool) -> Result<Option<RecoveryCandidate>> {
        let Some(directory) = self.directory_seal(false)? else {
            return Ok(None);
        };
        let base = self.anchor()?;
        let mut slots = self.slots()?;
        let candidate = if let Some(index) = Self::newest(&slots, Some(&base)) {
            let source = if matches!(slots[1 - index], Slot::Blocked) {
                RecoverySource::Prior
            } else {
                RecoverySource::Journal
            };
            let Slot::Valid(journal) = std::mem::replace(&mut slots[index], Slot::Missing) else {
                unreachable!("newest selects only checked slots")
            };
            Some(RecoveryCandidate {
                timeline: journal.timeline,
                generation: journal.generation,
                source,
                project: self.project.clone(),
                base_at_review: base.clone(),
                origin: Origin::Slot {
                    index,
                    envelope_sha256: journal.byte_hash,
                },
            })
        } else if allow_legacy {
            self.review_legacy(&base)?
        } else {
            None
        };
        if candidate.is_some() {
            self.check_directory(&directory)?;
            if self.anchor()? != base {
                return Ok(None);
            }
        }
        Ok(candidate)
    }

    fn parse_legacy(&self, bytes: &[u8]) -> Result<Checkpoint<Timeline>> {
        let record: Checkpoint<Timeline> =
            serde_json::from_slice(bytes).context("Недопустимый формат старого автосохранения")?;
        ensure!(
            record.format == FORMAT && record.version == 1 && record.project == self.name,
            "Файл не является старым автосохранением этого проекта"
        );
        check_schema(record.timeline_version)?;
        record
            .timeline
            .check_timeline_schema(record.timeline_version)?;
        Ok(record)
    }

    fn review_legacy(&self, base: &RecoveryAnchor) -> Result<Option<RecoveryCandidate>> {
        let Some((bytes, _)) = read_record(&self.directory.join(LEGACY_NAME))? else {
            return Ok(None);
        };
        let record = self.parse_legacy(&bytes)?;
        if record.revision != self.legacy_token()? {
            return Ok(None);
        }
        Ok(Some(RecoveryCandidate {
            timeline: self.normalize(record.timeline, record.timeline_version)?,
            generation: 0,
            source: RecoverySource::Legacy,
            project: self.project.clone(),
            base_at_review: base.clone(),
            origin: Origin::Legacy {
                revision: record.revision,
                envelope_sha256: sha(&bytes),
            },
        }))
    }

    /// Re-read the current offer and require both the same saved bytes and
    /// the exact same journal envelope. A new valid recovery supersedes
    /// an open older offer. Legacy remains historically metadata-only.
    pub fn recheck(&self, candidate: &RecoveryCandidate) -> Result<bool> {
        if self.project != candidate.project || self.anchor()? != candidate.base_at_review {
            return Ok(false);
        }
        Ok(self
            .review(candidate.source == RecoverySource::Legacy)?
            .is_some_and(|new| {
                new.base_at_review == candidate.base_at_review
                    && new.origin == candidate.origin
                    && new.generation == candidate.generation
                    && new.source == candidate.source
                    && new.timeline == candidate.timeline
            }))
    }

    /// Historical v1 writer kept for explicit compatibility callers only.
    /// The editor does not use this API. Once a v2 journal exists, legacy
    /// data is read-only even to this compatibility adapter.
    #[doc(hidden)]
    pub fn snapshot(&self, timeline: &Timeline) -> Result<()> {
        timeline.validate()?;
        let revision = self.legacy_token()?;
        let directory = self
            .directory_seal(true)?
            .context("Папка автосохранения не появилась")?;
        let lock_path = self.directory.join(LOCK_NAME);
        let guard = WriterGuard::acquire(&lock_path)?;
        self.check_directory(&directory)?;
        let no_journal = || -> Result<()> {
            for name in SLOT_NAMES {
                ensure!(
                    matches!(fs::symlink_metadata(self.directory.join(name)), Err(e) if e.kind() == ErrorKind::NotFound),
                    "При существующем журнале v2 старое автосохранение только для чтения"
                );
            }
            Ok(())
        };
        no_journal()?;
        let path = self.directory.join(LEGACY_NAME);
        let existing = read_record(&path)?;
        if let Some((bytes, _)) = &existing {
            let old = self.parse_legacy(bytes)?;
            if old.revision == revision && &old.timeline == timeline {
                return Ok(());
            }
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(".pending-recovery-")
            .tempfile_in(&self.directory)?;
        {
            let mut writer = CappedWriter {
                target: io::BufWriter::new(tmp.as_file_mut()),
                remaining: MAX_CHECKPOINT_BYTES,
            };
            serde_json::to_writer(
                &mut writer,
                &Checkpoint {
                    format: FORMAT.to_owned(),
                    version: 1,
                    project: self.name.clone(),
                    revision,
                    timeline_version: timeline.project_schema_version(),
                    timeline,
                },
            )?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        self.check_directory(&directory)?;
        guard.verify(&lock_path)?;
        no_journal()?;
        ensure!(
            read_record(&path)? == existing,
            "Старое автосохранение было заменено"
        );
        ensure!(
            self.legacy_token()? == revision,
            "Обычный файл проекта изменился во время записи"
        );
        let result = if existing.is_some() {
            tmp.persist(&path)
        } else {
            tmp.persist_noclobber(&path)
        };
        result.map_err(|e| e.error)?;
        #[cfg(unix)]
        let _ = File::open(&self.directory).and_then(|f| f.sync_all());
        Ok(())
    }

    /// Explicit old metadata-only lookup, kept for existing callers.
    /// Ordinary named open always uses review(false), never this adapter.
    #[doc(hidden)]
    pub fn load(&self) -> Result<Option<Timeline>> {
        let Some(directory) = self.directory_seal(false)? else {
            return Ok(None);
        };
        let Some((bytes, _)) = read_record(&self.directory.join(LEGACY_NAME))? else {
            return Ok(None);
        };
        let record = self.parse_legacy(&bytes)?;
        if record.revision != self.legacy_token()? {
            return Ok(None);
        }
        let timeline = self.normalize(record.timeline, record.timeline_version)?;
        self.check_directory(&directory)?;
        Ok(Some(timeline))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{impact::ImpactPulse, rhythm::BeatMarker, timeline::Title};
    use tempfile::tempdir;

    fn cut() -> Timeline {
        let mut cut = Timeline::default();
        cut.titles.push(Title {
            id: 1,
            text: "Recovery demo".into(),
            start_ms: 0,
            end_ms: 1_000,
            x: 0.1,
            y: 0.1,
            size: 0.09,
            color: [250, 250, 250],
        });
        cut
    }

    #[test]
    fn exact_rhythm_and_impact_recover_without_overwriting_primary_then_regular_save_wins() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("Мой монтаж.kadrs");
        let old = cut();
        old.save(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        assert_eq!(db.load().unwrap(), None);
        let mut active = old.clone();
        active
            .set_impact_pulses(vec![ImpactPulse {
                id: 1,
                peak_sample: 16_000,
                attack_samples: 400,
                hold_samples: 20,
                decay_samples: 600,
                intensity: 1.0,
                flash: 0.8,
                duck: 0.4,
            }])
            .unwrap();
        active
            .set_beat_markers(vec![BeatMarker {
                id: 1,
                sample: 16_001,
            }])
            .unwrap();
        db.snapshot(&active).unwrap();
        assert_eq!(db.load().unwrap(), Some(active));
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut newer = old;
        newer.titles[0].text = "Different explicit save with changed byte length".into();
        newer.save(&path).unwrap();
        assert_eq!(db.load().unwrap(), None);
        assert!(db.directory.join("latest.json").is_file());
    }

    #[test]
    fn never_clobbers_unrecognized_existing_snapshot() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("demo.kadrs");
        let cut = cut();
        cut.save(&path).unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        fs::create_dir(&db.directory).unwrap();
        let other = db.directory.join("latest.json");
        fs::write(&other, b"some unrelated data").unwrap();
        assert!(db.snapshot(&cut).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"some unrelated data");
    }

    #[test]
    fn v2_uses_exact_saved_bytes_and_keeps_source_branches_and_journal_read_only_on_review() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("Мой монтаж.kadrs");
        let saved = cut();
        saved.save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        let branches = path.with_file_name("Мой монтаж.kadrs.branches");
        fs::create_dir(&branches).unwrap();
        fs::write(branches.join("independent"), b"keep branch").unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        assert!(db.review(false).unwrap().is_none());
        assert!(!db.directory.exists());
        let anchor = db.anchor().unwrap();
        assert_eq!(RecoveryAnchor::from_bytes(&original).unwrap(), anchor);
        let mut f = File::open(&path).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(RecoveryAnchor::from_file(&mut f).unwrap(), anchor);
        assert_eq!(f.stream_position().unwrap(), 0);

        let mut prior = saved.clone();
        prior.titles[0].text = "Prior edit".into();
        let mut newest = saved;
        newest.titles[0].text = "Latest edit".into();
        db.snapshot_anchored(&anchor, &prior).unwrap();
        let first = db.review(false).unwrap().unwrap();
        assert_eq!(
            (first.source, first.generation),
            (RecoverySource::Journal, 1)
        );
        assert!(db.recheck(&first).unwrap());
        db.snapshot_anchored(&anchor, &newest).unwrap();
        let second = db.review(false).unwrap().unwrap();
        assert_eq!(
            (second.source, second.generation),
            (RecoverySource::Journal, 2)
        );
        assert_eq!(second.timeline, newest);
        assert!(!db.recheck(&first).unwrap());
        assert!(db.recheck(&second).unwrap());
        assert!(!db.directory.join(LEGACY_NAME).exists());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            fs::read(branches.join("independent")).unwrap(),
            b"keep branch"
        );

        let older = db.directory.join(SLOT_NAMES[0]);
        let newest_path = db.directory.join(SLOT_NAMES[1]);
        let intact = fs::read(&older).unwrap();
        let mut record: Journal<String> =
            serde_json::from_slice(&fs::read(&newest_path).unwrap()).unwrap();
        record.generation += 1; // Even corruption outside the timeline is protected.
        let corrupted = serde_json::to_vec(&record).unwrap();
        fs::write(&newest_path, &corrupted).unwrap();
        let backup = db.review(false).unwrap().unwrap();
        assert_eq!(
            (backup.source, backup.generation),
            (RecoverySource::Prior, 1)
        );
        assert_eq!(backup.timeline, prior);
        assert!(db.recheck(&backup).unwrap());
        assert!(!db.recheck(&second).unwrap());
        assert!(db.snapshot_anchored(&anchor, &newest).is_err());
        assert_eq!(fs::read(&older).unwrap(), intact);
        assert_eq!(fs::read(&newest_path).unwrap(), corrupted);
    }

    #[test]
    fn v2_sync_before_commit_is_injected_unsafe_target_and_advisory_lock_are_refused() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("demo.kadrs");
        let t = cut();
        t.save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        let anchor = db.anchor().unwrap();
        db.snapshot_anchored(&anchor, &t).unwrap();
        let old = fs::read(db.directory.join(SLOT_NAMES[0])).unwrap();
        let mut next = t.clone();
        next.titles[0].text = "New unsaved edit".into();
        let stopped = db.snapshot_inner(&anchor, &next, || {
            // Observe the actual fully staged file while the lock is held.
            let tmp = fs::read_dir(&db.directory)?
                .filter_map(|e| e.ok())
                .find(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".pending-recovery-")
                })
                .context("missing staged journal")?;
            let entry: Journal<String> = serde_json::from_slice(&fs::read(tmp.path())?)?;
            entry.check(&db.name)?;
            ensure!(entry.generation == 2, "wrong staged generation");
            ensure!(
                db.snapshot_anchored(&anchor, &next).is_err(),
                "second writer entered"
            );
            bail!("stop immediately after physical file sync")
        });
        assert!(stopped
            .unwrap_err()
            .to_string()
            .contains("physical file sync"));
        assert!(!db.directory.join(SLOT_NAMES[1]).exists());
        assert_eq!(fs::read(db.directory.join(SLOT_NAMES[0])).unwrap(), old);
        fs::write(db.directory.join(".pending-recovery-orphan"), b"partial").unwrap();
        assert_eq!(db.review(false).unwrap().unwrap().generation, 1);

        let occupied = db.directory.join(SLOT_NAMES[1]);
        assert!(db
            .snapshot_inner(&anchor, &next, || {
                fs::write(&occupied, b"unrecognized from a concurrent writer")?;
                Ok(())
            })
            .is_err());
        assert_eq!(
            fs::read(occupied).unwrap(),
            b"unrecognized from a concurrent writer"
        );
        assert_eq!(
            fs::read(db.directory.join(".pending-recovery-orphan")).unwrap(),
            b"partial"
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn v2_refuses_same_size_same_mtime_external_edit_before_commit_and_can_start_a_new_base() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("demo.kadrs");
        let original = cut();
        original.save(&path).unwrap();
        let bytes = fs::read(&path).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        let anchor = db.anchor().unwrap();
        db.snapshot_anchored(&anchor, &original).unwrap();
        let candidate = db.review(false).unwrap().unwrap();
        let mut changed = bytes.clone();
        let text = b"Recovery demo";
        let at = changed.windows(text.len()).position(|w| w == text).unwrap();
        changed[at] = b'S';
        assert_ne!(changed, bytes);
        let stopped = db.snapshot_inner(&anchor, &original, || {
            fs::write(&path, &changed)?;
            File::options()
                .write(true)
                .open(&path)?
                .set_modified(mtime)?;
            Ok(())
        });
        assert!(stopped.unwrap_err().is::<RecoveryStaleAnchor>());
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        assert_eq!(fs::metadata(&path).unwrap().len(), bytes.len() as u64);
        assert!(!db.recheck(&candidate).unwrap());
        assert!(db.review(false).unwrap().is_none());
        assert!(db
            .snapshot_anchored(&anchor, &original)
            .unwrap_err()
            .is::<RecoveryStaleAnchor>());
        assert!(!db.directory.join(SLOT_NAMES[1]).exists());

        let anchor_after_explicit_open = db.anchor().unwrap();
        assert_ne!(anchor, anchor_after_explicit_open);
        db.snapshot_anchored(&anchor_after_explicit_open, &original)
            .unwrap();
        let latest = db.review(false).unwrap().unwrap();
        assert_eq!(latest.generation, 2);
        assert_eq!(fs::read(&path).unwrap(), changed);
        assert_eq!(db.read_slot(0).valid().unwrap().base, anchor);
    }

    #[test]
    fn explicit_legacy_is_read_only_for_new_api_and_stays_weak() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("Мой монтаж.kadrs");
        let t = cut();
        t.save(&path).unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        db.snapshot(&t).unwrap();
        let old_path = db.directory.join(LEGACY_NAME);
        let legacy_bytes = fs::read(&old_path).unwrap();
        let old: Checkpoint<Timeline> = serde_json::from_slice(&legacy_bytes).unwrap();
        assert_eq!(old.version, 1);
        assert!(db.review(false).unwrap().is_none());
        let review = db.review(true).unwrap().unwrap();
        assert_eq!(
            (review.source, review.generation),
            (RecoverySource::Legacy, 0)
        );
        assert_eq!(review.timeline, t);
        assert!(db.recheck(&review).unwrap());
        let a = db.anchor().unwrap();
        db.snapshot_anchored(&a, &t).unwrap();
        assert_eq!(
            db.review(true).unwrap().unwrap().source,
            RecoverySource::Journal
        );
        assert!(!db.recheck(&review).unwrap());
        assert!(db.snapshot(&t).is_err());
        assert_eq!(fs::read(old_path).unwrap(), legacy_bytes);
    }

    #[test]
    fn oversize_or_nonregular_contract_preserves_foreign_slots() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("demo.kadrs");
        let t = cut();
        t.save(&path).unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        let a = db.anchor().unwrap();
        fs::create_dir(&db.directory).unwrap();
        let oversized = db.directory.join(SLOT_NAMES[0]);
        File::create(&oversized)
            .unwrap()
            .set_len(MAX_CHECKPOINT_BYTES + 1)
            .unwrap();
        db.snapshot_anchored(&a, &t).unwrap(); // B can be created without replacing A.
        let r = db.review(false).unwrap().unwrap();
        assert_eq!(r.source, RecoverySource::Prior);
        assert!(db.snapshot_anchored(&a, &t).is_err());
        assert_eq!(
            fs::metadata(&oversized).unwrap().len(),
            MAX_CHECKPOINT_BYTES + 1
        );

        let huge = tmp.path().join("large.kadrs");
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(huge)
            .unwrap();
        file.set_len(MAX_ANCHOR_BYTES + 1).unwrap();
        assert!(RecoveryAnchor::from_file(&mut file).is_err());
        let mut sink = CappedWriter {
            target: Vec::new(),
            remaining: 1,
        };
        assert!(sink.write_all(b"two").is_err());
        assert!(sink.target.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_sidecar_and_lock_fail_closed_and_unsafe_fixed_slot_is_never_replaced() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("demo.kadrs");
        let t = cut();
        t.save(&path).unwrap();
        let db = RecoveryStore::for_project(&path).unwrap();
        let a = db.anchor().unwrap();
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        symlink(&other, &db.directory).unwrap();
        assert!(db.review(false).is_err());
        assert!(db.snapshot_anchored(&a, &t).is_err());
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
        fs::remove_file(&db.directory).unwrap();
        fs::create_dir(&db.directory).unwrap();
        let outside = tmp.path().join("file");
        fs::write(&outside, b"keep").unwrap();
        let lock = db.directory.join(LOCK_NAME);
        symlink(&outside, &lock).unwrap();
        assert!(db.snapshot_anchored(&a, &t).is_err());
        fs::remove_file(&lock).unwrap();
        let hostile_slot = db.directory.join(SLOT_NAMES[0]);
        symlink(&outside, &hostile_slot).unwrap();
        db.snapshot_anchored(&a, &t).unwrap();
        assert!(db.snapshot_anchored(&a, &t).is_err());
        assert!(fs::symlink_metadata(hostile_slot)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }
}
