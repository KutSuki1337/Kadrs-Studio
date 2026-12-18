//! Exercise the same BranchStore + compose path the native editor uses, with real decoded video/audio.
use kadrs::{
    branches::BranchStore, caption_model::CaptionText, compose::render, media::MediaTools,
    timeline::Timeline,
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(args: &mut Command) -> Output {
    let output = args
        .output()
        .unwrap_or_else(|e| panic!("spawn {args:?}: {e}"));
    assert!(
        output.status.success(),
        "{args:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cli = Command::new(tools.ffmpeg());
    cli.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    cli
}

fn decode(tools: &MediaTools, result: &Path) -> (Vec<u8>, Vec<u8>) {
    let video = run(ffmpeg(tools).arg("-i").arg(result).args([
        "-map",
        "0:v:0",
        "-an",
        "-threads:v",
        "1",
        "-pix_fmt",
        "rgb24",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    let audio = run(ffmpeg(tools).arg("-i").arg(result).args([
        "-map", "0:a:0", "-vn", "-ar", "48000", "-ac", "2", "-f", "s16le", "pipe:1",
    ]))
    .stdout;
    (video, audio)
}

#[test]
fn first_restore_and_reopened_checkpoint_reproduce_video_and_pcm() {
    let tools = MediaTools::discover().expect("real FFmpeg and ffprobe");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let source = dir.join("Project footage.mkv");
    run(ffmpeg(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=24:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=512:r=48000:d=2",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-c:a",
            "pcm_s16le",
            "-shortest",
        ])
        .arg(&source));
    let source_size = fs::metadata(&source).unwrap().len();
    let project = dir.join("Cold Night.kadrs");
    let mut original = Timeline::default();
    original.base.width = 320;
    original.base.height = 180;
    original.base.fps = 24;
    original
        .append_video(tools.probe(&source).unwrap())
        .unwrap();
    original.save(&project).unwrap();
    let bytes = fs::read(&project).unwrap();

    let branch = BranchStore::for_project(&project).unwrap();
    let a = branch.snapshot("Основной монтаж", &original).unwrap();
    let mut alternate = original.clone();
    alternate.base.clips[0].volume = 0.25;
    alternate
        .add_caption(CaptionText {
            start_ms: 500,
            end_ms: 1500,
            text: "ALT / Другой монтаж".into(),
        })
        .unwrap();

    let snapshot = branch.restore(a.id, &alternate).unwrap();
    let checkpoint = snapshot.safety_revision.unwrap();
    let reopened = BranchStore::for_project(&project).unwrap();
    let rows = reopened.list().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(reopened.load(checkpoint.id).unwrap().1, alternate);

    let export = |label: &str, cut: &Timeline| {
        let path = dir.join(format!("{label}.mp4"));
        render(&tools, cut, &path, |_| {}).unwrap();
        decode(&tools, &path)
    };
    let base = export("Reference", &original);
    let restored = export("Restored", &snapshot.timeline);
    let b = export("Comparison", &reopened.load(checkpoint.id).unwrap().1);
    assert_eq!(base.0.len(), 48 * 320 * 180 * 3);
    assert_eq!(
        restored, base,
        "all RGB and decoded stereo PCM bytes reproduce"
    );
    assert_eq!(
        b.0.len(),
        base.0.len(),
        "caption changes image rather than timing"
    );
    assert_ne!(b.0, base.0, "the alternate has visibly different pixels");
    assert_eq!(
        b.1.len(),
        base.1.len(),
        "sound volume changes but not duration"
    );
    assert_ne!(b.1, base.1, "the alternate has different volume");
    assert_eq!(fs::read(&project).unwrap(), bytes);
    assert_eq!(fs::metadata(&source).unwrap().len(), source_size);
    let revision_bytes: u64 = fs::read_dir(branch.directory())
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    assert!(
        revision_bytes < source_size / 10,
        "immutable edit metadata only"
    );
}
