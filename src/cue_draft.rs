//! Explicit, independent .kevents v1 drafts. This module never opens media;
//! the caller binds the draft to its already selected original and verified PTS.

use crate::{
    killfeed_cue::Roi,
    killfeed_source::{Stamp, MAX_FRAMES},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{
    de::{self, value::MapAccessDeserializer, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    marker::PhantomData,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};
use tempfile::{Builder, NamedTempFile};

pub const MAX_DRAFT_ROWS: usize = 128;
pub const MAX_DRAFT_BYTES: u64 = 128 * 1024;
pub const MAX_SOURCE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_LABEL: usize = 64;
const FORMAT: &str = "kadrs.kevents";
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceSeal {
    pub bytes: u64,
    pub sha256: String,
}

impl SourceSeal {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_SOURCE_BYTES).contains(&self.bytes)
                && self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "Неверный размер или SHA-256 исходника в .kevents"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DraftSetup {
    pub roi: Roi,
    pub absent: Stamp,
    pub present: Stamp,
    pub begin: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftRow {
    pub stamp: Stamp,
    pub label: String,
    /// Saved visual similarity from the original recognition, not a new
    /// classification. None is a manual row, including a moved event.
    pub score: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftDocument {
    pub source: SourceSeal,
    pub setup: DraftSetup,
    pub examined: u32,
    pub uncertain: u32,
    pub rows: Vec<DraftRow>,
}

impl DraftDocument {
    pub fn validate(&self) -> Result<()> {
        self.source.validate()?;
        let setup = self.setup;
        setup.roi.validate()?;
        ensure!(
            setup.begin < self.examined
                && self.examined <= setup.end
                && setup.end <= MAX_FRAMES
                && self.uncertain <= self.examined - setup.begin,
            "Неверный полуоткрытый диапазон или число проверенных кадров в .kevents"
        );
        ensure!(
            setup.absent.ordinal != setup.present.ordinal,
            "Для .kevents нужны два разных кадра-образца"
        );
        let clock = (setup.absent.num, setup.absent.den);
        validate_stamp(setup.absent, clock)?;
        validate_stamp(setup.present, clock)?;
        ensure!(
            agrees_in_order(setup.absent, setup.present),
            "PTS кадров-образцов не соответствуют их номерам"
        );
        ensure!(
            self.rows.len() <= MAX_DRAFT_ROWS,
            "В .kevents не может быть больше {MAX_DRAFT_ROWS} строк"
        );
        let mut previous: Option<Stamp> = None;
        for row in &self.rows {
            validate_stamp(row.stamp, clock)?;
            ensure!(
                (setup.begin..self.examined).contains(&row.stamp.ordinal)
                    && previous.is_none_or(|p| {
                        row.stamp.ordinal > p.ordinal && row.stamp.pts > p.pts
                    })
                    && agrees_in_order(row.stamp, setup.absent)
                    && agrees_in_order(row.stamp, setup.present),
                "Строки .kevents должны совпадать с порядком PTS в пределах реально проверенных кадров"
            );
            ensure!(
                !row.label.is_empty()
                    && row.label.len() <= MAX_LABEL * 4
                    && row.label.chars().count() <= MAX_LABEL
                    && row.label.trim() == row.label
                    && !row.label.chars().any(char::is_control),
                "Название строки .kevents должно содержать от 1 до {MAX_LABEL} символов, без крайних пробелов и управляющих символов"
            );
            ensure!(
                row.score.is_none_or(|score| score <= 1_000),
                "Визуальное сходство должно находиться в диапазоне 0–1000"
            );
            previous = Some(row.stamp);
        }
        Ok(())
    }

    pub fn required_prefix(&self) -> Result<u32> {
        self.validate()?;
        Ok(self
            .setup
            .end
            .max(self.setup.absent.ordinal + 1)
            .max(self.setup.present.ordinal + 1))
    }

    /// Check the full decoded prefix and all persisted stamped positions.
    /// The table may contain calibration after the reviewed window. An
    /// honest early EOF is allowed, but never arbitrary omission of rows.
    pub fn validate_timeline(&self, marks: &[Stamp]) -> Result<()> {
        self.validate()?;
        ensure!(
            marks.len() <= MAX_FRAMES as usize
                && self.examined as usize == (self.setup.end as usize).min(marks.len()),
            "Число реально прочитанных кадров исходника отличается от .kevents"
        );
        let clock = (self.setup.absent.num, self.setup.absent.den);
        let mut previous: Option<i64> = None;
        for (i, &stamp) in marks.iter().enumerate() {
            validate_stamp(stamp, clock)?;
            ensure!(
                stamp.ordinal as usize == i && previous.is_none_or(|pts| stamp.pts > pts),
                "У прочитанных кадров нет единой непрерывной шкалы номеров и PTS"
            );
            previous = Some(stamp.pts);
        }
        for stamp in [self.setup.absent, self.setup.present]
            .into_iter()
            .chain(self.rows.iter().map(|row| row.stamp))
        {
            ensure!(
                marks.get(stamp.ordinal as usize) == Some(&stamp),
                "Кадр {} или его точный PTS не совпадает с исходником",
                stamp.ordinal
            );
        }
        Ok(())
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn validate_stamp(stamp: Stamp, clock: (u32, u32)) -> Result<()> {
    ensure!(
        stamp.ordinal < MAX_FRAMES
            && (stamp.num, stamp.den) == clock
            && (1..=i32::MAX as u32).contains(&stamp.num)
            && (1..=i32::MAX as u32).contains(&stamp.den)
            && gcd(stamp.num, stamp.den) == 1
            && (stamp.ordinal == 0) == (stamp.pts == 0)
            && stamp.pts >= 0
            && (stamp.pts as u128) * u128::from(stamp.num) < 60 * u128::from(stamp.den),
        "В .kevents должна быть единая точная шкала PTS исходника (0–60 секунд)"
    );
    Ok(())
}

fn agrees_in_order(a: Stamp, b: Stamp) -> bool {
    a.ordinal.cmp(&b.ordinal) == a.pts.cmp(&b.pts)
}

// serde-derived structs accept sequences as well as named objects. The
// adapter makes each wire record a *map only*, preserving duplicate-key
// detection by the typed deserializer (serde_json::Value would lose that).
#[derive(Serialize)]
#[serde(transparent)]
struct Named<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Map<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Map<T> {
            type Value = Named<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named .kevents JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Named)
            }
        }

        d.deserialize_map(Map(PhantomData))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireSeal {
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRoi {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireStamp {
    ordinal: u32,
    pts: i64,
    num: u32,
    den: u32,
}

impl From<Stamp> for WireStamp {
    fn from(
        Stamp {
            ordinal,
            pts,
            num,
            den,
        }: Stamp,
    ) -> Self {
        Self {
            ordinal,
            pts,
            num,
            den,
        }
    }
}

impl From<WireStamp> for Stamp {
    fn from(
        WireStamp {
            ordinal,
            pts,
            num,
            den,
        }: WireStamp,
    ) -> Self {
        Self {
            ordinal,
            pts,
            num,
            den,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireSetup {
    roi: Named<WireRoi>,
    absent: Named<WireStamp>,
    present: Named<WireStamp>,
    begin: u32,
    end: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRow {
    stamp: Named<WireStamp>,
    label: String,
    #[serde(deserialize_with = "required_score")]
    score: Option<u16>,
}

fn required_score<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<u16>, D::Error> {
    Option::<u16>::deserialize(d)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireDraft {
    format: String,
    version: u32,
    source: Named<WireSeal>,
    setup: Named<WireSetup>,
    examined: u32,
    uncertain: u32,
    #[serde(deserialize_with = "bounded_rows")]
    rows: Vec<Named<WireRow>>,
}

fn bounded_rows<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<Named<WireRow>>, D::Error> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<Named<WireRow>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a list of at most {MAX_DRAFT_ROWS} .kevents rows")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut rows = Vec::new();
            while rows.len() < MAX_DRAFT_ROWS {
                match seq.next_element()? {
                    Some(row) => rows.push(row),
                    None => return Ok(rows),
                }
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many .kevents rows"));
            }
            Ok(rows)
        }
    }
    d.deserialize_seq(Rows)
}

fn encode(draft: &DraftDocument) -> Result<Vec<u8>> {
    draft.validate()?;
    let DraftSetup {
        roi: Roi {
            x,
            y,
            width,
            height,
        },
        absent,
        present,
        begin,
        end,
    } = draft.setup;
    let wire = WireDraft {
        format: FORMAT.into(),
        version: VERSION,
        source: Named(WireSeal {
            bytes: draft.source.bytes,
            sha256: draft.source.sha256.clone(),
        }),
        setup: Named(WireSetup {
            roi: Named(WireRoi {
                x,
                y,
                width,
                height,
            }),
            absent: Named(absent.into()),
            present: Named(present.into()),
            begin,
            end,
        }),
        examined: draft.examined,
        uncertain: draft.uncertain,
        rows: draft
            .rows
            .iter()
            .map(|r| {
                Named(WireRow {
                    stamp: Named(r.stamp.into()),
                    label: r.label.clone(),
                    score: r.score,
                })
            })
            .collect(),
    };
    let encoded = serde_json::to_vec(&wire)?;
    ensure!(
        encoded.len() as u64 <= MAX_DRAFT_BYTES,
        "Черновик .kevents превышает 128 КиБ"
    );
    Ok(encoded)
}

fn decode(bytes: &[u8]) -> Result<DraftDocument> {
    ensure!(
        (1..=MAX_DRAFT_BYTES).contains(&(bytes.len() as u64)),
        "Нужен непустой файл .kevents не больше 128 КиБ"
    );
    let Named(wire) = serde_json::from_slice::<Named<WireDraft>>(bytes)
        .context("Неверная структура JSON .kevents")?;
    ensure!(
        wire.format == FORMAT && wire.version == VERSION,
        "Неизвестный формат или версия .kevents"
    );
    let WireSeal { bytes, sha256 } = wire.source.0;
    let WireSetup {
        roi:
            Named(WireRoi {
                x,
                y,
                width,
                height,
            }),
        absent,
        present,
        begin,
        end,
    } = wire.setup.0;
    let doc = DraftDocument {
        source: SourceSeal { bytes, sha256 },
        setup: DraftSetup {
            roi: Roi {
                x,
                y,
                width,
                height,
            },
            absent: absent.0.into(),
            present: present.0.into(),
            begin,
            end,
        },
        examined: wire.examined,
        uncertain: wire.uncertain,
        rows: wire
            .rows
            .into_iter()
            .map(|Named(r)| DraftRow {
                stamp: r.stamp.0.into(),
                label: r.label,
                score: r.score,
            })
            .collect(),
    };
    doc.validate()?;
    Ok(doc)
}

fn checked_name(path: &Path) -> Result<(&Path, &OsStr)> {
    ensure!(
        path.is_absolute()
            && !path.to_string_lossy().contains("://")
            && path
                .components()
                .all(|c| !matches!(c, Component::ParentDir))
            && path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("kevents")),
        "Выберите абсолютный локальный путь к файлу .kevents без переходов '..'"
    );
    #[cfg(windows)]
    {
        use std::path::Prefix;
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "Сетевые пути и пути к устройствам для .kevents не поддерживаются"
        );
        ensure!(
            path.file_name()
                .is_some_and(|n| !n.to_string_lossy().contains(':')),
            "Дополнительные потоки файлов для .kevents не поддерживаются"
        );
    }
    Ok((
        path.parent().context("У .kevents нет каталога")?,
        path.file_name().context("У .kevents нет имени файла")?,
    ))
}

fn alias(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        return meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    }
    #[cfg(not(windows))]
    false
}

fn open_no_follow(path: &Path, directory: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Don't block on a FIFO swapped after lstat or dereference a
        // raced leaf symlink. Directory handles are used with /proc/self/fd.
        const O_NONBLOCK: i32 = 0o4000;
        const O_DIRECTORY: i32 = 0o200000;
        const O_NOFOLLOW: i32 = 0o400000;
        options.custom_flags(O_NONBLOCK | O_NOFOLLOW | if directory { O_DIRECTORY } else { 0 });
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const REPARSE: u32 = 0x0020_0000;
        const BACKUP: u32 = 0x0200_0000;
        options.custom_flags(REPARSE | if directory { BACKUP } else { 0 });
        options.share_mode(1 | 2); // No delete/rename sharing while held.
    }
    #[cfg(not(any(
        windows,
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86"))
    )))]
    {
        let _ = (path, directory, options);
        bail!("Надёжное открытие локальных .kevents на этой платформе не поддерживается");
    }
    #[cfg(any(
        windows,
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86"))
    ))]
    Ok(options.open(path)?)
}

fn same_preopen(_a: &Metadata, _b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return (_a.dev(), _a.ino()) == (_b.dev(), _b.ino());
    }
    #[cfg(not(unix))]
    true
}

#[derive(Debug)]
struct Directory {
    path: PathBuf,
    file: File,
    identity: same_file::Handle,
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let meta = fs::symlink_metadata(ancestor)
                .context("Не удалось проверить локальный каталог .kevents")?;
            ensure!(
                meta.is_dir() && !alias(&meta),
                "Каталог .kevents не должен проходить через ссылку или точку перенаправления"
            );
        }
        let before = fs::symlink_metadata(path)?;
        ensure!(
            before.is_dir() && !alias(&before),
            "Нужен обычный каталог .kevents"
        );
        let file = open_no_follow(path, true)?;
        let opened = file.metadata()?;
        ensure!(
            opened.is_dir() && !alias(&opened) && same_preopen(&before, &opened),
            "Каталог .kevents изменился при открытии"
        );
        let identity = same_file::Handle::from_file(file.try_clone()?)?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            identity,
        })
    }

    fn verify_named(&self) -> Result<()> {
        ensure!(
            Self::open(&self.path)?.identity == self.identity,
            "Каталог .kevents изменился во время операции"
        );
        Ok(())
    }

    fn anchor(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _held = &self.file;
            self.path.clone()
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    object: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn regular(meta: &Metadata) -> Result<Self> {
        ensure!(
            meta.is_file() && !alias(meta) && (1..=MAX_DRAFT_BYTES).contains(&meta.len()),
            "Нужен обычный файл .kevents от 1 байта до 128 КиБ, без символической ссылки"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            size: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            object: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[derive(Debug)]
struct ReadWitness {
    stamp: FileStamp,
    handle: same_file::Handle,
}

impl ReadWitness {
    fn verify(&self, path: &Path) -> Result<()> {
        let named = FileStamp::regular(&fs::symlink_metadata(path)?)?;
        let now = open_no_follow(path, false)?;
        ensure!(
            named == self.stamp
                && FileStamp::regular(&now.metadata()?)? == self.stamp
                && same_file::Handle::from_file(now)? == self.handle,
            "Файл .kevents изменился во время чтения"
        );
        Ok(())
    }
}

fn read_bytes(path: &Path) -> Result<(Vec<u8>, ReadWitness)> {
    let before = FileStamp::regular(&fs::symlink_metadata(path)?)?;
    let mut file = open_no_follow(path, false)?;
    let opened = FileStamp::regular(&file.metadata()?)?;
    ensure!(opened == before, "Файл .kevents изменился при открытии");
    let handle = same_file::Handle::from_file(file.try_clone()?)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(opened.size as usize + 1)?;
    // Read one byte beyond the captured size to reject growth rather than
    // accepting a truncated prefix or allocating to a changed file length.
    Read::by_ref(&mut file)
        .take(opened.size + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == opened.size && FileStamp::regular(&file.metadata()?)? == opened,
        "Размер или содержимое .kevents изменились во время чтения"
    );
    let witness = ReadWitness {
        stamp: opened,
        handle,
    };
    witness.verify(path)?;
    Ok((bytes, witness))
}

pub fn read_draft(path: &Path) -> Result<DraftDocument> {
    let (parent, name) = checked_name(path)?;
    let directory = Directory::open(parent)?;
    let input = directory.anchor().join(name);
    let (bytes, witness) = read_bytes(&input)
        .with_context(|| format!("Не удалось прочитать .kevents: {}", path.display()))?;
    let decoded = decode(&bytes)?;
    witness.verify(&input)?;
    directory.verify_named()?;
    Ok(decoded)
}

fn require_unused(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => bail!("Файл или другое имя .kevents уже существует; выберите новое имя"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Не удалось проверить имя сохранения .kevents"),
    }
}

#[derive(Debug)]
struct PendingStage(Option<NamedTempFile>);

impl PendingStage {
    fn file(&self) -> Result<&NamedTempFile> {
        self.0.as_ref().context("Нет подготовленного .kevents")
    }

    fn file_mut(&mut self) -> Result<&mut NamedTempFile> {
        self.0.as_mut().context("Нет подготовленного .kevents")
    }

    fn persist(mut self, dest: &Path) -> Result<()> {
        let file = self.0.take().context("Нет подготовленного .kevents")?;
        match file.persist_noclobber(dest) {
            Ok(_) => Ok(()),
            Err(error) => {
                self.0 = Some(error.file);
                if error.error.kind() == io::ErrorKind::AlreadyExists {
                    bail!("Файл .kevents уже существует; выберите новое имя");
                }
                Err(error.error).context("Не удалось сохранить новый .kevents")
            }
        }
    }
}

impl Drop for PendingStage {
    fn drop(&mut self) {
        let Some(file) = &mut self.0 else {
            return;
        };
        // If a concurrent actor moved the original pending file and put
        // something else at its random name, do not delete the replacement.
        fn still_named(file: &NamedTempFile) -> Result<bool> {
            let named = fs::symlink_metadata(file.path())?;
            if !named.is_file() || alias(&named) {
                return Ok(false);
            }
            #[cfg(unix)]
            return Ok(same_preopen(&named, &file.as_file().metadata()?));
            #[cfg(not(unix))]
            Ok(
                same_file::Handle::from_file(open_no_follow(file.path(), false)?)?
                    == same_file::Handle::from_file(file.as_file().try_clone()?)?,
            )
        }
        if !matches!(still_named(file), Ok(true)) {
            file.disable_cleanup(true);
        }
    }
}

/// A verified pending file; the app is responsible for current job/project
/// scope and revalidating its already selected original before publication.
#[derive(Debug)]
pub struct PreparedDraft {
    // Drop the temporary path before the held directory descriptor it uses.
    stage: PendingStage,
    directory: Directory,
    name: OsString,
    expected: Vec<u8>,
    stage_stamp: FileStamp,
}

pub fn stage_draft(path: &Path, report: &DraftDocument) -> Result<PreparedDraft> {
    let (parent, name) = checked_name(path)?;
    let expected = encode(report)?;
    let directory = Directory::open(parent)?;
    directory.verify_named()?;
    let anchor = directory.anchor();
    require_unused(&anchor.join(name))?;
    let mut builder = Builder::new();
    builder.prefix(".kadrs-kevents-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }
    let mut stage = PendingStage(Some(
        builder
            .tempfile_in(&anchor)
            .context("Не удалось создать временный .kevents")?,
    ));
    stage.file_mut()?.write_all(&expected)?;
    stage.file()?.as_file().sync_all()?;
    let stage_stamp = FileStamp::regular(&stage.file()?.as_file().metadata()?)?;
    directory.verify_named()?;
    Ok(PreparedDraft {
        stage,
        directory,
        name: name.into(),
        expected,
        stage_stamp,
    })
}

impl PreparedDraft {
    /// Atomic no-replace publication in the held original parent. Before
    /// calling, the UI must have rechecked its own media and review fence.
    pub fn publish(self) -> Result<()> {
        self.directory.verify_named()?;
        let destination = self.directory.anchor().join(&self.name);
        require_unused(&destination)?;
        let staged = self.stage.file()?;
        let (bytes, witness) = read_bytes(staged.path())
            .context("Не удалось проверить временный .kevents перед сохранением")?;
        ensure!(
            bytes == self.expected
                && witness.stamp == self.stage_stamp
                && witness.handle == same_file::Handle::from_file(staged.as_file().try_clone()?)?
                && FileStamp::regular(&staged.as_file().metadata()?)? == self.stage_stamp,
            "Временный .kevents был изменён, сохранение отменено"
        );
        self.directory.verify_named()?;
        witness.verify(staged.path())?;
        // Never reopen the unchecked user pathname and never replace an
        // existing destination, even if it appeared after require_unused.
        self.stage.persist(&destination)?;
        // The data was synced before publish. Sync the held directory too
        // on Linux, so failure after publication is explicitly different
        // from a pre-publication refusal. Never delete the valid report.
        #[cfg(target_os = "linux")]
        self.directory
            .file
            .sync_all()
            .context("Файл .kevents уже создан, но синхронизация каталога не подтверждена")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    fn observed(n: u32) -> Vec<Stamp> {
        (0..n)
            .map(|ordinal| Stamp {
                ordinal,
                // Physical monotone, markedly variable rational PTS.
                pts: i64::from(ordinal) * 2_449 + i64::from(ordinal % 3) * 131,
                num: 1,
                den: 90_000,
            })
            .collect()
    }

    fn sample() -> DraftDocument {
        let clock = observed(21);
        DraftDocument {
            source: SourceSeal {
                bytes: 934_201,
                sha256: "6f".repeat(32),
            },
            setup: DraftSetup {
                roi: Roi {
                    x: 310,
                    y: 29,
                    width: 120,
                    height: 39,
                },
                absent: clock[0],
                present: clock[20],
                begin: 2,
                end: 14,
            },
            examined: 14,
            uncertain: 3,
            rows: vec![
                DraftRow {
                    stamp: clock[4],
                    label: "Метка №1".into(),
                    score: Some(0),
                },
                DraftRow {
                    stamp: clock[13],
                    label: "Метка №1".into(), // Distinct times, duplicate labels permitted.
                    score: None,
                },
            ],
        }
    }

    #[test]
    fn exact_future_reference_and_honest_short_eof_require_actual_checked_prefix() -> Result<()> {
        let d = sample();
        assert_eq!(d.required_prefix()?, 21);
        assert!(d.validate_timeline(&observed(21)).is_ok());
        assert!(d.validate_timeline(&observed(25)).is_ok());
        assert!(
            d.validate_timeline(&observed(20)).is_err(),
            "late calibration is unverified"
        );
        let mut shifted = observed(21);
        shifted[13].pts += 1;
        assert!(
            d.validate_timeline(&shifted).is_err(),
            "one observed tick matters"
        );
        let mut wrong_gap = observed(21);
        wrong_gap[11].ordinal += 1;
        assert!(
            d.validate_timeline(&wrong_gap).is_err(),
            "non-row frame table must also be exact"
        );
        let mut bounded = d.clone();
        bounded.setup.end = 25;
        bounded.examined = 21;
        assert_eq!(bounded.required_prefix()?, 25);
        assert!(
            bounded.validate_timeline(&observed(21)).is_ok(),
            "physical clean EOF"
        );
        assert!(
            bounded.validate_timeline(&observed(22)).is_err(),
            "examined length is not advisory"
        );
        bounded.examined = 2;
        bounded.rows.clear();
        assert!(
            bounded.validate().is_err(),
            "begin==examined has no observed range"
        );
        Ok(())
    }

    #[test]
    fn model_rejects_reversal_clock_malleability_bad_sentinels_and_ineligible_bounds() {
        let base = sample();
        let change = |edit: fn(&mut DraftDocument)| {
            let mut d = base.clone();
            edit(&mut d);
            assert!(d.validate().is_err(), "{d:?}");
        };
        change(|d| d.source.sha256.make_ascii_uppercase());
        change(|d| d.source.sha256.push('0'));
        change(|d| d.source.bytes = MAX_SOURCE_BYTES + 1);
        change(|d| d.source.bytes = 0);
        change(|d| d.setup.roi.x = u32::MAX);
        change(|d| d.setup.end = MAX_FRAMES + 1);
        change(|d| d.setup.present = d.setup.absent);
        change(|d| d.setup.present.pts = 0);
        change(|d| d.setup.present.ordinal = MAX_FRAMES);
        change(|d| d.setup.present.pts = 60 * i64::from(d.setup.present.den));
        change(|d| d.setup.absent.pts = 1);
        change(|d| d.uncertain = d.examined - d.setup.begin + 1);
        change(|d| d.rows.reverse());
        change(|d| d.rows[1].stamp = d.rows[0].stamp);
        change(|d| d.rows[0].stamp.num = 0);
        change(|d| d.rows[0].stamp.den *= 2);
        change(|d| d.rows[0].stamp.pts = i64::MAX);
        change(|d| d.rows[0].stamp.pts = -1);
        change(|d| d.rows[0].stamp = observed(3)[1]);
        change(|d| d.rows[1].stamp = observed(15)[14]);
        change(|d| d.rows[0].score = Some(1001));
        change(|d| d.rows[0].label = "крыша\nокно".into());
        change(|d| d.rows[0].label = "пусто\u{80}".into());
        change(|d| d.rows[0].label = " лишний край".into());
        change(|d| d.rows[0].label = "🎬".repeat(65));
        change(|d| {
            d.setup.absent.num *= 2;
            d.setup.absent.den *= 2;
            for x in
                std::iter::once(&mut d.setup.present).chain(d.rows.iter_mut().map(|r| &mut r.stamp))
            {
                x.num *= 2;
                x.den *= 2;
            }
        });
        let mut accepted = base;
        accepted.rows[0].label = "🎬".repeat(64);
        accepted.rows[0].score = Some(1000);
        assert!(accepted.validate().is_ok());
    }

    #[test]
    fn wire_named_maps_reject_duplicates_missing_provenance_unknown_paths_and_forged_types(
    ) -> Result<()> {
        let d = sample();
        let encoded = encode(&d)?;
        assert_eq!(decode(&encoded)?, d);
        let text = std::str::from_utf8(&encoded)?;
        assert!(text.contains("\"format\":\"kadrs.kevents\",\"version\":1"));
        assert!(text.contains("\"score\":null"));
        assert!(!text.contains("history"));
        assert!(!text.contains("path"));
        for (old, new) in [
            ("\"version\":1", "\"version\":1,\"version\":1"),
            ("\"version\":1", "\"version\":2"),
            ("\"version\":1", "\"version\":\"1\""),
            ("\"version\":1", "\"version\":1.0"),
            ("\"bytes\":934201", "\"bytes\":934201,\"bytes\":934201"),
            (
                "\"examined\":14",
                "\"path\":\"/tmp/original.mp4\",\"examined\":14",
            ),
            ("\"ordinal\":13", "\"ordinal\":13,\"ordinal\":13"),
            ("\"score\":null", "\"score\":null,\"score\":0"),
            ("\"score\":null", "\"score\":[]"),
            ("\"score\":null", "\"score\":-1"),
            ("\"score\":null", "\"score\":\"0\""),
            ("\"score\":0", "\"score\":0,\"id\":1"),
            ("\"score\":0", "\"score\":0,\"argv\":\"anything\""),
            (",\"score\":null", ""),
        ] {
            assert!(text.contains(old), "{old}");
            assert!(
                decode(text.replacen(old, new, 1).as_bytes()).is_err(),
                "{new}"
            );
        }
        let value: serde_json::Value = serde_json::from_slice(&encoded)?;
        for (pointer, replacement) in [
            (
                "",
                serde_json::json!([
                    FORMAT,
                    VERSION,
                    value["source"],
                    value["setup"],
                    14,
                    3,
                    value["rows"]
                ]),
            ),
            ("/source", serde_json::json!([934201, "6f".repeat(32)])),
            (
                "/setup",
                serde_json::json!([
                    value["setup"]["roi"],
                    value["setup"]["absent"],
                    value["setup"]["present"],
                    2,
                    14
                ]),
            ),
            ("/setup/roi", serde_json::json!([310, 29, 120, 39])),
            ("/setup/absent", serde_json::json!([0, 0, 1, 90000])),
            (
                "/rows/0",
                serde_json::json!([value["rows"][0]["stamp"], "a", 0]),
            ),
            ("/rows/0/stamp", serde_json::json!([4, 1, 1, 90000])),
            ("/rows", serde_json::json!({"0": value["rows"][0]})),
            (
                "/rows",
                serde_json::json!(vec![value["rows"][0].clone(); MAX_DRAFT_ROWS + 1]),
            ),
        ] {
            let mut bad = value.clone();
            *bad.pointer_mut(pointer).unwrap() = replacement;
            assert!(decode(&serde_json::to_vec(&bad)?).is_err(), "{pointer}");
        }
        assert!(decode(&[0xFF, 0xFE]).is_err());
        assert!(decode(&[]).is_err());
        assert!(decode(&vec![b' '; MAX_DRAFT_BYTES as usize + 1]).is_err());
        Ok(())
    }

    #[test]
    fn exactly_128_unique_rows_round_trip_no_hidden_local_ids() -> Result<()> {
        let marks = observed(128);
        let mut d = sample();
        d.setup.begin = 0;
        d.setup.end = 128;
        d.examined = 128;
        d.rows = marks
            .iter()
            .map(|stamp| DraftRow {
                stamp: *stamp,
                label: "🎬".repeat(64),
                score: (stamp.ordinal % 2 == 0).then_some(1000),
            })
            .collect();
        d.validate_timeline(&marks)?;
        let bytes = encode(&d)?;
        assert!((bytes.len() as u64) < MAX_DRAFT_BYTES);
        assert_eq!(decode(&bytes)?, d);
        d.rows.push(d.rows[0].clone());
        assert!(encode(&d).is_err());
        Ok(())
    }

    #[test]
    fn stage_drop_changes_nothing_and_publish_is_deterministic_foreign_file_noclobber() -> Result<()>
    {
        fn assert_send<T: Send>() {}
        assert_send::<PreparedDraft>();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("черновик.KEVENTS");
        let doc = sample();
        let pending = stage_draft(&path, &doc)?;
        assert!(!path.exists());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        drop(pending);
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        stage_draft(&path, &doc)?.publish()?;
        let original = fs::read(&path)?;
        assert_eq!(read_draft(&path)?, doc);
        assert!(stage_draft(&path, &doc).is_err());
        assert_eq!(fs::read(&path)?, original);

        let other = dir.path().join("new.kevents");
        let reserve = stage_draft(&other, &doc)?;
        fs::write(&other, b"competing writer")?;
        assert!(reserve.publish().is_err());
        assert_eq!(fs::read(&other)?, b"competing writer");
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn atomic_six_way_publication_produces_one_whole_parseable_winner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("open.kevents");
        let gate = Arc::new(Barrier::new(6));
        let staged = (0..6)
            .map(|i| {
                let mut report = sample();
                report.rows[0].label = format!("candidate #{i}");
                stage_draft(&path, &report).map(|prepared| (i, prepared))
            })
            .collect::<Result<Vec<_>>>()?;
        let handles: Vec<_> = staged
            .into_iter()
            .map(|(i, prepared)| {
                let gate = gate.clone();
                thread::spawn(move || {
                    gate.wait();
                    prepared.publish().ok().map(|_| i)
                })
            })
            .collect();
        let winners: Vec<_> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(
            read_draft(&path)?.rows[0].label,
            format!("candidate #{}", winners[0])
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replaced_leaf_or_directory_never_clobbered_replaced_stage_not_removed() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let doc = sample();
        let target = dir.path().join("draft.kevents");
        let pending = stage_draft(&target, &doc)?;
        symlink("missing-future-target", &target)?;
        assert!(pending.publish().is_err());
        assert!(read_draft(&target).is_err());
        assert!(stage_draft(&target, &doc).is_err());
        assert_eq!(fs::read_link(&target)?, Path::new("missing-future-target"));
        fs::remove_file(&target)?;
        let pending = stage_draft(&target, &doc)?;
        fs::create_dir(&target)?;
        assert!(pending.publish().is_err());
        assert!(target.is_dir());
        fs::remove_dir(&target)?;

        let pending = stage_draft(&target, &doc)?;
        let actual_stage_name = pending
            .stage
            .file()?
            .path()
            .file_name()
            .unwrap()
            .to_os_string();
        let actual_stage = dir.path().join(actual_stage_name);
        let moved = dir.path().join("moved-original.tmp");
        fs::rename(&actual_stage, &moved)?;
        fs::write(&actual_stage, b"independent replacement")?;
        assert!(pending.publish().is_err());
        assert!(!target.exists());
        assert_eq!(fs::read(&actual_stage)?, b"independent replacement");
        assert_eq!(decode(&fs::read(&moved)?)?, doc);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn moved_parent_drops_only_original_stage_without_publishing_in_replacement() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let named = root.path().join("directory");
        let moved = root.path().join("moved");
        fs::create_dir(&named)?;
        let target = named.join("new.kevents");
        let staged = stage_draft(&target, &sample())?;
        fs::rename(&named, &moved)?;
        fs::create_dir(&named)?;
        let stranger = named.join("unrelated");
        fs::write(&stranger, b"unchanged")?;
        assert!(staged.publish().is_err());
        assert!(!target.exists());
        assert_eq!(fs::read_dir(&moved)?.count(), 0);
        assert_eq!(fs::read_dir(&named)?.count(), 1);
        assert_eq!(fs::read(&stranger)?, b"unchanged");
        let aliased = root.path().join("fake");
        symlink(&moved, &aliased)?;
        assert!(stage_draft(&aliased.join("blocked.kevents"), &sample()).is_err());
        assert!(read_draft(&aliased.join("blocked.kevents")).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_witness_refuses_same_size_same_mtime_edits_and_stage_tamper() -> Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("on-disk.kevents");
        let doc = sample();
        stage_draft(&target, &doc)?.publish()?;
        let (bytes, witness) = read_bytes(&target)?;
        let modified = fs::metadata(&target)?.modified()?;
        let mut altered = doc.clone();
        altered.rows[0].label = "Метка №2".into();
        let new_bytes = encode(&altered)?;
        assert_eq!(bytes.len(), new_bytes.len());
        {
            let mut f = OpenOptions::new().write(true).open(&target)?;
            f.write_all(&new_bytes)?;
            f.set_times(fs::FileTimes::new().set_modified(modified))?;
        }
        assert_eq!(fs::metadata(&target)?.modified()?, modified);
        assert!(witness.verify(&target).is_err());
        assert_eq!(read_draft(&target)?, altered); // a separate explicit Open may read new bytes
        let absent = root.path().join("should-not-exist.kevents");
        let staged = stage_draft(&absent, &doc)?;
        fs::write(staged.stage.file()?.path(), new_bytes)?;
        assert!(staged.publish().is_err());
        assert!(!absent.exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        let large = root.path().join("large.kevents");
        File::create(&large)?.set_len(MAX_DRAFT_BYTES + 1)?;
        assert!(read_draft(&large).is_err());
        Ok(())
    }
}
