//! Original-media witness for the narrow Impact X render profile.
//! Structural edit policy belongs to Timeline; this module certifies the
//! original pixels and selected stream clock before use and publication.

use crate::{
    foundation::clock::FrameRate,
    media::{local_file, MediaTools},
    model::Media,
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use std::{
    fs::{self, Metadata},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MS: u64 = 8_000;
const MAX_EDGE: u32 = 1_280;
const MAX_PIXELS: u64 = 921_600;

#[derive(Debug)]
pub(crate) struct Witness {
    source: VerifiedCfrSource,
}

impl Witness {
    /// For comparing against the legacy selected input only, not for
    /// substituting an independently probed stream or a proxy.
    pub(crate) fn path(&self) -> &Path {
        self.source.path()
    }

    /// Absolute indices in the authenticated original container chosen by
    /// Kadrs' existing video/audio selector. Never use proxy stream indices.
    pub(crate) fn streams(&self) -> (u32, Option<u32>) {
        self.source.streams()
    }

    pub(crate) fn revalidate_media(&self, media: &Media) -> Result<()> {
        self.source
            .revalidate_media(media)
            .context("Оригинал смещения X не совпал с проверенным файлом и границами")
    }

    pub(crate) fn revalidate(&self) -> Result<()> {
        self.source
            .revalidate()
            .context("Оригинал смещения X изменился после проверки")
    }
}

fn extent(w: u32, h: u32, min: u32) -> bool {
    (min..=MAX_EDGE).contains(&w)
        && (min..=MAX_EDGE).contains(&h)
        && w % 2 == 0
        && h % 2 == 0
        && u64::from(w) * u64::from(h) <= MAX_PIXELS
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка оригинала смещения X отменена"
    );
    Ok(())
}

fn inspect_path(path: &Path) -> Result<(PathBuf, Metadata)> {
    ensure!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov")),
        "Смещение X требует локальный оригинал MP4 или MOV"
    );
    let (canonical, meta) = local_file(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_file() && meta.len() <= MAX_BYTES,
        "Смещение X требует обычный локальный MP4/MOV не более 64 МиБ"
    );
    Ok((canonical, meta))
}

/// Check one whole, actual zero-origin progressive selected stream. Use
/// the shared positive CFR cache and its one existing per-frame signal
/// verification. Before decode the shared probe checks the selected track
/// duration and the reported raster (up to 1920×1080). The narrower X bound is checked on the
/// decoded evidence, with no second FFprobe pass or header-only trust.
pub(crate) fn prove(
    tools: &MediaTools,
    timeline: &Timeline,
    total_frames: u64,
    cancel: &AtomicBool,
) -> Result<Witness> {
    check_cancel(cancel)?;
    let [clip] = timeline.base.clips.as_slice() else {
        anyhow::bail!("Смещение X требует один обычный клип V1 из оригинала");
    };
    let fps = timeline.base.fps;
    let ms = clip.media.duration_ms;
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (1..=MAX_MS).contains(&ms)
            && clip.in_ms == 0
            && clip.out_ms == ms,
        "Смещение X требует цельный оригинал до 8 секунд на такте 24/60/120 кадр/с"
    );
    ensure!(
        extent(timeline.base.width, timeline.base.height, 64),
        "Смещение X требует чётный холст 64–1280 px по каждой оси, до 921600 пикселей"
    );
    // Same nearest frame boundary as the existing ordinary Programme
    // renderer. A whole native frame need not end on an integer millisecond.
    // The full decoded count below is the final authority, not this shadow.
    let authored_frames = (ms * u64::from(fps) + 500) / 1_000;
    ensure!(
        total_frames != 0 && total_frames == authored_frames,
        "Длина Program не совпала с кадровыми границами оригинала смещения X"
    );
    let path = &clip.media.path;
    let (canonical, before) = inspect_path(path)?;
    let identity =
        Handle::from_path(&canonical).context("Не удалось определить исходный файл смещения X")?;
    check_cancel(cancel)?;

    let source = authenticate_sdr_lut(tools, &clip.media, FrameRate::new(fps, 1)?, cancel)
        .context("Не удалось подтвердить физический H.2648 TV/BT.709 оригинал смещения X")?;
    let (count, _, _) = source
        .decoded_timing()
        .context("Нет доказанного кадрового такта оригинала смещения X")?;
    let (w, h) = source
        .decoded_raster()
        .context("Нет доказанного растра оригинала смещения X")?;
    ensure!(
        count == total_frames && source.integer_fps() == fps,
        "Физическое число кадров оригинала смещения X не совпало с Program"
    );
    ensure!(
        extent(w, h, 2),
        "Смещение X требует чётный растр оригинала до 1280 px по каждой оси и 921600 пикселей"
    );
    ensure!(
        source.streams().1.is_some() == clip.media.has_audio
            && source.streams().1 != Some(source.streams().0),
        "Выбранный звук не совпал с проверенным оригиналом смещения X"
    );

    let (current, after) = inspect_path(path)?;
    ensure!(
        source.path() == canonical
            && current == canonical
            && Handle::from_path(&current)? == identity
            && before.len() == after.len()
            && before.modified()? == after.modified()?,
        "Оригинал смещения X изменился при проверке"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec()),
            "Оригинал смещения X изменился при проверке"
        );
    }
    let witness = Witness { source };
    witness.revalidate_media(&clip.media)?;
    check_cancel(cancel)?;
    Ok(witness)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::media::command;
    use serde_json::Value;
    use std::{fs::File, process::Command};

    fn checked(c: &mut Command) -> Result<Vec<u8>> {
        let out = c.output().with_context(|| format!("start {c:?}"))?;
        ensure!(
            out.status.success(),
            "{c:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    fn video(tools: &MediaTools, path: &Path, fps: u32, sound: bool, tag: &str) -> Result<()> {
        let mut c = command(tools.ffmpeg());
        c.args([
            "-nostdin",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s=96x64:r={fps}:d=1"),
        ]);
        if sound {
            c.args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=311:sample_rate=48000:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=761:sample_rate=48000:duration=1",
                "-map",
                "1:a:0",
                "-map",
                "0:v:0",
                "-map",
                "2:a:0",
                "-disposition:a:0",
                "0",
                "-disposition:a:1",
                "default",
                "-c:a",
                "pcm_s16le",
            ]);
        } else {
            c.arg("-an");
        }
        checked(
            c.args([
                "-vf",
                "setsar=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads:v",
                "1",
                "-qp",
                "0",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                tag,
                "-movflags",
                "+write_colr",
                "-video_track_timescale",
                "120000",
            ])
            .arg(path),
        )?;
        Ok(())
    }

    const TAGS: &str = "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off";

    fn project(tools: &MediaTools, path: &Path, fps: u32) -> Result<Timeline> {
        let mut t = Timeline::default();
        t.base.width = 96;
        t.base.height = 64;
        t.base.fps = fps;
        t.append_video(tools.probe(path)?)?;
        Ok(t)
    }

    #[test]
    fn exact_selected_original_and_audio_stream_are_witnessed_at_native_rates() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let active = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            let path = temp.path().join(format!("known original {fps}.mov"));
            video(&tools, &path, fps, true, TAGS)?;
            let t = project(&tools, &path, fps)?;
            let witness = prove(&tools, &t, u64::from(fps), &active)?;
            assert_eq!(witness.streams(), (1, Some(2)));
            assert_eq!(witness.streams(), tools.stream_indices(&path)?);
            witness.revalidate_media(&t.base.clips[0].media)?;
            let mut foreign = t.base.clips[0].media.clone();
            foreign.has_audio = false;
            assert!(witness.revalidate_media(&foreign).is_err());
            assert!(prove(&tools, &t, u64::from(fps) - 1, &active).is_err());

            // Replace the exact pathname with an equal-byte, equal-size
            // different regular inode while the old witness is still held.
            let equal = temp.path().join("equal bytes different original.mov");
            fs::copy(&path, &equal)?;
            fs::rename(&equal, &path)?;
            assert!(witness.revalidate().is_err());
        }
        Ok(())
    }

    #[test]
    fn apparent_rate_and_untrusted_colour_label_do_not_replace_physical_proof() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        let original = temp.path().join("exact.mp4");
        video(&tools, &original, 24, false, TAGS)?;

        let vfr = temp.path().join("24 fps metadata but one late frame.mp4");
        checked(
            command(tools.ffmpeg())
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&original)
                .args([
                    "-map",
                    "0:v:0",
                    "-c",
                    "copy",
                    "-bsf:v",
                    "setts=pts=PTS+500*not(abs(N-10)):dts=DTS:duration=DURATION",
                    "-video_track_timescale",
                    "120000",
                ])
                .arg(&vfr),
        )?;
        let raw = checked(
            command(tools.ffprobe())
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_streams",
                    "-show_frames",
                    "-show_entries",
                    "stream=avg_frame_rate,r_frame_rate,duration_ts,nb_frames:frame=pts",
                    "-of",
                    "json",
                ])
                .arg(&vfr),
        )?;
        let physical: Value = serde_json::from_slice(&raw)?;
        let header = &physical["streams"][0];
        assert_eq!(header["avg_frame_rate"], "24/1");
        assert_eq!(header["r_frame_rate"], "24/1");
        assert_eq!(header["duration_ts"], 120_000);
        assert_eq!(header["nb_frames"], "24");
        assert_eq!(physical["frames"][9]["pts"], 45_000);
        assert_eq!(physical["frames"][10]["pts"], 50_500);
        assert_eq!(physical["frames"][11]["pts"], 55_000);
        let result = prove(&tools, &project(&tools, &vfr, 24)?, 24, &cancel).unwrap_err();
        assert!(format!("{result:#}").contains("irregular"), "{result:#}");

        let wrong = temp.path().join("actual SD matrix, not 709.mp4");
        video(
            &tools,
            &wrong,
            24,
            false,
            "colorprim=bt709:transfer=bt709:colormatrix=smpte170m:fullrange=off",
        )?;
        let result = prove(&tools, &project(&tools, &wrong, 24)?, 24, &cancel).unwrap_err();
        assert!(
            format!("{result:#}").contains("явные теги BT.709"),
            "{result:#}"
        );
        Ok(())
    }

    #[test]
    fn source_size_scope_and_cancellation_refuse_without_decoding() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("bounded sparse demonstrator.mp4");
        File::create(&path)?.set_len(MAX_BYTES + 1)?;
        let mut t = Timeline::default();
        (t.base.width, t.base.height, t.base.fps) = (96, 64, 24);
        t.append_video(Media {
            path,
            duration_ms: 1_000,
            has_audio: false,
        })?;
        let cancelled = prove(&tools, &t, 24, &AtomicBool::new(true)).unwrap_err();
        assert!(format!("{cancelled:#}").contains("отменена"));
        let live = AtomicBool::new(false);
        let too_large = prove(&tools, &t, 24, &live).unwrap_err();
        assert!(format!("{too_large:#}").contains("64 МиБ"));
        t.base.clips[0].in_ms = 125;
        let trimmed = prove(&tools, &t, 21, &live).unwrap_err();
        assert!(format!("{trimmed:#}").contains("цельный оригинал"));
        assert!(extent(1_280, 720, 64));
        assert!(!extent(1_280, 722, 64));
        assert!(!extent(1282, 64, 2));
        assert!(!extent(127, 64, 2));
        Ok(())
    }
}
