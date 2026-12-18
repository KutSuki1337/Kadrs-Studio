//! Live, path-bound first-picture selection for Subject ROI. Both phases
//! use the existing observed-PTS decoder; this module neither interprets
//! timestamps from a thumbnail nor retains the full anchor decode.

use crate::{
    media::MediaTools,
    model::Media,
    motion_dna_decode::{
        decode_motion_similarity_pts, DecodedMotionPts, MAX_MOTION_MS, MOTION_HEIGHT, MOTION_WIDTH,
    },
};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use std::{
    fmt,
    fs::{self, Metadata, OpenOptions},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::SystemTime,
};

const MAX_PATH_COMPONENTS: usize = 256;

/// Tight grayscale pixels on the observed decoder's square-pixel fitted
/// canvas. PTS is the actual filter timestamp relative to the chosen seek
/// window; it can be positive and need not align to a nominal 12 Hz tick.
/// This receipt is runtime-only and can be shared via Arc.
pub struct SubjectRoiAnchor {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub pts: i64,
    pub time_base_num: u32,
    pub time_base_den: u32,
    source: RoiSource,
}

impl fmt::Debug for SubjectRoiAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubjectRoiAnchor")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pts", &self.pts)
            .field("time_base", &(self.time_base_num, self.time_base_den))
            .finish_non_exhaustive()
    }
}

impl SubjectRoiAnchor {
    /// Check the captured source locator, selection, and live file cheaply
    /// (metadata and held identity only, with no FFmpeg or media-byte read).
    /// This is not a content hash or a lock against changing the file.
    pub fn verify_subject_roi_source(
        &self,
        media: &Media,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<()> {
        self.source.verify_selection(media, start_ms, duration_ms)
    }
}

/// Prepare exactly the first eligible picture in the same bounded seek
/// range used by Subject analysis. A separate small prefix can miss that
/// picture in sparse VFR (or truncate the demuxer/decoder lookahead).
pub fn load_subject_roi_anchor(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<SubjectRoiAnchor> {
    check_cancel(cancel)?;
    let source = RoiSource::open(tools, media, start_ms, duration_ms)?;
    let batch = source.decode(tools, media, start_ms, duration_ms, cancel)?;
    let pts = *batch
        .pts
        .first()
        .context("Нет наблюдаемого PTS для выделения объекта")?;
    let pixels = batch
        .decoded
        .frames
        .into_iter()
        .next()
        .context("В выбранном диапазоне нет исходного кадра для выделения объекта")?;
    check_cancel(cancel)?;
    Ok(SubjectRoiAnchor {
        width: batch.decoded.width,
        height: batch.decoded.height,
        pts,
        pixels,
        time_base_num: batch.time_base_num,
        time_base_den: batch.time_base_den,
        source,
    })
}

/// Decode the same genuine pictures as ordinary Motion DNA PTS mode,
/// accepting only a batch whose first raster bytes and rational timestamp
/// exactly match the displayed anchor on the same original.
pub fn decode_subject_roi(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    anchor: &SubjectRoiAnchor,
    cancel: &AtomicBool,
) -> Result<DecodedMotionPts> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MOTION_WIDTH).contains(&anchor.width)
            && (1..=MOTION_HEIGHT).contains(&anchor.height)
            && anchor.pixels.len() == (anchor.width * anchor.height) as usize
            && anchor.pts >= 0
            && anchor.time_base_num != 0
            && anchor.time_base_den != 0,
        "Повреждён опорный кадр выделения объекта; откройте выделение заново"
    );
    let batch = anchor
        .source
        .decode(tools, media, start_ms, duration_ms, cancel)?;
    ensure!(
        batch.decoded.width == anchor.width
            && batch.decoded.height == anchor.height
            && batch.time_base_num == anchor.time_base_num
            && batch.time_base_den == anchor.time_base_den
            && batch.pts.first() == Some(&anchor.pts)
            && batch.decoded.frames.first().map(Vec::as_slice) == Some(anchor.pixels.as_slice()),
        "Первый исходный кадр больше не совпадает с выделением объекта; откройте его заново"
    );
    check_cancel(cancel)?;
    Ok(batch)
}

struct RoiSource {
    locator: PathBuf,
    canonical: PathBuf,
    media_duration_ms: u64,
    start_ms: u64,
    duration_ms: u64,
    selected_stream: Option<u32>,
    held: Handle,
    original: FileStamp,
}

impl RoiSource {
    fn open(tools: &MediaTools, media: &Media, start_ms: u64, duration_ms: u64) -> Result<Self> {
        ensure!(
            (1..=MAX_MOTION_MS).contains(&duration_ms)
                && start_ms
                    .checked_add(duration_ms)
                    .is_some_and(|end| end <= media.duration_ms),
            "Выберите диапазон выделения объекта внутри исходника, не длиннее {MAX_MOTION_MS} мс"
        );
        let locator = &media.path;
        let original = named_file(locator)?;
        let canonical = locator
            .canonicalize()
            .context("Не удалось подтвердить абсолютный путь исходника объекта")?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // No following a replaced final symlink or blocking on a FIFO.
            // The regular-file checks also cover substitutions after open.
            options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
        }
        let held = Handle::from_file(
            options
                .open(&canonical)
                .context("Не удалось открыть локальный исходник объекта")?,
        )?;
        let (selected_path, selected_stream) = tools.cached_video_input(&canonical)?;
        ensure!(
            selected_path == canonical,
            "Изменился путь потока исходника объекта"
        );
        let source = Self {
            locator: locator.to_owned(),
            canonical,
            media_duration_ms: media.duration_ms,
            start_ms,
            duration_ms,
            selected_stream,
            held,
            original,
        };
        source.verify_selection(media, start_ms, duration_ms)?;
        Ok(source)
    }

    fn verify_selection(&self, media: &Media, start_ms: u64, duration_ms: u64) -> Result<()> {
        ensure!(
            media.path.as_os_str() == self.locator.as_os_str()
                && media.duration_ms == self.media_duration_ms
                && start_ms == self.start_ms
                && duration_ms == self.duration_ms,
            "Опорный кадр относится к другому исходнику или диапазону; откройте выделение заново"
        );
        let check = || -> Result<()> {
            let locator_stamp = named_file(&self.locator)?;
            ensure!(
                locator_stamp == self.original
                    && self.locator.canonicalize()? == self.canonical
                    && named_file(&self.canonical)? == self.original
                    && FileStamp::of(&self.held.as_file().metadata()?)? == self.original,
                "Не совпадает физическое удостоверение исходника"
            );
            #[cfg(not(unix))]
            ensure!(
                Handle::from_path(&self.locator)? == self.held
                    && Handle::from_path(&self.canonical)? == self.held,
                "Не совпадает системное удостоверение исходника"
            );
            Ok(())
        };
        check().context("Исходник выделения объекта изменился; откройте выделение заново")
    }

    fn verify_decoder_input(&self, tools: &MediaTools) -> Result<()> {
        let (path, stream) = tools.cached_video_input(&self.canonical)?;
        ensure!(
            path == self.canonical && stream == self.selected_stream,
            "Выбранный поток исходника объекта изменился; откройте выделение заново"
        );
        Ok(())
    }

    fn decode(
        &self,
        tools: &MediaTools,
        media: &Media,
        start_ms: u64,
        duration_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<DecodedMotionPts> {
        check_cancel(cancel)?;
        self.verify_selection(media, start_ms, duration_ms)?;
        self.verify_decoder_input(tools)?;
        check_cancel(cancel)?;
        // Use only the path we proved, not an alternate locator or proxy.
        let original = Media {
            path: self.canonical.clone(),
            ..media.clone()
        };
        let decoded = decode_motion_similarity_pts(tools, &original, start_ms, duration_ms, cancel);
        check_cancel(cancel)?;
        // A swap may instead cause a decode failure; never accept it as a
        // complete batch or let it silently establish a new anchor.
        self.verify_selection(media, start_ms, duration_ms)?;
        self.verify_decoder_input(tools)?;
        check_cancel(cancel)?;
        decoded
    }
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity_and_ctime: (u64, u64, i64, i64),
    #[cfg(windows)]
    creation: u64,
}

impl FileStamp {
    fn of(meta: &Metadata) -> Result<Self> {
        ensure!(
            meta.is_file() && !alias(meta) && meta.len() != 0,
            "Выделение объекта требует непустой обычный локальный файл"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Ok(Self {
            bytes: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            identity_and_ctime: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            creation: meta.creation_time(),
        })
    }
}

fn named_file(path: &Path) -> Result<FileStamp> {
    let raw = path.as_os_str().as_encoded_bytes();
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && !raw.starts_with(b"//")
            && !raw.windows(3).any(|chunk| chunk == b"://"),
        "Выделение объекта требует абсолютный путь к локальному файлу"
    );
    for (i, component) in path.components().enumerate() {
        ensure!(
            i < MAX_PATH_COMPONENTS && component != Component::ParentDir,
            "Неоднозначный путь исходника выделения объекта"
        );
        #[cfg(windows)]
        if let Component::Prefix(prefix) = component {
            ensure!(
                matches!(
                    prefix.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                ),
                "Выделение объекта не поддерживает сеть или путь устройства"
            );
        }
    }
    for parent in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(parent).context("Не найдена папка исходного видео")?;
        ensure!(
            metadata.is_dir() && !alias(&metadata),
            "Путь исходника объекта не может проходить через ссылку"
        );
    }
    FileStamp::of(&fs::symlink_metadata(path).context("Не найдено исходное видео объекта")?)
}

fn alias(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x0400 != 0 // reparse point / junction / placeholder
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Выбор исходного кадра выделения объекта отменён"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::command;
    use std::process::Command;

    fn run(cmd: &mut Command) -> Vec<u8> {
        let result = cmd.output().unwrap();
        assert!(
            result.status.success(),
            "{cmd:?}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }

    fn cfr(tools: &MediaTools, file: &Path) {
        run(command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x108:rate=24:duration=1.75",
                "-vf",
                "setsar=4/3",
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-threads",
                "1",
                "-video_track_timescale",
                "24000",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(file));
    }

    fn vfr(tools: &MediaTools, file: &Path) {
        run(command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x108:rate=25:duration=0.56",
                "-vf",
                "settb=1/1000,setpts='if(eq(N,0),0,if(eq(N,1),40,380+(N-2)*110))'",
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1/1000",
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-threads",
                "1",
                "-video_track_timescale",
                "1000",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(file));
    }

    // Select a known independently encoded presentation ordinal by
    // sequential decode from source 0, not by the production window filter.
    // Only the proven raster boundary is asked for explicitly.
    fn physical_gray(tools: &MediaTools, file: &Path, ordinal: u64, w: u32, h: u32) -> Vec<u8> {
        let filter =
            format!("select='eq(n,{ordinal})',scale={w}:{h}:flags=area,setsar=1,format=gray");
        run(command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-i",
            ])
            .arg(file)
            .args([
                "-map",
                "0:v:0",
                "-vf",
                &filter,
                "-frames:v",
                "1",
                "-an",
                "-pix_fmt",
                "gray",
                "-threads:v",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]))
    }

    #[test]
    fn rotated_sar_cfr_anchor_is_physical_picture_at_exact_trim() {
        fn share<T: Send + Sync>() {}
        share::<SubjectRoiAnchor>();
        let tools = MediaTools::discover().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("wider-than-pixels.mp4");
        let rotated = tmp.path().join("turned.mp4");
        cfr(&tools, &base);
        run(command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-display_rotation:v:0",
                "90",
                "-i",
            ])
            .arg(&base)
            .args([
                "-map",
                "0:v:0",
                "-c:v",
                "copy",
                "-video_track_timescale",
                "24000",
            ])
            .arg(&rotated));
        let media = tools.probe(&rotated).unwrap();
        let go = AtomicBool::new(false);
        let start = 137;
        let span = 1_100;
        let anchor = load_subject_roi_anchor(&tools, &media, start, span, &go).unwrap();
        // display aspect reverse of 192*4:108*3 => 27:64, fit 76×180.
        assert_eq!((anchor.width, anchor.height), (76, 180));
        let n = 4; // ceil(24×0.137): actual original picture 166 2/3 ms.
        let raw = physical_gray(&tools, &rotated, n, anchor.width, anchor.height);
        assert_eq!(raw, anchor.pixels);
        assert_ne!(
            physical_gray(&tools, &rotated, n + 1, anchor.width, anchor.height),
            raw
        );
        assert_eq!(
            i128::from(anchor.pts) * i128::from(anchor.time_base_num) * 24_000,
            i128::from(anchor.time_base_den) * 712,
        );
        let batch = decode_subject_roi(&tools, &media, start, span, &anchor, &go).unwrap();
        assert!(batch.pts.len() > 1);
        assert_eq!(batch.pts.first(), Some(&anchor.pts));
        assert_eq!(batch.decoded.frames[0], raw);
        anchor
            .verify_subject_roi_source(&media, start, span)
            .unwrap();
        eprintln!(
            "rotated SAR CFR known ordinal {n}, anchor {}x{}, PTS {}×{}/{}",
            anchor.width, anchor.height, anchor.pts, anchor.time_base_num, anchor.time_base_den
        );
    }

    #[test]
    fn sparse_vfr_first_is_later_than_a_short_prefix_and_bytes_are_bound() {
        let tools = MediaTools::discover().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("long-real-gap.mp4");
        vfr(&tools, &file);
        let media = tools.probe(&file).unwrap();
        let go = AtomicBool::new(false);
        let mut anchor = load_subject_roi_anchor(&tools, &media, 110, 1200, &go).unwrap();
        // First two real samples at 0 and 40, third is at 380 ms.
        assert_eq!(
            i128::from(anchor.pts) * i128::from(anchor.time_base_num) * 1000,
            i128::from(anchor.time_base_den) * 270,
        );
        assert_eq!((anchor.width, anchor.height), (320, 180));
        assert_eq!(anchor.pixels, physical_gray(&tools, &file, 2, 320, 180));
        let batch = decode_subject_roi(&tools, &media, 110, 1200, &anchor, &go).unwrap();
        assert_eq!(batch.decoded.frames[0], anchor.pixels);
        assert!(batch.pts.windows(2).all(|w| w[0] < w[1]));
        assert!(batch.pts.len() >= 5);
        eprintln!(
            "sparse VFR known ordinal 2, raw PTS {}×{}/{}, {} observed frames",
            anchor.pts,
            anchor.time_base_num,
            anchor.time_base_den,
            batch.pts.len()
        );
        assert!(anchor.verify_subject_roi_source(&media, 111, 1200).is_err());
        assert!(anchor.verify_subject_roi_source(&media, 110, 1199).is_err());
        anchor.pixels[0] ^= 1;
        let different = decode_subject_roi(&tools, &media, 110, 1200, &anchor, &go).unwrap_err();
        assert!(different.to_string().contains("Первый исходный кадр"));
    }

    #[test]
    fn rejects_other_locator_cache_map_rename_and_edited_file_despite_restored_mtime() {
        let tools = MediaTools::discover().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.mp4");
        let copy = tmp.path().join("identical-copy.mp4");
        let saved = tmp.path().join("saved.mp4");
        cfr(&tools, &source);
        let media = tools.probe(&source).unwrap();
        let go = AtomicBool::new(false);
        let stopped = AtomicBool::new(true);
        let anchor = load_subject_roi_anchor(&tools, &media, 60, 1200, &go).unwrap();
        assert!(load_subject_roi_anchor(&tools, &media, 60, 1200, &stopped).is_err());
        assert!(decode_subject_roi(&tools, &media, 60, 1200, &anchor, &stopped).is_err());
        let warm = MediaTools::discover().unwrap(); // same binaries, *absent* cached stream proof
        let wrong_map = decode_subject_roi(&warm, &media, 60, 1200, &anchor, &go).unwrap_err();
        assert!(wrong_map.to_string().contains("поток исходника"));
        fs::copy(&source, &copy).unwrap();
        let different_path = Media {
            path: copy.clone(),
            ..media.clone()
        };
        assert!(anchor
            .verify_subject_roi_source(&different_path, 60, 1200)
            .is_err());
        #[cfg(unix)]
        {
            let alias = tmp.path().join("alias.mp4");
            std::os::unix::fs::symlink(&source, &alias).unwrap();
            let d = Media {
                path: alias,
                ..media.clone()
            };
            assert!(load_subject_roi_anchor(&tools, &d, 60, 1200, &go).is_err());
        }

        fs::rename(&source, &saved).unwrap();
        assert!(anchor.verify_subject_roi_source(&media, 60, 1200).is_err());
        let expect_mtime = fs::metadata(&saved).unwrap().modified().unwrap();
        fs::rename(&copy, &source).unwrap();
        let named = OpenOptions::new().write(true).open(&source).unwrap();
        named.set_modified(expect_mtime).unwrap();
        assert_eq!(named.metadata().unwrap().modified().unwrap(), expect_mtime);
        assert_eq!(fs::read(&source).unwrap(), fs::read(&saved).unwrap());
        assert!(anchor.verify_subject_roi_source(&media, 60, 1200).is_err());
        assert!(decode_subject_roi(&tools, &media, 60, 1200, &anchor, &go).is_err());

        // Linux ctime also catches a same-file rewrite with original length
        // and mtime kept. Use actual container bytes so a codec error would
        // not be the reason for the rejection.
        #[cfg(unix)]
        {
            use std::io::{Seek, SeekFrom, Write};
            let anchored_current = load_subject_roi_anchor(&tools, &media, 60, 1200, &go).unwrap();
            let bytes = fs::read(&source).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut same = named;
            same.seek(SeekFrom::Start(1)).unwrap();
            same.write_all(&bytes[1..2]).unwrap();
            same.sync_all().unwrap();
            same.set_modified(expect_mtime).unwrap();
            assert_eq!(fs::read(&source).unwrap(), bytes);
            assert!(anchored_current
                .verify_subject_roi_source(&media, 60, 1200)
                .is_err());
        }
    }
}
