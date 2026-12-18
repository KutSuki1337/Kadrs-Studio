use kadrs::{
    compose::render,
    media::MediaTools,
    timeline::{Timeline, Title, TransitionKind},
};
use std::{
    path::Path,
    process::{Command, Output},
};
fn command(cmd: &mut Command) -> Output {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
fn frames(path: &Path) -> String {
    let output = command(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_frames,avg_frame_rate",
                "-of",
                "csv=p=0",
            ])
            .arg(path),
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}
fn template() -> Timeline {
    let mut timeline = Timeline::default();
    timeline.base.width = 160;
    timeline.base.height = 90;
    timeline.base.fps = 29;
    timeline
}
#[test]
fn title_only_without_any_media_input() {
    let tools = MediaTools::discover().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut t = template();
    t.titles.push(Title {
        id: 1,
        text: "Без видео: 99%".into(),
        start_ms: 100,
        end_ms: 600,
        x: 0.2,
        y: 0.2,
        size: 0.15,
        color: [255; 3],
    });
    let out = dir.path().join("title # ?.mp4");
    render(&tools, &t, &out, |_| {}).unwrap();
    assert_eq!(frames(&out), "29/1,17");
}
#[test]
fn two_transitions_follow_a_cut_at_odd_fps_and_leave_black_tail() {
    let tools = MediaTools::discover().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut t = template();
    let clip = dir.path().join("24 fps # test.mkv");
    command(
        Command::new(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=24:d=1",
                "-threads",
                "1",
                "-c:v",
                "ffv1",
            ])
            .arg(&clip),
    );
    let media = tools.probe(&clip).unwrap();
    for _ in 0..4 {
        t.append_video(media.clone()).unwrap();
    }
    t.set_transition(t.base.clips[1].id, Some((TransitionKind::WipeLeft, 200)))
        .unwrap();
    t.set_transition(t.base.clips[2].id, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    t.titles.push(Title {
        id: 10,
        text: "Чёрная подложка".into(),
        start_ms: 3600,
        end_ms: 4100,
        x: 0.2,
        y: 0.2,
        size: 0.15,
        color: [255; 3],
    });
    let out = dir.path().join("odd output.mp4");
    render(&tools, &t, &out, |_| {}).unwrap();
    assert_eq!(frames(&out), "29/1,119");
}
