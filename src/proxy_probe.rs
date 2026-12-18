//! Conservative admission for editor preview proxies. Only local progressive
//! MP4/MOV pictures with an exact decoded integer-CFR clock are eligible.
//! Unsupported originals continue through the ordinary source preview path.

use crate::media::{checked_output_with_cancel, command, local_file, MediaTools};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::fmt;
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const MAX_PROXY_SOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_INTERNAL_PROXY_BYTES: u64 = 96 * 1024 * 1024;
const MAX_SOURCE_FPS: u32 = 120;
const MAX_SOURCE_SECONDS: u64 = 120;
const MAX_SOURCE_FRAMES: u64 = MAX_SOURCE_FPS as u64 * MAX_SOURCE_SECONDS;
const MAX_SOURCE_PIXELS: u64 = 3_840 * 2_160;
const MAX_DIMENSION: u32 = 8_192;
const MAX_STREAMS: usize = 32;
const MAX_HEADER_BYTES: usize = 512 * 1024;
const MAX_FRAME_REPORT_BYTES: usize = 8 * 1024 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(8);
const FRAME_TIMEOUT: Duration = Duration::from_secs(35);

const HEADER_FIELDS: &str = concat!(
    "stream=index,codec_type,codec_name,width,height,pix_fmt,bits_per_raw_sample,",
    "sample_aspect_ratio,display_aspect_ratio,field_order,color_range,color_space,",
    "color_transfer,color_primaries,r_frame_rate,avg_frame_rate,time_base,start_pts,",
    "duration_ts,nb_frames,crop_top,crop_bottom,crop_left,crop_right:",
    "stream_disposition=attached_pic,still_image,timed_thumbnails:stream_tags:",
    "stream_side_data=side_data_type,rotation:format=format_name,start_time:format_tags=major_brand",
);
const FRAME_FIELDS: &str = concat!(
    "frame=stream_index,pts,best_effort_timestamp,width,height,pix_fmt,duration,pkt_duration,",
    "sample_aspect_ratio,interlaced_frame,repeat_pict,color_range,color_space,color_transfer,",
    "color_primaries,crop_top,crop_bottom,crop_left,crop_right:",
    "frame_side_data=side_data_type,rotation",
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxySource {
    /// Absolute container stream index, shared with the source preview.
    pub video_stream: usize,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames: u64,
    /// The original time base is exactly 1/timescale. The proxy uses that
    /// same scale, so demuxer seek rounding does not change with substitution.
    pub timescale: u32,
}

/// A well-formed admission can still be outside this version's supported
/// slice. The UI can keep the original and distinguish this from cancellation
/// and ordinary file/process errors.
#[derive(Debug)]
pub struct ProxyUnsupported(String);

impl fmt::Display for ProxyUnsupported {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "Proxy not supported: {}", self.0)
    }
}
impl std::error::Error for ProxyUnsupported {}

fn unsupported(error: anyhow::Error) -> anyhow::Error {
    ProxyUnsupported(format!("{error:#}")).into()
}

impl ProxySource {
    /// Choose the largest even integer pair with exactly the original aspect
    /// ratio, no upscale and short edge no higher than the requested one.
    /// No approximate aspect, crop, letterbox or odd coded size is introduced.
    pub fn proxy_dimensions(&self, shorter_edge: u32) -> Result<(u32, u32)> {
        proportional(self.width, self.height, shorter_edge).map_err(unsupported)
    }
}

fn proportional(width: u32, height: u32, short: u32) -> Result<(u32, u32)> {
    check_geometry(width, height)?;
    let mut a = width;
    let mut b = height;
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let unit_w = width / a;
    let unit_h = height / a;
    // At least one of the coprime unit dimensions is odd. The multiplier
    // must therefore be even for either chroma-subsampled output axis.
    let factor = a.min(short / unit_w.min(unit_h)) & !1;
    ensure!(
        factor >= 2,
        "no even proxy dimensions preserve the exact {width}×{height} aspect ratio at a {short}-pixel short edge"
    );
    Ok((unit_w * factor, unit_h * factor))
}

/// Canonicalize through the application's local-file policy and verify every
/// presentation frame of the sole genuine MP4/MOV video stream. Unsupported
/// media are deliberately not coerced into CFR, rotated or stretched.
pub fn inspect_original(
    tools: &MediaTools,
    path: &Path,
    cancel: &AtomicBool,
) -> Result<ProxySource> {
    check_cancel(cancel)?;
    let (path, metadata) = local_file(path)?;
    if metadata.len() > MAX_PROXY_SOURCE_BYTES {
        return Err(ProxyUnsupported("source is larger than 2 GiB".to_owned()).into());
    }
    if !has_iso_file_type(&path)? {
        return Err(ProxyUnsupported(
            "only local MP4/MOV with an ISO file-type header is supported".to_owned(),
        )
        .into());
    }
    // A strict container allowlist precludes playlists and unexpected local
    // demuxers. Inspect the header before starting any full picture decode.
    let header = header_report(tools, &path, cancel)?;
    let video = parse_header(&header, false).map_err(unsupported)?;
    let report = frame_report(tools, &path, video.stream, cancel)?;
    let frames = verify_frames(&report, &video).map_err(unsupported)?;
    unchanged(&path, &metadata)?;
    check_cancel(cancel)?;
    Ok(ProxySource {
        video_stream: video.stream,
        width: video.width,
        height: video.height,
        fps: video.fps,
        frames,
        timescale: video.timescale,
    })
}

/// Verify only internal video-only H.264 MP4, with the original's exact
/// presentation frame count/rational clock and the requested proxy geometry.
/// Candidate paths may have a staging suffix: trust format, never extension.
pub fn inspect_proxy(
    tools: &MediaTools,
    path: &Path,
    source: &ProxySource,
    dimensions: (u32, u32),
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(
        proportional(source.width, source.height, dimensions.0.min(dimensions.1))? == dimensions,
        "Proxy dimensions do not preserve the exact original aspect ratio"
    );
    ensure!(
        (1..=MAX_SOURCE_FPS).contains(&source.fps)
            && source.timescale > 0
            && source.timescale <= i32::MAX as u32
            && source.timescale % source.fps == 0
            && (1..=u64::from(source.fps) * MAX_SOURCE_SECONDS).contains(&source.frames),
        "Invalid original proxy clock or frame count"
    );
    let (path, metadata) = local_file(path)?;
    ensure!(
        metadata.len() <= MAX_INTERNAL_PROXY_BYTES,
        "Internal proxy exceeds the 96 MiB file limit"
    );
    ensure!(
        has_iso_file_type(&path)?,
        "internal proxy is not a local MP4"
    );
    let header = header_report(tools, &path, cancel)?;
    let video = parse_header(&header, true)?;
    ensure!(
        (video.width, video.height) == dimensions
            && video.fps == source.fps
            && video.timescale == source.timescale
            && video.frames == source.frames,
        "Proxy dimensions, frame count, fps or track time base differ from its verified original"
    );
    let report = frame_report(tools, &path, video.stream, cancel)?;
    ensure!(
        verify_frames(&report, &video)? == source.frames,
        "Proxy decoded frame count changed"
    );
    unchanged(&path, &metadata)?;
    check_cancel(cancel)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Proxy probe canceled");
    Ok(())
}

fn has_iso_file_type(path: &Path) -> Result<bool> {
    let mut tag = [0; 8];
    match fs::File::open(path)?.read_exact(&mut tag) {
        Ok(()) => Ok(&tag[4..] == b"ftyp"),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error).context("Could not read the proxy media header"),
    }
}

fn unchanged(path: &Path, earlier: &Metadata) -> Result<()> {
    let now = fs::metadata(path).context("Proxy media changed during inspection")?;
    ensure!(
        now.is_file() && earlier.len() == now.len() && earlier.modified()? == now.modified()?,
        "Proxy media changed during inspection"
    );
    Ok(())
}

fn header_report(tools: &MediaTools, path: &Path, cancel: &AtomicBool) -> Result<Value> {
    probe(
        tools,
        path,
        &[
            "-show_streams",
            "-show_format",
            "-show_entries",
            HEADER_FIELDS,
        ],
        MAX_HEADER_BYTES,
        HEADER_TIMEOUT,
        cancel,
    )
}

fn frame_report(
    tools: &MediaTools,
    path: &Path,
    stream: usize,
    cancel: &AtomicBool,
) -> Result<Value> {
    // Decode the entire selected stream. Do not stop at an advertised frame
    // count or interval: that would silently admit a valid-looking prefix.
    // The verified media helper bounds both collected bytes and wall time and
    // kills/reaps on cancellation while independently draining each pipe.
    probe(
        tools,
        path,
        &[
            "-select_streams",
            &stream.to_string(),
            "-show_frames",
            "-show_entries",
            FRAME_FIELDS,
        ],
        MAX_FRAME_REPORT_BYTES,
        FRAME_TIMEOUT,
        cancel,
    )
}

fn probe(
    tools: &MediaTools,
    path: &Path,
    args: &[&str],
    limit: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Value> {
    check_cancel(cancel)?;
    let mut process = command(tools.ffprobe());
    process.args([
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
        "-threads",
        "1",
        "-probesize",
        "8388608",
        "-analyzeduration",
        "5000000",
        "-err_detect",
        "explode",
    ]);
    process.args(args).args(["-of", "json", "-i"]).arg(path);
    let bytes = checked_output_with_cancel(process, "Proxy FFprobe", limit, timeout, Some(cancel))?;
    check_cancel(cancel)?;
    serde_json::from_slice(&bytes).context("Invalid FFprobe proxy report")
}

#[derive(Clone, Copy)]
struct Video<'a> {
    stream: usize,
    width: u32,
    height: u32,
    fps: u32,
    timescale: u32,
    step_ticks: u64,
    frames: u64,
    pix_fmt: &'a str,
    color: ColorTags<'a>,
}

fn parse_header(report: &Value, proxy: bool) -> Result<Video<'_>> {
    let format = &report["format"];
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|names| names.split(',').any(|name| name == "mov")),
        "only MP4/MOV is supported"
    );
    ensure!(
        format["start_time"]
            .as_str()
            .and_then(|time| time.parse::<f64>().ok())
            == Some(0.0),
        "MP4/MOV container must have a known zero presentation origin"
    );
    let brand = format["tags"]["major_brand"]
        .as_str()
        .context("missing MP4/MOV major brand")?;
    ensure!(
        mp4_brand(brand) || (!proxy && brand == "qt  "),
        "container is not a supported MP4/MOV brand"
    );
    let streams = report["streams"]
        .as_array()
        .context("no container streams")?;
    ensure!(
        (1..=MAX_STREAMS).contains(&streams.len()),
        "unsupported container stream count"
    );
    let mut genuine = streams.iter().filter(|s| is_genuine_video(s));
    let stream = genuine.next().context("no genuine video stream")?;
    // A single genuine selected stream is unambiguous. Audio or cover art
    // may exist in an original; a proxy itself has exactly one stream total.
    ensure!(
        genuine.next().is_none(),
        "multiple genuine video streams are not supported"
    );
    let index = usize::try_from(number(&stream["index"]).context("missing video stream index")?)?;
    ensure!(index < MAX_STREAMS, "unsupported video stream index");
    let pix_fmt = stream["pix_fmt"]
        .as_str()
        .context("missing source pixel format")?;
    if proxy {
        ensure!(
            streams.len() == 1
                && index == 0
                && stream["codec_name"] == "h264"
                && pix_fmt == "yuv420p",
            "internal proxy must be a video-only H.264 MP4 (yuv420p)"
        );
    }
    ensure!(
        matches!(pix_fmt, "yuv420p" | "yuv422p" | "yuv444p")
            && number(&stream["bits_per_raw_sample"]).is_none_or(|bits| bits == 0 || bits == 8),
        "only 8-bit SDR planar YUV without alpha is supported"
    );
    ensure!(
        stream["field_order"]
            .as_str()
            .is_none_or(|field| matches!(field, "progressive" | "unknown" | "N/A")),
        "interlaced video is not supported"
    );
    let width = unsigned_u32(&stream["width"]).context("missing video width")?;
    let height = unsigned_u32(&stream["height"]).context("missing video height")?;
    check_geometry(width, height)?;
    ensure!(
        aspect(&stream["sample_aspect_ratio"]) == Some((1, 1)),
        "only explicit square pixels (SAR 1:1) are supported"
    );
    if let Some((num, den)) = aspect(&stream["display_aspect_ratio"]) {
        ensure!(
            u64::from(width) * u64::from(den) == u64::from(height) * u64::from(num),
            "display aspect ratio differs from square-pixel geometry"
        );
    }
    if let Some(tags) = stream["tags"].as_object() {
        ensure!(
            !tags
                .keys()
                .any(|key| key.eq_ignore_ascii_case("rotate")
                    || key.eq_ignore_ascii_case("stereo_mode")),
            "display transform or stereo orientation metadata is not supported"
        );
    }
    check_geometry_metadata(stream, false)?;
    let color = ColorTags::read(stream)?;
    let fps = integer_rate(&stream["avg_frame_rate"])
        .context("average rate is not a positive integer CFR")?;
    ensure!(
        fps <= MAX_SOURCE_FPS && integer_rate(&stream["r_frame_rate"]) == Some(fps),
        "nominal and average video rates must agree at an integer rate up to {MAX_SOURCE_FPS} fps"
    );
    let (num, timescale) =
        rational(&stream["time_base"]).context("missing or invalid video time base")?;
    ensure!(
        num == 1 && timescale <= i32::MAX as u32 && timescale % fps == 0,
        "video packet clock cannot represent an exact {fps} fps MP4 track"
    );
    ensure!(
        number(&stream["start_pts"]) == Some(0),
        "video must have a known zero presentation origin"
    );
    let step_ticks = u64::from(timescale / fps);
    let duration = number(&stream["duration_ts"]).context("missing exact video track duration")?;
    ensure!(
        duration > 0 && duration % step_ticks == 0,
        "video duration is not on its integer CFR clock"
    );
    let frames = duration / step_ticks;
    ensure!(
        frames <= u64::from(fps) * MAX_SOURCE_SECONDS && frames <= MAX_SOURCE_FRAMES,
        "source exceeds {MAX_SOURCE_SECONDS} seconds or {MAX_SOURCE_FRAMES} frames"
    );
    if let Some(reported) = number(&stream["nb_frames"]) {
        ensure!(
            reported == frames,
            "reported video frame count does not match the track duration and integer CFR"
        );
    }
    Ok(Video {
        stream: index,
        width,
        height,
        fps,
        timescale,
        step_ticks,
        frames,
        pix_fmt,
        color,
    })
}

fn verify_frames(report: &Value, header: &Video<'_>) -> Result<u64> {
    let frames = report["frames"]
        .as_array()
        .context("no decoded video frames")?;
    ensure!(
        frames.len() as u64 == header.frames,
        "decoded video frame count does not match the exact CFR track duration"
    );
    let mut first_color = None;
    for (i, frame) in frames.iter().enumerate() {
        let expected = i as u64 * header.step_ticks;
        ensure!(
            number(&frame["stream_index"]) == Some(header.stream as u64),
            "FFprobe returned an unexpected video stream"
        );
        ensure!(
            number(&frame["pts"]) == Some(expected),
            "missing or irregular presentation timestamp on decoded frame {i}; expected {expected} ticks"
        );
        if let Some(effort) = number(&frame["best_effort_timestamp"]) {
            ensure!(
                effort == expected,
                "best-effort timestamp disagrees with exact PTS on frame {i}"
            );
        }
        let duration = number(&frame["duration"]).or_else(|| number(&frame["pkt_duration"]));
        if let Some(duration) = duration {
            ensure!(
                duration == header.step_ticks,
                "variable or missing-duration timing on decoded frame {i}"
            );
        }
        ensure!(
            unsigned_u32(&frame["width"]) == Some(header.width)
                && unsigned_u32(&frame["height"]) == Some(header.height)
                && frame["pix_fmt"] == header.pix_fmt,
            "decoded geometry or pixel format changes at frame {i}"
        );
        if let Some(sar) = frame["sample_aspect_ratio"]
            .as_str()
            .filter(|value| *value != "N/A")
        {
            ensure!(
                split_ratio(sar, ':') == Some((1, 1)),
                "sample aspect ratio changes at frame {i}"
            );
        }
        ensure!(
            number(&frame["interlaced_frame"]) == Some(0)
                && number(&frame["repeat_pict"]).unwrap_or(0) == 0,
            "interlaced or repeated-field video at frame {i}"
        );
        check_geometry_metadata(frame, true)
            .with_context(|| format!("Unsupported metadata on frame {i}"))?;
        let color = ColorTags::read(frame)?;
        ensure!(
            color.compatible(header.color) && first_color.is_none_or(|first| first == color),
            "decoded SDR color interpretation changes at frame {i}"
        );
        first_color = Some(color);
    }
    Ok(frames.len() as u64)
}

fn check_geometry(width: u32, height: u32) -> Result<()> {
    ensure!(
        (2..=MAX_DIMENSION).contains(&width) && width % 2 == 0
            && (2..=MAX_DIMENSION).contains(&height) && height % 2 == 0
            && u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS,
        "unsupported video geometry; even dimensions and at most {MAX_SOURCE_PIXELS} pixels are required"
    );
    Ok(())
}

fn check_geometry_metadata(value: &Value, decoded: bool) -> Result<()> {
    for crop in ["crop_top", "crop_bottom", "crop_left", "crop_right"] {
        ensure!(
            number(&value[crop]).unwrap_or(0) == 0,
            "cropped display geometry is not supported"
        );
    }
    if let Some(items) = value["side_data_list"].as_array() {
        for side in items {
            let kind = side["side_data_type"].as_str().unwrap_or("");
            // Standard AVC/HEVC encoder-identification SEI is not a display
            // transform. Unknown side data is intentionally outside V1.
            ensure!(
                decoded
                    && matches!(
                        kind,
                        "H.26[45] User Data Unregistered SEI message"
                            | "H.264 User Data Unregistered SEI message"
                            | "H.265 User Data Unregistered SEI message"
                    ),
                "display transform, HDR or unsupported side metadata ({kind})"
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ColorTags<'a>([Option<&'a str>; 4]);

impl<'a> ColorTags<'a> {
    fn read(value: &'a Value) -> Result<Self> {
        let fields = [
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ];
        let tags = fields.map(|key| {
            value[key]
                .as_str()
                .filter(|s| !matches!(*s, "unknown" | "unspecified" | "N/A"))
        });
        let allowed: [&[&str]; 4] = [
            &["tv"],
            &["bt709", "fcc", "bt470bg", "smpte170m", "smpte240m"],
            &[
                "bt709",
                "gamma22",
                "gamma28",
                "smpte170m",
                "smpte240m",
                "iec61966-2-1",
            ],
            &[
                "bt709",
                "bt470m",
                "bt470bg",
                "smpte170m",
                "smpte240m",
                "film",
            ],
        ];
        for i in 0..fields.len() {
            ensure!(
                tags[i].is_none_or(|tag| allowed[i].contains(&tag)),
                "unsupported SDR color interpretation in {}",
                fields[i]
            );
        }
        Ok(Self(tags))
    }

    fn compatible(self, other: Self) -> bool {
        self.0
            .into_iter()
            .zip(other.0)
            .all(|(a, b)| a.is_none() || b.is_none() || a == b)
    }
}

fn mp4_brand(brand: &str) -> bool {
    matches!(
        brand,
        "isom"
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

fn is_genuine_video(stream: &Value) -> bool {
    stream["codec_type"] == "video"
        && ["attached_pic", "still_image", "timed_thumbnails"]
            .into_iter()
            .all(|flag| number(&stream["disposition"][flag]).unwrap_or(0) == 0)
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn unsigned_u32(value: &Value) -> Option<u32> {
    u32::try_from(number(value)?).ok()
}

fn split_ratio(text: &str, delimiter: char) -> Option<(u32, u32)> {
    let (a, b) = text.split_once(delimiter)?;
    let (a, b) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
    (a > 0 && b > 0).then_some((a, b))
}

fn rational(value: &Value) -> Option<(u32, u32)> {
    split_ratio(value.as_str()?, '/')
}

fn aspect(value: &Value) -> Option<(u32, u32)> {
    split_ratio(value.as_str()?, ':')
}

fn integer_rate(value: &Value) -> Option<u32> {
    let (num, den) = rational(value)?;
    if num % den != 0 {
        return None;
    }
    Some(num / den)
}
