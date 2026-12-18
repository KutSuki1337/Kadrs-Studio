use kadrs::media::{command, MediaTools};
use kadrs::model::Media;
use kadrs::motion_dna_decode::{
    decode_motion, DecodedMotion, MAX_MOTION_MS, MOTION_FPS, MOTION_HEIGHT, MOTION_WIDTH,
};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use tempfile::tempdir;

fn fixture(tools: &MediaTools, arguments: &[&str], path: &Path) {
    let output = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-threads",
            "1",
        ])
        .args(arguments)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn center(decoded: &DecodedMotion, frame: usize) -> [f64; 2] {
    let mut weight = 0u64;
    let (mut x, mut y) = (0u64, 0u64);
    for (i, &luma) in decoded.frames[frame].iter().enumerate() {
        if luma > 150 {
            weight += 1;
            x += (i % decoded.width as usize) as u64;
            y += (i / decoded.width as usize) as u64;
        }
    }
    assert!(weight > 200 && weight < 600, "bright pixel count {weight}");
    [x as f64 / weight as f64, y as f64 / weight as f64]
}

#[test]
fn real_640_by_360_24fps_video_with_audio_maps_seek_and_motion_to_bounded_luma_grid() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Motion DNA tests");
    let dir = tempdir().unwrap();
    let path = dir.path().join("движение source.mp4");
    fixture(&tools, &[
        "-f", "lavfi", "-i", "nullsrc=s=640x360:r=24:d=2.2,geq=lum='if(gte(X,30+N*4)*lt(X,70+N*4)*gte(Y,100)*lt(Y,140),214,28)':cb=128:cr=128",
        "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:d=2.2",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "ultrafast", "-b:v", "120k",
        "-threads:v", "1", "-c:a", "aac",
    ], &path);
    let media = tools.probe(&path).unwrap();
    assert!(media.has_audio);
    let token = AtomicBool::new(false);
    let frames = decode_motion(&tools, &media, 500, 1500, &token).unwrap();
    assert_eq!(
        (frames.width, frames.height, frames.fps),
        (MOTION_WIDTH, MOTION_HEIGHT, MOTION_FPS)
    );
    assert_eq!(frames.frames.len(), 18);
    assert!(frames.frames.iter().all(|gray| gray.len() == 57_600));
    let a = center(&frames, 0);
    let b = center(&frames, 6);
    assert!((a[0] - 48.5).abs() <= 2.0, "source seek position was {a:?}");
    assert!(
        (b[0] - a[0] - 24.0).abs() <= 2.0,
        "500-ms motion should be 24 analysis pixels: {a:?} -> {b:?}"
    );
    assert!((a[1] - 59.5).abs() <= 1.0 && (b[1] - a[1]).abs() <= 1.0);

    let tiny = decode_motion(&tools, &media, 0, 1, &token).unwrap();
    assert_eq!(tiny.frames.len(), 1);
    assert!(decode_motion(&tools, &media, 29, 1, &token).is_err());
    assert!(decode_motion(&tools, &media, 0, MAX_MOTION_MS + 1, &token).is_err());
    assert!(decode_motion(&tools, &media, media.duration_ms, 1, &token).is_err());
}

#[test]
fn cached_default_stream_and_uncached_first_genuine_video_are_explicit() {
    let cached = MediaTools::discover().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("two real videos.mkv");
    fixture(
        &cached,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=white:s=128x72:r=15:d=1",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=128x72:r=15:d=1",
            "-map",
            "0:v:0",
            "-map",
            "1:v:0",
            "-c:v",
            "ffv1",
            "-disposition:v:0",
            "0",
            "-disposition:v:1",
            "default",
        ],
        &path,
    );
    let media = cached.probe(&path).unwrap();
    let token = AtomicBool::new(false);
    let primary = decode_motion(&cached, &media, 0, 500, &token).unwrap();
    let independent = MediaTools::discover().unwrap();
    let fallback = decode_motion(&independent, &media, 0, 500, &token).unwrap();
    assert_eq!(primary.frames.len(), 6);
    assert_eq!(fallback.frames.len(), 6);
    assert!(primary.frames[0].iter().all(|&luma| luma < 20));
    assert!(fallback.frames[0].iter().all(|&luma| luma > 220));
}

#[test]
fn no_remote_playlist_audio_only_or_precanceled_input_is_analyzed() {
    let tools = MediaTools::discover().unwrap();
    let dir = tempdir().unwrap();
    let sound = dir.path().join("tone.wav");
    fixture(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:d=1",
            "-c:a",
            "pcm_s16le",
        ],
        &sound,
    );
    let playlist = dir.path().join("playlist.m3u8");
    fs::write(
        &playlist,
        b"#EXTM3U\n#EXTINF:1,\n./tone.wav\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    let token = AtomicBool::new(false);
    let fake = |path| Media {
        path,
        duration_ms: 1000,
        has_audio: true,
    };
    for path in [
        sound,
        playlist,
        Path::new("https://example.invalid/source.mp4").to_owned(),
    ] {
        assert!(decode_motion(&tools, &fake(path), 0, 500, &token).is_err());
    }
    let aborted = decode_motion(
        &tools,
        &fake(dir.path().join("not read")),
        0,
        500,
        &AtomicBool::new(true),
    )
    .unwrap_err();
    assert!(aborted.to_string().contains("canceled"));
}

#[test]
fn real_variable_timing_repeats_on_cfr_grid_and_display_rotation_moves_the_axis() {
    let tools = MediaTools::discover().unwrap();
    let dir = tempdir().unwrap();
    let vfr = dir.path().join("vfr.mp4");
    let rotated = dir.path().join("vfr-rotated.mp4");
    fixture(
        &tools,
        &[
            "-f", "lavfi", "-i",
            "nullsrc=s=640x360:r=24:d=1.5,geq=lum='if(gte(X,30+N*4)*lt(X,70+N*4)*gte(Y,100)*lt(Y,140),214,28)':cb=128:cr=128",
            "-vf", "select='eq(mod(n,5),0)+eq(mod(n,7),0)'",
            "-fps_mode", "passthrough", "-c:v", "libx264", "-pix_fmt", "yuv420p",
            "-preset", "ultrafast", "-threads:v", "1",
        ],
        &vfr,
    );
    let remux = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-display_rotation:v:0",
            "90",
            "-i",
        ])
        .arg(&vfr)
        .args(["-map", "0:v:0", "-c:v", "copy"])
        .arg(&rotated)
        .output()
        .unwrap();
    assert!(
        remux.status.success(),
        "rotation fixture: {}",
        String::from_utf8_lossy(&remux.stderr)
    );
    let media = tools.probe(&rotated).unwrap();
    let decoded = decode_motion(&tools, &media, 0, 1200, &AtomicBool::new(false)).unwrap();
    assert_eq!(decoded.frames.len(), 15);
    assert!(
        decoded.frames.windows(2).any(|pair| pair[0] == pair[1]),
        "VFR source is sampled onto a repeated 12-Hz grid"
    );
    let first = center(&decoded, 0);
    let last = center(&decoded, decoded.frames.len() - 1);
    assert!(
        (first[0] - last[0]).abs() < 1.0,
        "rotation should keep X stable: {first:?} -> {last:?}"
    );
    assert!(
        (first[1] - last[1]).abs() > 20.0,
        "horizontal source motion should become vertical: {first:?} -> {last:?}"
    );
}
