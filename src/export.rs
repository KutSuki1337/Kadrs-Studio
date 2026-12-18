use crate::media::{canvas_filter, command, trail_filter, MediaTools, INPUT_FORMATS};
use crate::model::{Clip, Project};
use anyhow::{bail, ensure, Context, Result};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

const AUDIO_RATE: u128 = 48_000;
const MICROSECONDS: u128 = 1_000_000;
const RENDER_SHARE: f32 = 0.94;

#[derive(Debug, Clone, Copy)]
struct Segment {
    frames: u128,
    samples: u128,
    start_us: u128,
    duration_us: u128,
}

fn rounded(numerator: u128, divisor: u128) -> u128 {
    (numerator + divisor / 2) / divisor
}

// Quantize cumulative cuts, not individual clip lengths: independent rounding
// would accumulate up to half a frame for every cut. A nonempty clip still
// gets at least one frame, and the sample clock uses those same cut points.
fn segment_plan(project: &Project) -> Vec<Segment> {
    let fps = u128::from(project.fps);
    let mut source_ms = 0;
    let mut frames_so_far = 0;
    project
        .clips
        .iter()
        .map(|clip| {
            source_ms += u128::from(clip.duration_ms());
            let next_frame = rounded(source_ms * fps, 1_000).max(frames_so_far + 1);
            let start_us = rounded(frames_so_far * MICROSECONDS, fps);
            let end_us = rounded(next_frame * MICROSECONDS, fps);
            let samples =
                rounded(next_frame * AUDIO_RATE, fps) - rounded(frames_so_far * AUDIO_RATE, fps);
            let segment = Segment {
                frames: next_frame - frames_so_far,
                samples,
                start_us,
                duration_us: end_us - start_us,
            };
            frames_so_far = next_frame;
            segment
        })
        .collect()
}

fn seconds(value: u128, denominator: u128, precision: usize) -> String {
    format!(
        "{}.{:0precision$}",
        value / denominator,
        value % denominator
    )
}

/// Render the project into a new MP4. FFmpeg never receives the actual
/// destination for writing: we publish it without replacing anything only
/// after all subprocesses have succeeded.
pub fn export(
    tools: &MediaTools,
    project: &Project,
    out: &Path,
    mut on_progress: impl FnMut(f32),
) -> Result<()> {
    project.validate()?;
    ensure!(!project.clips.is_empty(), "Add a clip before exporting");

    // An absolute path ensures a user-supplied filename cannot be interpreted
    // by FFmpeg as a protocol, pipe, or command-line option.
    let out = if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()?.join(out)
    };
    match fs::symlink_metadata(&out) {
        Ok(_) => bail!("Output already exists: {}", out.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("Cannot inspect output {}", out.display()))
        }
    }
    let parent = out
        .parent()
        .context("Output must have a parent directory")?;
    let mut render_dir = tempfile::Builder::new();
    render_dir.prefix(".kadrs-render-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        render_dir.permissions(fs::Permissions::from_mode(0o700));
    }
    let workspace = render_dir
        .tempdir_in(parent)
        .with_context(|| format!("Cannot create render workspace in {}", parent.display()))?;
    let pending = tempfile::Builder::new()
        .prefix(".kadrs-export-")
        .suffix(".mp4")
        .tempfile_in(workspace.path())
        .with_context(|| format!("Cannot create temporary MP4 in {}", parent.display()))?
        .into_temp_path();

    let pending_path: &Path = pending.as_ref();
    let movie_timescale = common_timescale(project.fps).to_string();
    let plan = segment_plan(project);
    let last = plan.last().context("Missing export plan")?;
    let total_us = last.start_us + last.duration_us;
    let mut reported = 0.0;
    on_progress(reported);
    let mut report = |fraction: f32| {
        let fraction = fraction.clamp(0.0, 0.995);
        if fraction > reported {
            reported = fraction;
            on_progress(reported);
        }
    };
    let mut manifest = String::from("ffconcat version 1.0\n");

    for (index, (clip, segment)) in project.clips.iter().zip(plan).enumerate() {
        let name = format!("segment-{index:06}.mov");
        let intermediate = workspace.path().join(&name);
        render_segment(tools, project, clip, segment, &intermediate, |at_us| {
            let at_us = segment.start_us + u128::from(at_us).min(segment.duration_us);
            report(RENDER_SHARE * (at_us as f64 / total_us as f64) as f32);
        })
        .with_context(|| {
            format!(
                "Could not render clip {} ({})",
                index + 1,
                clip.media.path.display()
            )
        })?;
        report(
            RENDER_SHARE
                * ((segment.start_us + segment.duration_us) as f64 / total_us as f64) as f32,
        );
        // Only generated portable relative names appear in this manifest,
        // never any original paths. FFmpeg's concat demuxer can stay in safe mode.
        manifest.push_str(&format!(
            "file {name}\nduration {}\n",
            seconds(segment.duration_us, MICROSECONDS, 6),
        ));
    }
    const MANIFEST: &str = "segments.ffconcat";
    fs::write(workspace.path().join(MANIFEST), manifest)
        .context("Cannot write FFmpeg concat manifest")?;

    let mut ffmpeg = ffmpeg_command(tools);
    // Keep parent directory names out of FFmpeg's URL resolution logic:
    // a literal '#' (or '?' on Unix) would be interpreted as URL syntax
    // while resolving the paths inside an absolute manifest filename.
    ffmpeg
        .current_dir(workspace.path())
        .args([
            "-f",
            "concat",
            "-safe",
            "1",
            "-protocol_whitelist",
            "file",
            "-i",
            MANIFEST,
        ])
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c:v",
            "copy",
            // Audio was kept as PCM until here, so there is one AAC encoder
            // delay for the final file and no delay or gap at clip joins.
            "-af",
            "asetpts=N",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-video_track_timescale",
        ])
        .arg(project.fps.to_string())
        .args([
            "-movie_timescale",
            &movie_timescale,
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(pending_path);
    run_ffmpeg(&mut ffmpeg, |at_us| {
        let fraction = (u128::from(at_us).min(total_us) as f64 / total_us as f64) as f32;
        report(RENDER_SHARE + (1.0 - RENDER_SHARE) * fraction);
    })
    .context("Could not assemble the MP4")?;

    fs::OpenOptions::new()
        .write(true)
        .open(pending_path)?
        .sync_all()
        .context("Cannot flush the finished MP4")?;
    pending
        .persist_noclobber(&out)
        .with_context(|| format!("Cannot publish MP4 without replacing {}", out.display()))?;
    on_progress(1.0);
    Ok(())
}

// The MOV/MP4 edit list's clock can represent both audio samples and
// video frames without the default millisecond rounding at each end.
fn common_timescale(fps: u32) -> u32 {
    const RATE: u32 = AUDIO_RATE as u32;
    let (mut left, mut right) = (RATE, fps);
    while right != 0 {
        (left, right) = (right, left % right);
    }
    RATE / left * fps
}

fn is_empty_output(error: &anyhow::Error) -> bool {
    let details = error.to_string();
    details.contains("Empty output stream") || details.contains("No packets were passed")
}

fn render_segment(
    tools: &MediaTools,
    project: &Project,
    clip: &Clip,
    segment: Segment,
    intermediate: &Path,
    mut on_progress: impl FnMut(u64),
) -> Result<()> {
    let (video, audio) = tools.stream_indices(&clip.media.path)?;
    let audio = audio.filter(|_| clip.media.has_audio && clip.volume > 0.0);
    let movie_timescale = common_timescale(project.fps).to_string();
    let mut render = |preroll_ms: u64, first_frame_only: bool| {
        let source_length = seconds(
            u128::from(clip.duration_ms()) + u128::from(preroll_ms),
            1_000,
            3,
        );
        let preroll = seconds(u128::from(preroll_ms), 1_000, 3);
        let seek = seconds(u128::from(clip.in_ms - preroll_ms), 1_000, 3);
        let fps = project.fps;
        // Normally do not keep any source frame from before the cut. For a
        // tiny selection between two source frames, retain the previous
        // visible frame instead, since the project must still show one frame.
        let trim = if first_frame_only {
            String::from("trim=end_frame=1,setpts=PTS-STARTPTS")
        } else if preroll_ms == 0 {
            format!("trim=end={source_length},setpts=PTS-STARTPTS")
        } else {
            format!("tpad=stop_mode=clone:stop=-1,trim=end={source_length},setpts=PTS-{preroll}/TB")
        };
        let canvas = canvas_filter(project.width, project.height);
        let trail = trail_filter(clip.blur_frames);
        let mut filters = format!(
            "[0:{video}]{trim},fps=fps={fps}:start_time=0:eof_action=pass,{canvas}{trail},\
             tpad=stop_mode=clone:stop=-1,trim=end_frame={},setpts=N[v];",
            segment.frames,
        );
        let samples = segment.samples;
        if let Some(audio) = audio {
            // The silence bed also covers an audio stream that exists in the
            // file but provides no samples inside this trim.
            filters.push_str(&format!(
                "anullsrc=r=48000:cl=stereo,atrim=end_sample={samples}[silence];\
                 [0:{audio}]atrim=start={preroll}:end={source_length},asetpts=PTS-{preroll}/TB,\
                 aresample=48000:async=1:first_pts=0,\
                 aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo,volume={}[sound];\
                 [silence][sound]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,\
                 asetpts=N[a]",
                clip.volume,
            ));
        } else {
            filters.push_str(&format!(
                "anullsrc=r=48000:cl=stereo,atrim=end_sample={samples}[a]"
            ));
        }
        let mut ffmpeg = ffmpeg_command(tools);
        ffmpeg
            .args([
                "-ss",
                &seek,
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                INPUT_FORMATS,
                "-i",
            ])
            .arg(&clip.media.path)
            .args([
                "-filter_complex_threads",
                "2",
                "-filter_complex",
                &filters,
                "-map",
                "[v]",
                "-map",
                "[a]",
            ])
            .args([
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-crf",
                "17",
                "-pix_fmt",
                "yuv420p",
                // Each clip starts with an IDR. Without B-frames the file
                // starts at zero DTS/PTS and the concat demuxer can join
                // these frames without a re-encode or a DTS overlap.
                "-bf",
                "0",
                "-threads:v",
                "4",
                "-video_track_timescale",
            ])
            .arg(fps.to_string())
            .args([
                "-movie_timescale",
                &movie_timescale,
                "-c:a",
                "pcm_s16le",
                "-abort_on",
                "empty_output_stream",
                "-f",
                "mov",
            ])
            .arg(intermediate);
        run_ffmpeg(&mut ffmpeg, &mut on_progress)
    };

    match render(0, false) {
        Err(error) if is_empty_output(&error) => {
            if clip.in_ms > 0 {
                match render(clip.in_ms, false) {
                    Err(error) if is_empty_output(&error) => {}
                    result => return result,
                }
            }
            // If a file starts with audio only, there may be no previous
            // video frame. Use the first available frame in that rare case.
            render(0, true).context("No source frame was available over the trim")
        }
        result => result,
    }
}

fn ffmpeg_command(tools: &MediaTools) -> Command {
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-nostats",
        "-y",
        "-progress",
        "pipe:1",
    ]);
    ffmpeg
}

fn run_ffmpeg(ffmpeg: &mut Command, mut on_progress: impl FnMut(u64)) -> Result<()> {
    let mut child = ffmpeg
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Cannot start FFmpeg")?;
    let stderr = child.stderr.take().context("Missing FFmpeg stderr pipe")?;
    let stdout = child
        .stdout
        .take()
        .context("Missing FFmpeg progress pipe")?;
    let log_thread = match thread::Builder::new()
        .name("ffmpeg-stderr".into())
        .spawn(move || log_tail(stderr))
    {
        Ok(log_thread) => log_thread,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("Cannot spawn FFmpeg log reader");
        }
    };
    let read_progress = (|| -> std::io::Result<()> {
        for line in BufReader::new(stdout).lines() {
            if let Some(at_us) = line?
                .strip_prefix("out_time_us=")
                .and_then(|v| v.parse::<u64>().ok())
            {
                on_progress(at_us);
            }
        }
        Ok(())
    })();
    if read_progress.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("Cannot wait for FFmpeg");
    let log = log_thread
        .join()
        .map_err(|_| anyhow::anyhow!("FFmpeg log reader panicked"))??;
    read_progress.context("Cannot read FFmpeg progress")?;
    let status = status?;
    if !status.success() {
        let details = String::from_utf8_lossy(&log);
        bail!("FFmpeg exited with {status}: {}", details.trim());
    }
    Ok(())
}

fn log_tail(mut input: impl Read) -> std::io::Result<Vec<u8>> {
    const LIMIT: usize = 32 * 1024;
    let mut tail = VecDeque::with_capacity(LIMIT);
    let mut buf = [0; 4096];
    loop {
        let read = input.read(&mut buf)?;
        if read == 0 {
            break;
        }
        let excess = (tail.len() + read).saturating_sub(LIMIT);
        tail.drain(..excess);
        tail.extend(&buf[..read]);
    }
    Ok(tail.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Media;
    use std::path::PathBuf;

    fn project(fps: u32, lengths: &[u64]) -> Project {
        Project {
            fps,
            clips: lengths
                .iter()
                .enumerate()
                .map(|(index, &length)| Clip {
                    id: index as u64 + 1,
                    media: Media {
                        path: PathBuf::from("source.mp4"),
                        duration_ms: length,
                        has_audio: false,
                    },
                    in_ms: 0,
                    out_ms: length,
                    blur_frames: 0,
                    volume: 1.0,
                })
                .collect(),
            ..Project::default()
        }
    }

    #[test]
    fn cumulative_rounding_keeps_audio_and_video_on_the_same_clock() {
        let plan = segment_plan(&project(29, &[400, 400, 400, 400, 400]));
        // Rounding the five clips individually gives the incorrect total of 60.
        assert_eq!(plan.iter().map(|s| s.frames).sum::<u128>(), 58);
        assert_eq!(plan.iter().map(|s| s.samples).sum::<u128>(), 96_000);
        assert_eq!(plan.iter().map(|s| s.duration_us).sum::<u128>(), 2_000_000);
    }

    #[test]
    fn clips_shorter_than_a_video_frame_remain_visible() {
        let plan = segment_plan(&project(25, &[2, 2, 996]));
        assert_eq!(
            plan.iter().map(|s| s.frames).collect::<Vec<_>>(),
            [1, 1, 23]
        );
    }

    #[test]
    fn stderr_capture_keeps_a_bounded_tail() {
        let data = [vec![b'a'; 40_000], b"final error".to_vec()].concat();
        let log = log_tail(data.as_slice()).unwrap();
        assert_eq!(log.len(), 32 * 1024);
        assert!(log.ends_with(b"final error"));
    }
}
