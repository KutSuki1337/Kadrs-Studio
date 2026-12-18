//! Bounded, local-only grayscale input for Motion DNA analysis. The frames
//! in the legacy decoders are resampled to a synthetic grid. The observed
//! decoder instead selects real pictures and retains their integer source PTS.

use crate::media::{command, MediaTools, INPUT_FORMATS};
use crate::model::Media;
use anyhow::{bail, ensure, Context, Result};
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const MOTION_WIDTH: u32 = 320;
pub const MOTION_HEIGHT: u32 = 180;
pub const MOTION_FPS: u32 = 12;
pub const MAX_MOTION_MS: u64 = 8_000;
pub const MAX_MOTION_FRAMES: usize = (MAX_MOTION_MS * MOTION_FPS as u64 / 1000) as usize;

const FRAME_BYTES: usize = (MOTION_WIDTH * MOTION_HEIGHT) as usize;
const MIN_SIMILARITY_SIDE: u32 = 64;
const MAX_INPUT_PIXELS: &str = "67108864"; // 8192², independent of analysis extent
const MAX_SOURCE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const MAX_DIAGNOSTIC_BYTES: usize = 8 * 1024;
const MAX_PTS_LINE_BYTES: usize = 4096;
const MAX_PTS_FRAMES: usize = MAX_MOTION_FRAMES + 1;
const PTS_LOG_PREFIX: &[u8] = b"[showinfo@kadrs_pts @ ";
const DECODE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct DecodedMotion {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Tight grayscale rows, one frame per element. The legacy decoders
    /// return a constant-rate grid. In DecodedMotionPts, fps is the nominal
    /// selection frequency; individual timestamps are authoritative.
    pub frames: Vec<Vec<u8>>,
}

/// Real selected pictures and their exact FFmpeg filter-native time base.
/// PTS are nonnegative after accurate seek to the requested window. The
/// first can be positive if no picture starts at that window origin.
#[derive(Debug)]
pub struct DecodedMotionPts {
    pub decoded: DecodedMotion,
    pub time_base_num: u32,
    pub time_base_den: u32,
    pub pts: Vec<i64>,
}

#[derive(Clone, Copy)]
enum FrameWire {
    LegacyRaw,
    SimilarityPgm,
}

/// Decode at most 8 seconds of a selected source video, never audio or cover
/// art. FFmpeg's normal display-matrix autorotation is applied first. Then
/// both visual axes are independently normalized to 320x180 (a deliberate
/// stretch for analysis, not a letterboxed preview). VFR may drop/repeat
/// frames. Grid index n means start_ms + 1000*n/12, not an original PTS.
///
/// Start is an accurate seek on the video's media clock. Only decoded frames
/// in [start, end) can contribute. A valid final source frame can be held for
/// the last grid sample; a selection with no real source frame fails. A tiny
/// selection that contains one may decode one frame, which by itself cannot
/// measure motion.
pub fn decode_motion(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<DecodedMotion> {
    decode(
        tools,
        media,
        start_ms,
        duration_ms,
        cancel,
        FrameWire::LegacyRaw,
    )
}

/// Analyze the true display aspect after normal autorotation. An 8-bit
/// grayscale rectangle is fitted to 320×180, rounded to nearest whole pixel
/// per axis, with square pixels and no bars. X/Y reference the actual w×h,
/// not the maximum box. Unknown SAR uses 1; explicit SAR outside 1/8..=8,
/// a visible short side below 64 pixels after fit, or a changing fitted
/// extent is refused rather than relabeled as square/stretch motion.
pub fn decode_motion_similarity(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<DecodedMotion> {
    decode(
        tools,
        media,
        start_ms,
        duration_ms,
        cancel,
        FrameWire::SimilarityPgm,
    )
}

/// Select at most the first genuine video picture in each half-open 12-Hz
/// bucket of the accurate-seek window. Omit the bucket if that picture is
/// closer than 1/24 s to the previous accepted picture. No synthetic tail,
/// duplicated frame, or constant-rate timestamp is emitted. Same-process
/// showinfo ordinals and pixel checksums must match the grayscale frames.
pub fn decode_motion_similarity_pts(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<DecodedMotionPts> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MAX_MOTION_MS).contains(&duration_ms),
        "Choose a Motion DNA source range from 1 to {MAX_MOTION_MS} ms"
    );
    let end = start_ms
        .checked_add(duration_ms)
        .context("Motion DNA source range overflows")?;
    ensure!(
        end <= media.duration_ms && end <= MAX_SOURCE_MS,
        "Motion DNA source range must lie inside the selected local video"
    );
    let (path, video_index) = tools.cached_video_input(&media.path)?;
    check_cancel(cancel)?;
    let map = video_index.map_or_else(|| "0:V:0".to_owned(), |index| format!("0:{index}"));
    let seek = seconds(start_ms);
    let elapsed = seconds(duration_ms);
    // Input packet bound: allow one second for normal decoder reordering and
    // coarse demuxer ticks. The downstream select still uses the exact
    // half-open range; this lookahead may not add any selected picture.
    let input_duration = seconds(duration_ms + 1000);
    // AVExpr uses f64. At <=8 seconds these epsilons cover roundoff at
    // equality, and are smaller than the closest distinct rational under
    // our i32::MAX time-base denominator: 1/(1000*den) at the trim, 1/den
    // at a bucket, and 1/(24*den) for spacing. The Rust reader independently
    // enforces the bounds from integer PTS; it never trusts pts_time.
    let graph = format!(
        "select='gte(t,0)*lt(t+1e-14,{elapsed})*\
         if(isnan(prev_pts),1,gt(floor(t*12+1e-11),floor(prev_pts*TB*12+1e-11)))*\
         if(isnan(prev_selected_pts),1,gte((pts-prev_selected_pts)*TB+1e-14,1/24))',\
         {},setsar=1,format=gray,showinfo@kadrs_pts=checksum=1",
        similarity_scale()
    );
    let frame_limit = (duration_ms * u64::from(MOTION_FPS)).div_ceil(1000) as usize;
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg
        .env_remove("AV_LOG_FORCE_COLOR")
        .env("AV_LOG_FORCE_NOCOLOR", "1")
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-v",
            "info",
            "-xerror",
            "-filter_threads",
            "1",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            INPUT_FORMATS,
            "-max_pixels",
            MAX_INPUT_PIXELS,
            "-accurate_seek",
            "-ss",
            &seek,
            "-t",
            &input_duration,
            "-i",
        ])
        .arg(&path)
        .args([
            "-map",
            &map,
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &graph,
            "-noautoscale",
            // Permit one extra picture on the wire only to detect and refuse
            // overrun rather than publish a deceptively complete prefix.
            "-frames:v",
            &(frame_limit + 1).to_string(),
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "filter",
            "-c:v",
            "pgm",
            "-threads:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
    decode_pts_child(ffmpeg, frame_limit, duration_ms, cancel, DECODE_TIMEOUT).with_context(|| {
        format!(
            "Could not decode observed Motion DNA source {}",
            path.display()
        )
    })
}

fn decode(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
    wire: FrameWire,
) -> Result<DecodedMotion> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MAX_MOTION_MS).contains(&duration_ms),
        "Choose a Motion DNA source range from 1 to {MAX_MOTION_MS} ms"
    );
    let end = start_ms
        .checked_add(duration_ms)
        .context("Motion DNA source range overflows")?;
    ensure!(
        end <= media.duration_ms && end <= MAX_SOURCE_MS,
        "Motion DNA source range must lie inside the selected local video"
    );
    let frame_count = (duration_ms * u64::from(MOTION_FPS)).div_ceil(1000) as usize;
    let (path, video_index) = tools.cached_video_input(&media.path)?;
    check_cancel(cancel)?;
    // Cached import uses the same primary video stream as other media tools.
    // After reopen/stale metadata, FFmpeg's uppercase V excludes cover art
    // and attached thumbnails; no blocking FFprobe is needed.
    let map = video_index.map_or_else(|| "0:V:0".to_owned(), |index| format!("0:{index}"));
    let seek = seconds(start_ms);
    let elapsed = seconds(duration_ms);
    let (scale, codec, muxer) = match wire {
        FrameWire::LegacyRaw => (
            format!("scale={MOTION_WIDTH}:{MOTION_HEIGHT}:flags=area"),
            "rawvideo",
            "rawvideo",
        ),
        FrameWire::SimilarityPgm => (similarity_scale(), "pgm", "image2pipe"),
    };
    let graph = format!(
        "settb=AVTB,trim=end={elapsed},tpad=stop_mode=clone:stop=-1,\
         fps=fps={MOTION_FPS}:start_time=0:round=near:eof_action=pass,\
         {scale},setsar=1,format=gray"
    );
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-xerror",
            "-filter_threads",
            "1",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            INPUT_FORMATS,
            "-max_pixels",
            MAX_INPUT_PIXELS,
            "-ss",
            &seek,
            "-i",
        ])
        .arg(&path)
        .args(["-map", &map, "-an", "-sn", "-dn", "-vf", &graph]);
    if matches!(wire, FrameWire::SimilarityPgm) {
        // Do not insert an implicit output resize on top of our display fit.
        ffmpeg.arg("-noautoscale");
    }
    ffmpeg.args([
        "-frames:v",
        &frame_count.to_string(),
        "-fps_mode",
        "passthrough",
        "-c:v",
        codec,
        "-threads:v",
        "1",
        "-pix_fmt",
        "gray",
        "-f",
        muxer,
        "pipe:1",
    ]);
    let decoded = decode_child(ffmpeg, frame_count, cancel, DECODE_TIMEOUT, wire)
        .with_context(|| format!("Could not decode Motion DNA source {}", path.display()))?;
    ensure!(
        decoded.frames.len() == frame_count,
        "The selected source range yielded {} of {frame_count} analysis frames. Select a range containing a decodable video frame.",
        decoded.frames.len()
    );
    check_cancel(cancel)?;
    Ok(decoded)
}

fn similarity_scale() -> String {
    // Input frames already include the decoder's display-matrix autorotation.
    // The scale filter's SAR may be unknown (zero); that means square here.
    // A 1x1 frame is an explicit rejection tag checked before allocation.
    const SAR: &str = "if(gt(sar,0),sar,1)";
    let dar = format!("(a*{SAR})");
    let supported = format!(
        "between({SAR},1/8,8)*between({dar},{MIN_SIMILARITY_SIDE}/{MOTION_HEIGHT},{MOTION_WIDTH}/{MIN_SIMILARITY_SIDE})"
    );
    format!(
        "scale=w='if({supported},round(min({MOTION_WIDTH},{MOTION_HEIGHT}*{dar})),1)':\
         h='if({supported},round(min({MOTION_HEIGHT},{MOTION_WIDTH}/{dar})),1)':flags=area:eval=frame"
    )
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Motion DNA analysis canceled"
    );
    Ok(())
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

fn decode_child(
    mut command: Command,
    frame_limit: usize,
    cancel: &AtomicBool,
    timeout: Duration,
    wire: FrameWire,
) -> Result<DecodedMotion> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MAX_MOTION_FRAMES).contains(&frame_limit),
        "Invalid Motion DNA frame budget"
    );
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start FFmpeg for Motion DNA")?;
    let Some(stdout) = child.stdout.take() else {
        kill_wait(&mut child);
        bail!("Missing Motion DNA video pipe");
    };
    let Some(stderr) = child.stderr.take() else {
        kill_wait(&mut child);
        bail!("Missing Motion DNA diagnostic pipe");
    };

    let (status, frames, stderr) = thread::scope(|scope| {
        let video = thread::Builder::new()
            .name("kadrs-motion-dna-video".into())
            .spawn_scoped(scope, move || match wire {
                FrameWire::LegacyRaw => Ok(DecodedMotion {
                    width: MOTION_WIDTH,
                    height: MOTION_HEIGHT,
                    fps: MOTION_FPS,
                    frames: read_frames(stdout, frame_limit)?,
                }),
                FrameWire::SimilarityPgm => read_pgm_frames(stdout, frame_limit),
            });
        let diagnostics = thread::Builder::new()
            .name("kadrs-motion-dna-log".into())
            .spawn_scoped(scope, move || read_diagnostic(stderr));
        let (video, diagnostics) = match (video, diagnostics) {
            (Ok(video), Ok(diagnostics)) => (video, diagnostics),
            (Err(error), _) | (_, Err(error)) => {
                kill_wait(&mut child);
                return Err(error).context("Could not start Motion DNA pipe readers");
            }
        };
        let status = wait_child(&mut child, cancel, timeout);
        let frames = video.join();
        let stderr = diagnostics.join();
        Ok((status, frames, stderr))
    })?;
    let status = status?;
    let stderr = stderr.map_err(|_| anyhow::anyhow!("Motion DNA diagnostic reader stopped"))??;
    let frames = frames.map_err(|_| anyhow::anyhow!("Motion DNA video reader stopped"))?;
    // A deliberate reader refusal may have closed FFmpeg's video pipe.
    // Keep that actual V2 geometry/stream error, not the resulting EPIPE.
    if matches!(wire, FrameWire::SimilarityPgm) && frames.is_err() {
        return frames;
    }
    if !status.success() {
        let diagnostic = String::from_utf8_lossy(&stderr);
        if diagnostic.trim().is_empty() {
            bail!("FFmpeg Motion DNA decode exited unsuccessfully ({status})");
        }
        bail!(
            "FFmpeg Motion DNA decode failed ({status}): {}",
            diagnostic.trim()
        );
    }
    frames
}

fn decode_pts_child(
    mut command: Command,
    frame_limit: usize,
    duration_ms: u64,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<DecodedMotionPts> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MAX_PTS_FRAMES).contains(&frame_limit),
        "Invalid observed Motion DNA frame budget"
    );
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start FFmpeg for observed Motion DNA")?;
    let Some(stdout) = child.stdout.take() else {
        kill_wait(&mut child);
        bail!("Missing observed Motion DNA video pipe");
    };
    let Some(stderr) = child.stderr.take() else {
        kill_wait(&mut child);
        bail!("Missing observed Motion DNA timestamp pipe");
    };
    let (status, frames, ledger) = thread::scope(|scope| {
        let pictures = thread::Builder::new()
            .name("kadrs-motion-pts-video".into())
            .spawn_scoped(scope, move || read_pgm_frames(stdout, frame_limit));
        let observed = thread::Builder::new()
            .name("kadrs-motion-pts-log".into())
            .spawn_scoped(scope, move || {
                read_pts_log(stderr, frame_limit, duration_ms)
            });
        let (pictures, observed) = match (pictures, observed) {
            (Ok(pictures), Ok(observed)) => (pictures, observed),
            (Err(error), _) | (_, Err(error)) => {
                kill_wait(&mut child);
                return Err(error).context("Could not start observed Motion DNA pipe readers");
            }
        };
        let status = wait_child(&mut child, cancel, timeout);
        Ok((status, pictures.join(), observed.join()))
    })?;
    let status = status?;
    check_cancel(cancel)?;
    let frames =
        frames.map_err(|_| anyhow::anyhow!("Observed Motion DNA video reader stopped"))??;
    let (ledger, diagnostic) =
        ledger.map_err(|_| anyhow::anyhow!("Observed Motion DNA timestamp reader stopped"))??;
    if !status.success() {
        bail!(
            "FFmpeg observed Motion DNA decode failed ({status}): {}",
            String::from_utf8_lossy(&diagnostic).trim()
        );
    }
    let decoded = ledger?.match_pictures(frames)?;
    check_cancel(cancel)?;
    Ok(decoded)
}

struct ObservedLedger {
    time_base: Option<(u32, u32)>,
    points: Vec<(i64, u32)>,
    frame_limit: usize,
    duration_ms: u64,
}

impl ObservedLedger {
    fn new(frame_limit: usize, duration_ms: u64) -> Self {
        Self {
            time_base: None,
            points: Vec::with_capacity(frame_limit),
            frame_limit,
            duration_ms,
        }
    }

    fn receive_line(&mut self, line: &[u8], truncated: bool) -> Result<()> {
        let Some(tagged) = line.strip_prefix(PTS_LOG_PREFIX) else {
            return Ok(()); // Foreign FFmpeg diagnostics are never parsed as evidence.
        };
        let body = tagged
            .splitn(2, |&byte| byte == b']')
            .nth(1)
            .and_then(|rest| rest.strip_prefix(b" "))
            .context("Invalid observed Motion DNA timestamp log tag")?;
        if body.starts_with(b"config in") {
            ensure!(!truncated, "Oversized observed Motion DNA time-base row");
            let (ratio, _) = std::str::from_utf8(body)?
                .strip_prefix("config in time_base: ")
                .and_then(|rest| rest.split_once(','))
                .context("Invalid observed Motion DNA time-base row")?;
            let (num, den) = ratio
                .split_once('/')
                .context("Invalid observed Motion DNA time-base ratio")?;
            let component = |part: &str| -> Result<u32> {
                ensure!(
                    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()),
                    "Invalid observed Motion DNA time-base component"
                );
                let v: u32 = part
                    .parse()
                    .context("Invalid observed Motion DNA time-base component")?;
                ensure!(
                    (1..=i32::MAX as u32).contains(&v),
                    "Unsupported observed Motion DNA time-base component"
                );
                Ok(v)
            };
            ensure!(
                self.time_base.is_none() && self.points.is_empty(),
                "Observed Motion DNA filter time base was declared twice or changed"
            );
            self.time_base = Some((component(num)?, component(den)?));
        } else if body.starts_with(b"n:") {
            ensure!(!truncated, "Oversized observed Motion DNA timestamp row");
            let text = std::str::from_utf8(body)?;
            let mut fields = text.split_ascii_whitespace();
            ensure!(
                fields.next() == Some("n:"),
                "Invalid observed frame ordinal field"
            );
            let ordinal = fields
                .next()
                .context("Missing observed frame ordinal")?
                .parse::<usize>()
                .context("Invalid observed frame ordinal")?;
            ensure!(
                ordinal == self.points.len(),
                "Missing, repeated or out-of-order observed Motion DNA frame ordinal"
            );
            ensure!(
                self.points.len() < self.frame_limit,
                "FFmpeg exceeded the capped Motion DNA timestamp budget"
            );
            ensure!(
                fields.next() == Some("pts:"),
                "Invalid observed frame PTS field"
            );
            let pts = fields
                .next()
                .context("Missing observed Motion DNA frame PTS")?
                .parse::<i64>()
                .context("Invalid integer observed Motion DNA frame PTS")?;
            let (num, den) = self
                .time_base
                .context("Missing observed Motion DNA filter time base")?;
            let rational = i128::from(pts) * i128::from(num);
            let den = i128::from(den);
            ensure!(
                pts >= 0 && rational * 1000 < i128::from(self.duration_ms) * den,
                "Observed Motion DNA frame PTS lies outside the selected half-open interval"
            );
            if let Some(&(prior, _)) = self.points.last() {
                ensure!(pts > prior, "Non-increasing observed Motion DNA frame PTS");
                let previous = i128::from(prior) * i128::from(num);
                ensure!(
                    (rational * i128::from(MOTION_FPS)) / den
                        > (previous * i128::from(MOTION_FPS)) / den,
                    "Duplicate observed Motion DNA 12 Hz bucket"
                );
                ensure!(
                    (rational - previous) * 24 >= den,
                    "Observed Motion DNA frames are less than 1/24 second apart"
                );
            }
            let mut checksums = fields.filter_map(|field| field.strip_prefix("checksum:"));
            let checksum = checksums
                .next()
                .context("Missing observed Motion DNA frame checksum")?;
            ensure!(
                checksums.next().is_none(),
                "Duplicate observed Motion DNA frame checksum"
            );
            ensure!(
                checksum.len() == 8 && checksum.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid observed Motion DNA frame checksum"
            );
            self.points.push((pts, u32::from_str_radix(checksum, 16)?));
        }
        Ok(())
    }

    fn match_pictures(self, decoded: DecodedMotion) -> Result<DecodedMotionPts> {
        let (time_base_num, time_base_den) = self
            .time_base
            .context("Missing observed Motion DNA filter time base")?;
        ensure!(
            self.points.len() == decoded.frames.len(),
            "Observed Motion DNA timestamp count ({}) differs from real picture count ({})",
            self.points.len(),
            decoded.frames.len()
        );
        ensure!(
            self.points.len() >= 2,
            "Choose a window containing at least two distinct observable Motion DNA pictures"
        );
        let mut pts = Vec::with_capacity(self.points.len());
        for ((time, checksum), picture) in self.points.into_iter().zip(&decoded.frames) {
            ensure!(
                checksum == ffmpeg_gray_checksum(picture),
                "Observed Motion DNA frame pixels do not match timestamp ordinal {}",
                pts.len()
            );
            pts.push(time);
        }
        Ok(DecodedMotionPts {
            decoded,
            time_base_num,
            time_base_den,
            pts,
        })
    }
}

// AVAdler-32 starts from seed 0 (unlike the usual zlib seed 1).
// Work on tight PGM grayscale pixels; the small chunks keep both sums in u32.
fn ffmpeg_gray_checksum(pixels: &[u8]) -> u32 {
    let (mut a, mut b) = (0_u32, 0_u32);
    for chunk in pixels.chunks(4096) {
        for byte in chunk {
            a += u32::from(*byte);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

// Drain both child pipes concurrently. Capped line capture never grows even
// when a demuxer emits a huge unrelated diagnostic without a newline.
fn read_pts_log(
    mut pipe: impl Read,
    frame_limit: usize,
    duration_ms: u64,
) -> io::Result<(Result<ObservedLedger>, Vec<u8>)> {
    let mut observed = ObservedLedger::new(frame_limit, duration_ms);
    let mut bytes = Vec::with_capacity(MAX_DIAGNOSTIC_BYTES);
    let mut scratch = [0; 1024];
    let mut line = Vec::with_capacity(512);
    let mut truncated = false;
    let mut error = None;
    loop {
        let n = read_some(&mut pipe, &mut scratch)?;
        if n == 0 {
            if error.is_none() && line.starts_with(PTS_LOG_PREFIX) {
                error = Some(anyhow::anyhow!(
                    "Partial observed Motion DNA timestamp diagnostic"
                ));
            }
            return Ok((error.map_or(Ok(observed), Err), bytes));
        }
        let keep = n.min(MAX_DIAGNOSTIC_BYTES - bytes.len());
        bytes.extend_from_slice(&scratch[..keep]);
        if error.is_some() {
            continue; // Once rejected, continue draining until the child exits.
        }
        for part in scratch[..n].split_inclusive(|&byte| byte == b'\n') {
            let message = part.strip_suffix(b"\n").unwrap_or(part);
            let keep = message.len().min(MAX_PTS_LINE_BYTES - line.len());
            line.extend_from_slice(&message[..keep]);
            truncated |= keep != message.len();
            if message.len() != part.len() {
                if let Err(invalid) = observed.receive_line(&line, truncated) {
                    error = Some(invalid);
                    break;
                }
                line.clear();
                truncated = false;
            }
        }
    }
}

fn wait_child(child: &mut Child, cancel: &AtomicBool, timeout: Duration) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Err(error) = check_cancel(cancel) {
            kill_wait(child);
            return Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(8)),
            Ok(None) => {
                kill_wait(child);
                bail!(
                    "Motion DNA decode timed out after {} seconds",
                    timeout.as_secs()
                );
            }
            Err(error) => {
                kill_wait(child);
                return Err(error).context("Could not wait for Motion DNA decoder");
            }
        }
    }
}

fn kill_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn read_some(pipe: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match pipe.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn read_frames(mut pipe: impl Read, limit: usize) -> Result<Vec<Vec<u8>>> {
    let mut frames = Vec::with_capacity(limit);
    for _ in 0..limit {
        // Check one byte before allocating a frame: EOF on a complete frame
        // boundary and EOF in the middle of raw pixels have different errors.
        let mut first = [0];
        if read_some(&mut pipe, &mut first)? == 0 {
            return Ok(frames);
        }
        let mut frame = vec![0; FRAME_BYTES];
        frame[0] = first[0];
        pipe.read_exact(&mut frame[1..])
            .context("FFmpeg returned a partial Motion DNA grayscale frame")?;
        frames.push(frame);
    }
    let mut extra = [0];
    ensure!(
        read_some(&mut pipe, &mut extra)? == 0,
        "FFmpeg exceeded the capped Motion DNA frame budget"
    );
    Ok(frames)
}

// The child is asked for FFmpeg's minimal binary PGM stream:
// P5\nW H\n255\n and W*H exact bytes, repeated per frame.
// No comments, whitespace search, variable-depth precision or arbitrary
// filenames are accepted. Even a malformed extent cannot allocate a plane.
fn read_pgm_frames(mut pipe: impl Read, limit: usize) -> Result<DecodedMotion> {
    let mut dimensions = None;
    let mut frames = Vec::with_capacity(limit);
    for _ in 0..limit {
        let mut first = [0u8; 1];
        if read_some(&mut pipe, &mut first)? == 0 {
            break;
        }
        let mut magic = [0u8; 2];
        pipe.read_exact(&mut magic)
            .context("Partial Motion DNA PGM magic")?;
        ensure!(
            first[0] == b'P' && magic == *b"5\n",
            "Invalid Motion DNA PGM header"
        );
        let mut line = [0u8; 7]; // "320 180"
        let mut len = 0;
        loop {
            let mut byte = [0u8; 1];
            pipe.read_exact(&mut byte)
                .context("Partial Motion DNA PGM extent")?;
            if byte[0] == b'\n' {
                break;
            }
            ensure!(len < line.len(), "Invalid Motion DNA PGM extent");
            line[len] = byte[0];
            len += 1;
        }
        let dimension = |text: &str| -> Result<u32> {
            ensure!(
                !text.is_empty() && text.len() <= 3 && text.bytes().all(|c| c.is_ascii_digit()),
                "Invalid Motion DNA PGM extent"
            );
            Ok(text.parse()?)
        };
        let (w, h) = std::str::from_utf8(&line[..len])?
            .split_once(' ')
            .context("Invalid Motion DNA PGM extent")?;
        let (width, height) = (dimension(w)?, dimension(h)?);
        ensure!(
            (MIN_SIMILARITY_SIDE..=MOTION_WIDTH).contains(&width)
                && (MIN_SIMILARITY_SIDE..=MOTION_HEIGHT).contains(&height),
            "Unsupported Motion DNA display aspect or SAR; fit requires at least {MIN_SIMILARITY_SIDE} squared pixels on each axis and SAR within 1/8–8"
        );
        ensure!(
            dimensions.is_none_or(|previous| previous == (width, height)),
            "Motion DNA source changes its fitted extent inside the chosen range"
        );
        let mut levels = [0u8; 4];
        pipe.read_exact(&mut levels)
            .context("Partial Motion DNA PGM levels")?;
        ensure!(
            levels == *b"255\n",
            "Expected 8-bit Motion DNA grayscale data"
        );
        let mut frame = vec![0; width as usize * height as usize];
        pipe.read_exact(&mut frame)
            .context("FFmpeg returned a partial Motion DNA grayscale frame")?;
        frames.push(frame);
        dimensions = Some((width, height));
    }
    let mut extra = [0u8; 1];
    ensure!(
        read_some(&mut pipe, &mut extra)? == 0,
        "FFmpeg exceeded the capped Motion DNA frame budget"
    );
    let (width, height) = dimensions.unwrap_or((0, 0));
    Ok(DecodedMotion {
        width,
        height,
        fps: MOTION_FPS,
        frames,
    })
}

fn read_diagnostic(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(MAX_DIAGNOSTIC_BYTES);
    let mut scratch = [0; 1024];
    loop {
        let n = read_some(&mut pipe, &mut scratch)?;
        if n == 0 {
            return Ok(bytes);
        }
        let keep = n.min(MAX_DIAGNOSTIC_BYTES - bytes.len());
        bytes.extend_from_slice(&scratch[..keep]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_grayscale_frame_reader_does_not_accept_partial_or_excess_pixels() {
        assert!(read_frames(&[2][..], 1)
            .unwrap_err()
            .to_string()
            .contains("partial"));
        let one = vec![16; FRAME_BYTES];
        assert_eq!(read_frames(one.as_slice(), 1).unwrap(), [one.clone()]);
        let mut extra = one;
        extra.push(0);
        assert!(read_frames(extra.as_slice(), 1)
            .unwrap_err()
            .to_string()
            .contains("budget"));
    }

    #[test]
    fn similarity_wire_checks_dimensions_precision_and_stream_extent_before_allocating() {
        let frame = |width: usize, height: usize| {
            let mut out = format!("P5\n{width} {height}\n255\n").into_bytes();
            out.resize(out.len() + width * height, 13);
            out
        };
        let portrait = frame(101, 180);
        let decoded = read_pgm_frames(&portrait[..], 1).unwrap();
        assert_eq!((decoded.width, decoded.height, decoded.fps), (101, 180, 12));
        assert_eq!(decoded.frames, vec![vec![13; 101 * 180]]);
        for (invalid, diagnostic) in [
            (b"P5\n1 1\n255\n".as_slice(), "display aspect or SAR"),
            (b"P5\n99999999 64\n255\n", "Invalid Motion DNA PGM extent"),
            (
                b"P5\n101 180\n999\n",
                "Expected 8-bit Motion DNA grayscale data",
            ),
            (
                &portrait[..portrait.len() - 1],
                "partial Motion DNA grayscale frame",
            ),
        ] {
            let error = read_pgm_frames(invalid, 1).unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{error:#}");
        }
        let mut changed = portrait.clone();
        changed.extend(frame(320, 180));
        assert!(read_pgm_frames(&changed[..], 2)
            .unwrap_err()
            .to_string()
            .contains("changes its fitted extent"));
        assert!(read_pgm_frames(&changed[..], 1)
            .unwrap_err()
            .to_string()
            .contains("budget"));
    }

    fn pts_log_line(data: &str) -> String {
        format!("[showinfo@kadrs_pts @ 0x7fe1] {data}\n")
    }

    #[test]
    fn observed_timestamp_reader_requires_exact_integer_ordinals_rational_time_bounds_and_pixels() {
        let base = pts_log_line("config in time_base: 1/24000, frame_rate: 24/1");
        let first_pixels = vec![1; 64 * 64];
        let second_pixels = vec![2; 64 * 64];
        let tagged = |i, pts, plane: &[u8]| {
            // The deliberately bogus decimal field is never used as truth.
            pts_log_line(&format!(
                "n: {i} pts: {pts} pts_time:-123.0 fmt:gray checksum:{:08X}",
                ffmpeg_gray_checksum(plane)
            ))
        };
        let first = tagged(0, 0, &first_pixels);
        let second = tagged(1, 2000, &second_pixels);
        let read = |data: &str| read_pts_log(data.as_bytes(), 2, 200).unwrap().0;
        let pair = || DecodedMotion {
            width: 64,
            height: 64,
            fps: 12,
            frames: vec![first_pixels.clone(), second_pixels.clone()],
        };
        let verified = read(&format!("{base}{first}{second}"))
            .unwrap()
            .match_pictures(pair())
            .unwrap();
        assert_eq!(verified.pts, [0, 2000]);
        assert_eq!((verified.time_base_num, verified.time_base_den), (1, 24000));

        assert!(read(&format!("{base}{first}"))
            .unwrap()
            .match_pictures(pair())
            .unwrap_err()
            .to_string()
            .contains("timestamp count"));
        let mut swapped = pair();
        swapped.frames.swap(0, 1);
        assert!(read(&format!("{base}{first}{second}"))
            .unwrap()
            .match_pictures(swapped)
            .unwrap_err()
            .to_string()
            .contains("pixels do not match"));
        for (bad_log, expected) in [
            (format!("{first}{second}"), "Missing"),
            (format!("{base}{base}{first}{second}"), "twice or changed"),
            (
                format!(
                    "{}{first}{second}",
                    pts_log_line("config in time_base: 0/1, frame_rate: 24/1")
                ),
                "component",
            ),
            (
                format!(
                    "{}{first}{second}",
                    pts_log_line("config in time_base: 1/2147483648, frame_rate: 24/1")
                ),
                "component",
            ),
            (format!("{base}{first}{first}"), "ordinal"),
            (format!("{base}{second}"), "ordinal"),
            (
                format!("{base}{first}{}", tagged(1, 0, &second_pixels)),
                "Non-increasing",
            ),
            (
                format!("{base}{first}{}", tagged(1, 400, &second_pixels)),
                "Duplicate",
            ),
            (
                format!(
                    "{base}{}{}",
                    tagged(0, 1999, &first_pixels),
                    tagged(1, 2000, &second_pixels)
                ),
                "less than",
            ),
            (
                format!("{base}{}", tagged(0, -1, &first_pixels)),
                "half-open",
            ),
            (
                format!("{base}{first}{}", tagged(1, 4800, &second_pixels)),
                "half-open",
            ),
            (
                format!(
                    "{base}{}",
                    pts_log_line("n: 0 pts: NOPTS pts_time:0 checksum:12345678")
                ),
                "integer",
            ),
            (
                format!(
                    "{base}{}",
                    pts_log_line("n: 0 pts: 0 checksum:12345678 checksum:87654321")
                ),
                "Duplicate",
            ),
            (
                format!("{base}{first}{second}{}", tagged(2, 4000, &first_pixels)),
                "budget",
            ),
            (format!("{base}{first}{}", second.trim_end()), "Partial"),
            (
                format!(
                    "{base}{}",
                    pts_log_line(&format!(
                        "n: 0 pts: 0 {}checksum:12345678",
                        " ".repeat(4200)
                    ))
                ),
                "Oversized",
            ),
        ] {
            let error = read(&bad_log).err().expect("invalid log was accepted");
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        let garbage = "x".repeat(MAX_DIAGNOSTIC_BYTES * 3);
        let (valid, tail) = read_pts_log(
            format!("{garbage}\n{base}{first}{second}").as_bytes(),
            2,
            200,
        )
        .unwrap();
        assert_eq!(tail.len(), MAX_DIAGNOSTIC_BYTES);
        assert_eq!(
            valid.unwrap().match_pictures(pair()).unwrap().pts,
            [0, 2000]
        );
    }

    #[test]
    fn cancellation_kills_the_observed_ffmpeg_decoder_while_both_pipes_are_live() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required");
        let mut ffmpeg = command(tools.ffmpeg());
        ffmpeg.args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-v",
            "info",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=96x64:r=12:d=6,format=gray",
            "-vf",
            "showinfo@kadrs_pts=checksum=1",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "filter",
            "-c:v",
            "pgm",
            "-threads:v",
            "1",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let error = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(180));
                cancel.store(true, Ordering::Relaxed);
            });
            decode_pts_child(ffmpeg, 72, 6000, &cancel, Duration::from_secs(9))
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("canceled"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn cancel_kills_a_real_active_ffmpeg_child_without_waiting_for_its_timeout() {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for Motion DNA tests");
        let mut ffmpeg = command(tools.ffmpeg());
        ffmpeg.args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=320x180:r=12:d=6,format=gray",
            "-frames:v",
            "72",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let failure = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            decode_child(
                ffmpeg,
                72,
                &cancel,
                Duration::from_secs(9),
                FrameWire::LegacyRaw,
            )
        })
        .unwrap_err();
        assert!(failure.to_string().contains("canceled"), "{failure:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
