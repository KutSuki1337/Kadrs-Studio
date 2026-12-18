//! Binding verification for a standalone cue draft. Its digest proves
//! equal bytes, not a path or a privilege to open another recording.

use crate::{
    catalog_assets::Sha256,
    cue_draft::{SourceSeal, MAX_SOURCE_BYTES},
    killfeed_source::{self, SourceWitness, Stamp, MAX_FRAMES},
    media::{local_file, MediaTools},
    model::Media,
};
use anyhow::{bail, ensure, Context, Result};
use same_file::Handle;
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

const HASH_PAGE_BYTES: usize = 256 * 1024;
const HASH_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct DraftVerification {
    pub seal: SourceSeal,
    pub stamps: Vec<Stamp>,
    pub witness: SourceWitness,
}

/// Verify the original the person already selected. Reopening a draft on
/// a byte-identical relocated original yields a fresh local witness.
/// Neither the report nor its binding can name a different media file.
pub fn verify_draft_source(
    tools: &MediaTools,
    media: &Media,
    expected: Option<&SourceSeal>,
    end_exclusive: u32,
    cancel: &AtomicBool,
) -> Result<DraftVerification> {
    ensure!(
        (1..=MAX_FRAMES).contains(&end_exclusive),
        "Недопустимая граница проверки исходника черновика"
    );
    check_cancel(cancel)?;
    if let Some(expected) = expected {
        expected.validate()?;
    }
    let deadline = Instant::now() + HASH_TIMEOUT;
    let (mut original, witness) = OpenOriginal::capture(media)?;
    if let Some(expected) = expected {
        ensure!(
            expected.bytes == original.stamp.size,
            "Выбранный исходник имеет другой размер, чем записано в черновике"
        );
    }

    let sha256 = hash_reader(&mut original.file, original.stamp.size, cancel, deadline)
        .context("Не удалось полностью проверить байты исходника черновика")?;
    original.verify(media, &witness)?;
    check_hash_budget(cancel, deadline)?;
    let seal = SourceSeal {
        bytes: original.stamp.size,
        sha256,
    };
    if let Some(expected) = expected {
        ensure!(
            expected == &seal,
            "SHA-256 выбранного исходника не совпадает с черновиком"
        );
    }

    // Only this original, after its full byte seal passed the comparison,
    // enters the existing exact .51 decode. Its raw frame is borrowed and
    // consumed by the scanner; never retain it in a standalone draft.
    let mut stamps = Vec::with_capacity(end_exclusive as usize);
    let observed =
        killfeed_source::scan_frames(tools, media, end_exclusive, cancel, |stamp, _| {
            ensure!(
                stamp.ordinal as usize == stamps.len() && stamp.ordinal < end_exclusive,
                "Нарушена последовательность физических меток исходника"
            );
            stamps.push(stamp);
            Ok(())
        })?;
    ensure!(
        observed as usize == stamps.len() && observed > 0,
        "Декодированные метки черновика не совпали с исходными кадрами"
    );
    original.verify(media, &witness)?;
    check_cancel(cancel)?;
    Ok(DraftVerification {
        seal,
        stamps,
        witness,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device_inode: (u64, u64),
    #[cfg(unix)]
    change_time: (i64, i64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileStamp {
    fn new(info: &Metadata) -> Result<Self> {
        ensure!(
            info.file_type().is_file() && (1..=MAX_SOURCE_BYTES).contains(&info.len()),
            "Исходник черновика должен быть непустым обычным файлом до 512 МиБ без ссылки"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            ensure!(
                info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "Точка повторной обработки не является обычным исходником черновика"
            );
        }
        Ok(Self {
            size: info.len(),
            modified: info.modified()?,
            #[cfg(unix)]
            device_inode: (info.dev(), info.ino()),
            #[cfg(unix)]
            change_time: (info.ctime(), info.ctime_nsec()),
            #[cfg(not(unix))]
            created: info.created().ok(),
        })
    }
}

/// Keep the opened readable source pinned through both stages. The
/// decoder independently rechecks its path before and after the scan;
/// the checks here also bind that path to the exact file we hashed.
struct OpenOriginal {
    file: File,
    handle: Handle,
    path: PathBuf,
    stamp: FileStamp,
}

impl OpenOriginal {
    fn capture(media: &Media) -> Result<(Self, SourceWitness)> {
        let witness = SourceWitness::capture(media)?;
        let (path, info) = local_file(&media.path)?;
        let stamp = FileStamp::new(&info)?;
        let file = open_no_follow(&media.path)?;
        ensure!(
            FileStamp::new(&file.metadata()?)? == stamp,
            "Открытый исходник не совпадает с проверенным файлом"
        );
        let handle = Handle::from_file(file.try_clone()?)
            .context("Не удалось проверить объект открытого исходника")?;
        let original = Self {
            file,
            handle,
            path,
            stamp,
        };
        original.verify(media, &witness)?;
        Ok((original, witness))
    }

    fn verify(&self, media: &Media, witness: &SourceWitness) -> Result<()> {
        witness.revalidate(media)?;
        let (path, info) = local_file(&media.path)?;
        ensure!(
            path == self.path
                && FileStamp::new(&info)? == self.stamp
                && FileStamp::new(&self.file.metadata()?)? == self.stamp,
            "Файл исходника изменился во время проверки черновика"
        );
        let current = open_no_follow(&media.path)?;
        ensure!(
            FileStamp::new(&current.metadata()?)? == self.stamp
                && Handle::from_file(current)? == self.handle,
            "Путь теперь указывает на другой исходник черновика"
        );
        witness.revalidate(media)
    }
}

fn open_no_follow(path: &Path) -> Result<File> {
    let before = FileStamp::new(&fs::symlink_metadata(path)?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        // Refuse a switched symlink and avoid waiting on a switched FIFO.
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .context("Не удалось открыть оригинал черновика")?;
    ensure!(
        FileStamp::new(&file.metadata()?)? == before,
        "Исходник был заменён при открытии"
    );
    Ok(file)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходника черновика отменена"
    );
    Ok(())
}

fn check_hash_budget(cancel: &AtomicBool, deadline: Instant) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(
        Instant::now() < deadline,
        "Проверка SHA-256 исходника превысила лимит 60 секунд"
    );
    Ok(())
}

fn hash_reader(
    mut reader: impl Read,
    length: u64,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<String> {
    ensure!(
        (1..=MAX_SOURCE_BYTES).contains(&length),
        "Недопустимый размер исходника для SHA-256"
    );
    check_hash_budget(cancel, deadline)?;
    let mut sha = Sha256::new();
    let mut page = vec![0; (length as usize).min(HASH_PAGE_BYTES)];
    let mut remain = length;
    while remain > 0 {
        let ask = page.len().min(remain as usize);
        let got = read_page(&mut reader, &mut page[..ask], cancel, deadline)?;
        ensure!(got != 0, "Исходник стал короче при чтении SHA-256");
        sha.update(&page[..got]);
        remain -= got as u64;
    }
    let mut extra = [0];
    ensure!(
        read_page(&mut reader, &mut extra, cancel, deadline)? == 0,
        "Исходник вырос при чтении SHA-256"
    );
    check_hash_budget(cancel, deadline)?;
    Ok(sha.finish_hex())
}

fn read_page(
    reader: &mut impl Read,
    page: &mut [u8],
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<usize> {
    loop {
        check_hash_budget(cancel, deadline)?;
        match reader.read(page) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => bail!("Не удалось прочитать байты исходника: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{foundation::clock::TimeBase, media::command};
    use serde_json::Value;
    use std::{fs::FileTimes, io::Write};

    #[test]
    fn exact_multiple_pages_short_reads_and_cancellation_refuse_partial_seals() -> Result<()> {
        struct Short<R>(R);
        impl<R: Read> Read for Short<R> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let cap = out.len().min(31);
                self.0.read(&mut out[..cap])
            }
        }
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let bytes: Vec<u8> = (0..2 * HASH_PAGE_BYTES + 17)
            .map(|i| ((i * 103) ^ (i >> 3)) as u8)
            .collect();
        let size = bytes.len() as u64;
        assert_eq!(
            hash_reader(Short(bytes.as_slice()), size, &cancel, deadline)?,
            "654e3c0da9dae112d9454ce0829ec6f99816a928540f4bc37f3fa3a7074a9c5d"
        );
        assert!(hash_reader(bytes.as_slice(), size + 1, &cancel, deadline).is_err());
        assert!(hash_reader(bytes.as_slice(), size - 1, &cancel, deadline).is_err());
        assert!(hash_reader(bytes.as_slice(), MAX_SOURCE_BYTES + 1, &cancel, deadline).is_err());
        assert!(hash_reader(bytes.as_slice(), size, &cancel, Instant::now()).is_err());
        struct CancelOnRead<'a>(&'a AtomicBool);
        impl Read for CancelOnRead<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                out[0] = 77;
                self.0.store(true, Ordering::Relaxed);
                Ok(1)
            }
        }
        assert!(hash_reader(CancelOnRead(&cancel), size, &cancel, deadline)
            .unwrap_err()
            .to_string()
            .contains("отменена"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn opened_handle_is_bound_to_regular_path_even_if_size_and_mtime_match() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("selected-original.mp4");
        fs::write(&path, b"aaaa")?;
        let media = Media {
            path: path.clone(),
            duration_ms: 100,
            has_audio: false,
        };
        let (opened, witness) = OpenOriginal::capture(&media)?;
        opened.verify(&media, &witness)?;
        // Same inode, length and restored mtime, but changed original bytes.
        let edited = OpenOptions::new().write(true).open(&path)?;
        (&edited).write_all(b"bbbb")?;
        edited.set_times(FileTimes::new().set_modified(opened.stamp.modified))?;
        assert_eq!(fs::metadata(&path)?.modified()?, opened.stamp.modified);
        assert!(opened.verify(&media, &witness).is_err());

        let (opened, witness) = OpenOriginal::capture(&media)?;
        let retired = temp.path().join("retired.mp4");
        fs::rename(&path, &retired)?;
        fs::write(&path, b"bbbb")?;
        File::open(&path)?.set_times(FileTimes::new().set_modified(opened.stamp.modified))?;
        assert_eq!(fs::metadata(&path)?.len(), opened.stamp.size);
        assert_eq!(fs::metadata(&path)?.modified()?, opened.stamp.modified);
        assert!(opened.verify(&media, &witness).is_err());
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&retired, &path)?;
        assert!(OpenOriginal::capture(&media).is_err());
        assert!(open_no_follow(&path).is_err());
        Ok(())
    }

    #[test]
    fn matching_sha_precedes_any_decoder_probe() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("not-video.mp4");
        fs::write(&path, b"x")?;
        let media = Media {
            path,
            duration_ms: 100,
            has_audio: false,
        };
        let cancel = AtomicBool::new(false);
        let wrong = SourceSeal {
            bytes: 1,
            sha256: "0".repeat(64),
        };
        assert!(
            verify_draft_source(&tools, &media, Some(&wrong), 1, &cancel)
                .unwrap_err()
                .to_string()
                .contains("SHA-256 выбранного исходника")
        );
        let accurate = SourceSeal {
            bytes: 1,
            sha256: "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881".into(),
        };
        assert!(
            verify_draft_source(&tools, &media, Some(&accurate), 1, &cancel)
                .unwrap_err()
                .to_string()
                .contains("заголовок MP4/MOV")
        );
        assert!(verify_draft_source(&tools, &media, None, 0, &cancel).is_err());
        assert!(verify_draft_source(&tools, &media, None, MAX_FRAMES + 1, &cancel).is_err());
        assert!(verify_draft_source(&tools, &media, None, 1, &AtomicBool::new(true)).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn actual_cfr_vfr_relocated_bytes_and_same_geometry_altered_bytes() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        for variable in [false, true] {
            let path = temp.path().join(format!("recording-{variable}.mp4"));
            encode(&tools, &path, variable)?;
            let baseline = fs::read(&path)?;
            let media = tools.probe(&path)?;
            let verified = verify_draft_source(&tools, &media, None, 70, &cancel)?;
            let official = command(Path::new("/usr/bin/sha256sum"))
                .arg(&path)
                .output()?;
            assert!(official.status.success());
            let sha_expected = std::str::from_utf8(&official.stdout)?
                .split_ascii_whitespace()
                .next()
                .context("Missing SHA-256 reference")?;
            assert_eq!(verified.seal.sha256, sha_expected);
            assert_eq!(verified.seal.bytes, baseline.len() as u64);
            let pts = reference_stamps(&tools, &path)?;
            assert_eq!(pts.len(), 23);
            if variable {
                assert!(pts
                    .windows(3)
                    .any(|w| w[1].pts - w[0].pts != w[2].pts - w[1].pts));
            }
            assert_eq!(verified.stamps, pts);
            assert_eq!(fs::read(&path)?, baseline);

            let copied = temp
                .path()
                .join(format!("moved and renamed {variable}.mp4"));
            fs::copy(&path, &copied)?;
            let relocated = tools.probe(&copied)?;
            assert!(verified.witness.revalidate(&relocated).is_err());
            let restored =
                verify_draft_source(&tools, &relocated, Some(&verified.seal), 11, &cancel)?;
            assert_eq!(restored.seal, verified.seal);
            assert_eq!(restored.stamps, pts[..11]);
            assert_ne!(restored.witness, verified.witness);
            restored.witness.revalidate(&relocated)?;

            // Mutate only the payload of a valid unused MP4 free box,
            // keeping identical native pictures, frame count, PTS and size.
            // A partial/last-frame/metadata hash would miss this change.
            let mut altered = baseline.clone();
            *altered.last_mut().unwrap() ^= 0xa5;
            fs::write(&copied, &altered)?;
            assert_eq!(reference_stamps(&tools, &copied)?, pts);
            assert_eq!(altered.len(), baseline.len());
            let err = verify_draft_source(&tools, &relocated, Some(&verified.seal), 70, &cancel)
                .unwrap_err();
            assert!(err.to_string().contains("SHA-256 выбранного исходника"));
            assert!(restored.witness.revalidate(&relocated).is_err());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn encode(tools: &MediaTools, path: &Path, variable: bool) -> Result<()> {
        let mut ffmpeg = command(tools.ffmpeg());
        ffmpeg.args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=96x54:r=24",
        ]);
        if variable {
            ffmpeg.args(["-vf", "settb=expr=1/24000,setpts='N*1000+floor(N/3)*500'"]);
        }
        let output = ffmpeg
            .args([
                "-frames:v",
                "23",
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "filter",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-threads:v",
                "1",
                "-video_track_timescale",
                "24000",
                "-movflags",
                "+faststart",
            ])
            .arg(path)
            .output()?;
        ensure!(
            output.status.success(),
            "Cannot encode independent CFR/VFR fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut file = OpenOptions::new().append(true).open(path)?;
        file.write_all(&[0, 0, 0, 16, b'f', b'r', b'e', b'e', 1, 2, 3, 4, 5, 6, 7, 8])?;
        file.sync_all()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn reference_stamps(tools: &MediaTools, path: &Path) -> Result<Vec<Stamp>> {
        let actual = command(tools.ffprobe())
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_frames",
                "-show_entries",
                "frame=pts,best_effort_timestamp:stream=time_base",
                "-of",
                "json",
                "-i",
            ])
            .arg(path)
            .output()?;
        assert!(actual.status.success());
        let json: Value = serde_json::from_slice(&actual.stdout)?;
        let (num, den) = json["streams"][0]["time_base"]
            .as_str()
            .unwrap()
            .split_once('/')
            .unwrap();
        let timebase = TimeBase::new(num.parse()?, den.parse()?)?;
        Ok(json["frames"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, picture)| {
                let pts = picture["pts"].as_i64().unwrap();
                assert_eq!(picture["best_effort_timestamp"].as_i64(), Some(pts));
                Stamp {
                    ordinal: i as u32,
                    pts,
                    num: timebase.numerator(),
                    den: timebase.denominator(),
                }
            })
            .collect())
    }
}
