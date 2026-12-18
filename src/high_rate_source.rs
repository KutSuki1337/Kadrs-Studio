//! Read-only 144/240 fps source viewer. No cadence estimates, cached
//! proxies, or Program transport. Only the exact original is decoded.

use crate::{
    foundation::clock::TimeBase,
    media::{checked_output_with_cancel, command, MediaTools},
    model::Media,
    precision_probe::{
        authenticate_high_rate, cached_high_rate, high_rate_header_hint, VerifiedCfrSource,
        MAX_SOURCE_PIXELS,
    },
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const WIDTH_LIMIT: u32 = 960;
const HEIGHT_LIMIT: u32 = 540;
const DECODE_TIMEOUT: Duration = Duration::from_secs(8);

/// A verified presentation clock and file witness for one local original.
/// The witness is transient and never written into the user's project.
#[derive(Clone, Debug)]
pub struct HighRateSource {
    source: VerifiedCfrSource,
    fps: u32,
    frames: u64,
    tick_step: u64,
    time_base: TimeBase,
}

impl HighRateSource {
    fn from_proof(source: VerifiedCfrSource) -> Result<Self> {
        let fps = source.integer_fps();
        let (frames, tick_step, time_base) = source
            .decoded_timing()
            .context("Нет результатов проверки кадров исходника")?;
        Ok(Self {
            source,
            fps,
            frames,
            tick_step,
            time_base,
        })
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The observed presentation time of a verified native frame.
    /// Although compact, the tick step is approved only after every
    /// individual decoded PTS and duration matched it exactly.
    pub fn frame_pts(&self, index: u64) -> Option<(u64, u32, u32)> {
        if index >= self.frames {
            return None;
        }
        Some((
            index.checked_mul(self.tick_step)?,
            self.time_base.numerator(),
            self.time_base.denominator(),
        ))
    }

    pub fn revalidate(&self) -> Result<()> {
        self.source.revalidate()
    }

    /// Check that the caller still plans to use the exact media record
    /// and file identified during verification, without decoding again.
    pub fn revalidate_media(&self, media: &Media) -> Result<()> {
        self.source.revalidate_media(media)
    }

    pub(crate) fn path(&self) -> &Path {
        self.source.path()
    }

    pub(crate) fn video_stream(&self) -> u32 {
        self.source.streams().0
    }

    pub(crate) fn audio_stream(&self) -> Option<u32> {
        self.source.streams().1
    }
}

/// Candidate rate of the editor-selected video stream. Header evidence
/// alone does not establish exact source cadence or enable exact editing.
pub fn high_rate_hint(
    tools: &MediaTools,
    media: &Media,
    cancel: &AtomicBool,
) -> Result<Option<u32>> {
    if let Some(proof) = cached_high_rate(tools, media, cancel)? {
        return Ok(Some(proof.integer_fps()));
    }
    high_rate_header_hint(tools, media, cancel)
}

/// Verify every decoded presentation PTS/duration and track end at 144
/// or 240 fps, with the strict high-rate source-only picture profile.
pub fn verify_high_rate_source(
    tools: &MediaTools,
    media: &Media,
    cancel: &AtomicBool,
) -> Result<HighRateSource> {
    if let Some(proof) = cached_high_rate(tools, media, cancel)? {
        return HighRateSource::from_proof(proof);
    }
    let fps = high_rate_header_hint(tools, media, cancel)?
        .context("Выбранный исходник не заявляет 144 или 240 кадр/с в локальном MP4/MOV")?;
    let proof = authenticate_high_rate(tools, media, fps, cancel)?;
    let source = HighRateSource::from_proof(proof)?;
    source.revalidate_media(media)?;
    check_cancel(cancel)?;
    Ok(source)
}

/// Decode one original in half-open native ordinal space. Seek to its
/// exact whole-second boundary, then count at most 240 presentation
/// frames (independent of packet/DTS ordering). FFmpeg must also deliver
/// the exact observed PTS for that ordinal or return no accepted picture.
pub fn preview_high_rate_frame(
    tools: &MediaTools,
    source: &HighRateSource,
    frame: u64,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    check_cancel(cancel)?;
    let (ticks, num, den) = source
        .frame_pts(frame)
        .context("Такого кадра в проверенном исходнике нет")?;
    ensure!(
        (1..=WIDTH_LIMIT).contains(&width) && (1..=HEIGHT_LIMIT).contains(&height),
        "Размер просмотра исходника должен быть от 1×1 до {WIDTH_LIMIT}×{HEIGHT_LIMIT}"
    );
    let bytes = (width as usize) * (height as usize) * 4;
    source.revalidate()?;
    let second = frame / u64::from(source.fps());
    let within = frame % u64::from(source.fps());
    // The chosen clock is below 2^53 ticks at the hard source limit,
    // so the equality in FFmpeg's expression engine remains exact.
    debug_assert!(ticks < (1_u64 << 53));
    let graph = format!(
        "trim=start_frame={within}:end_frame={},settb=expr={num}/{den},select='eq(pts,{ticks})',\
         scale=w='max(1,trunc(min({width},{height}*dar)))':h='max(1,trunc(min({height},{width}/dar)))':flags=bilinear,\
         setsar=1,format=rgba,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black",
        within + 1
    );
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-copyts",
            "-accurate_seek",
            "-noautorotate",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-enable_drefs",
            "0",
            "-use_absolute_path",
            "0",
            "-max_alloc",
            "67108864",
            "-max_pixels",
            &MAX_SOURCE_PIXELS.to_string(),
            "-max_streams",
            "32",
            "-err_detect",
            "explode",
            "-ss",
            &second.to_string(),
            "-i",
        ])
        .arg(source.path())
        .args([
            "-map",
            &format!("0:{}", source.video_stream()),
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &graph,
            "-frames:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "rgba",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
    let picture = checked_output_with_cancel(
        ffmpeg,
        "Кадр исходника FFmpeg",
        bytes,
        DECODE_TIMEOUT,
        Some(cancel),
    )?;
    check_cancel(cancel)?;
    source.revalidate()?;
    ensure!(
        picture.len() == bytes,
        "Декодер не вернул исходный кадр {frame} с ожидаемой меткой PTS {ticks}"
    );
    Ok(picture)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка или чтение кадра исходника отменены"
    );
    Ok(())
}

pub(crate) fn verify_video_header(video: &Value) -> Result<()> {
    ensure!(
        video["codec_name"].as_str() == Some("h264"),
        "Проверенный просмотр 144/240 требует исходник H.264"
    );
    ensure!(
        known_tag(&video["field_order"], &["progressive"]),
        "Чересстрочное видео не подходит для просмотра 144/240"
    );
    let depth = &video["bits_per_raw_sample"];
    ensure!(
        known_tag(depth, &["8", "0"]) || matches!(depth.as_u64(), Some(8 | 0)),
        "Проверенный просмотр 144/240 требует 8-битный источник"
    );
    let rotation = &video["tags"]["rotate"];
    ensure!(
        rotation.is_null() || matches!(rotation.as_str(), Some("0" | "0.000000")),
        "Поворот или матрица отображения исходника не поддерживаются"
    );
    verify_video_signal(video)
}

/// Declared and per-frame signal restriction separate from the CFR clock.
/// Standard 8-bit SDR only; no HDR or authored display transforms.
pub(crate) fn verify_video_signal(video: &Value) -> Result<()> {
    ensure!(
        matches!(video["pix_fmt"].as_str(), Some("yuv420p" | "yuvj420p")),
        "Проверенный просмотр 144/240 поддерживает 8-битный H.264 YUV420"
    );
    ensure!(
        known_tag(&video["color_range"], &["tv", "pc"])
            && known_tag(
                &video["color_space"],
                &["bt709", "smpte170m", "bt470bg", "smpte240m"],
            )
            && known_tag(
                &video["color_primaries"],
                &["bt709", "smpte170m", "bt470bg", "smpte240m"],
            )
            && known_tag(
                &video["color_transfer"],
                &[
                    "bt709",
                    "smpte170m",
                    "smpte240m",
                    "gamma22",
                    "gamma28",
                    "iec61966-2-1"
                ],
            ),
        "HDR, широкий цветовой охват или неизвестный профиль исходника не поддерживаются"
    );
    let sar = &video["sample_aspect_ratio"];
    ensure!(
        known_tag(sar, &["0:1"])
            || sar
                .as_str()
                .and_then(|s| s.split_once(':'))
                .is_some_and(|(a, b)| {
                    let valid = |x: &str| x.parse::<u16>().is_ok_and(|n| n != 0);
                    valid(a) && valid(b)
                }),
        "Растр исходника имеет неподдерживаемое соотношение сторон"
    );
    if let Some(side) = video["side_data_list"].as_array() {
        for data in side {
            ensure!(
                data["rotation"].is_null()
                    && matches!(
                        data["side_data_type"].as_str(),
                        Some(
                            "H.26[45] User Data Unregistered SEI message"
                                | "GOP timecode"
                                | "S12M timecode"
                                | "A53 Closed Captions"
                        )
                    ),
                "Не поддерживаются матрица отображения, HDR или дополнительные данные исходника"
            );
        }
    }
    Ok(())
}

fn known_tag(value: &Value, extra: &[&str]) -> bool {
    value.is_null()
        || value
            .as_str()
            .is_some_and(|s| matches!(s, "unknown" | "unspecified" | "N/A") || extra.contains(&s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn actual_bframes_and_exact_pts_on_both_sides_of_whole_seconds() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        for fps in [144_u32, 240] {
            let count = u64::from(fps) * 2 + 37;
            let timescale = fps * 1_000;
            let asset = temp.path().join(format!("known-B-frames-{fps}.mov"));
            let encoded = command(tools.ffmpeg())
                .args([
                    "-hide_banner",
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=s=96x54:r={fps}"),
                    "-frames:v",
                    &count.to_string(),
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-crf",
                    "18",
                    "-x264-params",
                    "keyint=1000:min-keyint=1000:scenecut=0:bframes=3",
                    "-video_track_timescale",
                    &timescale.to_string(),
                ])
                .arg(&asset)
                .output()?;
            ensure!(
                encoded.status.success(),
                "Cannot create local B-frames fixture: {}",
                String::from_utf8_lossy(&encoded.stderr)
            );
            let media = tools.probe(&asset)?;
            assert_eq!(high_rate_hint(&tools, &media, &cancel)?, Some(fps));
            let source = verify_high_rate_source(&tools, &media, &cancel)?;
            assert_eq!(source.fps(), fps);
            assert_eq!(source.frames(), count);
            assert_eq!(source.video_stream(), 0);
            assert_eq!(source.audio_stream(), None);
            assert_eq!(source.frame_pts(count), None);
            source.revalidate_media(&media)?;
            let again = verify_high_rate_source(&tools, &media, &cancel)?;
            assert_eq!(again.frame_pts(1), Some((1000, 1, timescale)));

            // Decode once in ordinary full sequential order, outside the
            // source selector's filter and whole-second seeking path.
            let expected = command(tools.ffmpeg())
                .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
                .arg(&asset)
                .args([
                    "-map",
                    "0:v:0",
                    "-pix_fmt",
                    "rgba",
                    "-c:v",
                    "rawvideo",
                    "-threads",
                    "1",
                    "-fps_mode",
                    "passthrough",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()?;
            assert!(expected.status.success());
            let bytes = 96 * 54 * 4;
            assert_eq!(expected.stdout.len(), count as usize * bytes);
            for frame in [
                0,
                u64::from(fps) - 1,
                u64::from(fps),
                2 * u64::from(fps) + 1,
                count - 1,
            ] {
                assert_eq!(source.frame_pts(frame), Some((frame * 1000, 1, timescale)));
                assert_eq!(
                    preview_high_rate_frame(&tools, &source, frame, 96, 54, &cancel)?,
                    expected.stdout[frame as usize * bytes..(frame as usize + 1) * bytes],
                    "{fps} fps, frame {frame}"
                );
            }
            let fitted = preview_high_rate_frame(&tools, &source, 0, 96, 96, &cancel)?;
            assert_eq!(fitted.len(), 96 * 96 * 4);
            assert!(fitted[..96 * 21 * 4]
                .chunks_exact(4)
                .all(|p| p == [0, 0, 0, 255]));
            assert_eq!(
                fitted[96 * 21 * 4..96 * (21 + 54) * 4],
                expected.stdout[..bytes]
            );
            assert!(preview_high_rate_frame(&tools, &source, count, 96, 54, &cancel).is_err());
            assert!(preview_high_rate_frame(&tools, &source, 0, 961, 54, &cancel).is_err());
            let mut unrelated = media.clone();
            unrelated.duration_ms += 1;
            assert!(source.revalidate_media(&unrelated).is_err());
            assert!(
                preview_high_rate_frame(&tools, &source, 0, 96, 54, &AtomicBool::new(true))
                    .is_err()
            );

            fs::write(&asset, b"not the verified MOV")?;
            assert!(source.revalidate().is_err());
            assert!(preview_high_rate_frame(&tools, &source, 0, 96, 54, &cancel).is_err());
            assert!(verify_high_rate_source(&tools, &media, &cancel).is_err());
        }
        Ok(())
    }

    #[test]
    fn strict_high_profile_declines_rotation_hdr_and_changed_decoded_formats() {
        let source = serde_json::json!({
            "codec_name": "h264", "pix_fmt": "yuv420p", "field_order": "progressive",
            "sample_aspect_ratio": "4:3", "color_space": "bt709",
            "color_primaries": "bt709", "color_transfer": "bt709", "color_range": "tv"
        });
        verify_video_header(&source).unwrap();
        for (field, value) in [
            ("codec_name", serde_json::json!("hevc")),
            ("field_order", serde_json::json!("tt")),
            ("pix_fmt", serde_json::json!("yuv420p10le")),
            ("bits_per_raw_sample", serde_json::json!(10)),
            ("sample_aspect_ratio", serde_json::json!("1:0")),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_primaries", serde_json::json!("bt2020")),
            ("color_space", serde_json::json!("bt2020nc")),
            ("tags", serde_json::json!({"rotate": "90"})),
        ] {
            let mut bad = source.clone();
            bad[field] = value;
            assert!(verify_video_header(&bad).is_err(), "{field}");
        }
        for kind in [
            "Display Matrix",
            "Mastering display metadata",
            "Content light level metadata",
        ] {
            let mut bad = source.clone();
            bad["side_data_list"] = serde_json::json!([{"side_data_type": kind}]);
            assert!(verify_video_signal(&bad).is_err(), "{kind}");
        }
        let mut allowed = source;
        allowed["side_data_list"] =
            serde_json::json!([{"side_data_type": "H.26[45] User Data Unregistered SEI message"}]);
        verify_video_signal(&allowed).unwrap();
    }
}
