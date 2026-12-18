use kadrs::media::{command, MediaTools};
use kadrs::model::Clip;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::tempdir;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FPS: u32 = 24;
const BYTES: usize = WIDTH as usize * HEIGHT as usize * 4;

fn fixture(tools: &MediaTools, path: &Path) {
    let output = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=192x128:r=20,setsar=2/1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=600:sample_rate=48000",
            "-t",
            "1.5",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path)
        .output()
        .expect("start FFmpeg");
    assert!(
        output.status.success(),
        "generate preview fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn streamed_preview_matches_still_preview_and_releases_child_after_cancel() {
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for streaming media tests");
    let dir = tempdir().unwrap();
    let source = dir.path().join("motion with audio.mkv");
    fixture(&tools, &source);
    let media = tools.probe(&source).expect("probe FFV1 and PCM");
    assert_eq!(media.duration_ms, 1500);
    assert!(media.has_audio);
    assert!(tools
        .probe(Path::new("https://example.invalid/video.mp4"))
        .is_err());
    let clip = Clip {
        id: 1,
        media,
        in_ms: 220,
        out_ms: 1000,
        blur_frames: 5,
        volume: 1.0,
    };
    let cancel = AtomicBool::new(false);
    let mut frames = Vec::new();
    tools
        .play_preview(
            &clip,
            430,
            WIDTH,
            HEIGHT,
            FPS,
            &cancel,
            |position, bytes| {
                assert_eq!(bytes.len(), BYTES);
                assert_eq!(&bytes[..4], &[0, 0, 0, 255], "opaque black letterbox");
                frames.push((position, bytes));
                if frames.len() == 3 {
                    cancel.store(true, Ordering::Relaxed);
                }
                true
            },
        )
        .expect("stream a trimmed motion trail and cancel");
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].0, 430);
    assert!(frames.windows(2).all(|pair| pair[0].0 < pair[1].0));
    for (position, bytes) in frames {
        let still = tools.preview(&clip, position, WIDTH, HEIGHT, FPS).unwrap();
        assert_eq!(bytes, still, "stream/still parity at {position} ms");
    }

    let never_cancel = AtomicBool::new(false);
    let mut natural_count = 0;
    tools
        .play_preview(&clip, 430, WIDTH, HEIGHT, FPS, &never_cancel, |_, _| {
            natural_count += 1;
            true
        })
        .expect("stream to natural end of trimmed clip");
    assert_eq!(natural_count, 7);

    let tiny = Clip {
        in_ms: 501,
        out_ms: 504,
        ..clip
    };
    assert_eq!(
        tools
            .preview(&tiny, 501, WIDTH, HEIGHT, 30)
            .expect("preview a selection between consecutive source frames")
            .len(),
        BYTES
    );
}
