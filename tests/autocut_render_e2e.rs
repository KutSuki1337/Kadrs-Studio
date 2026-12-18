use kadrs::autocut_render::{render_autocut_preview, MAX_AUTOCUT_PREVIEW_MS};
use kadrs::compose;
use kadrs::media::MediaTools;
use kadrs::timeline::{AudioClip, Timeline, TrackKind};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

fn run(mut command: Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn fixture(tools: &MediaTools, fps: u32) -> (tempfile::TempDir, Timeline, [PathBuf; 3]) {
    let home = tempfile::tempdir().unwrap();
    let mut timeline = Timeline::default();
    timeline.base.width = 960;
    timeline.base.height = 540;
    timeline.base.fps = fps;
    let left = home.path().join("Original A.mp4");
    let right = home.path().join("Original B.mp4");
    let soundtrack = home.path().join("Original music.wav");
    for (i, path) in [&left, &right].into_iter().enumerate() {
        let marker = i * 512;
        let filter = format!(
            "nullsrc=s=320x180:r={fps}:d=3,geq=lum='42+172*mod(floor((N+{marker})/pow(2,floor(X/32))),2)':cb=109:cr=153"
        );
        let mut process = Command::new(tools.ffmpeg());
        process
            .args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                &filter,
            ])
            .args([
                "-an",
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-preset",
                "ultrafast",
                "-threads:v",
                "1",
                "-video_track_timescale",
                "120000",
            ])
            .arg(path);
        run(process);
        timeline.append_video(tools.probe(path).unwrap()).unwrap();
    }
    timeline.trim_video(0, 250, 1_000).unwrap();
    timeline.trim_video(1, 1_500, 2_250).unwrap();

    let mut process = Command::new(tools.ffmpeg());
    process
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.32*sin(2*PI*440*t)|0.29*sin(2*PI*701*t):s=48000:d=3",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&soundtrack);
    run(process);
    let (path, duration) = tools.probe_audio(&soundtrack).unwrap();
    timeline.audio.push(AudioClip {
        id: 99,
        path,
        source_duration_ms: duration,
        in_ms: 250,
        out_ms: 1750,
        start_ms: 0,
        gain: 0.77,
        track: 1,
    });
    timeline.validate().unwrap();
    (home, timeline, [left, right, soundtrack])
}

fn decoded_audio(tools: &MediaTools, path: &Path) -> Vec<u8> {
    let mut process = Command::new(tools.ffmpeg());
    process
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]);
    run(process)
}

fn decoded_ids(tools: &MediaTools, path: &Path) -> Vec<u16> {
    let mut process = Command::new(tools.ffmpeg());
    process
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
            "-vf",
            "scale=160:2:flags=area,format=gray",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "gray",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
    let bytes = run(process);
    assert_eq!(bytes.len() % 320, 0);
    bytes
        .chunks_exact(320)
        .map(|frame| {
            (0..10).fold(0, |id, bit| {
                id | (u16::from(frame[8 + 16 * bit] > 125) << bit)
            })
        })
        .collect()
}

fn probe_pts(tools: &MediaTools, path: &Path) -> Value {
    let probe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut process = Command::new(probe);
    process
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
        .arg(path);
    serde_json::from_slice(&run(process)).unwrap()
}

#[test]
fn disposable_preview_preserves_real_24_60_120_cut_ordinals_pts_and_original_pcm() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for AutoCut preview");
    for fps in [24, 60, 120] {
        let (home, candidate, originals) = fixture(&tools, fps);
        let clean = candidate.clone();
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let start = Instant::now();
        let draft =
            render_autocut_preview(&tools, &candidate, &cancel, |p| progress.push(p)).unwrap();
        let draft_elapsed = start.elapsed();
        assert_eq!((draft.width, draft.height, draft.fps), (640, 360, fps));
        assert_eq!(draft.media.duration_ms, 1_500);
        assert!(draft.media.has_audio);
        assert_eq!(candidate, clean, "rendering cannot edit the candidate");
        assert!(progress.windows(2).all(|p| p[0] <= p[1]));
        assert_eq!(progress.first(), Some(&0.0));
        assert_eq!(progress.last(), Some(&1.0));
        assert_eq!(progress.iter().filter(|&&value| value == 1.0).count(), 1);
        assert_eq!(
            std::fs::read_dir(draft.media.path.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        draft.matches_sources(&candidate).unwrap();

        let full = home.path().join("Full original composition.mp4");
        let start = Instant::now();
        compose::render(&tools, &candidate, &full, |_| {}).unwrap();
        let full_elapsed = start.elapsed();
        let expected = (fps / 4..fps)
            .chain((fps * 3 / 2..fps * 9 / 4).map(|id| id + 512))
            .map(|id| id as u16)
            .collect::<Vec<_>>();
        let mut pts = Vec::new();
        for (path, (w, h)) in [(&full, (960, 540)), (&draft.media.path, (640, 360))] {
            let video = probe_pts(&tools, path);
            assert_eq!(video["streams"][0]["width"].as_u64(), Some(w));
            assert_eq!(video["streams"][0]["height"].as_u64(), Some(h));
            assert_eq!(video["streams"][0]["time_base"], format!("1/{fps}"));
            pts.clear();
            pts.extend(
                video["frames"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|f| f["best_effort_timestamp"].as_u64().unwrap()),
            );
            assert_eq!(
                pts,
                (0..u64::from(fps * 3 / 2)).collect::<Vec<_>>(),
                "{fps} FPS"
            );
            assert_eq!(decoded_ids(&tools, path), expected, "{fps} FPS");
        }
        let sound = decoded_audio(&tools, &draft.media.path);
        assert!(sound
            .chunks_exact(4)
            .any(|s| f32::from_le_bytes(s.try_into().unwrap()).abs() > 0.1));
        assert_eq!(
            sound,
            decoded_audio(&tools, &full),
            "original stereo PCM at {fps} FPS"
        );
        let bytes = std::fs::metadata(&draft.media.path).unwrap().len();
        eprintln!(
            "{fps} FPS: preview {draft_elapsed:?}, full {full_elapsed:?}, preview bytes={bytes}"
        );

        // A byte-identical fresh inode is still a changed original binding.
        let replacement = tempfile::NamedTempFile::new_in(home.path()).unwrap();
        std::fs::copy(&originals[0], replacement.path()).unwrap();
        replacement.persist(&originals[0]).unwrap();
        assert!(draft
            .matches_sources(&candidate)
            .unwrap_err()
            .to_string()
            .contains("changed"));
        let directory = draft.media.path.parent().unwrap().to_path_buf();
        drop(draft);
        assert!(
            !directory.exists(),
            "dropping the lease must remove its private draft"
        );
    }
}

#[test]
fn actual_preview_cancellation_and_input_bounds_do_not_produce_a_lease() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for AutoCut preview");
    let (home, mut candidate, originals) = fixture(&tools, 24);
    candidate
        .set_track_enabled(TrackKind::Audio, 1, false)
        .unwrap();
    let cancel = AtomicBool::new(false);
    let error = render_autocut_preview(&tools, &candidate, &cancel, |_| panic!("preflight only"))
        .unwrap_err();
    assert!(error.to_string().contains("soundtrack"));

    candidate
        .set_track_enabled(TrackKind::Audio, 1, true)
        .unwrap();
    let error = render_autocut_preview(&tools, &candidate, &cancel, |progress| {
        assert!(progress < 1.0, "cancellation cannot report complete");
        if progress > 0.0 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    assert!(format!("{error:#}").contains("canceled"), "{error:#}");

    cancel.store(false, Ordering::Relaxed);
    let replacement = tempfile::NamedTempFile::new_in(home.path()).unwrap();
    std::fs::copy(&originals[0], replacement.path()).unwrap();
    let mut replacement = Some(replacement);
    let stale = render_autocut_preview(&tools, &candidate, &cancel, |progress| {
        assert!(progress < 1.0, "stale output cannot report complete");
        // The normal compose output is privately written. Replacing an
        // original now must still be caught before revealing the draft.
        if progress >= 0.97 {
            if let Some(replacement) = replacement.take() {
                replacement.persist(&originals[0]).unwrap();
            }
        }
    })
    .unwrap_err();
    assert!(replacement.is_none());
    assert!(format!("{stale:#}").contains("changed"), "{stale:#}");

    candidate.base.clips[0].media.duration_ms = MAX_AUTOCUT_PREVIEW_MS + 10_000;
    candidate.base.clips[0].out_ms = MAX_AUTOCUT_PREVIEW_MS + 5_000;
    let error = render_autocut_preview(&tools, &candidate, &cancel, |_| panic!("preflight only"))
        .unwrap_err();
    assert!(error.to_string().contains("45 seconds"), "{error:#}");
}
