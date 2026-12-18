//! Actual shared Temporal Brush programme prepass with independent donor,
//! mask and aspect-fit oracles. Decoded source tracking is tested separately.
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    motion_dna::{
        MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample,
    },
    motion_transition::SourceStamp,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::{request_for, TemporalFollow},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const W: usize = 160;
const H: usize = 96;
const SOURCE_W: usize = 128;
const AREA: usize = W * H;
const FRAME: usize = AREA * 3 / 2;
const TRIM: u64 = 250;
const OUT: u64 = 1750;
const REF: u64 = 1000;
const SKIP: u64 = 217;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-v", "error", "-filter_threads", "1", "-threads", "1"]);
    cmd
}

fn run(command: &mut Command) -> Vec<u8> {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{command:?}: {error}"));
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn displaced(t: f64) -> [i32; 2] {
    [
        ((t - 1.0) * 72.0).round() as i32,
        ((t - 1.0) * -24.0).round() as i32,
    ]
}

fn make_original(tools: &MediaTools, path: &Path, fps: u32) {
    let mut command = ffmpeg(tools);
    let mut child = command
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "128x96",
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=exprs='0.12*sin(2*PI*431*t)|0.18*sin(2*PI*719*t)':s=48000:d=2:c=stereo",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-c:a",
            "aac",
            "-video_track_timescale",
            &fps.to_string(),
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut data = vec![128_u8; SOURCE_W * H * 3 / 2];
    for n in 0..2 * fps {
        let [dx, dy] = displaced(f64::from(n) / f64::from(fps));
        for (p, code) in data[..SOURCE_W * H].iter_mut().enumerate() {
            let (x, y) = ((p % SOURCE_W) as i32, (p / SOURCE_W) as i32);
            let xx = x - (49 + dx); // actual moved feature (canvas x=65 at REF).
            let yy = y - (59 + dy);
            *code = if xx.abs() < 10 && yy.abs() < 10 {
                100 + ((n as i32 * 13 + xx * 3 + yy * 7).rem_euclid(127)) as u8
            } else {
                28 + ((x * 7 + y * 3 + n as i32 * 5).rem_euclid(107)) as u8
            };
        }
        input.write_all(&data).unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn brush(
    id: u64,
    start_ms: u64,
    end_ms: u64,
    x: f32,
    y: f32,
    mode: TemporalMode,
) -> TemporalStroke {
    TemporalStroke {
        id,
        start_ms,
        end_ms,
        mode,
        points: vec![BrushPoint {
            x: x / W as f32,
            y: y / H as f32,
        }],
        radius: 0.105,
        feather: 0.0,
        strength: 1.0,
    }
}

fn measured(cut: &Timeline, id: u64, stroke_id: u64) -> TemporalFollow {
    let request = request_for(cut, id, stroke_id, REF).unwrap();
    // Bounded exact source ticks at just over one 12Hz interval,
    // nonzero first PTS. Positions are exact dyadic fractions of
    // source fitted axes, independent of renderer/model interpolation.
    let first_pts = 240;
    let ticks = (0..)
        .map(|i| i * 4125)
        .take_while(|&p| first_pts as u64 + p < request.window_ms * 48)
        .collect::<Vec<_>>();
    let profile = MotionProfile {
        samples: ticks
            .iter()
            .enumerate()
            .map(|(i, &tick)| MotionSample {
                at_ms: ((tick + 24) / 48) as u32,
                // 4125/48000 s = 11/128; source-normalized velocities
                // are 72/128 = 9/16 right and -24/96 = -1/4 down.
                x: i as f32 * 99.0 / 2048.0,
                y: -(i as f32) * 11.0 / 512.0,
                confidence: 1.0,
                quality: if i == 0 {
                    MotionQuality::Anchor
                } else {
                    MotionQuality::Measured
                },
            })
            .collect(),
        similarity: Some(MotionSimilarity {
            samples: vec![
                SimilaritySample {
                    log2_zoom: 0.0,
                    roll_deg: 0.0
                };
                ticks.len()
            ],
            translation_enabled: true,
            zoom_enabled: false,
            roll_enabled: false,
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 48_000,
                first_pts,
                ticks,
            }),
        }),
    };
    TemporalFollow {
        clip_id: id,
        stroke_id,
        trim_in_ms: request.clip.in_ms,
        trim_out_ms: request.clip.out_ms,
        stroke_start_ms: request.stroke.start_ms,
        stroke_end_ms: request.stroke.end_ms,
        mode: request.stroke.mode,
        reference_ms: REF,
        seek_ms: request.seek_ms,
        window_ms: request.window_ms,
        fit_width: 240,
        fit_height: 180,
        profile,
        source: SourceStamp::read(&request.clip.media.path).unwrap(),
        strength: 1.0,
    }
}

fn setup(tools: &MediaTools, dir: &Path, fps: u32) -> (Timeline, Timeline, Timeline, u64) {
    let media = dir.join(format!("original-4-by-3-{fps}.mp4"));
    make_original(tools, &media, fps);
    let mut untouched = Timeline::default();
    untouched.base.width = W as u32;
    untouched.base.height = H as u32;
    untouched.base.fps = fps;
    let id = untouched
        .append_video(tools.probe(&media).unwrap())
        .unwrap();
    untouched.trim_video(0, TRIM, OUT).unwrap();
    let mut stationary = untouched.clone();
    stationary
        .set_temporal_strokes(
            id,
            vec![
                brush(
                    1,
                    750,
                    1250,
                    65.0,
                    59.0,
                    TemporalMode::Freeze { anchor_ms: 500 },
                ),
                brush(
                    2,
                    900,
                    1400,
                    3.0,
                    11.0,
                    TemporalMode::Delay { delay_ms: SKIP },
                ),
            ],
        )
        .unwrap();
    let mut tracked = stationary.clone();
    for sid in [1, 2] {
        tracked
            .set_temporal_follow(id, sid, Some(measured(&stationary, id, sid)))
            .unwrap();
    }
    (untouched, stationary, tracked, id)
}

fn settings(cut: &Timeline) -> ExportSettings {
    ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(cut)
    }
}

fn render(tools: &MediaTools, cut: &Timeline, out: &Path, settings: ExportSettings) {
    render_with_settings(tools, cut, out, &settings, |_| {})
        .unwrap_or_else(|e| panic!("{out:?}: {e:#}"));
}

fn read(tools: &MediaTools, path: &Path, video: bool) -> Vec<u8> {
    let mut cmd = ffmpeg(tools);
    cmd.arg("-i").arg(path);
    if video {
        cmd.args([
            "-map",
            "0:v:0",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
        ]);
    } else {
        cmd.args(["-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "f32le"]);
    }
    run(cmd.arg("pipe:1"))
}

fn clocks(tools: &MediaTools, path: &Path, fps: u32) {
    let ffprobe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let out = run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,duration_ts:frame=media_type,best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path));
    let json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(json["streams"][0]["duration_ts"], fps * 3 / 2);
    assert_eq!(json["streams"][1]["time_base"], "1/48000");
    assert_eq!(json["streams"][1]["duration_ts"], 72_000);
    let frames = json["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["media_type"] == "video")
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), fps as usize * 3 / 2);
    for (i, item) in frames.into_iter().enumerate() {
        assert_eq!(item["best_effort_timestamp"], i);
    }
}

fn oracle(
    old: &[u8],
    fps: u32,
    n: usize,
    strokes: &[TemporalStroke],
    follow: bool,
) -> (Vec<u8>, usize, usize, bool) {
    let mut frame = old[n * FRAME..(n + 1) * FRAME].to_vec();
    let delay_frames = (SKIP * u64::from(fps)).div_ceil(1_000) as usize;
    let origin = TRIM as f64 / 1_000.0;
    let time = |i| origin + i as f64 / f64::from(fps);
    let mut painted = 0;
    let mut clipped = 0;
    let mut active = false;
    let contains =
        |start, end| (usize::try_from(start).unwrap()..usize::try_from(end).unwrap()).contains(&n);
    for stroke in strokes {
        let frame_ceil = |ms: u64| (ms * u64::from(fps)).div_ceil(1_000);
        if !contains(
            frame_ceil(stroke.start_ms - TRIM),
            frame_ceil(stroke.end_ms - TRIM),
        ) {
            continue;
        }
        active = true;
        let donor = if stroke.id == 1 {
            ((500 - TRIM) * u64::from(fps) / 1000) as usize
        } else {
            n.saturating_sub(delay_frames)
        };
        let (now, then) = if follow {
            (displaced(time(n)), displaced(time(donor)))
        } else {
            ([0; 2], [0; 2])
        };
        let cx = f64::from(stroke.points[0].x) * W as f64 - 0.5;
        let cy = f64::from(stroke.points[0].y) * H as f64 - 0.5;
        let rr = (f64::from(stroke.radius) * H as f64).powi(2);
        let fetch = |x: i32, y: i32| {
            ((0..W as i32).contains(&x) && (0..H as i32).contains(&y))
                .then_some(y as i64 * W as i64 + x as i64)
        };
        for yr in 0..H {
            for xr in 0..W {
                if (xr as f64 - cx).powi(2) + (yr as f64 - cy).powi(2) > rr {
                    continue;
                }
                let Some(dst) = fetch(xr as i32 + now[0], yr as i32 + now[1]) else {
                    continue;
                };
                let Some(src) = fetch(xr as i32 + then[0], yr as i32 + then[1]) else {
                    clipped += 1;
                    continue;
                };
                frame[dst as usize] = old[donor * FRAME + src as usize];
                painted += 1;
            }
        }
    }
    (frame, painted, clipped, active)
}

#[test]
fn actual_freeze_delay_follow_shifts_mask_and_original_donor_at_24_60_120() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    for fps in [24, 60, 120] {
        let (original, stationary, tracked, id) = setup(&tools, dir.path(), fps);
        let dry = dir.path().join(format!("unpainted-{fps}.mp4"));
        let fixed = dir.path().join(format!("fixed-mask-{fps}.mp4"));
        let moving = dir.path().join(format!("moving-mask-{fps}.mp4"));
        for (snapshot, output) in [
            (&original, &dry),
            (&stationary, &fixed),
            (&tracked, &moving),
        ] {
            render(&tools, snapshot, output, settings(snapshot));
        }
        clocks(&tools, &fixed, fps);
        clocks(&tools, &moving, fps);
        let audio = read(&tools, &dry, false);
        assert!(audio.len() >= 72_000 * 8 && audio.iter().any(|&p| p != 0));
        assert_eq!(audio, read(&tools, &fixed, false));
        assert_eq!(audio, read(&tools, &moving, false));
        let original = read(&tools, &dry, true);
        let legacy = read(&tools, &fixed, true);
        let followed = read(&tools, &moving, true);
        assert_eq!(original.len(), (fps as usize * 3 / 2) * FRAME);
        assert_eq!(legacy.len(), original.len());
        assert_eq!(followed.len(), original.len());
        let mut changed = 0;
        let mut clipped = 0;
        let mut painted = 0;
        for (n, (a, b)) in legacy
            .chunks_exact(FRAME)
            .zip(followed.chunks_exact(FRAME))
            .enumerate()
        {
            let strokes = stationary.temporal_strokes_for(id);
            let (static_ref, _, _, active) = oracle(&original, fps, n, strokes, false);
            let (moving_ref, p, o, _) = oracle(&original, fps, n, strokes, true);
            assert!(
                a == static_ref,
                "old stationary coordinates mismatch at {fps}/{n}"
            );
            assert!(
                b == moving_ref,
                "independent compensated donor/mask mismatch at {fps}/{n}: first mismatch {:?}",
                b.iter().zip(moving_ref).position(|(x, y)| *x != y)
            );
            if !active {
                assert_eq!(b, &original[n * FRAME..(n + 1) * FRAME]);
            }
            changed += usize::from(a != b);
            clipped += o;
            painted += p;
        }
        assert!(changed > fps as usize / 3 && clipped > 0 && painted > 200);
        eprintln!("{fps} fps: {changed} changed frames, {painted} independently matched donor samples, {clipped} clipped donor coordinates; identical decoded stereo");
    }
}

fn append_free(path: &Path) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(b"\0\0\0\x10freeCONTENTS").unwrap();
    file.sync_all().unwrap();
}

#[test]
fn static_and_stale_follow_are_exact_and_observed_mutation_is_no_clobber() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let (_, stationary, tracked, id) = setup(&tools, dir.path(), 24);
    let export = settings(&stationary);
    let reference = dir.path().join("stationary.mp4");
    render(&tools, &stationary, &reference, export);
    let expected = fs::read(reference).unwrap();

    let mut zero = tracked.clone();
    for sid in [1, 2] {
        let mut binding = zero.temporal_follow(id, sid).unwrap().clone();
        binding.strength = 0.0;
        zero.set_temporal_follow(id, sid, Some(binding)).unwrap();
    }
    let target = dir.path().join("zero.mp4");
    render(&tools, &zero, &target, export);
    assert_eq!(expected, fs::read(target).unwrap());

    let mut wrong = tracked.clone();
    wrong.base.fps = 29;
    let target = dir.path().join("unsupported-project-fps.mp4");
    render(&tools, &wrong, &target, export);
    assert_eq!(expected, fs::read(target).unwrap());

    let target = dir.path().join("must-not-publish.mp4");
    let mut changed = false;
    let original = &tracked.base.clips[0].media.path;
    let result = render_with_settings(&tools, &tracked, &target, &export, |progress| {
        if progress == 0.0 && !changed {
            append_free(original);
            changed = true;
        }
    });
    let error = result.unwrap_err();
    assert!(changed && !target.exists());
    assert!(
        format!("{error:#}").contains("Follow source changed during render"),
        "{error:#}"
    );

    let target = dir.path().join("stale-bounded-fingerprint.mp4");
    render(&tools, &tracked, &target, export);
    assert_eq!(expected, fs::read(target).unwrap());
}
