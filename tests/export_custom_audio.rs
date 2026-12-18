//! Real MKV -> MP4 clock, AAC and legacy-compatibility checks through the public exporter.
use kadrs::{
    compose::{render, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};
use tempfile::TempDir;

const RATE: usize = 48_000;
const SOURCE_FPS: usize = 120;
const SOURCE_SAMPLES_PER_FRAME: usize = RATE / SOURCE_FPS;
const TRIM_IN: u64 = 125;
const TRIM_OUT: u64 = 1375;
const LEADING_GAP: u64 = 171;
const FLASH_STARTS: [usize; 2] = [76, 135];
const FLASH_ENDS: [usize; 2] = [89, 146];
const LEFT_HZ: f64 = 937.0;
const RIGHT_HZ: f64 = 1679.0;
static SERIAL: Mutex<()> = Mutex::new(());

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|error| panic!("start {cmd:?}: {error}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn ffprobe(tools: &MediaTools) -> Command {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    let bin = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    let mut cmd = Command::new(bin);
    cmd.args(["-v", "error", "-of", "json"]);
    cmd
}

fn json(cmd: &mut Command) -> Value {
    serde_json::from_slice(&run(cmd).stdout).expect("ffprobe returned JSON")
}

fn integer(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected integer, got {value}"))
}

fn authored(tools: &MediaTools, dir: &Path) -> (Timeline, PathBuf, PathBuf) {
    let pcm = dir.join("stereo-source.s16le");
    let mut raw = Vec::with_capacity(RATE * 6);
    let mut state = 0x0b29_69f2_u32;
    let mut noise = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        f64::from(state >> 16) / 32768.0 - 1.0
    };
    for i in 0..(RATE * 3 / 2) {
        let marked = (0..FLASH_STARTS.len()).any(|j| {
            (FLASH_STARTS[j] * SOURCE_SAMPLES_PER_FRAME..FLASH_ENDS[j] * SOURCE_SAMPLES_PER_FRAME)
                .contains(&i)
        });
        let t = i as f64 / RATE as f64;
        // Low-level deterministic stereo background makes the 64 vs 192 kb/s
        // rate targets observably different without hiding the two markers.
        for (hz, level) in [(LEFT_HZ, 0.52), (RIGHT_HZ, 0.38)] {
            let x = 0.035 * noise()
                + if marked {
                    level * (std::f64::consts::TAU * hz * t).sin()
                } else {
                    0.0
                };
            raw.extend_from_slice(&((x * 32767.0) as i16).to_le_bytes());
        }
    }
    fs::write(&pcm, raw).unwrap();
    let source = dir.join("Source # окна.mkv");
    let flashes = format!(
        "color=black:s=96x54:r={SOURCE_FPS}:d=1.5,drawbox=color=white:thickness=fill:enable='between(n,{},{})+between(n,{},{})'",
        FLASH_STARTS[0], FLASH_ENDS[0] - 1, FLASH_STARTS[1], FLASH_ENDS[1] - 1
    );
    run(ffmpeg(tools)
        .args([
            "-f", "lavfi", "-i", &flashes, "-f", "s16le", "-ar", "48000", "-ac", "2", "-i",
        ])
        .arg(&pcm)
        .args(["-c:v", "ffv1", "-threads:v", "1", "-c:a", "pcm_s16le"])
        .arg(&source));
    let mut timeline = Timeline::default();
    (timeline.base.width, timeline.base.height, timeline.base.fps) = (96, 54, 29);
    let id = timeline
        .append_video(tools.probe(&source).expect("probe synchronized fixture"))
        .unwrap();
    timeline.base.clips[0].in_ms = TRIM_IN;
    timeline.base.clips[0].out_ms = TRIM_OUT;
    timeline.set_gap_before(id, LEADING_GAP).unwrap();
    let project = dir.join("Authored # clock.kadrs");
    timeline.save(&project).unwrap();
    let persisted: Value = serde_json::from_slice(&fs::read(&project).unwrap()).unwrap();
    assert_eq!(persisted["version"], 10);
    assert!(persisted["timeline"].get("export_settings").is_none());
    (Timeline::load(&project).unwrap(), project, source)
}

fn exact_stream_clocks(
    tools: &MediaTools,
    out: &Path,
    width: u32,
    height: u32,
    fps: u32,
) -> (usize, usize, u64) {
    let expected_frames = ((LEADING_GAP + TRIM_OUT - TRIM_IN) * u64::from(fps) + 500) / 1000;
    let expected_samples = (expected_frames * RATE as u64 + u64::from(fps) / 2) / u64::from(fps);
    let description = json(ffprobe(tools).args([
        "-show_entries", "stream=codec_type,codec_name,width,height,pix_fmt,r_frame_rate,avg_frame_rate,time_base,start_pts,duration_ts,nb_frames,sample_rate,channels",
    ]).arg(out));
    let streams = description["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
    let a = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["pix_fmt"], "yuv420p");
    assert_eq!(integer(&v["width"]), i64::from(width));
    assert_eq!(integer(&v["height"]), i64::from(height));
    assert_eq!(v["avg_frame_rate"], format!("{fps}/1"));
    assert_eq!(v["time_base"], format!("1/{fps}"));
    assert_eq!(integer(&v["start_pts"]), 0);
    assert_eq!(integer(&v["nb_frames"]), expected_frames as i64);
    assert_eq!(integer(&v["duration_ts"]), expected_frames as i64);
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(integer(&a["sample_rate"]), RATE as i64);
    assert_eq!(integer(&a["channels"]), 2);
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(integer(&a["start_pts"]), 0);
    assert_eq!(integer(&a["duration_ts"]), expected_samples as i64);

    let picture_pts = json(
        ffprobe(tools)
            .args([
                "-select_streams",
                "v:0",
                "-show_entries",
                "frame=best_effort_timestamp",
            ])
            .arg(out),
    );
    let picture_frames = picture_pts["frames"].as_array().unwrap();
    assert_eq!(picture_frames.len(), expected_frames as usize);
    for (i, frame) in picture_frames.iter().enumerate() {
        assert_eq!(integer(&frame["best_effort_timestamp"]), i as i64);
    }
    let sound_pts = json(
        ffprobe(tools)
            .args([
                "-select_streams",
                "a:0",
                "-show_entries",
                "frame=best_effort_timestamp,nb_samples",
            ])
            .arg(out),
    );
    let sound_frames = sound_pts["frames"].as_array().unwrap();
    let mut pos = 0;
    for frame in sound_frames {
        assert_eq!(integer(&frame["best_effort_timestamp"]), pos);
        pos += integer(&frame["nb_samples"]);
    }
    // Last AAC coded frame can contain trailing decoder padding. It is not
    // counted in the MP4 stream's authored duration (checked exactly above).
    assert!((expected_samples as i64..expected_samples as i64 + 1024).contains(&pos));

    let encoded = json(
        ffprobe(tools)
            .args([
                "-select_streams",
                "a:0",
                "-show_packets",
                "-show_entries",
                "packet=pts,size:packet_side_data=side_data_type,skip_samples",
            ])
            .arg(out),
    );
    let packets = encoded["packets"].as_array().unwrap();
    let first = &packets[0];
    let priming = first["side_data_list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|side| side["side_data_type"] == "Skip Samples")
        .expect("AAC priming is represented in MP4");
    let skip = integer(&priming["skip_samples"]);
    assert!(skip > 0);
    assert_eq!(integer(&first["pts"]) + skip, 0);
    assert_eq!(integer(&packets[1]["pts"]), 0);
    let audio_bytes = packets.iter().map(|p| integer(&p["size"]) as u64).sum();
    (
        expected_frames as usize,
        expected_samples as usize,
        audio_bytes,
    )
}

fn decoded_markers(
    tools: &MediaTools,
    out: &Path,
    width: u32,
    height: u32,
    frame_count: usize,
    sample_count: usize,
) -> (Vec<usize>, Vec<[f32; 2]>) {
    let y = run(ffmpeg(tools).args(["-i"]).arg(out).args([
        "-map",
        "0:v:0",
        "-an",
        "-threads:v",
        "1",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "gray",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    let area = width as usize * height as usize;
    assert_eq!(y.len(), frame_count * area);
    let mut flashes = Vec::new();
    let mut lit = false;
    for (i, frame) in y.chunks_exact(area).enumerate() {
        let this = frame[area / 2 + width as usize / 2] > 170;
        if this && !lit {
            flashes.push(i);
        }
        lit = this;
    }
    assert_eq!(flashes.len(), FLASH_STARTS.len());
    // Do not request remix or resampling: check the real decoded time grid.
    let bytes = run(ffmpeg(tools).args(["-i"]).arg(out).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(bytes.len() % 8, 0);
    let stereo: Vec<_> = bytes
        .chunks_exact(8)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect();
    assert!((sample_count..sample_count + 1024).contains(&stereo.len()));
    assert!(stereo[..(RATE / 10)]
        .iter()
        .all(|p| p[0].abs() < 0.001 && p[1].abs() < 0.001));
    (flashes, stereo)
}

fn channel_amplitude(segment: &[[f32; 2]], ch: usize, hz: f64) -> f64 {
    let (a, b) = segment
        .iter()
        .enumerate()
        .fold((0.0_f64, 0.0_f64), |(a, b), (i, p)| {
            let phase = std::f64::consts::TAU * hz * i as f64 / RATE as f64;
            let x = f64::from(p[ch]);
            (a + x * phase.cos(), b + x * phase.sin())
        });
    2.0 * a.hypot(b) / segment.len() as f64
}

fn check_marker_timing(for_fps: u32, flashes: &[usize], pcm: &[[f32; 2]]) -> Vec<f64> {
    let fps = f64::from(for_fps);
    let leading_frames = (LEADING_GAP * u64::from(for_fps) + 500) / 1000;
    let clip_zero = leading_frames as f64 / fps;
    let mut recovered_local = Vec::new();
    for (&source_frame, &out_frame) in FLASH_STARTS.iter().zip(flashes) {
        let expected =
            clip_zero + source_frame as f64 / SOURCE_FPS as f64 - TRIM_IN as f64 / 1000.0;
        let expected_sample = (expected * RATE as f64).round() as usize;
        let video = out_frame as f64 / fps;
        let first = expected_sample.saturating_sub(RATE / 20);
        let last = expected_sample + RATE / 20;
        let n = RATE / 250; // four-ms RMS, half-ms hop
        let onset = (first..last)
            .step_by(RATE / 2000)
            .find(|&at| {
                let power: f32 =
                    pcm[at..at + n].iter().map(|p| p[0] * p[0]).sum::<f32>() / n as f32;
                power.sqrt() >= 0.19
            })
            .expect("left sound marker crosses RMS threshold")
            + n / 2;
        let audio = onset as f64 / RATE as f64;
        eprintln!(
            "{for_fps} fps: expected {:7.3} ms, video {:7.3} ms, AAC {:7.3} ms, A/V Δ {:+.3} ms",
            expected * 1000.0,
            video * 1000.0,
            audio * 1000.0,
            (audio - video) * 1000.0
        );
        assert!(
            (audio - expected).abs() <= 0.010,
            "audio marker shifted on the PCM clock"
        );
        assert!(
            (video - expected).abs() <= 1.0 / fps + 0.003,
            "picture marker shifted more than a CFR step"
        );
        assert!(
            (video - audio).abs() <= 1.0 / fps + 0.010,
            "video and audio markers no longer agree"
        );
        let segment = &pcm[expected_sample + RATE / 50..expected_sample + RATE / 20];
        let left = channel_amplitude(segment, 0, LEFT_HZ);
        let right = channel_amplitude(segment, 1, RIGHT_HZ);
        assert!(
            left > 0.34 && right > 0.22,
            "stereo tone missing: {left} / {right}"
        );
        assert!(channel_amplitude(segment, 0, RIGHT_HZ) < 0.07);
        assert!(channel_amplitude(segment, 1, LEFT_HZ) < 0.07);
        recovered_local.push(audio - clip_zero);
    }
    recovered_local
}

#[test]
fn legacy_defaults_are_byte_identical_to_explicit_and_never_edited() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe required for export integration");
    let dir = TempDir::new().unwrap();
    let (timeline, project, source) = authored(&tools, dir.path());
    let old_project = fs::read(&project).unwrap();
    let old_source = fs::read(&source).unwrap();
    let settings = ExportSettings::from_timeline(&timeline);
    assert_eq!(
        (settings.width, settings.height, settings.fps),
        (96, 54, 29)
    );
    assert!(matches!(settings.video_rate, VideoRate::Crf(17)));
    assert_eq!(settings.audio_kbps, 192);
    let old = dir.path().join("legacy.mp4");
    let explicit = dir.path().join("explicit-default.mp4");
    render(&tools, &timeline, &old, |_| {}).unwrap();
    render_with_settings(&tools, &timeline, &explicit, &settings, |_| {}).unwrap();
    assert_eq!(fs::read(old).unwrap(), fs::read(explicit).unwrap());
    assert_eq!(fs::read(project).unwrap(), old_project);
    assert_eq!(fs::read(source).unwrap(), old_source);
}

#[test]
fn different_resolution_high_fps_and_aac_rate_keep_authored_picture_sound_in_sync() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe required for export integration");
    let dir = TempDir::new().unwrap();
    let (timeline, project, source) = authored(&tools, dir.path());
    let old_project = fs::read(&project).unwrap();
    let old_source = fs::read(&source).unwrap();
    let original = timeline.clone();
    let default = ExportSettings::from_timeline(&timeline);
    let custom = ExportSettings {
        width: 144,
        height: 80,
        fps: 119,
        video_rate: VideoRate::TargetKbps(900),
        audio_kbps: 64,
    };
    let mut measured = Vec::new();
    for (name, settings) in [("29 fps default", default), ("119 fps custom", custom)] {
        let out = dir.path().join(format!("{name}.mp4"));
        render_with_settings(&tools, &timeline, &out, &settings, |_| {})
            .unwrap_or_else(|err| panic!("{name}: {err:#}"));
        let (n, audio, bytes) =
            exact_stream_clocks(&tools, &out, settings.width, settings.height, settings.fps);
        let (flashes, pcm) =
            decoded_markers(&tools, &out, settings.width, settings.height, n, audio);
        measured.push((check_marker_timing(settings.fps, &flashes, &pcm), bytes));
    }
    for (&old, &new) in measured[0].0.iter().zip(&measured[1].0) {
        assert!(
            (old - new).abs() <= 0.010,
            "the content shifted when only export settings changed"
        );
    }
    eprintln!(
        "AAC packet bytes: 192k legacy {}, 64k custom {}",
        measured[0].1, measured[1].1
    );
    assert!(
        measured[1].1 < measured[0].1,
        "lower target should use fewer coded AAC bytes on this fixture (not exact CBR)"
    );
    assert_eq!(timeline, original);
    assert_eq!(fs::read(project).unwrap(), old_project);
    assert_eq!(fs::read(source).unwrap(), old_source);
}
