//! Cancellable local audio decode for Rhythm analysis (no playback, encode,
//! project mutation, or automatic gain). Output frames are source-trim
//! relative, with independent left/right 48 kHz samples.

use crate::{
    media::{command, wait_bounded_with_cancel, MediaTools, AUDIO_INPUT_FORMATS},
    media_source_witness::MediaSourceWitness,
};
use anyhow::{bail, ensure, Context, Result};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const RHYTHM_SAMPLE_RATE: u32 = 48_000;
pub const MAX_RHYTHM_MS: u64 = 120_000;
pub const MAX_RHYTHM_FRAMES: usize = (MAX_RHYTHM_MS * RHYTHM_SAMPLE_RATE as u64 / 1000) as usize;

const SAMPLES_PER_MS: u64 = RHYTHM_SAMPLE_RATE as u64 / 1000;
const FRAME_BYTES: usize = 2 * std::mem::size_of::<f32>();
const PREROLL_MS: u64 = 1_000;
const SEEK_GRID_MS: u64 = 200;
const MAX_INPUT_PIXELS: &str = "67108864";
const STDOUT_FRAME_BLOCK: usize = 4_096;
const DECODE_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_DIAGNOSTIC_BYTES: usize = 8 * 1024;

/// Decode the chosen audio stream of an absolute local path over [in_ms,
/// out_ms). Times are relative to the file's presentation origin (not to a
/// delayed audio track's first packet). The result carries exactly 48 stereo
/// frames per requested ms. Stereo inputs are not folded or gain-adjusted;
/// other input layouts use FFmpeg's standard stereo conversion.
///
/// Seek ahead of the selection and resample on the seek-local presentation
/// clock. FFmpeg supplies zeros before a delayed stream and for material
/// timestamp gaps (about 10 ms or greater); ordinary packet jitter stays
/// continuous. Sample-ordinal atrim makes the right edge exclusive. A final
/// submillisecond remainder may be zero-filled only at the probed, rounded-
/// up EOF, not for missing ranges beyond it.
pub fn decode_rhythm_audio(
    tools: &MediaTools,
    media: &Path,
    in_ms: u64,
    out_ms: u64,
    cancel: &AtomicBool,
) -> Result<Vec<[f32; 2]>> {
    let range = Selection::new(media, in_ms, out_ms, cancel)?;
    let (canonical, stream, source_end_ms) = tools.audio_index_cancelable(media, cancel)?;
    decode_selected(
        tools,
        &canonical,
        stream,
        source_end_ms,
        range,
        cancel,
        || Ok(()),
    )
}

/// The physical PCM and selected original's lifetime are bound together.
/// The caller must revalidate after analysis and at the authoring boundary.
#[derive(Debug)]
pub struct ReviewedRhythmAudio {
    pub frames: Vec<[f32; 2]>,
    pub source_end_ms: u64,
    pub source: Arc<MediaSourceWitness>,
}

/// Same sample clock and actual decoder as ordinary Rhythm, but with a
/// fresh stream selection and a retained live local-original witness.
/// A changed file never gets a receipt, even if it decodes successfully.
pub fn decode_rhythm_audio_reviewed(
    tools: &MediaTools,
    media: &Path,
    in_ms: u64,
    out_ms: u64,
    cancel: &AtomicBool,
) -> Result<ReviewedRhythmAudio> {
    let range = Selection::new(media, in_ms, out_ms, cancel)?;
    let source = Arc::new(MediaSourceWitness::capture(media)?);
    check_cancel(cancel)?;
    let probe = tools.audio_index_fresh_cancelable(media, cancel);
    check_cancel(cancel)?;
    source
        .revalidate_at(media)
        .context("Rhythm original changed during fresh audio probe")?;
    let (canonical, stream, source_end_ms) = probe?;
    ensure!(
        canonical.as_os_str() == source.canonical_path().as_os_str(),
        "Rhythm probe selected a different original"
    );

    let frames = decode_selected(
        tools,
        source.canonical_path(),
        stream,
        source_end_ms,
        range,
        cancel,
        || {
            source
                .revalidate_at(media)
                .context("Rhythm original changed before audio decode")
        },
    )?;
    source
        .revalidate_at(media)
        .context("Rhythm original changed during audio decode")?;
    check_cancel(cancel)?;
    Ok(ReviewedRhythmAudio {
        frames,
        source_end_ms,
        source,
    })
}

struct Selection {
    in_ms: u64,
    out_ms: u64,
    duration_ms: u64,
}

impl Selection {
    fn new(media: &Path, in_ms: u64, out_ms: u64, cancel: &AtomicBool) -> Result<Self> {
        check_cancel(cancel)?;
        ensure!(
            media.is_absolute(),
            "Rhythm analysis needs an absolute local audio path"
        );
        let duration_ms = out_ms
            .checked_sub(in_ms)
            .context("Rhythm out point must be after the in point")?;
        ensure!(
            (1..=MAX_RHYTHM_MS).contains(&duration_ms),
            "Choose a Rhythm source range from 1 to {MAX_RHYTHM_MS} ms"
        );
        Ok(Self {
            in_ms,
            out_ms,
            duration_ms,
        })
    }
}

fn decode_selected(
    tools: &MediaTools,
    canonical: &Path,
    stream: u32,
    source_end_ms: u64,
    range: Selection,
    cancel: &AtomicBool,
    before_decode: impl FnOnce() -> Result<()>,
) -> Result<Vec<[f32; 2]>> {
    let Selection {
        in_ms,
        out_ms,
        duration_ms,
    } = range;
    check_cancel(cancel)?;
    ensure!(
        out_ms <= source_end_ms,
        "Rhythm selection ends at {out_ms} ms, past the selected audio's {source_end_ms} ms end"
    );

    // 200 ms boundaries align the standard 44.1 kHz and 48 kHz families,
    // including 11,025 Hz. A real preroll lets the decoder and resampler
    // settle before the requested samples; in==0 does not seek.
    let seek_ms = in_ms.saturating_sub(PREROLL_MS) / SEEK_GRID_MS * SEEK_GRID_MS;
    let first = (in_ms - seek_ms) * SAMPLES_PER_MS;
    let end = (out_ms - seek_ms) * SAMPLES_PER_MS;
    let expected = (duration_ms * SAMPLES_PER_MS) as usize;
    let graph = format!(
        "aresample={RHYTHM_SAMPLE_RATE}:async=1:first_pts=0:min_hard_comp=0.01,\
         atrim=start_sample={first}:end_sample={end},\
         aformat=sample_fmts=flt:sample_rates={RHYTHM_SAMPLE_RATE}:channel_layouts=stereo"
    );
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-filter_threads",
        "1",
        "-threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        AUDIO_INPUT_FORMATS,
        "-max_pixels",
        MAX_INPUT_PIXELS,
    ]);
    if seek_ms != 0 {
        ffmpeg.args(["-ss", &seconds(seek_ms)]);
    }
    ffmpeg.arg("-i").arg(canonical).args([
        "-map",
        &format!("0:{stream}"),
        "-vn",
        "-sn",
        "-dn",
        "-af",
        &graph,
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]);
    before_decode()?;
    let mut frames = decode_child(ffmpeg, expected, cancel, DECODE_TIMEOUT)
        .with_context(|| format!("Could not decode Rhythm audio {}", canonical.display()))?;
    check_cancel(cancel)?;
    if out_ms == source_end_ms
        && !frames.is_empty()
        && expected.saturating_sub(frames.len()) < SAMPLES_PER_MS as usize
    {
        frames.resize(expected, [0.0, 0.0]);
    }
    ensure!(
        frames.len() == expected,
        "Rhythm range needs {expected} stereo samples, but only {} were available. Check the source and trim.",
        frames.len()
    );
    Ok(frames)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Rhythm analysis canceled");
    Ok(())
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

fn decode_child(
    mut process: Command,
    expected: usize,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<Vec<[f32; 2]>> {
    ensure!(
        (1..=MAX_RHYTHM_FRAMES).contains(&expected),
        "Invalid Rhythm PCM budget"
    );
    check_cancel(cancel)?;
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start FFmpeg for Rhythm analysis")?;
    let Some(stdout) = child.stdout.take() else {
        kill_wait(&mut child);
        bail!("Missing Rhythm PCM pipe")
    };
    let Some(stderr) = child.stderr.take() else {
        kill_wait(&mut child);
        bail!("Missing Rhythm diagnostic pipe")
    };
    let (status, frames, stderr) = thread::scope(|scope| {
        let audio = thread::Builder::new()
            .name("kadrs-rhythm-pcm".into())
            .spawn_scoped(scope, move || read_pcm(stdout, expected));
        let diagnostic = thread::Builder::new()
            .name("kadrs-rhythm-log".into())
            .spawn_scoped(scope, move || read_diagnostic(stderr));
        let (audio, diagnostic) = match (audio, diagnostic) {
            (Ok(audio), Ok(diagnostic)) => (audio, diagnostic),
            (Err(error), _) | (_, Err(error)) => {
                kill_wait(&mut child);
                return Err(error).context("Could not start Rhythm pipe readers");
            }
        };
        let status =
            wait_bounded_with_cancel(&mut child, "Rhythm audio decoder", timeout, Some(cancel));
        Ok((status, audio.join(), diagnostic.join()))
    })?;
    let status = status?;
    let stderr = stderr.map_err(|_| anyhow::anyhow!("Rhythm diagnostic reader stopped"))??;
    if !status.success() {
        let diagnostic = String::from_utf8_lossy(&stderr);
        if diagnostic.trim().is_empty() {
            bail!("FFmpeg Rhythm decode exited unsuccessfully ({status})");
        }
        bail!(
            "FFmpeg Rhythm decode failed ({status}): {}",
            diagnostic.trim()
        );
    }
    frames.map_err(|_| anyhow::anyhow!("Rhythm PCM reader stopped"))?
}

fn kill_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn read_some(pipe: &mut impl Read, output: &mut [u8]) -> io::Result<usize> {
    loop {
        match pipe.read(output) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn read_pcm(mut pipe: impl Read, expected: usize) -> Result<Vec<[f32; 2]>> {
    let mut frames = Vec::new();
    frames
        .try_reserve_exact(expected)
        .context("Could not allocate bounded Rhythm PCM")?;
    let mut chunk = [0; STDOUT_FRAME_BLOCK * FRAME_BYTES];
    let mut retained = 0;
    loop {
        let read = read_some(&mut pipe, &mut chunk[retained..])?;
        if read == 0 {
            ensure!(
                retained == 0,
                "FFmpeg returned a partial Rhythm stereo sample"
            );
            return Ok(frames);
        }
        let total = retained + read;
        let complete = total / FRAME_BYTES;
        ensure!(
            frames.len() + complete <= expected,
            "FFmpeg exceeded the capped Rhythm PCM sample budget"
        );
        let offset = complete * FRAME_BYTES;
        for frame in chunk[..offset].chunks_exact(FRAME_BYTES) {
            let left = f32::from_le_bytes(frame[..4].try_into().expect("bounded 4 bytes"));
            let right = f32::from_le_bytes(frame[4..].try_into().expect("bounded 4 bytes"));
            ensure!(
                left.is_finite() && right.is_finite(),
                "Rhythm audio contains a nonfinite sample"
            );
            frames.push([left, right]);
        }
        chunk.copy_within(offset..total, 0);
        retained = total - offset;
    }
}

fn read_diagnostic(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(MAX_DIAGNOSTIC_BYTES);
    let mut scratch = [0; 1_024];
    loop {
        let read = read_some(&mut pipe, &mut scratch)?;
        if read == 0 {
            return Ok(bytes);
        }
        let keep = read.min(MAX_DIAGNOSTIC_BYTES - bytes.len());
        bytes.extend_from_slice(&scratch[..keep]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn fixture(tools: &MediaTools, arguments: &[&str], path: &Path) {
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-threads",
                "1",
            ])
            .args(arguments)
            .arg(path)
            .output()
            .expect("start FFmpeg fixture");
        assert!(
            output.status.success(),
            "FFmpeg fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn actual_44k1_stereo_antiphase_survives_exact_nonzero_seek_and_trim() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Rhythm tests");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("антифаза source.wav");
        fixture(
            &tools,
            &[
                "-f", "lavfi", "-i",
                "aevalsrc=exprs='0.32*sin(2*PI*650*t)*(0.7+0.3*sin(2*PI*t))|-0.32*sin(2*PI*650*t)*(0.7+0.3*sin(2*PI*t))':s=44100:d=3:c=stereo",
                "-c:a", "pcm_f32le",
            ],
            &path,
        );
        let cancel = AtomicBool::new(false);
        let full = decode_rhythm_audio(&tools, &path, 0, 2761, &cancel).unwrap();
        let trimmed = decode_rhythm_audio(&tools, &path, 2457, 2761, &cancel).unwrap();
        assert_eq!(trimmed.len(), 304 * 48);
        assert!(trimmed.iter().any(|frame| frame[0].abs() > 0.1));
        assert!(trimmed
            .iter()
            .all(|frame| (frame[0] + frame[1]).abs() < 1e-6));
        let reference = &full[2457 * 48..2761 * 48];
        let error = reference
            .iter()
            .zip(&trimmed)
            .map(|(expected, actual)| (expected[0] - actual[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            error < 2e-6,
            "absolute nonzero seek changed resample phase by {error}"
        );
        assert!(decode_rhythm_audio(&tools, &path, 2_800, 3_001, &cancel).is_err());
    }

    #[test]
    fn actual_default_audio_stream_keeps_delayed_clock_across_nonzero_seek() {
        let tools = MediaTools::discover().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("two audio tracks.mkv");
        fixture(
            &tools,
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x36:r=25:d=4",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.75|0.75:s=44100:d=4:c=stereo",
                "-itsoffset",
                "0.470",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=exprs='if(lt(t,2),0.11,0.35)|-0.22':s=44100:d=3.5:c=stereo",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "ffv1",
                "-threads:v",
                "1",
                "-c:a",
                "pcm_s16le",
                "-disposition:a:0",
                "0",
                "-disposition:a:1",
                "default",
            ],
            &source,
        );
        let cancel = AtomicBool::new(false);
        let onset = decode_rhythm_audio(&tools, &source, 400, 525, &cancel).unwrap();
        assert_eq!(onset.len(), 125 * 48);
        assert!(onset[..3_200]
            .iter()
            .all(|frame| frame[0].abs() < 1e-6 && frame[1].abs() < 1e-6));
        let after = onset[4_200];
        assert!(
            (after[0] - 0.11).abs() < 0.004 && (after[1] + 0.22).abs() < 0.004,
            "{after:?}"
        );

        let cut = decode_rhythm_audio(&tools, &source, 2450, 2550, &cancel).unwrap();
        assert_eq!(cut.len(), 100 * 48);
        let edge = cut
            .iter()
            .position(|&[left, _]| left > 0.23)
            .expect("step at absolute source clock 2470ms");
        assert!(
            (edge as i32 - 20 * 48).abs() < 72,
            "actual stereo edge at {edge}"
        );
        assert!(cut.iter().all(|frame| (frame[1] + 0.22).abs() < 0.004));
    }

    #[test]
    fn local_bounds_pre_cancel_and_nonfinite_or_excess_reader_inputs_fail() {
        let tools = MediaTools::discover().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("external.m3u8");
        std::fs::write(
            &playlist,
            b"#EXTM3U\n#EXTINF:2,\n./never-read.mp3\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let live = AtomicBool::new(false);
        assert!(decode_rhythm_audio(&tools, &playlist, 0, 100, &live).is_err());
        assert!(decode_rhythm_audio(&tools, &playlist, 0, MAX_RHYTHM_MS + 1, &live).is_err());
        assert!(decode_rhythm_audio(&tools, Path::new("not absolute"), 0, 10, &live).is_err());
        let stopped = decode_rhythm_audio(
            &tools,
            &dir.path().join("not read"),
            0,
            100,
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(stopped.to_string().contains("canceled"));
        assert!(read_pcm(&[0; 3][..], 1)
            .unwrap_err()
            .to_string()
            .contains("partial"));
        assert!(read_pcm(&[0; 16][..], 1)
            .unwrap_err()
            .to_string()
            .contains("budget"));
        let mut nan = [0u8; 8];
        nan[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(read_pcm(nan.as_slice(), 1)
            .unwrap_err()
            .to_string()
            .contains("nonfinite"));
    }

    #[test]
    fn cancellation_stops_real_active_ffmpeg_without_waiting_full_timeout() {
        let tools = MediaTools::discover().unwrap();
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
            "aevalsrc=0.2|-0.3:s=48000:d=6:c=stereo",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]);
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        let error = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::Relaxed);
            });
            decode_child(
                ffmpeg,
                RHYTHM_SAMPLE_RATE as usize * 6,
                &stop,
                Duration::from_secs(8),
            )
        })
        .unwrap_err();
        assert!(error.to_string().contains("canceled"), "{error:#}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn actual_nonintegral_millisecond_eof_only_pads_its_rounded_tail() {
        let tools = MediaTools::discover().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("one extra source sample.wav");
        fixture(
            &tools,
            &[
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.25|-0.25:s=48000:d=3:c=stereo",
                "-af",
                "atrim=end_sample=96001",
                "-c:a",
                "pcm_f32le",
            ],
            &source,
        );
        let (_, end_ms) = tools.probe_audio(&source).unwrap();
        assert_eq!(end_ms, 2001);
        let token = AtomicBool::new(false);
        let decoded = decode_rhythm_audio(&tools, &source, 1999, end_ms, &token).unwrap();
        assert_eq!(decoded.len(), 96);
        assert!(decoded[..49].iter().all(|&frame| frame == [0.25, -0.25]));
        assert!(decoded[49..].iter().all(|&frame| frame == [0.0, 0.0]));
        assert!(decode_rhythm_audio(&tools, &source, 1999, end_ms + 1, &token).is_err());
    }
}
