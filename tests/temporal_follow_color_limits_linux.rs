//! Independent legacy-scope controls for first effective Freeze + Follow metadata.
//! Invoke this same public-entry test with --nocapture on both pinned engines:
//! CONTROL rows include the MP4, decoded planes, AAC packets/clock and stereo PCM.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_assets::sha256_hex,
    compose::{
        render_draft_proxies, render_original_draft_cancelable, render_with_settings,
        render_with_settings_cancelable,
    },
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    model::Media,
    motion_dna::{
        MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample,
    },
    motion_transition::SourceStamp,
    proxy_cache::{ProxyCache, ProxyEntry, ProxySize},
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::{request_for, TemporalFollow},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

const SMALL: (u32, u32) = (192, 108);
const LARGE: (u32, u32) = (768, 432);
const DRAFT: (u32, u32) = (512, 288);
const CUSTOM: (u32, u32) = (320, 180);
const FPS: u32 = 24;
const STROKE: u64 = 7;
const PROOF_TAGS: [&str; 4] = ["tv", "bt709", "bt709", "bt709"];
const TAG_KEYS: [&str; 4] = [
    "color_range",
    "color_space",
    "color_transfer",
    "color_primaries",
];

#[derive(Clone, Copy)]
struct Signal {
    sar: &'static str,
    matrix: &'static str,
    transfer: &'static str,
    primaries: &'static str,
    pix: &'static str,
    rail: usize,
}

const STRICT: Signal = Signal {
    sar: "1/1",
    matrix: "bt709",
    transfer: "bt709",
    primaries: "bt709",
    pix: "yuv420p",
    rail: 0,
};
const UNKNOWN_SAR: Signal = Signal { sar: "0", ..STRICT };
const WIDE_SAR: Signal = Signal {
    sar: "4/3",
    ..STRICT
};
const UNKNOWN_MATRIX: Signal = Signal {
    matrix: "unknown",
    rail: 1,
    ..STRICT
};
const SD: Signal = Signal {
    matrix: "smpte170m",
    transfer: "smpte170m",
    primaries: "smpte170m",
    ..STRICT
};
const PQ10: Signal = Signal {
    matrix: "bt2020nc",
    transfer: "smpte2084",
    primaries: "bt2020",
    pix: "yuv420p10le",
    ..STRICT
};

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn ffprobe(tools: &MediaTools) -> Command {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = Command::new(if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    });
    c.args(["-v", "error", "-of", "json"]);
    c
}

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let done = c.output().with_context(|| format!("Run {c:?}"))?;
    ensure!(
        done.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    Ok(done.stdout)
}

fn probe(tools: &MediaTools, path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&run(ffprobe(tools).args([
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=codec_name,width,height,pix_fmt,time_base,sample_aspect_ratio,display_aspect_ratio,color_range,color_space,color_transfer,color_primaries:frame=pts,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries",
    ]).arg(path))?)?)
}

fn frames(report: &Value, size: (u32, u32), fps: u32, count: usize) -> Result<&[Value]> {
    let stream = &report["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["width"], size.0);
    assert_eq!(stream["height"], size.1);
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("rational video clock")?;
    let (a, b): (u64, u64) = (a.parse()?, b.parse()?);
    assert!(a > 0 && b > 0);
    let frames = report["frames"]
        .as_array()
        .context("decoded video pictures")?;
    assert_eq!(frames.len(), count);
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(
            frame["pts"].as_u64().context("video PTS")? * a * u64::from(fps),
            n as u64 * b,
            "physical presentation frame {n}"
        );
    }
    Ok(frames)
}

fn cell(id: usize, k: usize) -> bool {
    match k {
        0 => true,
        1 => false,
        2..=8 => (id >> (k - 2)) & 1 != 0,
        _ => (id >> (k - 9)) & 1 == 0,
    }
}

fn make_original(
    tools: &MediaTools,
    path: &Path,
    size: (u32, u32),
    signal: Signal,
) -> Result<Media> {
    let (w, h) = (size.0 as usize, size.1 as usize);
    let mut child = ffmpeg(tools).args([
        "-f", "rawvideo", "-pix_fmt", "yuv420p", "-video_size", &format!("{w}x{h}"),
        "-framerate", "24", "-i", "pipe:0", "-f", "lavfi", "-i",
        "aevalsrc=0.25*sin(2*PI*487*t)|0.16*sin(2*PI*811*t):s=48000:d=1:c=stereo",
        "-map", "0:v:0", "-map", "1:a:0", "-vf", &format!(
            "format={},setsar={},setparams=range=limited:colorspace={}:color_trc={}:color_primaries={}",
            signal.pix,signal.sar,signal.matrix,signal.transfer,signal.primaries),
        "-c:v", "libx264", "-preset", "ultrafast", "-threads:v", "1", "-qp", "0", "-bf", "0",
        "-video_track_timescale", "24000", "-movflags", "+write_colr", "-c:a", "pcm_s16le",
    ]).arg(path).stdin(Stdio::piped()).stderr(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    let written = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("encoder stdin")?;
        let mut yuv = vec![0; w * h * 3 / 2];
        for n in 0..FPS as usize {
            yuv[..w * h].fill(if n % 2 == 0 { 45 } else { 184 } + (n / 2) as u8);
            yuv[w * h..w * h * 5 / 4].fill(98 + (n / 4) as u8);
            yuv[w * h * 5 / 4..].fill(154 - (n / 4) as u8);
            for (row, y_ref) in [18, 82].into_iter().enumerate() {
                let code = n + 32 * signal.rail;
                let code = if row == 0 { code } else { 127 - code };
                for bit in 0..16 {
                    let x = 24 + 9 * bit;
                    for y in (y_ref * h / 108)..((y_ref + 8) * h / 108) {
                        yuv[y * w + x * w / 192..y * w + (x + 9) * w / 192]
                            .fill(if cell(code, bit) { 215 } else { 28 });
                    }
                }
            }
            writer.write_all(&yuv)?;
        }
        Ok(())
    })();
    let done = child.wait_with_output()?;
    ensure!(
        done.status.success(),
        "make original: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    written?;
    // Real QuickTime free box at the end, not part of any picture/timing.
    let mut append = fs::OpenOptions::new().append(true).open(path)?;
    append.write_all(b"\0\0\0\x10freeoriginal")?;
    drop(append);

    let report = probe(tools, path)?;
    let stream = &report["streams"][0];
    assert_eq!(stream["pix_fmt"], signal.pix);
    for entry in std::iter::once(stream).chain(frames(&report, size, FPS, FPS as usize)?) {
        if signal.sar == "0" {
            assert!(
                missing_sar(entry),
                "media must have physically unknown SAR: {entry}"
            );
        } else {
            assert_eq!(entry["sample_aspect_ratio"], signal.sar.replace('/', ":"));
        }
        for (field, expected) in
            TAG_KEYS
                .into_iter()
                .zip(["tv", signal.matrix, signal.transfer, signal.primaries])
        {
            if expected == "unknown" {
                assert!(
                    entry[field].is_null() || entry[field] == "unknown",
                    "genuinely unproved matrix: {entry}"
                );
            } else {
                assert_eq!(entry[field], expected, "authored source signal: {entry}");
            }
        }
    }
    let source = tools.probe(path)?;
    assert_eq!(source.duration_ms, 1000);
    assert!(source.has_audio);
    Ok(source)
}

fn missing_sar(entry: &Value) -> bool {
    let s = &entry["sample_aspect_ratio"];
    s.is_null() || s == "N/A" || s == "0:1"
}

fn proved(entry: &Value) -> bool {
    entry["sample_aspect_ratio"] == "1:1"
        && TAG_KEYS
            .into_iter()
            .zip(PROOF_TAGS)
            .all(|(field, tag)| entry[field] == tag)
}

#[derive(Clone, Copy)]
enum State {
    Active,
    Dormant,
    ZeroAlpha,
    SelfDonor,
    OffCanvas,
    Delay,
}

fn timeline(size: (u32, u32), originals: &[&Media]) -> Result<Timeline> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (size.0, size.1, FPS);
    for &source in originals {
        cut.append_video(source.clone())?;
    }
    Ok(cut)
}

fn author(cut: &mut Timeline, place: usize, state: State) -> Result<()> {
    let id = cut.base.clips[place].id;
    let (start, end, reference, anchor) = if matches!(state, State::SelfDonor) {
        (375, 400, 390, 375)
    } else {
        (250, 500, 375, 125)
    };
    let mode = if matches!(state, State::Delay) {
        TemporalMode::Delay { delay_ms: 125 }
    } else {
        TemporalMode::Freeze { anchor_ms: anchor }
    };
    cut.set_temporal_strokes(
        id,
        vec![TemporalStroke {
            id: STROKE,
            start_ms: start,
            end_ms: end,
            mode,
            points: vec![BrushPoint { x: 0.5, y: 0.5 }],
            radius: 0.085,
            feather: 0.0,
            strength: if matches!(state, State::ZeroAlpha) {
                0.0001
            } else {
                1.0
            },
        }],
    )?;
    let req = request_for(cut, id, STROKE, reference)?;
    // Use observed, every-second physical CFR picture, starting at the
    // first actual integer 24 fps ordinal at or after the millisecond seek.
    let first = (req.seek_ms * 24).div_ceil(1000) * 1000 - req.seek_ms * 24;
    let ticks = (0u64..)
        .map(|i| i * 2000)
        .take_while(|tick| first + tick < req.window_ms * 24)
        .collect::<Vec<_>>();
    let samples = ticks
        .iter()
        .enumerate()
        .map(|(i, &pts)| MotionSample {
            at_ms: ((pts + 12) / 24) as u32,
            // For off-canvas: donor #3 is on the zero plateau, reference #9
            // is on 1.5× width, so *every* donor sample is off the left edge.
            x: if matches!(state, State::OffCanvas) {
                if i >= 3 {
                    1.5
                } else {
                    0.0
                }
            } else {
                i as f32 / 64.0
            },
            y: 0.0,
            confidence: 1.0,
            quality: if i == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            },
        })
        .collect();
    let profile = MotionProfile {
        samples,
        similarity: Some(MotionSimilarity {
            samples: vec![
                SimilaritySample {
                    log2_zoom: 0.0,
                    roll_deg: 0.0
                };
                ticks.len()
            ],
            translation_enabled: true,
            zoom_enabled: false,
            roll_enabled: false,
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 24000,
                first_pts: i64::try_from(first)?,
                ticks,
            }),
        }),
    };
    let proof = TemporalFollow {
        clip_id: id,
        stroke_id: STROKE,
        trim_in_ms: req.clip.in_ms,
        trim_out_ms: req.clip.out_ms,
        stroke_start_ms: start,
        stroke_end_ms: end,
        mode,
        reference_ms: reference,
        seek_ms: req.seek_ms,
        window_ms: req.window_ms,
        fit_width: 320,
        fit_height: 180,
        profile,
        source: SourceStamp::read(&req.clip.media.path)?,
        strength: if matches!(state, State::Dormant) {
            0.0
        } else {
            1.0
        },
    };
    cut.set_temporal_follow(id, STROKE, Some(proof))?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Route<'a> {
    Configured {
        size: (u32, u32),
        fps: u32,
    },
    Draft {
        authored: (u32, u32),
    },
    Proxy {
        entries: &'a BTreeMap<PathBuf, ProxyEntry>,
        used: Option<u64>,
    },
}

struct Output {
    path: PathBuf,
    size: (u32, u32),
    video: Value,
    yuv: Vec<u8>,
    hashes: [String; 4],
}
impl Output {
    fn not_proved(&self) {
        assert!(
            !std::iter::once(&self.video["streams"][0])
                .chain(self.video["frames"].as_array().unwrap())
                .all(proved),
            "unexpected newly certified TV/709 square programme: {:?}",
            self.path
        );
    }
    fn all_proved(&self) {
        assert!(
            std::iter::once(&self.video["streams"][0])
                .chain(self.video["frames"].as_array().unwrap())
                .all(proved),
            "legacy tagged output: {:?}",
            self.path
        );
    }
    fn pixel(&self, n: usize, x: usize, y: usize) -> u8 {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        self.yuv[n * (w * h * 3 / 2) + y * w + x]
    }
    fn center(&self, n: usize) -> u8 {
        self.pixel(n, self.size.0 as usize / 2, self.size.1 as usize / 2)
    }
    fn assert_rail(&self, n: usize, id: usize) {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        for (y, code) in [(22, id), (86, 127 - id)] {
            for bit in 0..16 {
                let value = self.pixel(n, (28 + 9 * bit) * w / 192, y * h / 108);
                assert!(
                    if cell(code, bit) {
                        value > 175
                    } else {
                        value < 65
                    },
                    "wrong source picture {id} at {n}, y {y}, k {bit}, got Y{value}"
                );
            }
        }
    }
    fn same_sound(&self, other: &Self) {
        assert_eq!(
            self.hashes[2..],
            other.hashes[2..],
            "AAC packets, packet times or stereo PCM changed"
        );
    }
}

fn configured(cut: &Timeline, size: (u32, u32), fps: u32) -> ExportSettings {
    ExportSettings {
        width: size.0,
        height: size.1,
        fps,
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(cut)
    }
}

fn render(
    tools: &MediaTools,
    root: &Path,
    label: &str,
    cut: &Timeline,
    route: Route<'_>,
) -> Result<Output> {
    let path = root.join(format!("{label}.mp4"));
    let cancel = AtomicBool::new(false);
    let size = (cut.base.width, cut.base.height);
    let (size, fps) = match route {
        Route::Configured { size, fps } => {
            render_with_settings(tools, cut, &path, &configured(cut, size, fps), |_| {})?;
            (size, fps)
        }
        Route::Draft { authored } => {
            render_original_draft_cancelable(tools, cut, &path, authored, &cancel, |_| {})?;
            (size, FPS)
        }
        Route::Proxy { entries, used } => {
            let selected = render_draft_proxies(tools, cut, &path, entries, &cancel, |_| {})?;
            assert_eq!(
                selected,
                used.into_iter().collect::<Vec<_>>(),
                "genuine proxy substitution vs checked original fallback"
            );
            (size, FPS)
        }
    };
    let count = (cut.duration_ms() * u64::from(fps) / 1000) as usize;
    let video = probe(tools, &path)?;
    let measured = frames(&video, size, fps, count)?;
    let yuv = run(ffmpeg(tools).arg("-i").arg(&path).args([
        "-map",
        "0:v:0",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(yuv.len(), count * size.0 as usize * size.1 as usize * 3 / 2);
    let pcm = run(ffmpeg(tools).arg("-i").arg(&path).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(pcm.len() >= count * 48_000 * 4 / fps as usize && pcm.iter().any(|&v| v != 0));
    let aac = run(ffprobe(tools)
        .args([
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=pts,dts,duration,size,flags,data_hash",
        ])
        .arg(&path))?;
    let parsed: Value = serde_json::from_slice(&aac)?;
    let packets = parsed["packets"]
        .as_array()
        .context("AAC packet clock and payload digests")?;
    assert!(
        !packets.is_empty()
            && packets.iter().all(|p| p["data_hash"]
                .as_str()
                .is_some_and(|s| s.starts_with("SHA256:")))
    );
    let hashes = [
        sha256_hex(&fs::read(&path)?),
        sha256_hex(&yuv),
        sha256_hex(&pcm),
        sha256_hex(&aac),
    ];
    let tags = |entry: &Value| {
        [
            "sample_aspect_ratio",
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ]
        .map(|key| entry[key].as_str().unwrap_or("-"))
        .join("/")
    };
    eprintln!("CONTROL {label} {}x{} {fps}fps/{count} mp4={} yuv={} pcm={} aac={} stream={} first={} last={}",
        size.0,size.1,hashes[0],hashes[1],hashes[2],hashes[3],tags(&video["streams"][0]),tags(&measured[0]),tags(&measured[count-1]));
    Ok(Output {
        path,
        size,
        video,
        yuv,
        hashes,
    })
}

#[test]
fn unproved_follow_exports_keep_legacy_result_and_ordinary_picture_authority() -> Result<()> {
    let tools =
        MediaTools::discover().context("FFmpeg/FFprobe are required for real Follow controls")?;
    let d = tempfile::tempdir()?;
    let root = d.path();
    let route = Route::Configured {
        size: SMALL,
        fps: FPS,
    };
    let known = make_original(&tools, &root.join("known.mov"), SMALL, STRICT)?;
    let untagged = make_original(
        &tools,
        &root.join("unknown-matrix.mov"),
        SMALL,
        UNKNOWN_MATRIX,
    )?;
    for (tag, media) in [
        (
            "unknown-sar",
            make_original(&tools, &root.join("unknown-sar.mov"), SMALL, UNKNOWN_SAR)?,
        ),
        (
            "non-square-sar",
            make_original(&tools, &root.join("non-square.mov"), SMALL, WIDE_SAR)?,
        ),
        ("unknown-matrix", untagged.clone()),
        (
            "bt601",
            make_original(&tools, &root.join("smpte170m.mov"), SMALL, SD)?,
        ),
        (
            "pq-10bit",
            make_original(&tools, &root.join("pq10.mov"), SMALL, PQ10)?,
        ),
    ] {
        let mut active = timeline(SMALL, &[&media])?;
        author(&mut active, 0, State::Active)?;
        let out = render(&tools, root, tag, &active, route)?;
        out.not_proved();
        assert!(
            out.center(6) > 145,
            "the old Follow/Freeze donor must still be painted on even recipient #6: {tag}"
        );
        if tag != "non-square-sar" {
            out.assert_rail(6, if tag == "unknown-matrix" { 38 } else { 6 });
        }
    }
    for (label, originals, owner) in [
        ("known-then-unknown", [&known, &untagged], 0),
        ("unknown-then-known", [&untagged, &known], 1),
    ] {
        let mut cut = timeline(SMALL, &originals)?;
        author(&mut cut, owner, State::Active)?;
        let out = render(&tools, root, label, &cut, route)?;
        out.not_proved();
        for (place, media) in originals.into_iter().enumerate() {
            out.assert_rail(
                place * 24 + 6,
                if media.path == known.path { 6 } else { 38 },
            );
        }
        assert!(out.center(owner * 24 + 6) > 145);
    }
    let dry = timeline(SMALL, &[&known])?;
    let dry_file = render(&tools, root, "legacy-dry", &dry, route)?;
    dry_file.all_proved();
    let mut static_cut = dry.clone();
    author(&mut static_cut, 0, State::Active)?;
    static_cut.set_temporal_follow(static_cut.base.clips[0].id, STROKE, None)?;
    let static_file = render(&tools, root, "legacy-static", &static_cut, route)?;
    static_file.all_proved();
    assert!(dry_file.center(6) < 80 && static_file.center(6) > 145);
    let mut dormant = None;
    for (name, state, expect_donor, test_frame) in [
        ("dormant-follow", State::Dormant, true, 6),
        ("alpha-rounds-to-zero", State::ZeroAlpha, false, 6),
        ("only-self-donor", State::SelfDonor, false, 9),
        ("translated-donor-off-canvas", State::OffCanvas, false, 6),
        ("follow-delay-not-freeze", State::Delay, true, 6),
    ] {
        let mut cut = dry.clone();
        author(&mut cut, 0, state)?;
        let rendered = render(&tools, root, name, &cut, route)?;
        rendered.not_proved();
        rendered.same_sound(&dry_file);
        rendered.assert_rail(test_frame, test_frame);
        if expect_donor {
            assert!(rendered.center(test_frame) > 145);
        } else {
            assert_eq!(
                rendered.center(test_frame),
                dry_file.center(test_frame),
                "no effect on that physical recipient: {name}"
            );
        }
        if matches!(state, State::Dormant) {
            dormant = Some(rendered);
        }
    }

    let mut guarded = dry.clone();
    author(&mut guarded, 0, State::Active)?;
    let original = fs::read(&known.path)?;
    let last = original.len() - 1;
    let mut changed = original.clone();
    changed[last] ^= 1; // physical samples/headers remain the same; sampled EOF evidence does not.
    let replacement = root.join("replacement.mov");
    fs::write(&replacement, changed)?;
    let stop = AtomicBool::new(false);
    let dst = root.join("canceled.mp4");
    let cfg = configured(&guarded, SMALL, FPS);
    let mut canceled = false;
    let err = render_with_settings_cancelable(&tools, &guarded, &dst, &cfg, &stop, |p| {
        assert!(p < 1.0 && !dst.exists());
        if p > 0.0 {
            canceled = true;
            stop.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    assert!(canceled && format!("{err:#}").to_lowercase().contains("cancel"));
    assert!(!dst.exists());
    let mut replaced = false;
    let dst = root.join("source-changed-while-rendering.mp4");
    let err = render_with_settings(&tools, &guarded, &dst, &cfg, |p| {
        assert!(p < 1.0 && !dst.exists());
        if p > 0.0 && !replaced {
            fs::rename(&replacement, &known.path).unwrap();
            replaced = true;
        }
    })
    .unwrap_err();
    assert!(replaced && !dst.exists());
    eprintln!("DENIED live-source-change: {err:#}");
    assert_ne!(
        SourceStamp::read(&known.path)?,
        guarded
            .temporal_follow(guarded.base.clips[0].id, STROKE)
            .context("saved follow")?
            .source
    );
    let fallback = render(
        &tools,
        root,
        "stale-follow-static-fallback",
        &guarded,
        route,
    )?;
    fallback.not_proved();
    assert_eq!(
        fallback.hashes,
        dormant.context("dormant reference")?.hashes,
        "stale evidence starts on the same legacy static fallback, with no retag"
    );
    fs::remove_file(&known.path)?;
    let dst = root.join("missing-original.mp4");
    let err = render_with_settings(&tools, &guarded, &dst, &cfg, |p| assert!(p < 1.0)).unwrap_err();
    assert!(!dst.exists());
    eprintln!("DENIED missing-original: {err:#}");
    Ok(())
}

#[test]
fn resized_exports_scaled_draft_and_real_proxy_context_do_not_certify_follow() -> Result<()> {
    let tools = MediaTools::discover()
        .context("FFmpeg/FFprobe are required for real resizing/proxy controls")?;
    let d = tempfile::tempdir()?;
    let root = d.path();
    let media = make_original(&tools, &root.join("large-709.mov"), LARGE, STRICT)?;
    let mut active = timeline(LARGE, &[&media])?;
    let id = active.base.clips[0].id;
    author(&mut active, 0, State::Active)?;
    let export = render(
        &tools,
        root,
        "resized-configured",
        &active,
        Route::Configured {
            size: CUSTOM,
            fps: FPS,
        },
    )?;
    export.not_proved();
    export.assert_rail(6, 6);
    assert!(export.center(6) > 145);
    let rate = render(
        &tools,
        root,
        "custom-clock",
        &active,
        Route::Configured {
            size: LARGE,
            fps: 30,
        },
    )?;
    rate.not_proved();
    let mut draft = active.clone();
    (draft.base.width, draft.base.height) = DRAFT;
    let scaled = render(
        &tools,
        root,
        "scaled-original-draft",
        &draft,
        Route::Draft { authored: LARGE },
    )?;
    scaled.not_proved();
    scaled.assert_rail(6, 6);
    assert!(scaled.center(6) > 145);

    let cache = ProxyCache::new()?;
    let proxy = cache.generate(
        &tools,
        &media.path,
        ProxySize::P360,
        &AtomicBool::new(false),
        |_| {},
    )?;
    assert!(proxy.valid_for(&media.path));
    frames(&probe(&tools, proxy.path())?, (640, 360), FPS, FPS as usize)?;
    let entries = BTreeMap::from([(media.path.clone(), proxy)]);
    let proxy_context = render(
        &tools,
        root,
        "proxy-enabled-active-follow-uses-original",
        &draft,
        Route::Proxy {
            entries: &entries,
            used: None,
        },
    )?;
    proxy_context.not_proved();
    assert_eq!(proxy_context.hashes,scaled.hashes,"legacy brush prevents selecting a real available proxy; provenance still excludes qualification");
    let dry = timeline(DRAFT, &[&media])?;
    assert_eq!(dry.base.clips[0].id, id);
    let selected = render(
        &tools,
        root,
        "real-proxy-selected-for-dry",
        &dry,
        Route::Proxy {
            entries: &entries,
            used: Some(id),
        },
    )?;
    selected.assert_rail(6, 6);
    assert!(selected.center(6) < 80);
    selected.same_sound(&scaled);
    Ok(())
}
