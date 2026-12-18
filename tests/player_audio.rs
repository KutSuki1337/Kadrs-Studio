use kadrs::media::{command, MediaTools};
use kadrs::player::play_draft;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn make_source(tools: &MediaTools, arguments: &[&str], path: &Path) {
    let output = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_threads",
            "1",
        ])
        .args(arguments)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "synthetic input failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn probes_standalone_stereo_audio_and_measures_actual_envelope() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for media tests");
    let dir = tempdir().unwrap();
    let path = dir.path().join("anti phase stereo.wav");
    make_source(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.25*sin(2*PI*440*t)|-0.25*sin(2*PI*440*t):s=48000:d=0.8",
            "-c:a",
            "pcm_s16le",
        ],
        &path,
    );
    let (located, duration) = tools.probe_audio(&path).unwrap();
    assert_eq!(located, path.canonicalize().unwrap());
    assert_eq!(duration, 800);
    assert!(tools.probe(&path).is_err());
    let waveform = tools.waveform(&path, 24).unwrap();
    assert_eq!(waveform.len(), 24);
    assert!(waveform.iter().all(|value| (0.15..0.30).contains(value)));
    assert!(tools.waveform(&path, 0).is_err());
}

#[test]
fn composed_seek_uses_the_audio_master_clock_and_cancels() {
    // SDL dummy plays in real time without requiring speakers in Linux CI.
    // Configure it before invoking cargo rather than changing test process env.
    if std::env::var("SDL_AUDIODRIVER").as_deref() != Ok("dummy") {
        return;
    }
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for media tests");
    assert!(
        tools.ffplay().is_some(),
        "install FFplay for the SDL dummy playback test"
    );
    let dir = tempdir().unwrap();
    let path = dir.path().join("audio master.mp4");
    make_source(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=600:sample_rate=48000",
            "-t",
            "1.25",
            "-c:v",
            "mpeg4",
            "-threads:v",
            "1",
            "-c:a",
            "aac",
        ],
        &path,
    );
    let draft = tools.probe(&path).unwrap();
    let cancel = AtomicBool::new(false);
    let mut stamps = Vec::new();
    let start = Instant::now();
    let report = play_draft(
        &tools,
        &draft,
        350,
        160,
        90,
        24,
        &cancel,
        |position, bytes| {
            assert_eq!(bytes.len(), 160 * 90 * 4);
            stamps.push(position);
            if stamps.len() == 5 {
                cancel.store(true, Ordering::Relaxed);
            }
            true
        },
    )
    .unwrap();
    assert_eq!(stamps.len(), 5);
    assert_eq!(stamps[0], 350);
    assert!(stamps.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(start.elapsed() >= Duration::from_millis(250));
    assert!(report.audio_synchronized, "{report:?}");
    assert!(report.audio_warning.is_none());
}
