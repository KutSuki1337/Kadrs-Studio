//! Real native-CFR picture and 48 kHz audio oracle for extracted source
//! audio. Frame IDs and stereo chirps are authored independently of the
//! editor. Export expectations use integer rational clocks, not its planner.

use anyhow::{anyhow, ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    retime::Retime,
    timeline::{AudioClip, Timeline, TrackKind, TransitionKind},
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const W: usize = 160;
const H: usize = 96;
const PIXELS: usize = W * H;
const VIDEO_BYTES: usize = PIXELS * 3 / 2;
const RATE: usize = 48_000;
const SOURCE_MS: usize = 5_500;
const MAIN_IN: usize = 4_247;
const MAIN_OUT: usize = 5_020;
const J_IN: usize = 4_130;
const L_OUT: usize = 5_157;
const OFFSET: usize = 41;
const CUT_A: usize = 517;
const CUT_B: usize = CUT_A + MAIN_OUT - MAIN_IN;
const END: usize = CUT_B + 575;
const DEFAULT_AUDIO: u32 = 2;
const EMBEDDED_GAIN: f32 = 0.73;
const EDITED_GAIN: f32 = 0.57;
const PULSE: usize = 960;
const MARKS: [usize; 5] = [4_166, 4_288, 4_491, 4_861, 5_088];
const CODE_X: usize = 12;
const CODE_CELL: usize = 6;
const CODE_BITS: usize = 24;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-filter_threads",
        "1",
    ]);
    command
}

fn ffprobe(tools: &MediaTools) -> Command {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    Command::new(if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    })
}

fn run(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let stdout = run(ffprobe(tools)
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path))?
    .stdout;
    serde_json::from_slice(&stdout).context("invalid FFprobe report")
}

fn sample(mark: usize, n: usize, channel: usize) -> i16 {
    // Hann-enveloped chirps are both uniquely matchable and far enough
    // apart to expose accidental double playback or cross-cut audio leaks.
    let x = n as f64 / (PULSE - 1) as f64;
    let envelope = (std::f64::consts::PI * x).sin().powi(2);
    let sweep = match channel {
        0 => 2_700.0,
        _ => 3_500.0,
    };
    let t = n as f64 / RATE as f64;
    let freq = 550.0 + mark as f64 * 347.0 + channel as f64 * 197.0;
    let cycles = freq * t + 0.5 * sweep * x * t;
    let amplitude = if channel == 0 { 0.28 } else { 0.21 };
    (32_767.0 * amplitude * envelope * (std::f64::consts::TAU * cycles).sin()).round() as i16
}

fn write_wav(path: &Path, distractor: bool) -> Result<()> {
    let frames = SOURCE_MS * RATE / 1_000;
    let len = (frames * 4) as u32;
    let mut f = BufWriter::new(File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16_u32.to_le_bytes())?;
    f.write_all(&1_u16.to_le_bytes())?;
    f.write_all(&2_u16.to_le_bytes())?;
    f.write_all(&(RATE as u32).to_le_bytes())?;
    f.write_all(&((RATE * 4) as u32).to_le_bytes())?;
    f.write_all(&4_u16.to_le_bytes())?;
    f.write_all(&16_u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&len.to_le_bytes())?;
    let mut next = 0;
    for n in 0..frames {
        while next < MARKS.len() && n >= MARKS[next] * 48 + PULSE {
            next += 1;
        }
        for channel in 0..2 {
            let sound = if distractor {
                let t = n as f64 / RATE as f64;
                let freq = 271.0 + channel as f64 * 101.0;
                (9_700.0 * (std::f64::consts::TAU * freq * t).sin()) as i16
            } else if next < MARKS.len() && n >= MARKS[next] * 48 {
                sample(next, n - MARKS[next] * 48, channel)
            } else {
                0
            };
            f.write_all(&sound.to_le_bytes())?;
        }
    }
    f.flush()?;
    Ok(())
}

fn frame_bit(id: usize, i: usize) -> bool {
    match i {
        0 | 23 => true,
        1 | 22 => false,
        2..=11 => (id >> (i - 2)) & 1 == 1,
        12..=21 => (id >> (i - 12)) & 1 == 0,
        _ => unreachable!("fixture barcode cell"),
    }
}

fn write_native_rgb(output: &mut impl Write, fps: usize) -> std::io::Result<()> {
    let mut rgb = vec![0_u8; PIXELS * 3];
    for id in 0..SOURCE_MS * fps / 1_000 {
        let moving_x = 18 + id / 3 % 101;
        for y in 0..H {
            for x in 0..W {
                let pixel = if (10..26).contains(&y)
                    && (CODE_X..CODE_X + CODE_BITS * CODE_CELL).contains(&x)
                {
                    let light = frame_bit(id, (x - CODE_X) / CODE_CELL);
                    [if light { 237 } else { 18 }; 3]
                } else if (moving_x..moving_x + 19).contains(&x) && (50..75).contains(&y) {
                    [206, 132, 47]
                } else {
                    let texture = ((x / 8 + 5 * (y / 7) + id / 11) % 35) as u8;
                    [53 + texture, 81 + texture, 129 + texture]
                };
                let begin = 3 * (y * W + x);
                rgb[begin..begin + 3].copy_from_slice(&pixel);
            }
        }
        output.write_all(&rgb)?;
    }
    Ok(())
}

fn make_sources(tools: &MediaTools, dir: &Path, fps: usize) -> Result<(PathBuf, PathBuf)> {
    let distractor = dir.join("not the default PCM.wav");
    let marked = dir.join("default stereo chirps.wav");
    write_wav(&distractor, true)?;
    write_wav(&marked, false)?;
    let source = dir.join(format!("Native RGB [{fps}] with stereo PCM.mov"));
    let silent = dir.join(format!("Native RGB [{fps}] no sound.mov"));
    let mut encoder = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            "160x96",
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(&distractor)
        .arg("-i")
        .arg(&marked)
        .args([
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
            "-c:v",
            "libx264rgb",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "pcm_s16le",
            "-movflags",
            "+faststart",
        ])
        .arg(&source)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = write_native_rgb(
        &mut encoder.stdin.take().context("missing generated RGB pipe")?,
        fps,
    );
    let result = encoder.wait_with_output()?;
    ensure!(
        result.status.success(),
        "native RGB fixture failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    write?;
    run(ffmpeg(tools)
        .arg("-i")
        .arg(&source)
        .args([
            "-map",
            "0:v:0",
            "-c",
            "copy",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&silent))?;
    let metadata = probe(
        tools,
        &source,
        &[
            "-show_entries",
            "stream=index,codec_type,codec_name:stream_disposition=default",
        ],
    )?;
    let streams = metadata["streams"]
        .as_array()
        .context("fixture streams absent")?;
    ensure!(
        streams.len() == 3
            && streams[0]["codec_type"] == "audio"
            && streams[0]["index"] == 0
            && streams[0]["disposition"]["default"] == 0
            && streams[1]["codec_type"] == "video"
            && streams[1]["index"] == 1
            && streams[2]["codec_type"] == "audio"
            && streams[2]["index"] == DEFAULT_AUDIO
            && streams[2]["codec_name"] == "pcm_s16le"
            && streams[2]["disposition"]["default"] == 1,
        "fixture did not produce the authored default absolute audio stream: {metadata}"
    );
    Ok((source, silent))
}

fn timeline(tools: &MediaTools, source: &Path, silent: &Path) -> Result<(Timeline, [u64; 3])> {
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = 30;
    let silent = tools.probe(silent)?;
    let audio = tools.probe(source)?;
    ensure!(!silent.has_audio && audio.has_audio);
    let a = t.append_video(silent.clone())?;
    let b = t.append_video(audio)?;
    let c = t.append_video(silent)?;
    t.base.trim(0, 500, 500 + CUT_A as u64)?;
    t.base.trim(1, MAIN_IN as u64, MAIN_OUT as u64)?;
    t.base.trim(2, 1_100, 1_675)?;
    t.base.clips[1].volume = EMBEDDED_GAIN;
    t.validate()?;
    assert_eq!(t.duration_ms(), END as u64);
    Ok((t, [a, b, c]))
}

fn number(value: &Value) -> Result<i128> {
    if let Some(text) = value.as_str() {
        Ok(text.parse()?)
    } else {
        value
            .as_i64()
            .map(i128::from)
            .ok_or_else(|| anyhow!("expected FFprobe integer, got {value}"))
    }
}

fn verify_clock(tools: &MediaTools, path: &Path, fps: usize, count: usize) -> Result<()> {
    let streams = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_entries",
            "stream=time_base,r_frame_rate,avg_frame_rate,duration_ts,nb_frames,width,height",
        ],
    )?;
    let v = &streams["streams"][0];
    ensure!(v["r_frame_rate"] == format!("{fps}/1") && v["avg_frame_rate"] == format!("{fps}/1"));
    ensure!(number(&v["width"])? == W as i128 && number(&v["height"])? == H as i128);
    ensure!(
        number(&v["nb_frames"])? == count as i128,
        "{path:?}: incorrect stored video frame count"
    );
    let (a, b) = v["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing video time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    ensure!(
        a > 0 && b > 0 && number(&v["duration_ts"])? * a * fps as i128 == count as i128 * b,
        "{path:?}: not an exact frame-quantized video duration ({v})"
    );
    let frames = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,best_effort_timestamp",
        ],
    )?;
    let packets = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts",
        ],
    )?;
    let frames = frames["frames"]
        .as_array()
        .context("missing actual video frames")?;
    let mut pts: Vec<i128> = packets["packets"]
        .as_array()
        .context("missing actual video packets")?
        .iter()
        .map(|p| number(&p["pts"]))
        .collect::<Result<_>>()?;
    pts.sort_unstable();
    ensure!(
        frames.len() == count && pts.len() == count,
        "{path:?}: frame/packet count mismatch"
    );
    for (i, (frame, packet)) in frames.iter().zip(pts).enumerate() {
        for tick in [
            number(&frame["pts"])?,
            number(&frame["best_effort_timestamp"])?,
            packet,
        ] {
            ensure!(
                tick * a * fps as i128 == i as i128 * b,
                "{path:?}: unexpected frame {i} PTS {tick} × {a}/{b}"
            );
        }
    }
    Ok(())
}

fn decoded_video(tools: &MediaTools, path: &Path, fps: usize, frames: usize) -> Result<Vec<u8>> {
    verify_clock(tools, path, fps, frames)?;
    let data = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout;
    ensure!(
        data.len() == frames * VIDEO_BYTES,
        "{path:?}: actual decoded video length changed"
    );
    Ok(data)
}

fn decoded_pcm(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    Ok(run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?
    .stdout)
}

fn code(frame: &[u8]) -> Result<usize> {
    let mut bits = [false; CODE_BITS];
    for (i, bit) in bits.iter_mut().enumerate() {
        let at = 16 * W + CODE_X + CODE_CELL * i + 2;
        let y = u16::from(frame[at]) + u16::from(frame[at + 1]);
        ensure!(y < 105 || y > 365, "unreadable barcode cell {i}: {y}/2");
        *bit = y > 365;
    }
    ensure!(
        bits[0] && !bits[1] && !bits[22] && bits[23],
        "native ID guards damaged"
    );
    let mut n = 0;
    for bit in 0..10 {
        ensure!(
            bits[2 + bit] != bits[12 + bit],
            "native ID complement damaged at bit {bit}"
        );
        n |= usize::from(bits[2 + bit]) << bit;
    }
    Ok(n)
}

fn picture_frame(ms: usize, fps: usize) -> usize {
    (ms * fps + 500) / 1_000
}

fn expected_picture_id(frame: usize, fps: usize) -> usize {
    let a = picture_frame(CUT_A, fps);
    let b = picture_frame(CUT_B, fps);
    let (in_ms, elapsed) = if frame < a {
        (500, frame)
    } else if frame < b {
        (MAIN_IN, frame - a)
    } else {
        (1_100, frame - b)
    };
    // Editor's original native-120 normalization uses nearest rather than
    // up-rounded source PTS. At the other rates the active source picture
    // is the predecessor of the exact source-in point.
    (in_ms * fps + if fps == 120 { 500 } else { 0 }) / 1_000 + elapsed
}

fn sample_at(pcm: &[u8], frame: usize, channel: usize) -> f64 {
    let at = 4 * frame + 2 * channel;
    f64::from(i16::from_le_bytes([pcm[at], pcm[at + 1]]))
}

fn match_mark(pcm: &[u8], mark: usize, expected: usize) -> (usize, f64, f64) {
    let waveform: Vec<_> = (0..PULSE)
        .map(|n| [f64::from(sample(mark, n, 0)), f64::from(sample(mark, n, 1))])
        .collect();
    let input_energy = waveform
        .iter()
        .map(|w| w[0].powi(2) + w[1].powi(2))
        .sum::<f64>();
    let mut best = (0, f64::NEG_INFINITY, 0.0);
    for found in expected - 192..=expected + 192 {
        let mut inner = 0.0;
        let mut energy = 0.0;
        for (i, w) in waveform.iter().enumerate() {
            for (channel, &template) in w.iter().enumerate() {
                let decoded = sample_at(pcm, found + i, channel);
                energy += decoded * decoded;
                inner += decoded * template;
            }
        }
        if energy > 0.0 {
            let corr = inner / (input_energy * energy).sqrt();
            if corr > best.1 {
                best = (found, corr, inner / input_energy);
            }
        }
    }
    best
}

fn verify_markers(pcm: &[u8], fps: usize, edited: bool) -> Result<usize> {
    let exact = picture_frame(END, fps) * RATE / fps;
    let n = pcm.len() / 4;
    ensure!(
        pcm.len() % 4 == 0 && (exact..exact + 1_024).contains(&n),
        "AAC decode has wrong duration for exact picture clock"
    );
    let original_anchor = picture_frame(CUT_A, fps) * RATE / fps;
    let shifted_anchor = original_anchor - (MAIN_IN - J_IN - OFFSET) * 48;
    let gain = if edited { EDITED_GAIN } else { EMBEDDED_GAIN };
    let mut largest_shift = 0;
    let mut expected_marks = Vec::new();
    for (i, ms) in MARKS.into_iter().enumerate() {
        if !edited && !(MAIN_IN..MAIN_OUT).contains(&ms) {
            continue;
        }
        let expected = if edited {
            shifted_anchor + (ms - J_IN) * 48
        } else {
            original_anchor + (ms - MAIN_IN) * 48
        };
        let (found, corr, actual_gain) = match_mark(pcm, i, expected);
        let shift = found.abs_diff(expected);
        ensure!(shift <= 5 && corr >= 0.87 && (actual_gain - f64::from(gain)).abs() <= 0.075,
            "{fps} fps edited={edited} chirp {i}: expected sample {expected}, found {found}, correlation {corr:.3}, gain {actual_gain:.3} vs {gain}");
        largest_shift = largest_shift.max(shift);
        expected_marks.push(expected);
    }
    // A real duplicate mix, wrong default audio stream, or leaked trimmed
    // pings must produce energy beyond authorized isolated pulse windows.
    // 2.5ms RMS blocks ignore ordinary low AAC ringing near either end.
    let mut loud_runs = 0;
    let mut last_loud = false;
    for start in (0..n.saturating_sub(120)).step_by(120) {
        let power = (start..start + 120)
            .flat_map(|j| [sample_at(pcm, j, 0), sample_at(pcm, j, 1)])
            .map(|w| (w / 32_768.0).powi(2))
            .sum::<f64>()
            / 240.0;
        let loud = power.sqrt() > 0.025;
        if loud {
            ensure!(expected_marks.iter().any(|&p| start + 192 >= p && start <= p + PULSE + 192),
                "unexpected audible source event, doubled playback, or wrong stream at sample {start}");
            loud_runs += usize::from(!last_loud);
        }
        last_loud = loud;
    }
    ensure!(
        loud_runs == expected_marks.len(),
        "expected {} separated markers, heard {loud_runs}",
        expected_marks.len()
    );
    if edited {
        assert!(expected_marks[0] + PULSE < original_anchor);
        assert!(expected_marks[4] > picture_frame(CUT_B, fps) * RATE / fps);
    }
    Ok(largest_shift)
}

fn settings(fps: usize) -> ExportSettings {
    ExportSettings {
        width: W as u32,
        height: H as u32,
        fps: fps as u32,
        video_rate: VideoRate::Crf(0),
        audio_kbps: 192,
    }
}

#[test]
fn detached_native_24_60_120_audio_keeps_exact_picture_pcm_and_signed_j_l_offsets() -> Result<()> {
    let tools =
        MediaTools::discover().context("FFmpeg/FFprobe required for linked audio oracle")?;
    let root = tempfile::tempdir()?;
    for fps in [24_usize, 60, 120] {
        let folder = root.path().join(format!("{fps} native"));
        fs::create_dir(&folder)?;
        let (source, silent) = make_sources(&tools, &folder, fps)?;
        let source_before = fs::read(&source)?;
        let source_frames = SOURCE_MS * fps / 1_000;
        let native = decoded_video(&tools, &source, fps, source_frames)?;
        for (n, frame) in native.chunks_exact(VIDEO_BYTES).enumerate() {
            assert_eq!(code(frame)?, n, "genuine authored native fixture");
        }
        drop(native);

        let (base, [_, video, _]) = timeline(&tools, &source, &silent)?;
        let mut cut = base.clone();
        let audio_id = cut.detach_source_audio(video, DEFAULT_AUDIO, 1)?;
        assert_eq!(cut.linked_audio_for_video(video), Some(audio_id));
        let link = &cut.detached_audio[&audio_id];
        assert_eq!(
            (
                link.video_id,
                link.stream_index,
                link.anchor_start_ms,
                link.anchor_end_ms
            ),
            (video, DEFAULT_AUDIO, CUT_A as u64, CUT_B as u64)
        );
        assert_eq!(cut.base, base.base);
        let render = |name: &str, timeline: &Timeline| -> Result<(Vec<u8>, Vec<u8>)> {
            let path = folder.join(format!("{name}.mp4"));
            render_with_settings(&tools, timeline, &path, &settings(fps), |_| {})
                .with_context(|| format!("actual {fps} fps {name} export"))?;
            Ok((
                decoded_video(&tools, &path, fps, picture_frame(END, fps))?,
                decoded_pcm(&tools, &path)?,
            ))
        };
        let (plain, plain_audio) = render("before", &base)?;
        for (index, frame) in plain.chunks_exact(VIDEO_BYTES).enumerate() {
            assert_eq!(
                code(frame)?,
                expected_picture_id(index, fps),
                "{fps} fps output frame {index}: original frame ID drift"
            );
        }
        let baseline_residual = verify_markers(&plain_audio, fps, false)?;
        let (detached, detached_audio) = render("detach only", &cut)?;
        assert!(
            detached == plain,
            "{fps} fps detach-only altered the decoded visual source"
        );
        assert!(
            detached_audio == plain_audio,
            "{fps} fps detach-only altered the decoded PCM"
        );

        let start = CUT_A - (MAIN_IN - J_IN) + OFFSET;
        cut.update_detached_audio(
            audio_id,
            J_IN as u64,
            L_OUT as u64,
            start as u64,
            EDITED_GAIN,
        )?;
        assert_eq!(cut.duration_ms(), base.duration_ms());
        assert_eq!(cut.video_spans(), base.video_spans());
        let (edited, edited_audio) = render("J lead plus L tail and independent offset", &cut)?;
        assert!(
            edited == plain,
            "{fps} fps sound editing altered the decoded visual source"
        );
        let edited_residual = verify_markers(&edited_audio, fps, true)?;
        assert_ne!(
            edited_audio, plain_audio,
            "{fps} fps audible edit produced no change"
        );
        assert_eq!(cut.base, base.base);

        if fps == 60 {
            let mut muted = cut.clone();
            muted.set_track_enabled(TrackKind::Audio, 1, false)?;
            let (muted_picture, muted_pcm) =
                render("edited lane muted without embedded audio returning", &muted)?;
            assert!(muted_picture == plain);
            assert!(
                muted_pcm.iter().all(|&b| b == 0),
                "muting a linked lane leaked the original embedded stream"
            );
        }
        cut.restore_source_audio(audio_id)?;
        assert_eq!(
            cut, base,
            "{fps} fps restore did not recover exact source edit"
        );
        let (restored, restored_audio) = render("restored", &cut)?;
        assert!(
            restored == plain && restored_audio == plain_audio,
            "{fps} fps restored picture/audio differs from original"
        );
        assert_eq!(
            fs::read(&source)?,
            source_before,
            "source file bytes changed during the job"
        );
        eprintln!(
            "{fps} fps: all native IDs and output packet/frame PTS exact, detach/restore identical {} decoded stereo samples; 3→5 chirps after J/L+offset, baseline/edited maximum residual {baseline_residual}/{edited_residual} samples",
            plain_audio.len() / 4
        );
    }
    Ok(())
}

#[test]
fn guards_reject_ambiguous_audio_source_and_transition_or_retime_without_mutating_the_cut(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let root = tempfile::tempdir()?;
    let (source, silent) = make_sources(&tools, root.path(), 60)?;
    let (clean, [first, video, silent_clip]) = timeline(&tools, &source, &silent)?;
    let mut no_audio = clean.clone();
    assert!(no_audio
        .detach_source_audio(silent_clip, DEFAULT_AUDIO, 1)
        .is_err());
    assert_eq!(no_audio, clean);

    for left in [first, video] {
        let mut with_seam = clean.clone();
        with_seam.set_transition(left, Some((TransitionKind::Dissolve, 185)))?;
        let original = with_seam.clone();
        assert!(with_seam
            .detach_source_audio(video, DEFAULT_AUDIO, 1)
            .is_err());
        assert_eq!(with_seam, original);
        let mut already_detached = clean.clone();
        already_detached.detach_source_audio(video, DEFAULT_AUDIO, 1)?;
        let original = already_detached.clone();
        assert!(already_detached
            .set_transition(left, Some((TransitionKind::Dissolve, 185)))
            .is_err());
        assert_eq!(already_detached, original);
    }
    let mut retimed = clean.clone();
    retimed.set_primary_retime(video, Retime::Forward { speed: 1.25 })?;
    let original = retimed.clone();
    assert!(retimed
        .detach_source_audio(video, DEFAULT_AUDIO, 1)
        .is_err());
    assert_eq!(retimed, original);

    let mut detached = clean.clone();
    let link = detached.detach_source_audio(video, DEFAULT_AUDIO, 1)?;
    let original = detached.clone();
    assert!(detached
        .detach_source_audio(video, DEFAULT_AUDIO, 0)
        .is_err());
    assert!(detached
        .set_primary_retime(video, Retime::Forward { speed: 1.25 })
        .is_err());
    assert!(
        detached
            .update_detached_audio(link, 0, SOURCE_MS as u64, 510, 0.57)
            .is_err(),
        "edit may not extend the picture canvas"
    );
    assert_eq!(detached, original);

    let mut occupied = clean.clone();
    occupied.audio.push(AudioClip {
        id: occupied.fresh_id()?,
        path: source.clone(),
        source_duration_ms: SOURCE_MS as u64,
        in_ms: 0,
        out_ms: 110,
        start_ms: 380,
        gain: 0.30,
        track: 1,
    });
    occupied.validate()?;
    // Initial extraction starts at 517 and does not collide. Moving the
    // J lead to 441 would overlap [380,490) on the same audio track.
    let mut adjacent = occupied.clone();
    let adjacent_link = adjacent.detach_source_audio(video, DEFAULT_AUDIO, 1)?;
    let adjacent_before = adjacent.clone();
    let overlap = adjacent
        .update_detached_audio(
            adjacent_link,
            J_IN as u64,
            L_OUT as u64,
            (CUT_A - (MAIN_IN - J_IN) + OFFSET) as u64,
            EDITED_GAIN,
        )
        .unwrap_err();
    ensure!(format!("{overlap:#}").contains("overlaps another item"));
    assert_eq!(adjacent, adjacent_before);
    occupied.audio[0].start_ms = 520;
    let blocked = occupied.clone();
    let overlap = occupied
        .detach_source_audio(video, DEFAULT_AUDIO, 1)
        .unwrap_err();
    ensure!(format!("{overlap:#}").contains("overlaps another item"));
    assert_eq!(occupied, blocked);
    // Time overlap in a different lane is legitimate and not rejected.
    occupied.detach_source_audio(video, DEFAULT_AUDIO, 0)?;

    let bad_render = |case: &str, cut: &Timeline| -> Result<()> {
        let path = root.path().join(format!("{case}.mp4"));
        ensure!(
            render_with_settings(&tools, cut, &path, &settings(60), |_| {}).is_err()
                && !path.exists(),
            "{case}: missing or changed actual audio must fail without publishing"
        );
        Ok(())
    };
    let mut wrong_stream = clean.clone();
    wrong_stream.detach_source_audio(video, 0, 1)?;
    bad_render("non-default saved absolute audio stream", &wrong_stream)?;
    let stored = root.path().join("temporarily moved original.mov");
    fs::rename(&source, &stored)?;
    bad_render("missing physical source", &detached)?;
    fs::copy(&silent, &source)?;
    bad_render("same path changed to video-only", &detached)?;
    assert_eq!(detached, original);
    Ok(())
}
