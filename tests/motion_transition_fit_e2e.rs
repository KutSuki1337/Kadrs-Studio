use kadrs::{
    foundation::graph::TransitionPreset,
    media::MediaTools,
    model::Media,
    motion_transition::review_pair,
    motion_transition_fit::analyze_motion_transition,
    timeline::{Timeline, TransitionKind},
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
enum Scene {
    Drift {
        vx: f64,
        vy: f64,
        change_before: f64,
    },
    Jitter,
    Flat,
    Cut,
    Roll,
}

fn hash(x: i32, y: i32, seed: u32) -> f64 {
    let z = (x as u32).wrapping_mul(2_848_167_591) ^ (y as u32).wrapping_mul(1_364_091_829) ^ seed;
    let z = (z ^ (z >> 13)).wrapping_mul(3_080_679_593);
    f64::from((z ^ (z >> 16)) & 255)
}

fn smooth_lattice(x: f64, y: f64, spacing: f64, seed: u32) -> f64 {
    let (x, y) = (x / spacing, y / spacing);
    let (i, j) = (x.floor() as i32, y.floor() as i32);
    let (u, v) = (x - f64::from(i), y - f64::from(j));
    let mix = |a, b, t| (1.0 - t) * a + t * b;
    mix(
        mix(hash(i, j, seed), hash(i + 1, j, seed), u),
        mix(hash(i, j + 1, seed), hash(i + 1, j + 1, seed), u),
        v,
    )
}

fn raster_pattern(frame: &mut [u8], w: u32, h: u32, t: f64, scene: Scene, salt: u32) {
    if matches!(scene, Scene::Flat) {
        frame.fill(118);
        return;
    }
    let (dx, dy) = match scene {
        Scene::Drift {
            vx,
            vy,
            change_before,
        } => {
            // Opposite/independent pre-window drift ensures testing just the
            // cropped media interval, not a whole-file linear approximation.
            let warmup = t.min(change_before);
            let valid = (t - change_before).max(0.0);
            (-0.19 * warmup + valid * vx, 0.12 * warmup + valid * vy)
        }
        Scene::Jitter => (t * 0.15 + 0.010 * (t * 13.0).sin(), -0.05 * t),
        Scene::Cut | Scene::Roll => (t * 0.13, -0.07 * t),
        Scene::Flat => unreachable!(),
    };
    let degrees = if matches!(scene, Scene::Roll) {
        6.0 * (t - 1.75).max(0.0)
    } else {
        0.0
    };
    let (sn, cs) = degrees.to_radians().sin_cos();
    let (center_x, center_y) = (f64::from(w - 1) * 0.5, f64::from(h - 1) * 0.5);
    let seed = salt
        ^ if matches!(scene, Scene::Cut) && t >= 2.17 {
            0x8127_391c
        } else {
            0
        };
    for (i, pixel) in frame.iter_mut().enumerate() {
        let x = (i % w as usize) as f64 - center_x - dx * f64::from(w);
        let y = (i / w as usize) as f64 - center_y - dy * f64::from(h);
        let (px, py) = (x * cs + y * sn, y * cs - x * sn);
        let noise = 0.56 * smooth_lattice(px, py, 3.8, seed)
            + 0.33 * smooth_lattice(px + py * 0.13, py, 12.7, seed ^ 0xa8c2_119d);
        *pixel = (17.0 + noise).round() as u8;
    }
}

fn media(
    tools: &MediaTools,
    path: &Path,
    dims: (u32, u32),
    native_fps: u32,
    select: Option<&str>,
    scene: Scene,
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
    if let Some(filter) = select {
        command.args(["-vf", filter]);
    }
    let mut process = command
        .args([
            "-an",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-g",
            "1",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = process.stdin.take().unwrap();
    let mut frame = vec![0; (w * h) as usize];
    for i in 0..(native_fps * 13 / 4) {
        raster_pattern(
            &mut frame,
            w,
            h,
            i as f64 / f64::from(native_fps),
            scene,
            seed,
        );
        pipe.write_all(&frame).unwrap();
    }
    drop(pipe);
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "source FFmpeg fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let m = tools.probe(path).unwrap();
    assert!(m.duration_ms >= 3_000 && !m.has_audio);
    m
}

fn timeline(a: Media, b: Media, fps: u32, graph: bool) -> (Timeline, u64, u64) {
    let mut t = Timeline::default();
    t.base.fps = fps;
    let a = t.base.append(a).unwrap();
    let b = t.base.append(b).unwrap();
    t.base.trim(0, 875, 2575).unwrap();
    t.base.trim(1, 1125, 2900).unwrap();
    if graph {
        t.set_transition_graph(a, 750, TransitionPreset::sweep())
            .unwrap();
    } else {
        t.set_transition(a, Some((TransitionKind::Dissolve, 750)))
            .unwrap();
    }
    t.validate().unwrap();
    (t, a, b)
}

fn close(actual: f32, expected: f64) {
    assert!(
        (f64::from(actual) - expected).abs() < 0.017,
        "expected {expected}, exact fitted {actual}"
    );
}

#[test]
fn actual_two_sides_use_cropped_cfr_vfr_pts_and_neither_edit_nor_guess_phase() {
    let tools = MediaTools::discover().expect("real local FFmpeg required by Twin Drift test");
    let dir = tempdir().unwrap();
    let ap = dir.path().join("A original 24.mkv");
    let bp = dir.path().join("B original portrait VFR.mkv");
    let a = media(
        &tools,
        &ap,
        (320, 180),
        24,
        None,
        Scene::Drift {
            vx: 0.16,
            vy: -0.11,
            change_before: 1.68,
        },
        19_112,
    );
    let b = media(
        &tools,
        &bp,
        (144, 256),
        60,
        Some("select='not(eq(mod(n,4),2))'"),
        Scene::Drift {
            vx: -0.23,
            vy: 0.19,
            change_before: 0.95,
        },
        11_225,
    );
    let a_bytes = fs::read(&ap).unwrap();
    let b_bytes = fs::read(&bp).unwrap();
    for fps in [24, 30, 60, 120] {
        let (timeline, left, right) = timeline(a.clone(), b.clone(), fps, true);
        let before = timeline.clone();
        let motion =
            analyze_motion_transition(&tools, &timeline, left, &AtomicBool::new(false)).unwrap();
        motion.validate().unwrap();
        assert_eq!(timeline, before);
        assert_eq!(
            (
                motion.fps,
                motion.overlap_ms,
                motion.strength,
                motion.phase_x,
                motion.phase_y
            ),
            (fps, 750, 1.0, 0.0, 0.0)
        );
        assert_eq!(
            (
                motion.a.clip_id,
                motion.a.in_ms,
                motion.a.out_ms,
                motion.a.seek_ms,
                motion.a.window_ms
            ),
            (left, 875, 2575, 1825, 750)
        );
        assert_eq!(
            (
                motion.b.clip_id,
                motion.b.in_ms,
                motion.b.out_ms,
                motion.b.seek_ms,
                motion.b.window_ms
            ),
            (right, 1125, 2900, 1125, 750)
        );
        assert_eq!((motion.a.fit_width, motion.a.fit_height), (320, 180));
        assert_eq!(motion.b.fit_height, 180);
        assert!((100..=103).contains(&motion.b.fit_width));
        close(motion.a.vx, 0.16);
        close(motion.a.vy, -0.11);
        close(motion.b.vx, -0.23);
        close(motion.b.vy, 0.19);
        assert!(motion.a.confidence >= 0.58 && motion.b.confidence >= 0.58);
        assert!(motion.a.residual < 0.008 && motion.b.residual < 0.012);
        assert!(motion.a.observed.first_pts >= 0);
        assert!(motion.b.observed.first_pts >= 0);
        let (low, high) =
            motion
                .b
                .observed
                .ticks
                .windows(2)
                .fold((u64::MAX, 0), |(low, high), pair| {
                    let dt = pair[1] - pair[0];
                    (low.min(dt), high.max(dt))
                });
        assert!(
            (high - low) * u64::from(motion.b.observed.time_base_num) * 1000
                >= 6 * u64::from(motion.b.observed.time_base_den),
            "Test must be true VFR, got {:?}",
            motion.b.observed
        );
        assert!(motion.sources_match(&review_pair(&timeline, left).unwrap()));
        eprintln!("{fps} fps: A=({:.5},{:.5}), c={:.3}, rms={:.6}, {}/{}, first={} ticks={:?}; B=({:.5},{:.5}), c={:.3}, rms={:.6}, {}/{}, first={} ticks={:?}",
            motion.a.vx,motion.a.vy,motion.a.confidence,motion.a.residual,
            motion.a.observed.time_base_num,motion.a.observed.time_base_den,motion.a.observed.first_pts,motion.a.observed.ticks,
            motion.b.vx,motion.b.vy,motion.b.confidence,motion.b.residual,
            motion.b.observed.time_base_num,motion.b.observed.time_base_den,motion.b.observed.first_pts,motion.b.observed.ticks,
        );
    }
    assert_eq!(fs::read(&ap).unwrap(), a_bytes);
    assert_eq!(fs::read(&bp).unwrap(), b_bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn true_flat_cut_long_gap_rotation_jitter_and_non_graph_are_refused_transactionally() {
    let tools = MediaTools::discover().expect("real local FFmpeg required by Twin Drift test");
    let dir = tempdir().unwrap();
    let b = media(
        &tools,
        &dir.path().join("B test.mkv"),
        (256, 144),
        24,
        None,
        Scene::Drift {
            vx: -0.14,
            vy: 0.18,
            change_before: 0.90,
        },
        18_225,
    );
    for (name, scene, select, expected) in [
        (
            "flat",
            Scene::Flat,
            None,
            vec!["unreliable motion evidence"],
        ),
        (
            "cut",
            Scene::Cut,
            None,
            vec!["detected a cut", "unreliable motion evidence"],
        ),
        (
            "gap",
            Scene::Drift {
                vx: 0.15,
                vy: -0.15,
                change_before: 1.60,
            },
            Some("select='not(between(t,2.04,2.32))'"),
            vec!["observed a source PTS gap above"],
        ),
        ("roll", Scene::Roll, None, vec!["contains zoom or roll"]),
        (
            "jitter",
            Scene::Jitter,
            None,
            // The upstream similarity estimator can refuse rapid,
            // irregular motion as a cut before line fitting. This is a
            // refusal test, not an assertion that the residual gate ran.
            vec![
                "detected a cut",
                "nonlinear or jittery",
                "is jittery between observed frames",
            ],
        ),
    ] {
        let path = dir.path().join(format!("A {name}.mkv"));
        let a = media(&tools, &path, (256, 144), 24, select, scene, 76_023);
        let (timeline, id, _) = timeline(a.clone(), b.clone(), 24, true);
        let before = timeline.clone();
        let bytes = fs::read(&path).unwrap();
        let failure = format!(
            "{:#}",
            analyze_motion_transition(&tools, &timeline, id, &AtomicBool::new(false)).unwrap_err()
        );
        assert!(failure.contains("A tail"), "{name}: {failure}");
        assert!(
            expected.iter().any(|s| failure.contains(s)),
            "{name}: {failure}"
        );
        eprintln!("{name} refused: {failure}");
        assert_eq!(timeline, before);
        assert_eq!(fs::read(path).unwrap(), bytes);
        let (manual, id, _) = crate::timeline(a, b.clone(), 24, false);
        assert!(analyze_motion_transition(&tools, &manual, id, &AtomicBool::new(false)).is_err());
    }
    let no_source = Timeline::default();
    let err = analyze_motion_transition(&tools, &no_source, 1, &AtomicBool::new(true)).unwrap_err();
    assert!(err.to_string().contains("canceled"));
}
