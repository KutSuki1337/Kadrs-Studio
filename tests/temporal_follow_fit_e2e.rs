use kadrs::{
    media::MediaTools,
    model::Media,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::request_for,
    temporal_follow_fit::analyze_temporal_follow,
    timeline::Timeline,
};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};
use tempfile::tempdir;

#[derive(Clone, Copy)]
enum Pattern {
    Moving([f64; 2]),
    Cut,
    Flat,
}

fn lattice(x: i32, y: i32, seed: u32) -> f64 {
    let mut z = seed ^ (x as u32).wrapping_mul(0xb68a_3923) ^ (y as u32).wrapping_mul(0x83ed_bc61);
    z = (z ^ (z >> 13)).wrapping_mul(0x2c81_b123);
    z = (z ^ (z >> 17)).wrapping_mul(0xaaf6_b911);
    f64::from((z ^ (z >> 15)) & 255)
}

fn texture(x: f64, y: f64, step: f64, seed: u32) -> f64 {
    let (x, y) = (x / step, y / step);
    let (col, row) = (x.floor() as i32, y.floor() as i32);
    let (u, v) = (x - f64::from(col), y - f64::from(row));
    let blend = |a, b, t| a * (1.0 - t) + b * t;
    blend(
        blend(lattice(col, row, seed), lattice(col + 1, row, seed), u),
        blend(
            lattice(col, row + 1, seed),
            lattice(col + 1, row + 1, seed),
            u,
        ),
        v,
    )
}

fn raster(buf: &mut [u8], dims: (u32, u32), native_time: f64, style: Pattern, seed: u32) {
    let (w, h) = dims;
    let (x_speed, y_speed, seed) = match style {
        Pattern::Moving([x, y]) => (x, y, seed),
        Pattern::Cut => (
            0.13,
            -0.09,
            if native_time >= 1.3833 {
                seed ^ 0xbc23_481f
            } else {
                seed
            },
        ),
        Pattern::Flat => {
            buf.fill(132);
            return;
        }
    };
    let (dx, dy) = (
        x_speed * native_time * f64::from(w),
        y_speed * native_time * f64::from(h),
    );
    for (i, v) in buf.iter_mut().enumerate() {
        let (x, y) = ((i % w as usize) as f64 - dx, (i / w as usize) as f64 - dy);
        *v = (22.0
            + 0.57 * texture(x, y, 4.4, seed)
            + 0.29 * texture(x + 0.19 * y, y, 12.1, seed ^ 0xaf51_13cb))
        .round() as u8;
    }
}

fn original(
    tools: &MediaTools,
    path: &Path,
    dims: (u32, u32),
    native_fps: u32,
    select: Option<&str>,
    style: Pattern,
    seed: u32,
) -> Media {
    let (w, h) = dims;
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-f",
        "rawvideo",
        "-pixel_format",
        "gray",
        "-video_size",
        &format!("{w}x{h}"),
        "-framerate",
        &native_fps.to_string(),
        "-i",
        "pipe:0",
    ]);
    if let Some(select) = select {
        command.args(["-vf", select]);
    }
    let mut ffmpeg = command
        .args([
            "-an",
            "-c:v",
            "ffv1",
            "-g",
            "1",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = ffmpeg.stdin.take().unwrap();
    let mut frame = vec![0; (w * h) as usize];
    for i in 0..(native_fps * 13 / 4) {
        raster(
            &mut frame,
            dims,
            f64::from(i) / f64::from(native_fps),
            style,
            seed,
        );
        stdin.write_all(&frame).unwrap();
    }
    drop(stdin);
    let result = ffmpeg.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "could not encode independent source: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    tools.probe(path).unwrap()
}

const TRIM_IN: u64 = 725;
const TRIM_OUT: u64 = 2800;
const STROKE_ID: u64 = 77;
const REF: u64 = 1450;
const DELAY: u64 = 375;
const ANCHOR: u64 = 885;

fn bristle(mode: TemporalMode) -> TemporalStroke {
    let (start_ms, end_ms) = match mode {
        TemporalMode::Freeze { .. } => (1275, 1675),
        TemporalMode::Delay { .. } => (1310, 1760),
        TemporalMode::ReverseFrames { .. }
        | TemporalMode::HalfSpeedFrames { .. }
        | TemporalMode::DoubleSpeedFrames { .. }
        | TemporalMode::FrameEcho { .. } => {
            unreachable!("legacy Follow fixture is Freeze/Delay only")
        }
    };
    TemporalStroke {
        id: STROKE_ID,
        start_ms,
        end_ms,
        mode,
        points: vec![
            BrushPoint { x: 0.45, y: 0.5 },
            BrushPoint { x: 0.53, y: 0.57 },
        ],
        radius: 0.075,
        feather: 0.33,
        strength: 0.86,
    }
}

fn edit(preceding: Media, target: Media, fps: u32, mode: TemporalMode) -> (Timeline, u64) {
    let mut t = Timeline::default();
    t.base.fps = fps;
    t.base.append(preceding).unwrap();
    t.base.trim(0, 118, 1139).unwrap();
    let clip = t.base.append(target).unwrap();
    t.base.trim(1, TRIM_IN, TRIM_OUT).unwrap();
    t.set_temporal_strokes(clip, vec![bristle(mode)]).unwrap();
    t.validate().unwrap();
    assert_eq!(t.video_spans()[1].start_ms, 1021);
    (t, clip)
}

fn close(measured: [f64; 2], velocity: [f64; 2], source_ms: f64, label: &str) {
    for (got, v) in measured.into_iter().zip(velocity) {
        let expected = (source_ms - REF as f64) * v / 1000.0;
        assert!(
            (got - expected).abs() < 0.0035,
            "{label}: {source_ms} ms expected {expected}, measured {got}"
        );
    }
}

#[test]
fn real_cfr_and_vfr_refit_trimmed_stroke_source_with_exact_current_and_legacy_donors() {
    let tools = MediaTools::discover()
        .expect("real FFmpeg and FFprobe needed for the analysis entry point");
    let dir = tempdir().unwrap();
    let cfr_path = dir.path().join("CFR 24 original.mkv");
    let vfr_path = dir.path().join("VFR portrait original.mkv");
    let cfr = original(
        &tools,
        &cfr_path,
        (320, 180),
        24,
        None,
        Pattern::Moving([0.14, -0.12]),
        812_278,
    );
    let vfr = original(
        &tools,
        &vfr_path,
        (144, 256),
        60,
        Some("select='not(eq(mod(n,4),2))'"),
        Pattern::Moving([-0.20, 0.17]),
        73_256,
    );
    let bytes_cfr = fs::read(&cfr_path).unwrap();
    let bytes_vfr = fs::read(&vfr_path).unwrap();
    let modes = [
        (
            TemporalMode::Freeze { anchor_ms: ANCHOR },
            &vfr,
            &cfr,
            [0.14, -0.12],
        ),
        (
            TemporalMode::Delay { delay_ms: DELAY },
            &cfr,
            &vfr,
            [-0.20, 0.17],
        ),
    ];
    for (mode, preceding, target, velocity) in modes {
        for fps in [24, 30, 60, 120] {
            let (timeline, id) = edit(preceding.clone(), target.clone(), fps, mode);
            let before = timeline.clone();
            let request = request_for(&timeline, id, STROKE_ID, REF).unwrap();
            let follow = analyze_temporal_follow(
                &tools,
                &timeline,
                id,
                STROKE_ID,
                REF,
                &AtomicBool::new(false),
            )
            .unwrap_or_else(|err| panic!("{mode:?} {fps} fps: {err:#}"));
            follow.validate().unwrap();
            assert_eq!(timeline, before);
            assert!(
                timeline.temporal_follow(id, STROKE_ID).is_none(),
                "analysis cannot attach its draft"
            );
            assert_eq!((follow.clip_id, follow.stroke_id), (id, STROKE_ID));
            assert_eq!((follow.trim_in_ms, follow.trim_out_ms), (TRIM_IN, TRIM_OUT));
            assert_eq!(
                (follow.stroke_start_ms, follow.stroke_end_ms),
                (bristle(mode).start_ms, bristle(mode).end_ms)
            );
            assert_eq!(
                (follow.reference_ms, follow.seek_ms, follow.window_ms),
                (REF, request.seek_ms, request.window_ms)
            );
            assert_eq!((follow.mode, follow.strength), (mode, 1.0));
            assert!(follow.matches_timeline(&timeline, id, STROKE_ID));
            assert!(follow.sources_match(&timeline.base.clips[1]));
            assert!(
                !follow.sources_match(&timeline.base.clips[0]),
                "own original only"
            );
            let s = follow.profile.similarity.as_ref().unwrap();
            assert!(s.translation_enabled && !s.zoom_enabled && !s.roll_enabled);
            let clock = s.source_clock.as_ref().unwrap();
            assert!(clock.first_pts >= 0 && clock.ticks.len() >= 5);
            assert!(follow.seek_ms > 0 && follow.window_ms <= 8000);
            assert_eq!(follow.source_offset_at_ms(REF).unwrap(), [0.0, 0.0]);
            assert!(
                follow.source_offset_at_ms(0).is_none(),
                "no extrapolation to unobserved source"
            );
            let current = fps as u64 * 3 / 4;
            let donor = match mode {
                TemporalMode::Freeze { .. } => ((ANCHOR - TRIM_IN) * u64::from(fps)) / 1000,
                TemporalMode::Delay { .. } => {
                    current.saturating_sub((DELAY * u64::from(fps)).div_ceil(1000))
                }
                TemporalMode::ReverseFrames { .. }
                | TemporalMode::HalfSpeedFrames { .. }
                | TemporalMode::DoubleSpeedFrames { .. }
                | TemporalMode::FrameEcho { .. } => {
                    unreachable!("legacy Follow fixture is Freeze/Delay only")
                }
            };
            for (label, k) in [("current", current), ("legacy donor", donor)] {
                // Independent exact programme mapping before testing
                // interpolation: do not quantize native frame time to ms.
                let source_ms = TRIM_IN as f64 + k as f64 * 1000.0 / f64::from(fps);
                close(
                    follow.source_offset_at_frame(fps, k).unwrap(),
                    velocity,
                    source_ms,
                    label,
                );
            }
            if matches!(mode, TemporalMode::Delay { .. }) {
                assert_eq!(follow.fit_height, 180);
                assert!((100..=103).contains(&follow.fit_width));
                let (low, high) = clock
                    .ticks
                    .windows(2)
                    .fold((u64::MAX, 0), |(low, high), p| {
                        let gap = p[1] - p[0];
                        (low.min(gap), high.max(gap))
                    });
                assert!(
                    (high - low) * u64::from(clock.time_base_num) * 1000
                        >= 6 * u64::from(clock.time_base_den),
                    "must test genuinely nonuniform source samples, {clock:?}"
                );
            } else {
                assert_eq!((follow.fit_width, follow.fit_height), (320, 180));
            }
            eprintln!(
                "{mode:?} {fps} fps observed seek={}, len={}, first={}/({}/{}), ticks={:?}",
                follow.seek_ms,
                follow.window_ms,
                clock.first_pts,
                clock.time_base_num,
                clock.time_base_den,
                clock.ticks
            );
        }
    }
    assert_eq!(fs::read(&cfr_path).unwrap(), bytes_cfr);
    assert_eq!(fs::read(&vfr_path).unwrap(), bytes_vfr);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn real_flat_cut_and_vfr_gap_reject_same_source_follow_without_any_timeline_mutation() {
    let tools = MediaTools::discover().expect("real FFmpeg required for refusal controls");
    let dir = tempdir().unwrap();
    let preceding = original(
        &tools,
        &dir.path().join("preceding.mkv"),
        (256, 144),
        24,
        None,
        Pattern::Moving([-0.19, 0.17]),
        419,
    );
    let mode = TemporalMode::Delay { delay_ms: DELAY };
    for (label, style, select) in [
        ("flat", Pattern::Flat, None),
        ("cut", Pattern::Cut, None),
        (
            "gap",
            Pattern::Moving([0.17, -0.11]),
            Some("select='not(between(t,1.08,1.43))'"),
        ),
    ] {
        let path = dir.path().join(format!("control-{label}.mkv"));
        let target = original(&tools, &path, (256, 144), 24, select, style, 529_032);
        let before_media = fs::read(&path).unwrap();
        let (t, clip_id) = edit(preceding.clone(), target.clone(), 60, mode);
        let before = t.clone();
        let error =
            analyze_temporal_follow(&tools, &t, clip_id, STROKE_ID, REF, &AtomicBool::new(false))
                .expect_err("control footage is not appropriate for same-source following");
        let reason = format!("{error:#}");
        assert!(
            reason.contains("did not have trustworthy source coverage"),
            "{label}: {reason}"
        );
        assert!(t.temporal_follow(clip_id, STROKE_ID).is_none());
        assert_eq!(t, before);
        assert_eq!(fs::read(&path).unwrap(), before_media);
        eprintln!("{label} refused: {reason}");

        let outside = analyze_temporal_follow(
            &tools,
            &t,
            clip_id,
            STROKE_ID,
            1111,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(
            !format!("{outside:#}").contains("Cannot decode"),
            "invalid reference must fail before media launch"
        );
        let unsupported = edit(preceding.clone(), target, 25, mode).0;
        let unsupported = analyze_temporal_follow(
            &tools,
            &unsupported,
            clip_id,
            STROKE_ID,
            REF,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(
            !format!("{unsupported:#}").contains("Cannot decode"),
            "unsupported project rate must fail before media launch"
        );
    }
    let error = analyze_temporal_follow(
        &tools,
        &Timeline::default(),
        1,
        STROKE_ID,
        REF,
        &AtomicBool::new(true),
    )
    .unwrap_err();
    assert!(error.to_string().contains("canceled"));
}
