//! Independent real FFmpeg verification of captions and styled titles.
//! Synthetic static picture isolates typography; source audio and video PTS
//! are measured from the exported MP4 rather than assumed from the model.

use kadrs::{
    caption_model::{CaptionText, TitleDecoration, TitleFont, TitleStyle},
    compose::render,
    media::MediaTools,
    srt,
    timeline::{Timeline, Title},
};
use serde_json::{json, Value};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};
use tempfile::TempDir;

const W: usize = 416;
const H: usize = 234;
const FPS: usize = 20;
const N: usize = 40;
const B: usize = W * H * 3;
const FIRST: &str = "ШИРОКО ЖЮЯ\n<i>100% %{n}: {кадр} [;], 'да'</i>";
const SECOND: &str = "НИЖНИЙ ТЕКСТ\nЁлка, щука и щёки";
static SERIAL: Mutex<()> = Mutex::new(());

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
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
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn base(tools: &MediaTools, dir: &Path) -> Timeline {
    let path = dir.join("video test [gray].mkv");
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=0x535353:s=416x234:r=20:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=733:sample_rate=48000:duration=2",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&path));
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = FPS as u32;
    t.append_video(tools.probe(&path).unwrap()).unwrap();
    t
}

fn export(tools: &MediaTools, t: &Timeline, path: &Path) -> Vec<u8> {
    let mut progress = Vec::new();
    render(tools, t, path, |p| progress.push(p))
        .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
    assert_eq!(progress.last().copied(), Some(1.0));
    assert!(progress.windows(2).all(|p| p[0] <= p[1]));
    let frames = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(frames.len(), N * B, "frame count for {}", path.display());
    frames
}

fn decode_pcm(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-ac", "2", "-ar", "48000", "-f", "f32le", "pipe:1",
    ]))
    .stdout
}

fn clock(tools: &MediaTools, path: &Path) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    let bin = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    serde_json::from_slice(&run(Command::new(bin).args([
        "-v", "error", "-show_entries", "stream=codec_name,avg_frame_rate,nb_frames,width,height:frame=media_type,best_effort_timestamp_time,nb_samples:format=duration", "-of", "json",
    ]).arg(path)).stdout).unwrap()
}

fn frame(frames: &[u8], n: usize) -> &[u8] {
    &frames[n * B..(n + 1) * B]
}
fn mae(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(&a, &b)| f64::from(a.abs_diff(b)))
        .sum::<f64>()
        / a.len() as f64
}
fn white(p: &[u8]) -> bool {
    p.iter().all(|&x| x >= 168)
}
fn count_px(f: &[u8], predicate: impl Fn(&[u8]) -> bool) -> usize {
    f.chunks_exact(3).filter(|p| predicate(p)).count()
}

fn bands(f: &[u8]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (row, line) in f.chunks_exact(W * 3).enumerate() {
        if count_px(line, white) < 3 {
            continue;
        }
        if let Some(span) = spans.last_mut() {
            // Merge dots/accents separated by a short gap, not whole text lines.
            if row <= span.1 + 3 {
                span.1 = row;
                continue;
            }
        }
        spans.push((row, row));
    }
    spans.retain(|(from, to)| to - from >= 3);
    spans
}

fn changed_white(a: &[u8], b: &[u8], ys: (usize, usize)) -> usize {
    (ys.0..=ys.1)
        .map(|y| {
            let at = y * W * 3;
            a[at..at + W * 3]
                .chunks_exact(3)
                .zip(b[at..at + W * 3].chunks_exact(3))
                .filter(|(p, q)| white(p) != white(q))
                .count()
        })
        .sum()
}

#[test]
fn cyrillic_srt_multiline_stack_half_open_frames_and_true_no_burn() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for render integration tests");
    let dir = TempDir::new().unwrap();
    let base = base(&tools, dir.path());
    let source=format!("\u{feff}1\r\n00:00:00,425 --> 00:00:01,425\r\n{}\r\n\r\n2\r\n00:00:00,925 --> 00:00:01,725\r\n{}\r\n",FIRST.replace('\n',"\r\n"),SECOND.replace('\n',"\r\n"));
    let cues =
        srt::parse(source.as_bytes()).expect("UTF-8 BOM, CRLF, and literal style-looking text");
    assert_eq!(
        cues,
        [
            CaptionText {
                start_ms: 425,
                end_ms: 1425,
                text: FIRST.into()
            },
            CaptionText {
                start_ms: 925,
                end_ms: 1725,
                text: SECOND.into()
            }
        ]
    );
    let mut visible = base.clone();
    visible.replace_captions(cues.clone()).unwrap();
    assert!(visible.captions_visible);
    let project = dir.path().join("subtitle project.kadrs");
    visible.save(&project).unwrap();
    let visible = Timeline::load(&project).unwrap();
    assert_eq!(visible.captions.len(), 2);
    let doc: Value = serde_json::from_slice(&fs::read(project).unwrap()).unwrap();
    assert_eq!(doc["version"], 10);
    let sidecar = dir.path().join("Отдельные русские субтитры.srt");
    srt::write_new(&sidecar, &cues).unwrap();
    assert_eq!(srt::read(&sidecar).unwrap(), cues);
    let original = fs::read(&sidecar).unwrap();
    assert!(srt::write_new(&sidecar, &cues[0..1]).is_err());
    assert_eq!(fs::read(&sidecar).unwrap(), original);
    let base_path = dir.path().join("without-cues.mp4");
    let reference = export(&tools, &base, &base_path);
    let burned_path = dir.path().join("burned-cues.mp4");
    let burned = export(&tools, &visible, &burned_path);
    let mut hidden = visible.clone();
    hidden.captions_visible = false;
    let hidden_path = dir.path().join("no-burn.mp4");
    let clear = export(&tools, &hidden, &hidden_path);
    assert_eq!(
        reference, clear,
        "disabling captions must omit the burn filters entirely"
    );
    assert_eq!(
        hidden.captions.len(),
        2,
        "no-burn must not remove editable captions/sidecar data"
    );

    // 425/925/1425/1725 ms fall halfway between certified 20fps ticks.
    // Half-up quantization yields frames 9/19/29/35; end is exclusive.
    for n in 0..N {
        let count = count_px(frame(&burned, n), white);
        if (9..35).contains(&n) {
            assert!(
                count > 200,
                "subtitles missing from active frame {n}: {count} white glyph pixels"
            );
        } else {
            assert_eq!(
                count, 0,
                "subtitle glyphs leaked outside half-open cues at frame {n}"
            );
            assert!(
                mae(frame(&burned, n), frame(&reference, n)) < 0.7,
                "backing leaked outside cue interval at frame {n}"
            );
        }
    }
    let a = bands(frame(&burned, 12));
    let stacked = bands(frame(&burned, 22));
    let b = bands(frame(&burned, 31));
    eprintln!("Cyrillic line bands: first {a:?}, overlap {stacked:?}, second {b:?}");
    assert_eq!(
        (a.len(), stacked.len(), b.len()),
        (2, 4, 2),
        "each overlapping caption's two lines must be separately visible"
    );
    assert!(
        stacked[1].1 + 5 < stacked[2].0,
        "overlapping cue line bands cannot collide"
    );
    assert!(
        (stacked[3].1 as isize - a[1].1 as isize).abs() <= 3,
        "older cue should remain in bottom position when the newer one overlaps"
    );
    assert!(
        (b[1].1 as isize - a[1].1 as isize).abs() <= 3,
        "remaining cue drops back towards the bottom safe margin"
    );
    assert!(
        stacked[0].0 > H / 2 && stacked[3].1 < H - 5,
        "stack is within bottom safe area rather than clipped to the canvas"
    );
    // The test text contains a frame number expansion. The same active
    // cue's white mask must stay unchanged, not substitute a changing number.
    let literal_stability = changed_white(frame(&burned, 11), frame(&burned, 17), a[1]);
    assert!(
        literal_stability < 18,
        "literal %{{n}} apparently changed between frames: {literal_stability} glyph pixels"
    );
    let mut edited = visible.clone();
    edited
        .replace_captions(vec![
            CaptionText {
                start_ms: 425,
                end_ms: 1425,
                text: "ГОЛОС БВЫЪ\n100% : {кадр} [;], 'да'".into(),
            },
            cues[1].clone(),
        ])
        .unwrap();
    let altered = export(
        &tools,
        &edited,
        &dir.path().join("changed Cyrillic and literal text.mp4"),
    );
    let first = changed_white(frame(&burned, 12), frame(&altered, 12), a[0]);
    let second = changed_white(frame(&burned, 12), frame(&altered, 12), a[1]);
    eprintln!("Actual glyph masks changed {first} Cyrillic pixels and {second} literal-tag/percent pixels");
    assert!(
        first > 75,
        "different same-script text must not appear as repeated replacement glyphs"
    );
    assert!(
        second > 75,
        "tag/percent/braces were stripped, interpreted or not drawn"
    );
    let original_clock = clock(&tools, &base_path);
    assert_eq!(original_clock["streams"][0]["codec_name"], "h264");
    assert_eq!(original_clock["streams"][1]["codec_name"], "aac");
    assert_eq!(original_clock["format"]["duration"], "2.000000");
    let pts: Vec<_> = original_clock["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["media_type"] == "video")
        .map(|f| {
            f["best_effort_timestamp_time"]
                .as_str()
                .unwrap()
                .parse::<f64>()
                .unwrap()
        })
        .collect();
    assert_eq!(pts.len(), N);
    assert!(pts
        .iter()
        .enumerate()
        .all(|(i, &t)| (t - i as f64 / FPS as f64).abs() < 1e-6));
    let pcm = decode_pcm(&tools, &base_path);
    assert!(
        pcm.chunks_exact(4)
            .any(|p| f32::from_le_bytes(p.try_into().unwrap()).abs() > 0.03),
        "test source tone is not silent"
    );
    for path in [&burned_path, &hidden_path] {
        assert_eq!(
            clock(&tools, path),
            original_clock,
            "caption switch must not affect audio/video presentation timing"
        );
        assert_eq!(
            decode_pcm(&tools, path),
            pcm,
            "caption switch must not affect decoded audio"
        );
    }
}

#[test]
fn real_title_sans_mono_colored_box_and_outline_and_legacy_v8_stay_distinct() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for render integration tests");
    let dir = TempDir::new().unwrap();
    let mut plain = base(&tools, dir.path());
    let id = plain.fresh_id().unwrap();
    plain.titles.push(Title {
        id,
        text: "ЖiW 100% {Ё}".into(),
        start_ms: 400,
        end_ms: 1500,
        x: 0.15,
        y: 0.24,
        size: 0.13,
        color: [246, 220, 75],
    });
    let raw = export(&tools, &plain, &dir.path().join("sans.mp4"));
    let mut v8 = json!({"version":8,"timeline":plain});
    for name in [
        "caption_visible",
        "captions_visible",
        "captions",
        "title_styles",
    ] {
        v8["timeline"].as_object_mut().unwrap().remove(name);
    }
    let legacy = dir.path().join("legacy video title.kadrs");
    fs::write(&legacy, serde_json::to_vec_pretty(&v8).unwrap()).unwrap();
    let legacy = Timeline::load(&legacy).expect("legacy v8 title should migrate to Sans/None");
    assert!(legacy.captions.is_empty() && legacy.captions_visible);
    assert_eq!(legacy.title_style(id), TitleStyle::default());
    assert_eq!(
        raw,
        export(&tools, &legacy, &dir.path().join("legacy sans.mp4"))
    );
    let styles = [
        (
            "mono",
            TitleStyle {
                font: TitleFont::Mono,
                decoration: TitleDecoration::None,
                decoration_color: [0, 0, 0],
            },
        ),
        (
            "box",
            TitleStyle {
                font: TitleFont::Mono,
                decoration: TitleDecoration::Box,
                decoration_color: [224, 32, 158],
            },
        ),
        (
            "outline",
            TitleStyle {
                font: TitleFont::Sans,
                decoration: TitleDecoration::Outline,
                decoration_color: [19, 212, 225],
            },
        ),
    ];
    let mut images = Vec::new();
    for (name, style) in styles {
        let mut cut = plain.clone();
        cut.set_title_style(id, style).unwrap();
        let project = dir.path().join(format!("{name} project.kadrs"));
        cut.save(&project).unwrap();
        let reloaded = Timeline::load(&project).unwrap();
        assert_eq!(reloaded.title_style(id), style);
        let output = export(
            &tools,
            &reloaded,
            &dir.path().join(format!("{name} title.mp4")),
        );
        assert!(
            mae(frame(&raw, 7), frame(&output, 7)) < 0.7
                && mae(frame(&raw, 30), frame(&output, 30)) < 0.7,
            "title decorations must obey title in/out boundaries"
        );
        images.push(output);
    }
    let yellow = |p: &[u8]| p[0] > 175 && p[1] > 160 && p[2] < 124;
    let magenta = |p: &[u8]| p[0] > 155 && p[1] < 105 && p[2] > 100;
    let cyan = |p: &[u8]| p[0] < 103 && p[1] > 145 && p[2] > 145;
    let sans = frame(&raw, 16);
    let mono = frame(&images[0], 16);
    let boxed = frame(&images[1], 16);
    let outlined = frame(&images[2], 16);
    let font_change = sans
        .chunks_exact(3)
        .zip(mono.chunks_exact(3))
        .filter(|(a, b)| yellow(a) != yellow(b))
        .count();
    assert!(
        count_px(sans, yellow) > 300 && count_px(mono, yellow) > 300 && font_change > 200,
        "title font selector didn't change the actual glyph mask"
    );
    let box_count = count_px(boxed, magenta);
    let outline_count = count_px(outlined, cyan);
    eprintln!("Mono changes {font_change} fill pixels; Box {box_count} magenta pixels; Outline {outline_count} cyan pixels");
    assert!(
        box_count > 2500,
        "custom Box must paint a contiguous colored backing"
    );
    assert!(
        outline_count > 150 && outline_count * 2 < box_count,
        "custom Outline must visibly follow glyph edges, not become a filled box"
    );
    assert!(
        count_px(boxed, yellow) > 250 && count_px(outlined, yellow) > 250,
        "decorate, don't replace the styled title text"
    );
    assert_eq!(count_px(sans, magenta) + count_px(sans, cyan), 0);
}
