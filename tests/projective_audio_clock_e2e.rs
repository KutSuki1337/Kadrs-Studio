//! Verify that projective joins alter only the video branch.
use kadrs::{
    compose::{render, render_cancelable},
    media::MediaTools,
    model::Media,
    projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection},
    retime::Retime,
    timeline::{Timeline, TransitionKind},
};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

fn run(command: &mut Command) -> Vec<u8> {
    let output = command.output().expect("start FFmpeg");
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn fixture(tools: &MediaTools, path: &Path, color: &str, hz: u32) {
    run(Command::new(tools.ffmpeg())
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color={color}:s=160x90:r=30:d=1.6"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={hz}:sample_rate=48000:duration=1.6"),
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path));
}

fn decoded(tools: &MediaTools, path: &Path, video: bool) -> Vec<u8> {
    let mut command = Command::new(tools.ffmpeg());
    command.args(["-v", "error", "-i"]).arg(path);
    if video {
        command.args([
            "-an",
            "-threads:v",
            "1",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
    } else {
        command.args(["-vn", "-f", "s16le", "pipe:1"]);
    }
    run(&mut command)
}

#[test]
fn native_and_legacy_adjacent_seams_keep_one_frame_clock_and_identical_audio() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render tests");
    let dir = tempfile::tempdir().unwrap();
    let mut timeline = Timeline::default();
    timeline.base.width = 160;
    timeline.base.height = 90;
    timeline.base.fps = 29;
    let mut ids = Vec::new();
    for (i, (color, hz)) in [("red", 440), ("lime", 660), ("blue", 880), ("yellow", 1040)]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(format!("patch {i} #.mkv"));
        fixture(&tools, &path, color, hz);
        ids.push(timeline.append_video(tools.probe(&path).unwrap()).unwrap());
    }
    timeline.set_gap_before(ids[0], 170).unwrap();
    timeline
        .set_primary_retime(ids[1], Retime::Forward { speed: 1.25 })
        .unwrap();
    let right = TransitionProjection {
        direction: ProjectionDirection::Right,
        ease: ProjectionEase::Linear,
        strength: 90,
    };
    timeline
        .set_transition_with_projection(ids[0], Some((TransitionKind::PerspectiveFlip, 390, right)))
        .unwrap();
    timeline
        .set_transition(ids[1], Some((TransitionKind::Dissolve, 310)))
        .unwrap();
    timeline
        .set_transition_with_projection(
            ids[2],
            Some((
                TransitionKind::PerspectivePush,
                320,
                TransitionProjection::default(),
            )),
        )
        .unwrap();
    let expected_frames = ((timeline.duration_ms() * 29 + 500) / 1000) as usize;
    let projective = dir.path().join("two projective overlaps.mp4");
    let mut progress = Vec::new();
    render(&tools, &timeline, &projective, |p| progress.push(p)).unwrap();
    assert_eq!(progress.first(), Some(&0.0));
    assert_eq!(progress.last(), Some(&1.0));
    assert!(progress.windows(2).all(|p| p[0] <= p[1]));

    let adjacent = dir.path().join("three adjacent native overlaps.mp4");
    let mut native = timeline.clone();
    native
        .set_transition(ids[1], Some((TransitionKind::PerspectiveSwing, 310)))
        .unwrap();
    render(&tools, &native, &adjacent, |_| {}).unwrap();

    timeline
        .set_transition(ids[0], Some((TransitionKind::Dissolve, 390)))
        .unwrap();
    timeline
        .set_transition(ids[2], Some((TransitionKind::Dissolve, 320)))
        .unwrap();
    let dissolve = dir.path().join("same timeline dissolve.mp4");
    render(&tools, &timeline, &dissolve, |_| {}).unwrap();

    let projected_frames = decoded(&tools, &projective, true);
    let dissolved_frames = decoded(&tools, &dissolve, true);
    assert_eq!(projected_frames.len(), expected_frames * 160 * 90 * 3);
    assert_eq!(projected_frames.len(), dissolved_frames.len());
    assert_ne!(projected_frames, dissolved_frames);
    let adjacent_frames = decoded(&tools, &adjacent, true);
    assert_eq!(adjacent_frames.len(), projected_frames.len());
    assert_ne!(adjacent_frames, projected_frames);
    let audio_3d = decoded(&tools, &projective, false);
    assert!(audio_3d.iter().any(|&value| value != 0));
    assert_eq!(audio_3d, decoded(&tools, &dissolve, false));
    assert_eq!(audio_3d, decoded(&tools, &adjacent, false));
}

#[test]
fn oversized_3d_overlap_is_rejected_before_probe_or_publication() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render tests");
    let dir = tempfile::tempdir().unwrap();
    let mut timeline = Timeline::default();
    let absent = dir.path().join("not decoded.mp4");
    let src = Media {
        path: absent,
        duration_ms: 7000,
        has_audio: false,
    };
    let left = timeline.append_video(src.clone()).unwrap();
    timeline.append_video(src).unwrap();
    timeline
        .set_transition(left, Some((TransitionKind::PerspectiveSwing, 5000)))
        .unwrap();
    let output = dir.path().join("not created.mp4");
    let error = render(&tools, &timeline, &output, |_| {}).unwrap_err();
    assert!(format!("{error:#}").contains("240 million pixel-frame"));
    assert!(!output.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn cancel_during_native_prepass_cleans_private_workspace_and_does_not_publish() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render tests");
    let dir = tempfile::tempdir().unwrap();
    let mut timeline = Timeline::default();
    timeline.base.width = 160;
    timeline.base.height = 90;
    timeline.base.fps = 29;
    let a = dir.path().join("original left.mkv");
    let b = dir.path().join("original right.mkv");
    fixture(&tools, &a, "red", 440);
    fixture(&tools, &b, "blue", 880);
    let seam = timeline.append_video(tools.probe(&a).unwrap()).unwrap();
    timeline.append_video(tools.probe(&b).unwrap()).unwrap();
    timeline
        .set_transition(seam, Some((TransitionKind::PerspectiveFlip, 850)))
        .unwrap();
    let output = dir.path().join("not published.mp4");
    let cancel = AtomicBool::new(false);
    let mut reached_prepass = false;
    let error = render_cancelable(&tools, &timeline, &output, &cancel, |progress| {
        if progress > 0.0 {
            // The pump can produce the entire short overlap in one supervisor
            // tick. The first progress sample may be exactly the 72% prepass
            // boundary, not a smaller intermediate value. Identify the phase
            // by its actual workspace, not a timing-sensitive strict inequality.
            assert!(progress <= 0.72, "test must cancel in the seam prepass");
            let seam_workspace = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .find(|path| path.join("seam-001-a.graph").is_file())
                .expect("actual projective seam workspace must already exist");
            assert!(seam_workspace.join("seam-001-b.graph").is_file());
            assert!(!seam_workspace.join("compose.graph").exists());
            reached_prepass = true;
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    assert!(reached_prepass);
    assert!(format!("{error:#}").contains("Render canceled"));
    assert!(!output.exists());
    assert!(a.is_file() && b.is_file());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
