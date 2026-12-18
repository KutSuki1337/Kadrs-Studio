//! Real CPU integration tests. No network, external media, GPU, or test-only app paths.
//! Requires the same FFmpeg/ffprobe and libx264/AAC encoders as production export.

use kadrs::{export::export, media::MediaTools, model::Project};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 128;
const FPS: u32 = 20;
const AUDIO_RATE: usize = 48_000;
const RGB_FRAME_BYTES: usize = WIDTH as usize * HEIGHT as usize * 3;
const RGBA_FRAME_BYTES: usize = WIDTH as usize * HEIGHT as usize * 4;
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
static MEDIA_LOCK: Mutex<()> = Mutex::new(());

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        loop {
            let suffix = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!("kadrs-e2e-{}-{suffix}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create test directory {}: {err}", dir.display()),
            }
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if env::var_os("KADRS_KEEP_TEST_MEDIA").is_some() {
            eprintln!("retained QA fixture directory: {}", self.0.display());
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|err| panic!("start {cmd:?}: {err}"));
    assert!(
        output.status.success(),
        "{cmd:?} returned {}:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn source(tools: &MediaTools, path: &Path, lavfi: &str, with_audio: bool) {
    let mut cmd = ffmpeg(tools);
    cmd.args(["-f", "lavfi", "-i", lavfi]);
    if with_audio {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=480:sample_rate=48000:duration=1.5",
            "-c:a",
            "pcm_s16le",
        ]);
    } else {
        cmd.arg("-an");
    }
    run(cmd.args(["-c:v", "ffv1", "-threads:v", "1"]).arg(path));
}

fn tone_patch(tools: &MediaTools, dir: &TestDir) -> PathBuf {
    let path = dir.file("цвет и звук.mkv");
    source(
        tools,
        &path,
        concat!(
            "color=black:s=192x128:r=20:d=1.5,",
            "drawbox=x=0:y=0:w=iw:h=ih:c=red:t=fill:enable='lt(t,0.5)',",
            "drawbox=x=0:y=0:w=iw:h=ih:c=green:t=fill:enable='between(t,0.5,0.999)',",
            "drawbox=x=0:y=0:w=iw:h=ih:c=blue:t=fill:enable='gte(t,1)'",
        ),
        true,
    );
    path
}

fn silent_patch(tools: &MediaTools, dir: &TestDir) -> PathBuf {
    let path = dir.file("silent portrait.mkv");
    source(tools, &path, "color=yellow:s=96x128:r=20:d=0.5", false);
    path
}

fn moving_patch(tools: &MediaTools, dir: &TestDir) -> PathBuf {
    let path = dir.file("moving box.mkv");
    source(
        tools,
        &path,
        concat!(
            "nullsrc=s=192x128:r=20:d=2,",
            "geq=lum='if(between(X,16+4*N,39+4*N)*between(Y,40,87),235,16)':cb=128:cr=128",
        ),
        false,
    );
    path
}

fn project() -> Project {
    let mut p = Project::default();
    p.width = WIDTH;
    p.height = HEIGHT;
    p.fps = FPS;
    p
}

fn rgb_video(tools: &MediaTools, path: &Path) -> Vec<u8> {
    let mut cmd = ffmpeg(tools);
    run(cmd.args(["-threads", "1", "-i"]).arg(path).args([
        "-map",
        "0:v:0",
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
    ]))
    .stdout
}

fn audio_samples(tools: &MediaTools, path: &Path) -> Vec<f32> {
    let mut cmd = ffmpeg(tools);
    let bytes = run(cmd.arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1",
    ]))
    .stdout;
    assert_eq!(bytes.len() % 4, 0);
    bytes
        .chunks_exact(4)
        .map(|x| f32::from_le_bytes(x.try_into().unwrap()))
        .collect()
}

fn pixel(data: &[u8], frame: usize, x: usize, y: usize) -> [u8; 3] {
    assert!(x < WIDTH as usize && y < HEIGHT as usize);
    let offset = frame * RGB_FRAME_BYTES + 3 * (y * WIDTH as usize + x);
    data[offset..offset + 3].try_into().unwrap()
}

fn rgba_pixel(data: &[u8], x: usize, y: usize) -> [u8; 4] {
    let offset = 4 * (y * WIDTH as usize + x);
    data[offset..offset + 4].try_into().unwrap()
}

fn near_color(actual: [u8; 3], expected: [u8; 3], tolerance: u8, desc: &str) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(value, expected)| value.abs_diff(expected) <= tolerance),
        "{desc}: expected ~{expected:?}, got {actual:?}"
    );
}

fn export_checked(tools: &MediaTools, project: &Project, path: &Path) {
    let mut progress = Vec::new();
    export(tools, project, path, |value| progress.push(value))
        .unwrap_or_else(|err| panic!("export to {} failed: {err:#}", path.display()));
    assert!(path.metadata().unwrap().len() > 0, "export is empty");
    assert!(
        progress
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
        "unexpected export progress: {progress:?}"
    );
    assert!(
        progress.windows(2).all(|pair| pair[0] <= pair[1]),
        "regressing export progress: {progress:?}"
    );
    assert!(
        progress.last().is_some_and(|p| (p - 1.0).abs() < 0.0001),
        "export never reported completion: {progress:?}"
    );
}

fn rms(samples: &[f32]) -> f64 {
    let power = samples.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
    (power / samples.len() as f64).sqrt()
}

fn tone_magnitude(samples: &[f32], hz: f64) -> f64 {
    let phase_step = std::f64::consts::TAU * hz / AUDIO_RATE as f64;
    let (re, im) = samples
        .iter()
        .enumerate()
        .fold((0., 0.), |(re, im), (i, &x)| {
            let (s, c) = (i as f64 * phase_step).sin_cos();
            (re + f64::from(x) * c, im + f64::from(x) * s)
        });
    re.hypot(im) / samples.len() as f64
}

fn sample_range(samples: &[f32], start_ms: usize, end_ms: usize) -> &[f32] {
    &samples[start_ms * AUDIO_RATE / 1000..end_ms * AUDIO_RATE / 1000]
}

fn verify_mux(tools: &MediaTools, path: &Path) {
    // Use ffprobe independent of MediaTools::probe, so the exporter and test do
    // not share the same metadata parser. Support sibling Windows binaries.
    let candidate = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    let executable = if candidate.is_file() {
        candidate
    } else {
        PathBuf::from("ffprobe")
    };
    let output = run(Command::new(executable)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,width,height,avg_frame_rate,pix_fmt:format=format_name",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path));
    let meta = String::from_utf8(output.stdout).unwrap();
    let codecs: Vec<_> = meta
        .lines()
        .filter_map(|line| line.strip_prefix("codec_name="))
        .collect();
    assert_eq!(codecs, ["h264", "aac"], "mux:\n{meta}");
    let expected_fields = [
        "pix_fmt=yuv420p".into(),
        format!("width={WIDTH}"),
        format!("height={HEIGHT}"),
        format!("avg_frame_rate={FPS}/1"),
    ];
    for field in expected_fields {
        assert!(
            meta.lines().any(|line| line == field),
            "missing {field}:\n{meta}"
        );
    }
    assert!(
        meta.lines().any(|line| line.starts_with("format_name=")
            && line
                .trim_start_matches("format_name=")
                .split(',')
                .any(|name| name == "mp4")),
        "expected the MP4 container:\n{meta}"
    );
}

#[test]
fn edit_roundtrip_and_export_preserve_picture_sound_order_and_timing() {
    let _serial = MEDIA_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for media integration tests");
    let dir = TestDir::new();
    let tone_path = tone_patch(&tools, &dir);
    let portrait_path = silent_patch(&tools, &dir);
    let tone = tools.probe(&tone_path).expect("probe source with PCM");
    let portrait = tools
        .probe(&portrait_path)
        .expect("probe video-only source");
    assert_eq!((tone.duration_ms, tone.has_audio), (1500, true));
    assert_eq!((portrait.duration_ms, portrait.has_audio), (500, false));

    let mut project = project();
    let first = project.append(tone.clone()).unwrap();
    project.trim(0, 250, 1250).unwrap();
    let third = project.split(0, 750).unwrap();
    let second = project.append(portrait).unwrap();
    project.move_clip(2, 1).unwrap();
    project.append(tone).unwrap();
    project.remove(3).unwrap();
    project.clips[0].volume = 0.25;
    assert_eq!(project.duration_ms(), 1500);

    let project_path = dir.file("монтаж.kadrs.json");
    project.save(&project_path).unwrap();
    let project = Project::load(&project_path).unwrap();
    assert_eq!(
        (project.width, project.height, project.fps),
        (WIDTH, HEIGHT, FPS)
    );
    assert_eq!(project.duration_ms(), 1500);
    assert_eq!(
        project
            .clips
            .iter()
            .map(|x| (x.id, x.in_ms, x.out_ms))
            .collect::<Vec<_>>(),
        [(first, 250, 750), (second, 0, 500), (third, 750, 1250)]
    );
    assert_eq!(project.clips[0].volume, 0.25);

    let out = dir.file("готовое видео.mp4");
    export_checked(&tools, &project, &out);
    verify_mux(&tools, &out);

    let video = rgb_video(&tools, &out);
    assert_eq!(
        video.len(),
        30 * RGB_FRAME_BYTES,
        "expected exactly 30 decoded video frames"
    );
    let reds = [255, 0, 0];
    let greens = [0, 128, 0];
    let blues = [0, 0, 255];
    let yellows = [255, 255, 0];
    let black = [0, 0, 0];
    for (frame, color) in [
        (0, reds),
        (4, reds),
        (5, greens),
        (9, greens),
        (10, yellows),
        (19, yellows),
        (20, greens),
        (24, greens),
        (25, blues),
        (29, blues),
    ] {
        near_color(
            pixel(&video, frame, 96, 64),
            color,
            19,
            &format!("frame {frame} center"),
        );
    }
    // A 96x128 square-pixel source must remain 96x128 inside the 192x128 canvas.
    for (x, color) in [
        (12, black),
        (40, black),
        (56, yellows),
        (136, yellows),
        (152, black),
        (180, black),
    ] {
        near_color(
            pixel(&video, 14, x, 64),
            color,
            22,
            &format!("portrait center row x={x}"),
        );
    }

    let audio = audio_samples(&tools, &out);
    let expected_samples = 3 * AUDIO_RATE / 2;
    // AAC packet rounding/flush is at most about one frame here.
    assert!(
        audio.len().abs_diff(expected_samples) <= 1024,
        "decoded {} samples instead of ~{expected_samples}",
        audio.len()
    );
    let quiet = sample_range(&audio, 120, 420);
    let silent = sample_range(&audio, 580, 920);
    let loud = sample_range(&audio, 1080, 1380);
    let quiet_rms = rms(quiet);
    let loud_rms = rms(loud);
    let silent_rms = rms(silent);
    assert!(loud_rms > 0.035, "missing loud audio: RMS {loud_rms}");
    assert!(
        silent_rms < 0.0015,
        "video-only clip is not silent: RMS {silent_rms}"
    );
    assert!(
        (0.20..0.30).contains(&(quiet_rms / loud_rms)),
        "volume expected 0.25, measured {:.3} (RMS {quiet_rms} / {loud_rms})",
        quiet_rms / loud_rms
    );
    assert!(
        tone_magnitude(loud, 480.0) > 10.0 * tone_magnitude(loud, 540.0).max(0.0001),
        "exported audio lost its expected 480 Hz tone"
    );
}

#[test]
fn motion_trail_is_causal_visible_and_resets_at_clip_boundaries() {
    let _serial = MEDIA_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for media integration tests");
    let dir = TestDir::new();
    let moving = tools.probe(&moving_patch(&tools, &dir)).unwrap();
    let portrait = tools.probe(&silent_patch(&tools, &dir)).unwrap();
    let mut project = project();
    for index in 0..2 {
        project.append(moving.clone()).unwrap();
        project.trim(index, 250, 1000).unwrap();
    }
    project.append(portrait).unwrap();
    project.clips[1].blur_frames = 4;
    project.clips[2].blur_frames = 4;

    let out = dir.file("motion trail.mp4");
    export_checked(&tools, &project, &out);
    let video = rgb_video(&tools, &out);
    assert_eq!(video.len(), 40 * RGB_FRAME_BYTES);

    let black = [0, 0, 0];
    let white = [255, 255, 255];
    // Both clips' first frame is n=5 in the source; n=4's leading edge is x=32.
    // The preceding timeline clip ends on n=19, whose box covers x=100.
    near_color(
        pixel(&video, 15, 54, 64),
        white,
        17,
        "first blurred frame remains bright",
    );
    near_color(
        pixel(&video, 15, 32, 64),
        black,
        17,
        "no frames before the trim enter the trail",
    );
    near_color(
        pixel(&video, 15, 100, 64),
        black,
        17,
        "no trail from preceding clip",
    );
    // On the first frame of the following (also blurred) clip, yellow is pure.
    near_color(
        pixel(&video, 30, 96, 64),
        [255, 255, 0],
        19,
        "fresh history on next clip",
    );

    // Source n=11 at 550 ms: x=60..83. In a causal 4-frame blend the
    // n=8..11 windows overlap at x=64, while x=50 and x=82 hit only one frame.
    for (x, clean, blurred) in [(50, 0, 64), (82, 255, 64), (64, 255, 255), (92, 0, 0)] {
        near_color(
            pixel(&video, 6, x, 64),
            [clean; 3],
            18,
            &format!("clean x={x}"),
        );
        near_color(
            pixel(&video, 21, x, 64),
            [blurred; 3],
            24,
            &format!("causal blur x={x}"),
        );
    }
    near_color(
        pixel(&video, 21, 64, 20),
        black,
        15,
        "unmoving background stays black",
    );

    let clip = &project.clips[1];
    let first_preview = tools
        .preview(clip, 250, WIDTH, HEIGHT, FPS)
        .expect("preview at clip in point");
    let preview = tools
        .preview(clip, 550, WIDTH, HEIGHT, FPS)
        .expect("preview with motion trailer");
    for (decoded, rendered) in [(15, first_preview), (21, preview)] {
        assert_eq!(rendered.len(), RGBA_FRAME_BYTES);
        for (x, y) in [
            (32, 64),
            (50, 64),
            (64, 64),
            (82, 64),
            (92, 64),
            (100, 64),
            (64, 20),
        ] {
            let [r, g, b, alpha] = rgba_pixel(&rendered, x, y);
            assert_eq!(alpha, 255, "preview alpha at ({x}, {y})");
            near_color(
                [r, g, b],
                pixel(&video, decoded, x, y),
                25,
                &format!("preview matches decoded frame {decoded} at ({x}, {y})"),
            );
        }
    }
}
