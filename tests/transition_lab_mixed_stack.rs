//! Exercise cross-feature composition, branch/recovery and real AV data using
//! exactly the public Timeline, persistence and compose APIs used by Studio.
use kadrs::{
    branches::BranchStore,
    compose::render,
    foundation::graph::TransitionPreset,
    impact::ImpactPulse,
    media::MediaTools,
    recovery::RecoveryStore,
    rhythm::BeatMarker,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{Timeline, TransitionKind},
};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(command: &mut Command) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|err| panic!("start {command:?}: {err}"));
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    command
}

fn fixture(tools: &MediaTools, path: &Path, image: &str, frequency: u32) {
    run(ffmpeg(tools)
        .args(["-f", "lavfi", "-i", image, "-f", "lavfi", "-i"])
        .arg(format!("sine=f={frequency}:sample_rate=48000:duration=1.6"))
        .args([
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-c:a",
            "alac",
            "-shortest",
        ])
        .arg(path));
}

fn decoded(tools: &MediaTools, path: &Path, kind: &str) -> Vec<u8> {
    let mut command = ffmpeg(tools);
    command.arg("-i").arg(path);
    if kind == "video" {
        command.args([
            "-map",
            "0:v:0",
            "-an",
            "-threads:v",
            "1",
            "-pix_fmt",
            "gray",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
    } else {
        command.args([
            "-map", "0:a:0", "-vn", "-ar", "48000", "-ac", "2", "-f", "s16le", "pipe:1",
        ]);
    }
    run(&mut command).stdout
}

fn project_version(path: &Path) -> u64 {
    let content: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    content["version"].as_u64().unwrap()
}

#[test]
fn graph_preserves_existing_stack_audio_and_restored_project_exactly() {
    let tools = MediaTools::discover().expect("real FFmpeg and ffprobe");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let a = dir.join("warm target.mp4");
    let b = dir.join("cool target.mp4");
    fixture(&tools, &a, "testsrc2=s=192x108:r=30:duration=1.6", 410);
    fixture(
        &tools,
        &b,
        "color=c=white:size=192x108:rate=30:duration=1.6",
        641,
    );
    let mut cut = Timeline::default();
    cut.base.width = 192;
    cut.base.height = 108;
    cut.base.fps = 30;
    let left = cut.append_video(tools.probe(&a).unwrap()).unwrap();
    cut.append_video(tools.probe(&b).unwrap()).unwrap();
    cut.set_temporal_strokes(
        left,
        vec![TemporalStroke {
            id: 1,
            start_ms: 750,
            end_ms: 1600,
            mode: TemporalMode::Freeze { anchor_ms: 250 },
            points: vec![
                BrushPoint { x: 0.26, y: 0.46 },
                BrushPoint { x: 0.36, y: 0.51 },
            ],
            radius: 0.13,
            feather: 0.5,
            strength: 1.0,
        }],
    )
    .unwrap();
    cut.set_beat_markers(vec![BeatMarker {
        id: 100,
        sample: 57_599,
    }])
    .unwrap();
    cut.set_impact_pulses(vec![ImpactPulse {
        id: 101,
        peak_sample: 64_000,
        attack_samples: 1700,
        hold_samples: 300,
        decay_samples: 4800,
        intensity: 0.72,
        flash: 0.23,
        duck: 0.27,
    }])
    .unwrap();
    let overlap = 600;
    cut.set_transition(left, Some((TransitionKind::Dissolve, overlap)))
        .unwrap();
    let project = dir.join("branches.kadrs");
    cut.save(&project).unwrap();
    assert_eq!(project_version(&project), 13, "brush-only legacy project");
    let saved = fs::read(&project).unwrap();
    let versions = BranchStore::for_project(&project).unwrap();
    let original = versions.snapshot("before authoring", &cut).unwrap();

    let mut graph = cut.clone();
    graph
        .set_transition_graph(left, overlap, TransitionPreset::iris())
        .unwrap();
    assert_eq!(graph.video_spans(), cut.video_spans());
    assert_eq!(graph.duration_ms(), cut.duration_ms());
    assert_eq!(graph.beat_markers, cut.beat_markers);
    assert_eq!(graph.impact_pulses, cut.impact_pulses);
    assert_eq!(
        graph.temporal_strokes_for(left),
        cut.temporal_strokes_for(left)
    );

    let recovery = RecoveryStore::for_project(&project).unwrap();
    recovery.snapshot(&graph).unwrap();
    assert_eq!(recovery.load().unwrap().as_ref(), Some(&graph));

    let result = versions.restore(original.id, &graph).unwrap();
    let alternate = versions.load(result.safety_revision.unwrap().id).unwrap().1;
    assert_eq!(result.timeline, cut);
    assert_eq!(alternate, graph);
    assert_eq!(
        fs::read(&project).unwrap(),
        saved,
        "restoring alternatives does not edit the project"
    );
    let other_path = dir.join("iris alternate.kadrs");
    alternate.save(&other_path).unwrap();
    assert_eq!(project_version(&other_path), 14);
    let alternate = Timeline::load(&other_path).unwrap();
    assert_eq!(alternate, graph);

    let result = |label: &str, edit: &Timeline| {
        let path = dir.join(format!("{label}.mp4"));
        render(&tools, edit, &path, |_| {}).unwrap();
        (
            decoded(&tools, &path, "video"),
            decoded(&tools, &path, "audio"),
        )
    };
    let flat = result("flat", &cut);
    let lab = result("iris", &graph);
    let restored = result("restore", &alternate);
    assert_eq!(
        lab, restored,
        "v14 reopened graph reproduces all decoded pixel and audio bytes"
    );
    assert_eq!(
        flat.0.len(),
        lab.0.len(),
        "both keep exactly the ordinary seam clock"
    );
    assert_eq!(
        flat.1, lab.1,
        "picture-only graph must not change decoded mixed PCM"
    );
    assert!(
        lab.1.iter().any(|byte| *byte != 0),
        "uses real audio, not silent equality"
    );
    let pixels = 192 * 108;
    let sample =
        |bytes: &[u8], frame: usize, x: usize, y: usize| bytes[pixels * frame + 192 * y + x];
    let frame = 39; // Actual midpoint of a 600ms overlap at 30Hz.
    assert!(sample(&lab.0, frame, 10, 10).abs_diff(sample(&flat.0, frame, 10, 10)) >= 15);
    assert!(sample(&lab.0, frame, 96, 54).abs_diff(sample(&flat.0, frame, 96, 54)) >= 15);
    assert!(sample(&lab.0, frame + 20, 96, 54).abs_diff(sample(&flat.0, frame + 20, 96, 54)) <= 2);
}
