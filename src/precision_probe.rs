//! Conservative source admission for exact-frame edits. This does not transcode
//! VFR, fix timestamps, or infer a clock from nominal / average FPS. It proves
//! the decoded presentation clock of the video stream used by this editor.
//! For embedded audio only the declared selected stream origin is checked, not
//! the sample contents or every audio timestamp.

use crate::{
    foundation::clock::{FrameRate, TimeBase},
    media::{
        checked_output_with_cancel, command, local_file, selected_streams_from_probe, MediaTools,
    },
    model::Media,
};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use serde_json::Value;
use std::{
    fs::{self, File, Metadata},
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SOURCE_SECONDS: u64 = 120;
const MAX_SOURCE_FRAMES: u64 = 14_400;
pub(crate) const MAX_SOURCE_PIXELS: u64 = 3_840 * 2_160;
const MAX_SOURCE_FPS: u32 = 240;
const MAX_STREAMS: usize = 32;
const MAX_HEADER_BYTES: usize = 512 * 1024;
const MAX_FRAME_REPORT_BYTES: usize = 6 * 1024 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(8);
const FRAME_TIMEOUT: Duration = Duration::from_secs(35);

const HEADER_FIELDS: &str = concat!(
    "stream=index,codec_type,codec_name,width,height,channels,start_time,start_pts,",
    "duration,duration_ts,time_base,nb_frames:",
    "stream_disposition=default,attached_pic,timed_thumbnails,still_image:",
    "stream_tags=DURATION:format=format_name,start_time,duration:format_tags=major_brand",
);
const FRAME_FIELDS: &str =
    "frame=stream_index,pts,best_effort_timestamp,duration,pkt_duration,interlaced_frame,repeat_pict";
const HIGH_RATE_HEADER_FIELDS: &str = concat!(
    "stream=index,codec_type,codec_name,width,height,channels,start_time,start_pts,",
    "duration,duration_ts,time_base,nb_frames,avg_frame_rate,r_frame_rate,",
    "field_order,pix_fmt,bits_per_raw_sample,sample_aspect_ratio,",
    "color_space,color_range,color_transfer,color_primaries:",
    "stream_disposition=default,attached_pic,timed_thumbnails,still_image:",
    "stream_tags=DURATION,rotate:stream_side_data=side_data_type,rotation:",
    "format=format_name,start_time,duration:format_tags=major_brand",
);
const HIGH_RATE_FRAME_FIELDS: &str = concat!(
    "frame=stream_index,pts,best_effort_timestamp,duration,pkt_duration,interlaced_frame,repeat_pict,",
    "width,height,pix_fmt,sample_aspect_ratio,color_space,color_range,color_transfer,color_primaries:",
    "frame_side_data=side_data_type,rotation",
);
// The high-rate report has additional signal and frame geometry fields.
const HIGH_RATE_REPORT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CfrProfile {
    Precision,
    HighRate,
    SdrLut,
    Stabilize,
}
impl CfrProfile {
    fn verifies_signal(self) -> bool {
        matches!(self, Self::HighRate | Self::SdrLut | Self::Stabilize)
    }
}

/// Verify a real, local MP4/MOV original at the requested rate. Admission
/// requires zero format/video origin and, if selected, zero embedded-audio
/// presentation origin, representable per-frame ticks and exact match of
/// every decoded PTS, decoded duration and the declared video end.
/// B-frames are checked in decoded presentation order. The entire supported
/// source is verified; a valid-looking prefix is never sufficient. This slice
/// is bounded to 120 seconds, 14,400 frames, 2 GiB and 8,294,400 pixels.
pub fn verify_media(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    cancel: &AtomicBool,
) -> Result<()> {
    verify_media_streams(tools, media, fps, CfrProfile::Precision, cancel).map(|_| ())
}

fn verify_media_streams(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    profile: CfrProfile,
    cancel: &AtomicBool,
) -> Result<((u32, Option<u32>), Proof)> {
    check_cancel(cancel)?;
    ensure!(
        u64::from(fps.numerator()) <= u64::from(fps.denominator()) * u64::from(MAX_SOURCE_FPS),
        "Precision source proof supports rates up to {MAX_SOURCE_FPS} fps"
    );
    let (path, meta) = local_file(&media.path)?;
    ensure!(
        meta.len() <= MAX_SOURCE_BYTES,
        "Precision source exceeds the 2 GiB proof limit"
    );
    if profile == CfrProfile::Stabilize {
        ensure!(
            meta.len() <= crate::motion_stabilize::MAX_STABILIZE_SOURCE_BYTES,
            "Стабилизация требует оригинал не более 64 МиБ"
        );
    }
    let identity = Handle::from_path(&path).context("Could not identify precision source file")?;
    let mut tag = [0; 8];
    File::open(&path)?
        .read_exact(&mut tag)
        .context("Precision source has no MP4/MOV file-type header")?;
    ensure!(
        &tag[4..] == b"ftyp",
        "Precision source must be a local MP4/MOV with a file-type header"
    );

    let header = probe(
        tools,
        &path,
        &[
            "-show_streams",
            "-show_format",
            "-show_entries",
            if profile.verifies_signal() {
                HIGH_RATE_HEADER_FIELDS
            } else {
                HEADER_FIELDS
            },
        ],
        MAX_HEADER_BYTES,
        HEADER_TIMEOUT,
        cancel,
    )?;
    let (selected_video, selected_audio) =
        selected_streams_from_probe(&header).context("No usable precision source video stream")?;
    // Do not prove a different stream if editing is already using a cached
    // stream selection for this path.
    let (_, cached_video) = tools.cached_video_input(&path)?;
    ensure!(
        cached_video.is_none_or(|index| index == selected_video),
        "Current editor and precision source video stream selections disagree"
    );
    let header = serde_json::from_slice(&header).context("Invalid precision source header")?;
    let proof = validate_header(&header, media, fps, selected_video, selected_audio, profile)?;
    unchanged(&media.path, &path, &identity, &meta)?;

    let frames = probe(
        tools,
        &path,
        &[
            "-select_streams",
            &selected_video.to_string(),
            "-show_frames",
            "-show_entries",
            if profile.verifies_signal() {
                HIGH_RATE_FRAME_FIELDS
            } else {
                FRAME_FIELDS
            },
        ],
        if profile.verifies_signal() {
            HIGH_RATE_REPORT_BYTES
        } else {
            MAX_FRAME_REPORT_BYTES
        },
        FRAME_TIMEOUT,
        cancel,
    )?;
    let frames =
        serde_json::from_slice(&frames).context("Invalid precision source frame report")?;
    verify_frames(&frames, selected_video, proof, profile, cancel)?;
    unchanged(&media.path, &path, &identity, &meta)?;
    check_cancel(cancel)?;
    Ok(((selected_video, selected_audio), proof))
}

#[derive(Clone, Copy, Debug)]
struct Proof {
    step_ticks: u64,
    count: u64,
    time_base: TimeBase,
    width: u64,
    height: u64,
}

fn validate_header(
    header: &Value,
    media: &Media,
    fps: FrameRate,
    video_index: u32,
    audio_index: Option<u32>,
    profile: CfrProfile,
) -> Result<Proof> {
    let format = &header["format"];
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|s| s.split(',').any(|name| name == "mov"))
            && format["tags"]["major_brand"]
                .as_str()
                .is_some_and(mp4_mov_brand),
        "Precision source container is not a supported MP4/MOV brand"
    );
    ensure!(
        zero_origin(&format["start_time"]),
        "Precision source container must have a known zero presentation origin"
    );
    let streams = header["streams"]
        .as_array()
        .context("Missing precision source streams")?;
    ensure!(
        (1..=MAX_STREAMS).contains(&streams.len()),
        "Too many precision source streams"
    );
    let stream = |index: u32| -> Result<&Value> {
        let mut matches = streams
            .iter()
            .filter(|s| unsigned(&s["index"]) == Some(index.into()));
        let selected = matches
            .next()
            .context("Missing selected precision source stream")?;
        ensure!(
            matches.next().is_none(),
            "Ambiguous precision source stream index"
        );
        Ok(selected)
    };
    let video = stream(video_index)?;
    match profile {
        CfrProfile::Precision => {}
        CfrProfile::HighRate => crate::high_rate_source::verify_video_header(video)?,
        CfrProfile::SdrLut | CfrProfile::Stabilize => {
            crate::media::verify_sdr_lut_signal(video, true)?;
        }
    }
    let width = unsigned(&video["width"]).context("Missing precision source width")?;
    let height = unsigned(&video["height"]).context("Missing precision source height")?;
    ensure!(
        width > 0
            && height > 0
            && width
                .checked_mul(height)
                .is_some_and(|p| p <= MAX_SOURCE_PIXELS),
        "Precision source exceeds the {MAX_SOURCE_PIXELS}-pixel proof limit"
    );
    if profile == CfrProfile::SdrLut {
        ensure!(
            (2..=1920).contains(&width)
                && (2..=1080).contains(&height)
                && width % 2 == 0
                && height % 2 == 0,
            "SDR LUT требует чётный исходный растр не более 1920×1080"
        );
    } else if profile == CfrProfile::Stabilize {
        ensure!(
            (80..=1280).contains(&width)
                && (80..=1280).contains(&height)
                && width % 2 == 0
                && height % 2 == 0
                && width * height <= 921_600,
            "Стабилизация требует чётный исходный растр 80–1280 px по каждой оси, до 921600 пикселей"
        );
    }
    ensure!(
        unsigned(&video["start_pts"]) == Some(0) && zero_origin(&video["start_time"]),
        "Selected precision video must have a known zero presentation origin"
    );
    ensure!(
        media.has_audio == audio_index.is_some(),
        "Selected embedded audio changed; reimport the precision source"
    );
    if let Some(index) = audio_index {
        let audio = stream(index)?;
        ensure!(
            unsigned(&audio["start_pts"]) == Some(0) && zero_origin(&audio["start_time"])
                && time_base(&audio["time_base"]).is_some(),
            "Selected embedded audio must have a known zero presentation origin for precision edits"
        );
    }

    let tb =
        time_base(&video["time_base"]).context("Missing exact precision source video time base")?;
    let ticks_num = u128::from(fps.denominator()) * u128::from(tb.denominator());
    let ticks_den = u128::from(fps.numerator()) * u128::from(tb.numerator());
    ensure!(
        ticks_num >= ticks_den && ticks_num % ticks_den == 0,
        "Precision video track time base cannot represent every boundary of the requested frame rate"
    );
    let step_ticks =
        u64::try_from(ticks_num / ticks_den).context("Precision source tick step overflow")?;
    let total_ticks =
        unsigned(&video["duration_ts"]).context("Missing exact precision source video duration")?;
    ensure!(
        total_ticks > 0 && total_ticks % step_ticks == 0,
        "Precision source duration is not on the requested exact frame clock"
    );
    let count = total_ticks / step_ticks;
    // Use the time-base fraction, not the lossy decimal duration from FFprobe.
    let duration_num = u128::from(total_ticks) * u128::from(tb.numerator());
    let duration_den = u128::from(tb.denominator());
    ensure!(
        count <= MAX_SOURCE_FRAMES
            && duration_num <= u128::from(MAX_SOURCE_SECONDS) * duration_den,
        "Precision source exceeds the {MAX_SOURCE_SECONDS}-second or {MAX_SOURCE_FRAMES}-frame proof limit"
    );
    if profile == CfrProfile::Stabilize {
        ensure!(
            duration_num * 2 >= duration_den
                && duration_num <= 3 * duration_den
                && count <= crate::motion_stabilize::MAX_STABILIZE_FRAMES as u64,
            "Стабилизация требует 0,5–3 секунды и до 360 физических кадров до декодирования"
        );
    }
    if let Some(declared) = unsigned(&video["nb_frames"]) {
        ensure!(
            declared == count,
            "Declared video frame count does not match the requested exact frame rate"
        );
    }
    ensure!(
        (duration_num * 1_000).div_ceil(duration_den) == u128::from(media.duration_ms),
        "Precision source duration changed; reimport the original video"
    );
    Ok(Proof {
        step_ticks,
        count,
        time_base: tb,
        width,
        height,
    })
}

fn verify_frames(
    report: &Value,
    stream: u32,
    proof: Proof,
    profile: CfrProfile,
    cancel: &AtomicBool,
) -> Result<()> {
    let frames = report["frames"]
        .as_array()
        .context("No decoded precision source frames")?;
    ensure!(
        frames.len() as u64 == proof.count,
        "Decoded frame count does not match the requested exact frame rate and source duration"
    );
    for (i, frame) in frames.iter().enumerate() {
        check_cancel(cancel)?;
        let at = (i as u64)
            .checked_mul(proof.step_ticks)
            .context("Precision source PTS overflow")?;
        ensure!(
            unsigned(&frame["stream_index"]) == Some(stream.into()),
            "Unexpected decoded precision video stream at frame {i}"
        );
        ensure!(
            unsigned(&frame["pts"]) == Some(at)
                && unsigned(&frame["best_effort_timestamp"]) == Some(at),
            "Missing or irregular presentation PTS at decoded frame {i}; expected {at} ticks"
        );
        let duration = unsigned(&frame["duration"]);
        let packet_duration = unsigned(&frame["pkt_duration"]);
        ensure!(
            duration.or(packet_duration) == Some(proof.step_ticks)
                && packet_duration.is_none_or(|d| d == proof.step_ticks),
            "Missing or irregular decoded duration at frame {i}; expected {} ticks",
            proof.step_ticks
        );
        ensure!(
            unsigned(&frame["interlaced_frame"]) == Some(0)
                && unsigned(&frame["repeat_pict"]) == Some(0),
            "Interlaced or repeated-field video at frame {i} is not supported by precision edits"
        );
        if profile.verifies_signal() {
            ensure!(
                unsigned(&frame["width"]) == Some(proof.width)
                    && unsigned(&frame["height"]) == Some(proof.height),
                "Геометрия видео изменилась в исходном кадре {i}"
            );
            let signal = match profile {
                CfrProfile::HighRate => crate::high_rate_source::verify_video_signal(frame),
                CfrProfile::SdrLut | CfrProfile::Stabilize => {
                    crate::media::verify_sdr_lut_signal(frame, false)
                }
                CfrProfile::Precision => unreachable!("no per-frame signal check"),
            };
            signal.with_context(|| format!("Неподдерживаемый сигнал в исходном кадре {i}"))?;
        }
    }
    Ok(())
}

/// Metadata only; a candidate rate is explicitly NOT a CFR proof.
pub(crate) fn high_rate_header_hint(
    tools: &MediaTools,
    media: &Media,
    cancel: &AtomicBool,
) -> Result<Option<u32>> {
    check_cancel(cancel)?;
    let (path, meta) = local_file(&media.path)?;
    if meta.len() < 8 || meta.len() > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    let mut tag = [0; 8];
    File::open(&path)?.read_exact(&mut tag)?;
    if &tag[4..] != b"ftyp" {
        return Ok(None);
    }
    let identity = Handle::from_path(&path).context("Не удалось опознать файл исходника")?;
    let header = probe(
        tools,
        &path,
        &[
            "-show_streams",
            "-show_format",
            "-show_entries",
            HIGH_RATE_HEADER_FIELDS,
        ],
        MAX_HEADER_BYTES,
        HEADER_TIMEOUT,
        cancel,
    )?;
    let (index, _) = selected_streams_from_probe(&header)?;
    let header: Value = serde_json::from_slice(&header)?;
    let Some(video) = header["streams"].as_array().and_then(|streams| {
        streams
            .iter()
            .find(|stream| unsigned(&stream["index"]) == Some(u64::from(index)))
    }) else {
        return Ok(None);
    };
    unchanged(&media.path, &path, &identity, &meta)?;
    check_cancel(cancel)?;
    let rate = |value: &Value| -> Option<u32> {
        let (num, den) = value.as_str()?.split_once('/')?;
        let fps = FrameRate::new(num.parse().ok()?, den.parse().ok()?).ok()?;
        (fps.denominator() == 1 && matches!(fps.numerator(), 144 | 240)).then_some(fps.numerator())
    };
    Ok(rate(&video["avg_frame_rate"]).or_else(|| rate(&video["r_frame_rate"])))
}

fn probe(
    tools: &MediaTools,
    path: &Path,
    args: &[&str],
    cap: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    check_cancel(cancel)?;
    let mut process = command(tools.ffprobe());
    process
        .args([
            "-hide_banner",
            "-v",
            "error",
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
            &MAX_STREAMS.to_string(),
            "-threads",
            "1",
            "-probesize",
            "8388608",
            "-analyzeduration",
            "5000000",
            "-err_detect",
            "explode",
        ])
        .args(args)
        .args(["-of", "json", "-i"])
        .arg(path);
    let output =
        checked_output_with_cancel(process, "Precision FFprobe", cap, timeout, Some(cancel))?;
    check_cancel(cancel)?;
    Ok(output)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Precision source proof canceled"
    );
    Ok(())
}

fn unchanged(requested: &Path, path: &Path, identity: &Handle, before: &Metadata) -> Result<()> {
    // Check snapshots across the two reads. This is not a permanent file
    // lease: the caller still owns checking unchanged originals before Apply.
    let now = fs::symlink_metadata(path).context("Precision original changed during proof")?;
    ensure!(
        requested.canonicalize().ok().as_deref() == Some(path)
            && now.is_file()
            && &Handle::from_path(path)? == identity
            && before.len() == now.len()
            && before.modified()? == now.modified()?,
        "Precision original changed during proof"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (before.ctime(), before.ctime_nsec()) == (now.ctime(), now.ctime_nsec()),
            "Precision original changed during proof"
        );
    }
    Ok(())
}

fn time_base(value: &Value) -> Option<TimeBase> {
    let (num, den) = value.as_str()?.split_once('/')?;
    TimeBase::new(num.parse().ok()?, den.parse().ok()?).ok()
}

fn unsigned(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn zero_origin(value: &Value) -> bool {
    // FFprobe emits time strings here, so no floating-point comparison or
    // accepting a nonzero exponent that underflows in a float parser.
    let Some(value) = value.as_str() else {
        return false;
    };
    let value = value.strip_prefix('-').unwrap_or(value);
    let zero = |text: &str| !text.is_empty() && text.bytes().all(|b| b == b'0');
    if let Some((whole, fraction)) = value.split_once('.') {
        zero(whole) && zero(fraction)
    } else {
        zero(value)
    }
}

fn mp4_mov_brand(brand: &str) -> bool {
    matches!(
        brand,
        "qt  "
            | "isom"
            | "iso2"
            | "iso3"
            | "iso4"
            | "iso5"
            | "iso6"
            | "iso7"
            | "iso8"
            | "iso9"
            | "mp41"
            | "mp42"
            | "avc1"
            | "av01"
            | "hvc1"
            | "hev1"
            | "M4V "
            | "MSNV"
            | "dash"
    )
}

/// A positive local certification, not a durable identity token or content
/// hash. It avoids spending another full-source proof on each preview after a
/// user has edited the same original; a reopened/changed source is proved again.
#[derive(Clone, Debug)]
pub(crate) struct VerifiedCfrSource {
    requested: std::path::PathBuf,
    path: std::path::PathBuf,
    handle: std::sync::Arc<Handle>,
    metadata: Metadata,
    fps: FrameRate,
    duration_ms: u64,
    has_audio: bool,
    streams: (u32, Option<u32>),
    profile: CfrProfile,
    timing: Option<Proof>,
}

impl VerifiedCfrSource {
    pub(crate) fn revalidate(&self) -> Result<()> {
        unchanged(&self.requested, &self.path, &self.handle, &self.metadata)
    }

    pub(crate) fn streams(&self) -> (u32, Option<u32>) {
        self.streams
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn integer_fps(&self) -> u32 {
        debug_assert_eq!(self.fps.denominator(), 1);
        self.fps.numerator()
    }

    /// The decoded first frame and presentation origin were both zero;
    /// each observed frame exactly matched this checked integer tick step.
    pub(crate) fn decoded_timing(&self) -> Option<(u64, u64, TimeBase)> {
        self.timing.map(|p| (p.count, p.step_ticks, p.time_base))
    }

    pub(crate) fn decoded_raster(&self) -> Option<(u32, u32)> {
        self.timing.map(|p| (p.width as u32, p.height as u32))
    }

    pub(crate) fn revalidate_media(&self, media: &Media) -> Result<()> {
        ensure!(
            media.path == self.requested
                && media.duration_ms == self.duration_ms
                && media.has_audio == self.has_audio,
            "Исходник не совпадает с проверенным путём и границами"
        );
        self.revalidate()
    }

    /// Reuse strictly stronger evidence for the Native-RGB job on this
    /// same local original, without a second full decode or a dual race.
    pub(crate) fn revalidate_native_lut(&self, media: &Media, fps: FrameRate) -> Result<()> {
        ensure!(
            self.profile == CfrProfile::SdrLut && self.fps == fps && self.timing.is_some(),
            "SDR LUT: доказательство не совпадает с тактом Native V1"
        );
        self.revalidate_media(media)
    }

    fn same_source(&self, other: &Self) -> bool {
        self.path == other.path
            && self.handle == other.handle
            && self.fps == other.fps
            && self.profile == other.profile
            && self.duration_ms == other.duration_ms
            && self.has_audio == other.has_audio
            && self.metadata.len() == other.metadata.len()
            && self.metadata.modified().ok() == other.metadata.modified().ok()
    }
}

const MAX_CACHED_CFR_SOURCES: usize = 16;

/// Return a completed, currently valid proof for a local original; a render
/// may hold its witness and check it again on both sides of decoding.
pub(crate) fn authenticate_cached(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    cancel: &AtomicBool,
) -> Result<VerifiedCfrSource> {
    authenticate_profile(tools, media, fps, CfrProfile::Precision, cancel)
}

/// Use the same exact selected-source CFR, cache and witness as SourceProof,
/// but never reuse a geometry-only proof to admit a declared SDR signal.
pub(crate) fn authenticate_sdr_lut(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    cancel: &AtomicBool,
) -> Result<VerifiedCfrSource> {
    ensure!(
        media
            .path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("mp4") || s.eq_ignore_ascii_case("mov")),
        "SDR LUT требует локальный MP4 или MOV"
    );
    authenticate_profile(tools, media, fps, CfrProfile::SdrLut, cancel)
}

/// The same SDR signal and every-frame clock proof, with a separate
/// portrait-safe cache key and bounds specific to Stabilize V1.
pub(crate) fn authenticate_stabilize(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    cancel: &AtomicBool,
) -> Result<VerifiedCfrSource> {
    ensure!(
        fps.denominator() == 1
            && matches!(fps.numerator(), 24 | 60 | 120)
            && media.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mov") || ext.eq_ignore_ascii_case("mp4")
            }),
        "Стабилизация требует исходный MP4/MOV с частотой 24, 60 или 120 кадров/с"
    );
    authenticate_profile(tools, media, fps, CfrProfile::Stabilize, cancel)
}

pub(crate) fn authenticate_high_rate(
    tools: &MediaTools,
    media: &Media,
    fps: u32,
    cancel: &AtomicBool,
) -> Result<VerifiedCfrSource> {
    ensure!(
        matches!(fps, 144 | 240),
        "Поддерживаются только 144 и 240 кадр/с"
    );
    authenticate_profile(
        tools,
        media,
        FrameRate::new(fps, 1)?,
        CfrProfile::HighRate,
        cancel,
    )
}

/// A still-current *positive* high-rate proof avoids a repeated metadata
/// probe on each view or render. Untested hints are not cached as proofs.
pub(crate) fn cached_high_rate(
    tools: &MediaTools,
    media: &Media,
    cancel: &AtomicBool,
) -> Result<Option<VerifiedCfrSource>> {
    check_cancel(cancel)?;
    let cached = tools
        .exact_cfr_cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .rev()
        .find(|entry| {
            entry.profile == CfrProfile::HighRate
                && entry.requested == media.path
                && entry.duration_ms == media.duration_ms
                && entry.has_audio == media.has_audio
        })
        .cloned();
    let known = cached.filter(|entry| entry.revalidate().is_ok());
    check_cancel(cancel)?;
    Ok(known)
}

fn authenticate_profile(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    profile: CfrProfile,
    cancel: &AtomicBool,
) -> Result<VerifiedCfrSource> {
    check_cancel(cancel)?;
    let (path, metadata) = local_file(&media.path)?;
    let mut source = VerifiedCfrSource {
        requested: media.path.clone(),
        handle: std::sync::Arc::new(
            Handle::from_path(&path).context("Could not identify precision source file")?,
        ),
        path,
        metadata,
        fps,
        duration_ms: media.duration_ms,
        has_audio: media.has_audio,
        streams: (0, None),
        profile,
        timing: None,
    };
    let slot = &tools.exact_cfr_cache;
    let known = {
        let entries = slot.lock().unwrap_or_else(|error| error.into_inner());
        entries
            .iter()
            .find(|entry| entry.same_source(&source))
            .cloned()
    };
    if let Some(certified) = known {
        // Only the canonical file key is reused across aliases; the current alias
        // path and both metadata snapshots must still identify this source.
        let mut observed = certified.clone();
        observed.requested = source.requested.clone();
        if observed.revalidate().is_ok() && source.revalidate().is_ok() {
            check_cancel(cancel)?;
            return Ok(observed);
        }
    }

    let (streams, timing) = verify_media_streams(tools, media, fps, profile, cancel)?;
    source.streams = streams;
    source.timing = Some(timing);
    source.revalidate()?;
    check_cancel(cancel)?;
    let mut entries = slot.lock().unwrap_or_else(|error| error.into_inner());
    entries.retain(|entry| {
        entry.path != source.path || entry.fps != source.fps || entry.profile != source.profile
    });
    if entries.len() >= MAX_CACHED_CFR_SOURCES {
        entries.pop_front();
    }
    entries.push_back(source.clone());
    Ok(source)
}

/// Bounded, cancellable certification shared by the precise-edit dialog
/// and exact renderer. Failed or cancelled checks do not enter the cache.
pub fn verify_media_cached(
    tools: &MediaTools,
    media: &Media,
    fps: FrameRate,
    cancel: &AtomicBool,
) -> Result<()> {
    authenticate_cached(tools, media, fps, cancel).map(|_| ())
}

#[cfg(test)]
mod native_source_cache_tests {
    use super::*;

    #[test]
    fn actual_certification_is_bounded_cancellable_and_rejects_replaced_original() -> Result<()> {
        let tools = MediaTools::discover()?;
        let dir = tempfile::tempdir()?;
        let asset = dir.path().join("certified.mp4");
        let encode = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=96x64:r=120:d=0.25",
                "-threads",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-video_track_timescale",
                "12000",
            ])
            .arg(&asset)
            .status()?;
        ensure!(
            encode.success(),
            "Cannot generate exact-source test footage"
        );
        let media = tools.probe(&asset)?;
        let fps = FrameRate::new(120, 1)?;
        let cancel = AtomicBool::new(false);
        let proof = authenticate_cached(&tools, &media, fps, &cancel)?;
        assert_eq!(proof.streams(), (0, None));
        proof.revalidate()?;
        assert_eq!(tools.exact_cfr_cache.lock().unwrap().len(), 1);
        verify_media_cached(&tools, &media, fps, &cancel)?;
        assert_eq!(tools.exact_cfr_cache.lock().unwrap().len(), 1);
        cancel.store(true, Ordering::Release);
        assert!(verify_media_cached(&tools, &media, fps, &cancel).is_err());
        cancel.store(false, Ordering::Release);
        fs::write(&asset, b"not the certified MP4")?;
        assert!(proof.revalidate().is_err());
        assert!(verify_media_cached(&tools, &media, fps, &cancel).is_err());
        Ok(())
    }
}
