use kadrs::caption_model::{CaptionText, MAX_CAPTION_CUES};
use kadrs::compose::render;
use kadrs::media::MediaTools;
use kadrs::timeline::Timeline;
use std::path::Path;
use std::process::Command;

fn decode(tools: &MediaTools, path: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new(tools.ffmpeg())
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args(args)
        .arg("pipe:1")
        .output()
        .expect("run FFmpeg decoder");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn caption(start_ms: u64, end_ms: u64, text: &str) -> CaptionText {
    CaptionText {
        start_ms,
        end_ms,
        text: text.to_owned(),
    }
}

#[test]
fn caption_only_stays_frame_and_audio_exact_when_burn_in_is_hidden() {
    let Ok(tools) = MediaTools::discover() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let shown = dir.path().join("видно #1.mp4");
    let hidden = dir.path().join("скрыто #1.mp4");
    let mut timeline = Timeline::default();
    (timeline.base.width, timeline.base.height, timeline.base.fps) = (192, 108, 29);
    // Round(521 * 29) and Round(527 * 29) are both 15 on the ms grid.
    // A sub-frame subtitle survives on the one scheduled frame, including
    // when it is the only content and therefore sets the timeline length.
    timeline
        .add_caption(caption(521, 527, "Ёж: <i>%{n}</i> ' [;] не код"))
        .unwrap();
    assert_eq!(timeline.duration_ms(), 527);
    render(&tools, &timeline, &shown, |_| {}).unwrap();
    timeline.captions_visible = false;
    render(&tools, &timeline, &hidden, |_| {}).unwrap();
    let rgb = ["-an", "-pix_fmt", "rgb24", "-f", "rawvideo"];
    let visible_pixels = decode(&tools, &shown, &rgb);
    let hidden_pixels = decode(&tools, &hidden, &rgb);
    let frame_bytes = 192 * 108 * 3;
    assert_eq!(visible_pixels.len(), frame_bytes * 16);
    assert_eq!(hidden_pixels.len(), visible_pixels.len());
    // H.264 can create subtle ringing near changes, so require almost all
    // earlier pixels to stay black instead of insisting on exact RGB bytes.
    assert!(visible_pixels[..frame_bytes * 15].iter().all(|&x| x < 12));
    assert!(visible_pixels[frame_bytes * 15..].iter().any(|&x| x > 200));
    assert!(hidden_pixels.iter().all(|&x| x < 12));
    let pcm = ["-vn", "-f", "s16le"];
    let a = decode(&tools, &shown, &pcm);
    assert!(!a.is_empty());
    assert_eq!(a, decode(&tools, &hidden, &pcm));
    assert!(a.iter().all(|&x| x == 0));
}

#[test]
fn nonoverlapping_512_cues_are_all_rendered() {
    let Ok(tools) = MediaTools::discover() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("512.mp4");
    let mut timeline = Timeline::default();
    (timeline.base.width, timeline.base.height, timeline.base.fps) = (160, 90, 25);
    let cues = (0..MAX_CAPTION_CUES)
        .map(|i| {
            let t = i as u64 * 40;
            caption(
                t,
                t + 40,
                if i % 2 == 0 {
                    "Точки: …"
                } else {
                    "СЛОВО"
                },
            )
        })
        .collect();
    timeline.replace_captions(cues).unwrap();
    render(&tools, &timeline, &output, |_| {}).unwrap();
    let bytes = decode(
        &tools,
        &output,
        &["-an", "-pix_fmt", "gray", "-f", "rawvideo"],
    );
    let mut frames = bytes.chunks_exact(160 * 90);
    assert_eq!(frames.len(), MAX_CAPTION_CUES);
    let mut previous = None;
    for frame in &mut frames {
        assert!(frame.iter().any(|&px| px > 150), "a cue was not drawn");
        if let Some(previous) = previous {
            assert_ne!(
                frame, previous,
                "a touching cue was repeated instead of moving on"
            );
        }
        previous = Some(frame);
    }
    assert!(frames.remainder().is_empty());
}

#[test]
fn overfull_caption_lane_errors_without_truncating_or_publishing() {
    let Ok(tools) = MediaTools::discover() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("must-not-exist.mp4");
    let mut timeline = Timeline::default();
    (timeline.base.width, timeline.base.height, timeline.base.fps) = (320, 180, 25);
    let cues = (0..40).map(|_| caption(0, 100, "Одна строка.")).collect();
    timeline.replace_captions(cues).unwrap();
    let err = render(&tools, &timeline, &output, |_| {}).unwrap_err();
    assert!(
        format!("{err:#}").contains("40 active caption cue(s) cannot fit"),
        "{err:#}"
    );
    assert!(format!("{err:#}").contains("keep the SRT"), "{err:#}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    timeline.captions_visible = false;
    render(&tools, &timeline, &output, |_| {}).unwrap();
    assert!(output.is_file());
}
