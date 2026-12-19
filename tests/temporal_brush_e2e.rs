//! Production Temporal Brush through the same composer/AAC export as the app.
//! The authored test media couples color stages to oscillator frequencies, so
//! a frozen/late program region can be distinguished from actual A/V drift.

use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    grade::ColorGrade,
    impact::ImpactPulse,
    media::MediaTools,
    rhythm::BeatMarker,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

const W: usize = 128;
const H: usize = 72;
const SRC_FPS: usize = 120;
const RATE: usize = 48_000;
const DURATION: usize = 2_250;
const SAMPLES: usize = DURATION * RATE / 1_000;
const STAGE_Y: [u8; 6] = [31, 57, 98, 143, 191, 232];
const STAGE_HZ: [f64; 6] = [422.0, 622.0, 811.0, 1039.0, 1331.0, 1699.0];
const PRE: f64 = 471.0;
const POST: f64 = 1917.0;
const BED: f64 = 259.0;

#[derive(Clone, Copy)]
enum Picture {
    Pre,
    Stepped,
    Post,
}

impl Picture {
    fn spec(self, quarter: usize) -> (u8, f64) {
        match self {
            Self::Pre => (26, PRE),
            Self::Stepped => (STAGE_Y[quarter.min(5)], STAGE_HZ[quarter.min(5)]),
            Self::Post => (76, POST),
        }
    }
}

fn run(cmd: &mut Command) -> Output {
    let o = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        o.status.success(),
        "{cmd:?}: {}\n{}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    o
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    cmd
}

fn ffprobe(tools: &MediaTools, media: &Path, args: &[&str]) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = if sibling.is_file() {
        Command::new(sibling)
    } else {
        Command::new("ffprobe")
    };
    let data = run(cmd
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(media));
    serde_json::from_slice(&data.stdout).unwrap()
}

fn number(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected numeric ffprobe field, got {v}"))
}

fn wave(path: &Path, ms: usize, amp: f64, tone: impl Fn(usize) -> f64) {
    let samples = ms * RATE / 1000;
    let length = (samples * 4) as u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + length).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes()); // PCM L/R, not stereo container tags only.
    wav.extend(2u16.to_le_bytes());
    wav.extend((RATE as u32).to_le_bytes());
    wav.extend((RATE as u32 * 4).to_le_bytes());
    wav.extend(4u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(length.to_le_bytes());
    for i in 0..samples {
        for hz in [tone(i), tone(i) + 57.0] {
            let code = (amp * i16::MAX as f64 * (TAU * hz * i as f64 / RATE as f64).sin()) as i16;
            wav.extend(code.to_le_bytes());
        }
    }
    fs::write(path, wav).unwrap();
}

fn source(tools: &MediaTools, path: &Path, ms: usize, picture: Picture) {
    let pcm = path.with_extension("wav");
    wave(&pcm, ms, 0.19, |i| picture.spec(i / (RATE / 4)).1);
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "128x72",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(&pcm)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "12",
            "-bf",
            "0",
            "-threads:v",
            "2",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "alac",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut frame = vec![128u8; W * H * 3 / 2];
    let write = (|| {
        for n in 0..(ms * SRC_FPS / 1000) {
            frame[..W * H].fill(picture.spec(n / (SRC_FPS / 4)).0);
            // Preserved above all mask probes, visibly distinguishes native
            // source frames even when color and oscillator remain constant.
            for bit in 0..8 {
                let x = bit * 8 + 4;
                for y in 2..6 {
                    frame[y * W + x..y * W + x + 5].fill(if n & (1 << bit) != 0 {
                        182
                    } else {
                        41
                    });
                }
            }
            input.write_all(&frame)?;
        }
        Ok::<(), std::io::Error>(())
    })();
    drop(input);
    let status = child.wait_with_output().unwrap();
    assert!(
        write.is_ok() && status.status.success(),
        "write fixture {write:?}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn base(tools: &MediaTools, dir: &Path) -> (Timeline, u64) {
    let preceding = dir.join("preceding clip.mp4");
    let target = dir.join("stepped colours and tone programme 120 fps.mp4");
    let following = dir.join("following clip.mp4");
    let bed = dir.join("independent room tone.wav");
    source(tools, &preceding, 500, Picture::Pre);
    source(tools, &target, 1500, Picture::Stepped);
    source(tools, &following, 500, Picture::Post);
    wave(&bed, DURATION, 0.071, |_| BED);
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = 120;
    cut.append_video(tools.probe(&preceding).unwrap()).unwrap();
    let target_id = cut.append_video(tools.probe(&target).unwrap()).unwrap();
    let following_id = cut.append_video(tools.probe(&following).unwrap()).unwrap();
    cut.base.trim(1, 250, 1500).unwrap();
    cut.set_gap_before(following_id, 250).unwrap();
    cut.set_color_grade(
        target_id,
        ColorGrade {
            brightness: 0.035,
            contrast: 1.04,
            ..ColorGrade::default()
        },
    )
    .unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&bed).unwrap();
    let id = cut.fresh_id().unwrap();
    cut.audio.push(AudioClip {
        id,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: DURATION as u64,
        start_ms: 0,
        gain: 0.83,
        track: 0,
    });
    // Existing post-mix Impact plus inert guide metadata must survive either
    // renderer graph and the project round trip.
    cut.set_impact_pulses(vec![ImpactPulse {
        id: 90,
        peak_sample: 64_800,
        attack_samples: 2_400,
        hold_samples: 2_400,
        decay_samples: 4_800,
        intensity: 0.8,
        flash: 0.0,
        duck: 0.31,
    }])
    .unwrap();
    cut.set_beat_markers(vec![BeatMarker {
        id: 91,
        sample: 60_003,
    }])
    .unwrap();
    (cut, target_id)
}

fn stroke(id: u64, from: u64, to: u64, mode: TemporalMode, x: f32, y: f32) -> TemporalStroke {
    TemporalStroke {
        id,
        start_ms: from,
        end_ms: to,
        mode,
        points: vec![
            BrushPoint { x: x - 0.018, y },
            BrushPoint { x, y },
            BrushPoint { x: x + 0.02, y },
        ],
        radius: 0.17,
        feather: 0.62,
        strength: 1.0,
    }
}

fn render(tools: &MediaTools, project: &Timeline, path: &Path, fps: usize) {
    let settings = ExportSettings {
        fps: fps as u32,
        video_rate: VideoRate::Crf(12),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(project)
    };
    render_with_settings(tools, project, path, &settings, |_| {})
        .unwrap_or_else(|e| panic!("export {path:?}: {e:#}"));
}

fn clock(tools: &MediaTools, path: &Path, fps: usize) -> Vec<f64> {
    let info=ffprobe(tools,path,&[
        "-show_streams","-show_entries",
        "stream=codec_name,width,height,nb_frames,duration,r_frame_rate,sample_rate,channels,start_time",
    ]);
    let v = &info["streams"][0];
    let a = &info["streams"][1];
    let frames = DURATION * fps / 1000;
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["width"], W as u64);
    assert_eq!(v["height"], H as u64);
    assert_eq!(v["r_frame_rate"], format!("{fps}/1"));
    assert_eq!(number(&v["nb_frames"]) as usize, frames);
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["channels"], 2);
    assert_eq!(number(&a["sample_rate"]), RATE as f64);
    for stream in [a, v] {
        assert_eq!(number(&stream["start_time"]), 0.0);
        assert!((number(&stream["duration"]) - DURATION as f64 / 1000.0).abs() < 0.000002);
    }
    let frames_info = ffprobe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp_time",
        ],
    );
    let pts: Vec<_> = frames_info["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| number(&frame["best_effort_timestamp_time"]))
        .collect();
    assert_eq!(pts.len(), frames);
    for (n, &t) in pts.iter().enumerate() {
        assert!(
            (t - n as f64 / fps as f64).abs() < 0.000002,
            "{fps} fps frame {n}: {t}"
        );
    }
    pts
}

fn pcm(tools: &MediaTools, path: &Path) -> Vec<u8> {
    let data = run(ffmpeg(tools).arg("-i").arg(path).args([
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
    assert_eq!(data.len() % 8, 0);
    assert!((SAMPLES..SAMPLES + 1024).contains(&(data.len() / 8)));
    data
}

fn measure_tone(pcm: &[u8], ms: usize, hz: f64, ch: usize) -> f64 {
    let center = ms * RATE / 1000;
    let half = 960;
    let mut sin = 0.0;
    let mut cos = 0.0;
    for n in center - half..center + half {
        let i = n * 8 + ch * 4;
        let s = f32::from_le_bytes(pcm[i..i + 4].try_into().unwrap()) as f64;
        let phase = TAU * hz * n as f64 / RATE as f64;
        sin += s * phase.sin();
        cos += s * phase.cos();
    }
    sin.hypot(cos) / half as f64
}

fn check_audible_phase(audio: &[u8]) {
    // At global 1125/1375ms the video brush will sample other times in
    // different regions while the normal primary tone stays at 1039/1331 Hz.
    for (ms, hz) in [
        (250, PRE),
        (625, 622.0),
        (875, 811.0),
        (1125, 1039.0),
        (1375, 1331.0),
        (2000, POST),
    ] {
        for ch in 0..2 {
            let shift = ch as f64 * 57.0;
            let tone = measure_tone(audio, ms, hz + shift, ch);
            let earlier = measure_tone(audio, ms, STAGE_HZ[1] + shift, ch);
            assert!(tone>0.077 && (hz==STAGE_HZ[1] || earlier<tone*0.25),
                "decoded ch {ch} programme {ms}ms: expected {hz}Hz, tone {tone}, old-time amplitude {earlier}");
        }
    }
    // Through the explicit .25s video gap still hear the independent bed,
    // but no tone from the earlier or following primary clip.
    for ch in 0..2 {
        let shift = ch as f64 * 57.0;
        assert!(measure_tone(audio, 1625, BED + shift, ch) > 0.035);
        assert!(measure_tone(audio, 1625, 1331.0 + shift, ch) < 0.012);
        assert!(measure_tone(audio, 1625, POST + shift, ch) < 0.012);
    }
}

fn video(tools: &MediaTools, path: &Path, fps: usize) -> Vec<u8> {
    let raw = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "gray",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(raw.len(), DURATION * fps / 1000 * W * H);
    raw
}

fn frame(data: &[u8], ms: usize, fps: usize) -> &[u8] {
    let i = (ms * fps + 500) / 1000;
    &data[i * W * H..(i + 1) * W * H]
}
fn luma(frame: &[u8], x: usize, y: usize) -> f64 {
    let mut sum = 0u32;
    for j in y - 1..=y + 1 {
        for i in x - 1..=x + 1 {
            sum += u32::from(frame[j * W + i]);
        }
    }
    f64::from(sum) / 9.0
}

fn pictures(dry: &[u8], brushed: &[u8], fps: usize) {
    let at = |data, ms, x, y| luma(frame(data, ms, fps), x, y);
    let early = at(dry, 625, 15, 32);
    let mid = at(dry, 875, 15, 32);
    let late = at(dry, 1375, 15, 32);
    let original = at(dry, 1125, 15, 32);
    let actual = frame(brushed, 1125, fps);
    assert!(mid - early > 25.0 && late - original > 28.0 && original - early > 60.0);
    assert!(
        (luma(actual, 38, 30) - early).abs() < 4.0,
        "{fps} fps early Freeze core"
    );
    assert!(
        (at(brushed, 875, 90, 30) - early).abs() < 4.0,
        "{fps} fps delay clamp used the prior clip or the pre-trim source"
    );
    assert!(
        (at(brushed, 1375, 90, 30) - mid).abs() < 4.0,
        "{fps} fps later Delay core"
    );
    assert!(
        (luma(actual, 64, 55) - late).abs() < 4.0,
        "{fps} fps future Freeze anchor did not clamp to last visible source time after trim"
    );
    assert!(
        (luma(actual, 15, 32) - original).abs() < 3.0,
        "{fps} fps outside changed"
    );
    let intermediates = (19..38)
        .filter(|&x| {
            let p = luma(actual, x, 30);
            early + 0.15 * (original - early) < p && p < original - 0.15 * (original - early)
        })
        .count();
    assert!(
        intermediates >= 2,
        "{fps} fps no smooth feather band at Freeze edge"
    );
    for ms in [250, 625, 1625, 1875] {
        for (x, y) in [(38, 30), (64, 55), (90, 30), (15, 32)] {
            assert!((at(dry,ms,x,y)-at(brushed,ms,x,y)).abs()<3.0,
                "{fps} fps brush leaked across inactive window, timeline gap or clip boundary at {ms}ms");
        }
    }
    eprintln!(
        "{fps} fps brush bases {early:.1}/{mid:.1}/{original:.1}/{late:.1}; early core {:.1}, backward/in clamp {:.1}, post-trim anchor core {:.1}, feather transitions {intermediates} pixels",
        luma(actual,38,30),at(brushed,875,90,30),luma(actual,64,55)
    );
}

#[test]
fn temporal_brush_local_pixels_can_retime_but_programme_audio_and_pts_cannot() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe with x264, ALAC and AAC");
    let dir = tempdir().unwrap();
    let (mut original, id) = base(&tools, dir.path());
    let mut brushed = original.clone();
    let strokes = vec![
        stroke(
            100,
            600,
            1210,
            TemporalMode::Freeze { anchor_ms: 375 },
            0.30,
            0.42,
        ),
        stroke(
            101,
            550,
            1250,
            TemporalMode::Delay { delay_ms: 470 },
            0.70,
            0.42,
        ),
        stroke(
            102,
            850,
            1490,
            TemporalMode::Freeze { anchor_ms: 1480 },
            0.50,
            0.76,
        ),
    ];
    // These are absolute source positions. Trimming later shortens the
    // active interval and makes the third explicit Freeze anchor clamp,
    // without modifying that authored number on disk.
    brushed.set_temporal_strokes(id, strokes).unwrap();
    original.base.trim(1, 250, 1250).unwrap();
    brushed.base.trim(1, 250, 1250).unwrap();
    for cut in [&original, &brushed] {
        assert_eq!(cut.duration_ms(), DURATION as u64);
        cut.validate().unwrap();
    }
    let legacy = dir.path().join("legacy with no brush strokes.kadrs");
    let active = dir.path().join("brushed and cropped.kadrs");
    original.save(&legacy).unwrap();
    brushed.save(&active).unwrap();
    let legacy_json: Value = serde_json::from_slice(&fs::read(&legacy).unwrap()).unwrap();
    let active_json: Value = serde_json::from_slice(&fs::read(&active).unwrap()).unwrap();
    assert!(number(&active_json["version"]) > number(&legacy_json["version"]));
    let reopened = Timeline::load(&active).unwrap();
    assert_eq!(
        reopened, brushed,
        "round trip rewrote source-time strokes or existing effects"
    );
    assert_eq!(Timeline::load(&legacy).unwrap(), original);
    assert_eq!(reopened.base, original.base);
    assert_eq!(reopened.impact_pulses, original.impact_pulses);
    assert_eq!(reopened.beat_markers, original.beat_markers);
    for fps in [24, 60, 120] {
        let dry = dir.path().join(format!("legacy {fps}.mp4"));
        let work = dir.path().join(format!("brush {fps}.mp4"));
        render(&tools, &original, &dry, fps);
        render(&tools, &reopened, &work, fps);
        assert_eq!(
            clock(&tools, &dry, fps),
            clock(&tools, &work, fps),
            "brush changed exact output PTS"
        );
        let before = pcm(&tools, &dry);
        let after = pcm(&tools, &work);
        assert!(
            before == after,
            "brush changed any decoded AAC PCM at {fps} fps"
        );
        check_audible_phase(&after);
        pictures(&video(&tools, &dry, fps), &video(&tools, &work, fps), fps);
        eprintln!(
            "{fps} fps: {} frames identical PTS, {} byte-identical decoded stereo PCM bytes",
            fps * DURATION / 1000,
            after.len()
        );
    }
}

#[test]
fn first_real_freeze_carries_the_full_proved_709_signal_after_sampling() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe for native Freeze color proof");
    let dir = tempdir().unwrap();
    let tags = |item: &Value| {
        assert_eq!(item["color_range"], "tv");
        for name in ["color_space", "color_transfer", "color_primaries"] {
            assert_eq!(item[name], "bt709", "missing {name}: {item}");
        }
    };
    for fps in [24u64, 60, 120] {
        let media = dir.path().join(format!("proved-{fps}.mov"));
        run(ffmpeg(&tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "nullsrc=s=128x72:r={fps}:d=0.5,geq=lum='16+N*3':cb='64+N':cr='192-N',setsar=1"
                ),
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.25*sin(2*PI*701*t)|0.22*sin(2*PI*887*t):s=48000:d=0.5",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-bf",
                "0",
                "-crf",
                "0",
                "-vf",
                "setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
                "-video_track_timescale",
                "120000",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&media));
        let mut cut = Timeline::default();
        cut.base.width = W as u32;
        cut.base.height = H as u32;
        cut.base.fps = fps as u32;
        cut.append_video(kadrs::model::Media {
            path: media,
            duration_ms: 500,
            has_audio: true,
        })
        .unwrap();
        let id = cut.base.clips[0].id;
        let settings = ExportSettings {
            video_rate: VideoRate::Crf(0),
            ..ExportSettings::from_timeline(&cut)
        };
        let dry = dir.path().join(format!("dry-{fps}.mp4"));
        let live = dir.path().join(format!("first-effective-{fps}.mp4"));
        render_with_settings(&tools, &cut, &dry, &settings, |_| {}).unwrap();
        cut.set_temporal_strokes(
            id,
            vec![stroke(
                20,
                125,
                250,
                TemporalMode::Freeze { anchor_ms: 0 },
                0.5,
                0.5,
            )],
        )
        .unwrap();
        render_with_settings(&tools, &cut, &live, &settings, |_| {}).unwrap();
        let metadata = |path| {
            ffprobe(
                &tools,
                path,
                &[
                    "-select_streams",
                    "v:0",
                    "-show_streams",
                    "-show_frames",
                    "-show_entries",
                    "stream=time_base,color_range,color_space,color_transfer,color_primaries:frame=pts,color_range,color_space,color_transfer,color_primaries",
                ],
            )
        };
        let old = metadata(&dry);
        let got = metadata(&live);
        tags(&got["streams"][0]);
        let old_frames = old["frames"].as_array().unwrap();
        let got_frames = got["frames"].as_array().unwrap();
        let count = usize::try_from(fps / 2).unwrap();
        assert_eq!(got_frames.len(), count);
        assert_eq!(old_frames.len(), count);
        assert_eq!(got["streams"][0]["time_base"], old["streams"][0]["time_base"]);
        let (num, den) = got["streams"][0]["time_base"]
            .as_str()
            .unwrap()
            .split_once('/')
            .unwrap();
        let num = num.parse::<u64>().unwrap();
        let den = den.parse::<u64>().unwrap();
        for (i, (with_freeze, without)) in got_frames.iter().zip(old_frames).enumerate() {
            tags(with_freeze);
            assert_eq!(with_freeze["pts"], without["pts"]);
            assert_eq!(with_freeze["pts"].as_u64().unwrap() * num * fps, i as u64 * den);
        }
        let picture = |path: &Path| {
            run(ffmpeg(&tools).arg("-i").arg(path).args([
                "-map", "0:v:0", "-an", "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1",
            ]))
            .stdout
        };
        let before = picture(&dry);
        let after = picture(&live);
        let frame_bytes = W * H * 3 / 2;
        assert_eq!(after.len(), count * frame_bytes);
        assert_eq!(before.len(), after.len());
        let target = usize::try_from((fps * 125).div_ceil(1000)).unwrap();
        let y_mid = H / 2 * W + W / 2;
        let i = target * frame_bytes;
        assert_eq!(after[i + y_mid], before[y_mid], "physical donor at {fps}");
        assert_ne!(after[i + y_mid], before[i + y_mid], "the Freeze must really render");
        assert_eq!(after[i], before[i], "luma outside the paint");
        let last = (count - 1) * frame_bytes;
        assert_eq!(after[last..], before[last..], "all planes after the interval");
        let audio = |path: &Path| {
            run(ffmpeg(&tools).arg("-i").arg(path).args([
                "-map", "0:a:0", "-vn", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1",
            ]))
            .stdout
        };
        let a = audio(&live);
        assert!(a.len() >= 24_000 * 4 && a.iter().any(|&v| v != 0));
        assert_eq!(a, audio(&dry), "numerical stereo PCM equality");
    }
}
