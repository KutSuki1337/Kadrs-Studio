use kadrs::compose::{render_cancelable, render_with_settings};
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::media::MediaTools;
use kadrs::scene3d::{SceneCamera, SceneId, ScenePrimitive, SceneTransform};
use kadrs::scene3d_motion::{SceneObjectTrack, SceneTransformKey};
use kadrs::timeline::Timeline;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

fn run(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn moving(timeline: &mut Timeline) -> SceneId {
    let id = timeline.new_scene_3d("Moving sphere".into()).unwrap();
    let mut scene = timeline.scenes3d[&id].clone();
    scene.camera = SceneCamera {
        position: [0.0, 0.0, 5.0],
        target: [0.0, 0.0, 0.0],
        fov_y_degrees: 40.0,
    };
    scene.background = [19, 20, 21];
    scene.light.intensity = 0.0;
    scene.light.ambient = 1.0;
    let mut sphere = scene
        .objects
        .iter()
        .find(|object| object.primitive == ScenePrimitive::Sphere)
        .unwrap()
        .clone();
    sphere.color = [240, 16, 16];
    let pose = |x| SceneTransform {
        translation: [x, 0.0, 0.0],
        scale: [0.65; 3],
        ..SceneTransform::default()
    };
    sphere.transform = pose(-1.4);
    let object_id = sphere.id;
    scene.objects = vec![sphere];
    scene.animation.objects.push(SceneObjectTrack {
        object_id,
        keys: vec![
            SceneTransformKey {
                ms: 0,
                value: pose(-1.4),
            },
            SceneTransformKey {
                ms: 1_000,
                value: pose(1.4),
            },
        ],
    });
    timeline.update_scene_3d(id, scene).unwrap();
    id
}

fn static_scene(timeline: &mut Timeline) -> SceneId {
    let id = timeline.new_scene_3d("Ordinary static S1".into()).unwrap();
    let mut scene = timeline.scenes3d[&id].clone();
    scene.objects.clear();
    scene.background = [11, 181, 176];
    timeline.update_scene_3d(id, scene).unwrap();
    id
}

fn audio(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(Command::new(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ]))
}

fn picture(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(Command::new(tools.ffmpeg())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "rgb24",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]))
}

fn probe(tools: &MediaTools, path: &Path) -> Value {
    let ffprobe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    serde_json::from_slice(&run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,time_base:frame=best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path)))
    .unwrap()
}

fn rounded(ms: u64, fps: u32) -> usize {
    ((ms * u64::from(fps) + 500) / 1_000) as usize
}

fn export(tools: &MediaTools, timeline: &Timeline, path: &Path, width: u32, height: u32) {
    let mut settings = ExportSettings::from_timeline(timeline);
    settings.width = width;
    settings.height = height;
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, timeline, path, &settings, |_| {}).unwrap();
}

#[test]
fn actual_animated_s1_uses_each_trimmed_clock_and_does_not_cover_pipe_gap() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for scene pipe E2E");
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("White V1 plus audible AV.mkv");
    run(Command::new(tools.ffmpeg())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=white:size=160x90:rate=120:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=f=512:r=48000:d=1",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&original));
    for fps in [24, 60, 120] {
        let mut clean = Timeline::default();
        clean.base.width = 160;
        clean.base.height = 90;
        clean.base.fps = fps;
        clean.append_video(tools.probe(&original).unwrap()).unwrap();
        let mut timeline = clean.clone();
        let motion = moving(&mut timeline);
        let still = static_scene(&mut timeline);
        timeline.add_scene_clip(motion, 101, 0, 206).unwrap(); // [101,307)
        timeline.add_scene_clip(still, 307, 10, 195).unwrap(); // [307,492)
        timeline.add_scene_clip(motion, 600, 740, 939).unwrap(); // [600,799)
        let baseline = dir.path().join(format!("base-{fps}.mp4"));
        export(&tools, &clean, &baseline, 160, 90);
        let original_audio = audio(&tools, &baseline);
        assert!(original_audio.iter().any(|b| *b != 0));
        for (width, height) in [(160, 90), (96, 54)] {
            let path = dir.path().join(format!("s1-{fps}-{width}.mp4"));
            let start = Instant::now();
            export(&tools, &timeline, &path, width, height);
            eprintln!(
                "{width}x{height} @ {fps}: actual composed export {:?}, {} bytes",
                start.elapsed(),
                std::fs::metadata(&path).unwrap().len()
            );
            let metadata = probe(&tools, &path);
            assert_eq!(metadata["streams"][0]["width"], width);
            assert_eq!(metadata["streams"][0]["height"], height);
            assert_eq!(metadata["streams"][0]["time_base"], format!("1/{fps}"));
            let ordinals = metadata["frames"]
                .as_array()
                .unwrap()
                .iter()
                .map(|frame| frame["best_effort_timestamp"].as_u64().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                ordinals,
                (0..u64::from(fps)).collect::<Vec<_>>(),
                "no duplicated or lost program frames"
            );
            let pictures = picture(&tools, &path);
            assert_eq!(pictures.len(), (width * height * 3 * fps) as usize);
            let first = rounded(101, fps)..rounded(307, fps);
            let middle = rounded(307, fps)..rounded(492, fps);
            let second = rounded(600, fps)..rounded(799, fps);
            for (i, frame) in pictures
                .chunks_exact((width * height * 3) as usize)
                .enumerate()
            {
                let ms = if first.contains(&i) {
                    Some((i - first.start) as f64 * 1000.0 / f64::from(fps))
                } else if second.contains(&i) {
                    Some(740.0 + (i - second.start) as f64 * 1000.0 / f64::from(fps))
                } else {
                    None
                };
                if let Some(ms) = ms {
                    let red: Vec<_> = frame
                        .chunks_exact(3)
                        .enumerate()
                        .filter(|(_, pix)| pix[0] > 170 && pix[1] < 65 && pix[2] < 65)
                        .map(|(index, _)| (index % width as usize) as f64 + 0.5)
                        .collect();
                    assert!(red.len() > 5, "{fps} FPS: motion raster missing at {i}");
                    let center = red.iter().sum::<f64>() / red.len() as f64;
                    let world_x = -1.4 + (ms / 1000.0) * 2.8;
                    let expected = f64::from(width) * 0.5
                        + world_x * f64::from(height) * 0.5 / (5.0 * 20.0_f64.to_radians().tan());
                    assert!((center - expected).abs() <= 2.0, "{fps} FPS {width} {i}: observed {center:.2}, expected {expected:.2} at {ms}ms");
                } else if middle.contains(&i) {
                    assert!(
                        frame[0] < 30 && frame[1] > 155 && frame[2] > 150,
                        "{fps} FPS: pipe gap obscured static S1 at {i}"
                    );
                } else {
                    assert!(
                        frame
                            .chunks_exact(3)
                            .all(|p| p[0] >= 249 && p[1] >= 249 && p[2] >= 249),
                        "{fps} FPS: unexpected stream persistence across S1 gap {i}"
                    );
                }
            }
            assert_eq!(
                audio(&tools, &path),
                original_audio,
                "{fps} FPS: preserve actual decoded audio PCM"
            );
        }
    }
}

#[test]
fn excessive_active_or_dense_pipe_windows_reject_before_render_and_never_clobber() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for scene pipe E2E");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("untouched.mp4");
    std::fs::write(&out, b"preserve").unwrap();
    let cancel = AtomicBool::new(false);
    let mut active = Timeline::default();
    active.base.width = 2_560;
    active.base.height = 1_440;
    active.base.fps = 120;
    let scene = moving(&mut active);
    active.add_scene_clip(scene, 0, 0, 1_000).unwrap();
    let err = render_cancelable(&tools, &active, &out, &cancel, |_| {
        panic!("reject before render")
    })
    .unwrap_err();
    assert!(err.to_string().contains("240 million"), "{err:#}");
    let mut dense = Timeline::default();
    dense.base.width = 960;
    dense.base.height = 540;
    dense.base.fps = 120;
    let scene = moving(&mut dense);
    dense.add_scene_clip(scene, 0, 0, 200).unwrap();
    dense.add_scene_clip(scene, 6_000, 500, 700).unwrap();
    let err = render_cancelable(&tools, &dense, &out, &cancel, |_| {
        panic!("reject before render")
    })
    .unwrap_err();
    assert!(err.to_string().contains("360 million"), "{err:#}");
    assert_eq!(std::fs::read(&out).unwrap(), b"preserve");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn cancellation_reaps_a_real_animated_ffmpeg_and_publishes_no_partial_file() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for scene pipe E2E");
    let dir = tempfile::tempdir().unwrap();
    let mut cut = Timeline::default();
    cut.base.width = 640;
    cut.base.height = 360;
    cut.base.fps = 120;
    let scene = moving(&mut cut);
    cut.add_scene_clip(scene, 0, 0, 4_000).unwrap();
    let out = dir.path().join("canceled.mp4");
    let cancel = AtomicBool::new(false);
    let mut progressed = false;
    let err = render_cancelable(&tools, &cut, &out, &cancel, |progress| {
        assert!(progress < 1.0, "cannot report a canceled publication");
        if progress > 0.0 {
            progressed = true;
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    assert!(
        progressed,
        "real FFmpeg must see rendered frames before cancellation: {err:#}"
    );
    assert_eq!(err.to_string(), "Render canceled");
    assert!(!out.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
