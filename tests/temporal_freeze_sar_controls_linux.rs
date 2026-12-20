//! Genuine fallback renders for the narrowly qualified first-active Freeze
//! SAR change. Run the same suite with --nocapture on both pinned engines;
//! CONTROL receipts identify complete MP4s, decoded planes, AAC and PCM.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_assets::sha256_hex,
    compose::{render_original_draft_cancelable, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    model::Media,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_freeze_map::prepare_temporal_freeze_coverage,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const SMALL: (usize, usize) = (192, 112);
const AUTHORED: (usize, usize) = (640, 360);
const DRAFT: (usize, usize) = (512, 288);
const FPS: usize = 24;
const FRAMES: usize = 24;
const STROKE: u64 = 82;

#[derive(Clone, Copy)]
enum Input {
    Proved,
    NonSquare,
    Unknown,
    Pq10,
}

impl Input {
    fn signal(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Proved | Self::NonSquare => ("yuv420p", "bt709", "bt709", "bt709"),
            Self::Unknown => ("yuv420p", "unknown", "unknown", "unknown"),
            Self::Pq10 => ("yuv420p10le", "bt2020nc", "smpte2084", "bt2020"),
        }
    }

    fn sar(self) -> &'static str {
        match self {
            Self::NonSquare => "4/3",
            _ => "1/1",
        }
    }

    fn chart(self) -> usize {
        match self {
            Self::Proved => 0,
            Self::NonSquare => 1,
            Self::Unknown => 2,
            Self::Pq10 => 3,
        }
    }
}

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

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("run {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn integer(value: &Value) -> Result<usize> {
    if let Some(s) = value.as_str() {
        return Ok(s.parse()?);
    }
    Ok(usize::try_from(
        value.as_u64().context("integer probe field")?,
    )?)
}

fn probe(tools: &MediaTools, path: &Path) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(Command::new(bin)
        .args([
            "-v", "error", "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
            "stream=codec_name,width,height,time_base,pix_fmt,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio,display_aspect_ratio:frame=pts,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries",
            "-of", "json",
        ])
        .arg(path))?)?)
}

fn clock(report: &Value, size: (usize, usize)) -> Result<&[Value]> {
    let stream = &report["streams"][0];
    assert_eq!(
        (integer(&stream["width"])?, integer(&stream["height"])?),
        size
    );
    assert_eq!(stream["codec_name"], "h264");
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("video time base")?;
    let (a, b) = (a.parse::<usize>()?, b.parse::<usize>()?);
    assert!(a > 0 && b > 0);
    let frames = report["frames"]
        .as_array()
        .context("physical video pictures")?;
    assert_eq!(frames.len(), FRAMES);
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(integer(&frame["pts"])? * a * FPS, n * b, "frame {n}");
    }
    Ok(frames)
}

fn bits(id: usize, bit: usize) -> bool {
    match bit {
        0 => true,
        1 => false,
        2..=8 => (id >> (bit - 2)) & 1 != 0,
        _ => (id >> (bit - 9)) & 1 == 0,
    }
}

fn make_original(
    tools: &MediaTools,
    path: &Path,
    size: (usize, usize),
    input: Input,
) -> Result<Media> {
    let (w, h) = size;
    let (pixel, matrix, transfer, primaries) = input.signal();
    let mut encoder = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", &format!("{w}x{h}"),
            "-framerate", "24", "-i", "pipe:0", "-f", "lavfi", "-i",
            "aevalsrc=0.25*sin(2*PI*683*t)|0.17*sin(2*PI*919*t):s=48000:d=1:c=stereo",
            "-map", "0:v:0", "-map", "1:a:0", "-vf",
            &format!(
                "format={pixel},setsar={},setparams=range=limited:colorspace={matrix}:color_trc={transfer}:color_primaries={primaries}",
                input.sar()
            ),
            "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-bf", "0", "-threads:v", "1",
            "-video_track_timescale", "24000", "-movflags", "+write_colr", "-c:a", "pcm_s16le",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut writer = encoder.stdin.take().context("input pipe")?;
        let mut yuv = vec![128_u8; w * h * 3 / 2];
        for n in 0..FRAMES {
            // Alternating picture codes distinguish the effect from its own
            // recipient even for equal surviving frame number/barcode.
            yuv[..w * h].fill(if n % 2 == 0 { 44 } else { 183 } + (n / 2) as u8);
            for (row, t) in [5, h - 13].into_iter().enumerate() {
                let code = n + 32 * input.chart();
                let id = if row == 0 { code } else { 127 - code };
                for bit in 0..16 {
                    let x = 26 + 8 * bit;
                    for y in t..t + 8 {
                        yuv[y * w + x..y * w + x + 8].fill(if bits(id, bit) { 216 } else { 27 });
                    }
                }
            }
            writer.write_all(&yuv)?;
        }
        Ok(())
    })();
    let done = encoder.wait_with_output()?;
    ensure!(
        done.status.success(),
        "encode original: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    written?;
    let report = probe(tools, path)?;
    let v = &report["streams"][0];
    assert_eq!(v["sample_aspect_ratio"], input.sar().replace('/', ":"));
    assert_eq!(v["pix_fmt"], pixel);
    for entry in std::iter::once(v).chain(clock(&report, size)?.iter()) {
        if matches!(input, Input::Unknown) {
            // With all color fields unspecified, libx264 can omit the
            // signal tuple entirely even for limited input sample codes.
            assert!(
                entry["color_range"].is_null()
                    || entry["color_range"] == "unknown"
                    || entry["color_range"] == "tv"
            );
        } else {
            assert_eq!(entry["color_range"], "tv");
        }
        for (field, expected) in [
            ("color_space", matrix),
            ("color_transfer", transfer),
            ("color_primaries", primaries),
        ] {
            if expected == "unknown" {
                assert!(
                    entry[field].is_null() || entry[field] == "unknown",
                    "{entry}"
                );
            } else {
                assert_eq!(entry[field], expected, "{entry}");
            }
        }
    }
    let source = tools.probe(path)?;
    assert_eq!(source.duration_ms, 1_000);
    assert!(source.has_audio);
    Ok(source)
}

fn timeline(size: (usize, usize), sources: &[(&Media, u64, u64)]) -> Result<Timeline> {
    let mut cut = Timeline::default();
    cut.base.width = size.0.try_into()?;
    cut.base.height = size.1.try_into()?;
    cut.base.fps = FPS.try_into()?;
    for (media, start, end) in sources {
        cut.append_video((*media).clone())?;
        let inserted = cut.base.clips.last_mut().unwrap();
        inserted.in_ms = *start;
        inserted.out_ms = *end;
    }
    cut.validate()?;
    Ok(cut)
}

fn freeze(
    cut: &mut Timeline,
    place: usize,
    start: u64,
    end: u64,
    anchor: u64,
    strength: f32,
) -> Result<()> {
    cut.set_temporal_strokes(
        cut.base.clips[place].id,
        vec![TemporalStroke {
            id: STROKE,
            start_ms: start,
            end_ms: end,
            mode: TemporalMode::Freeze { anchor_ms: anchor },
            points: vec![BrushPoint { x: 0.5, y: 0.5 }],
            radius: 0.16,
            feather: 0.0,
            strength,
        }],
    )
}

struct Output {
    container: Vec<u8>,
    picture: Vec<u8>,
    pcm: Vec<u8>,
    aac: Vec<u8>,
    report: Value,
    size: (usize, usize),
}

impl Output {
    fn frame(&self, n: usize) -> &[u8] {
        let bytes = self.size.0 * self.size.1 * 3 / 2;
        &self.picture[n * bytes..(n + 1) * bytes]
    }

    fn luma(&self, n: usize, x: usize, y: usize) -> u8 {
        self.frame(n)[y * self.size.0 + x]
    }

    fn middle(&self, n: usize) -> u8 {
        self.luma(n, self.size.0 / 2, self.size.1 / 2)
    }

    fn none_sar(&self) -> Result<()> {
        let missing = |entry: &Value| {
            let sar = &entry["sample_aspect_ratio"];
            assert!(
                sar.is_null() || sar == "N/A" || sar == "0:1",
                "unexpectedly set SAR {entry}"
            );
        };
        missing(&self.report["streams"][0]);
        for frame in clock(&self.report, self.size)? {
            missing(frame);
        }
        Ok(())
    }

    fn small_rails(&self, n: usize, id: usize) {
        assert_eq!(self.size, SMALL);
        for (y, expected) in [(9, id), (SMALL.1 - 9, 127 - id)] {
            for bit in 0..16 {
                let code = self.luma(n, 30 + 8 * bit, y);
                assert!(
                    if bits(expected, bit) {
                        code >= 180
                    } else {
                        code <= 60
                    },
                    "physical rail frame {n}, id {expected}, bit {bit}: {code}"
                );
            }
        }
    }
}

fn render(
    tools: &MediaTools,
    dir: &Path,
    label: &str,
    cut: &Timeline,
    authored_draft: Option<(usize, usize)>,
) -> Result<Output> {
    let dst = dir.join(format!("{label}.mp4"));
    if let Some((w, h)) = authored_draft {
        render_original_draft_cancelable(
            tools,
            cut,
            &dst,
            (w.try_into()?, h.try_into()?),
            &AtomicBool::new(false),
            |_| {},
        )?;
    } else {
        let mut settings = ExportSettings::from_timeline(cut);
        settings.video_rate = VideoRate::Crf(0);
        render_with_settings(tools, cut, &dst, &settings, |_| {})?;
    }
    let size = (cut.base.width as usize, cut.base.height as usize);
    let report = probe(tools, &dst)?;
    let frames = clock(&report, size)?;
    let picture = run(ffmpeg(tools).arg("-i").arg(&dst).args([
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
    let pcm = run(ffmpeg(tools).arg("-i").arg(&dst).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    let aac = run(ffmpeg(tools)
        .arg("-i")
        .arg(&dst)
        .args(["-map", "0:a:0", "-c:a", "copy", "-f", "adts", "pipe:1"]))?;
    let container = fs::read(&dst)?;
    assert_eq!(picture.len(), FRAMES * size.0 * size.1 * 3 / 2);
    assert!(pcm.len() >= 48_000 * 4 && pcm.iter().any(|&v| v != 0));
    assert!(!aac.is_empty());
    let signal = |frame: &Value| -> String {
        [
            "sample_aspect_ratio",
            "display_aspect_ratio",
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ]
        .map(|field| frame[field].as_str().unwrap_or("-"))
        .join("/")
    };
    eprintln!(
        "CONTROL {label} {w}x{h} mp4={} yuv={} pcm={} aac={} stream={} first={} last={}",
        sha256_hex(&container),
        sha256_hex(&picture),
        sha256_hex(&pcm),
        sha256_hex(&aac),
        signal(&report["streams"][0]),
        signal(&frames[0]),
        signal(&frames[FRAMES - 1]),
        w = size.0,
        h = size.1
    );
    Ok(Output {
        container,
        picture,
        pcm,
        aac,
        report,
        size,
    })
}

fn same_sound(active: &Output, dry: &Output) {
    assert!(active.pcm == dry.pcm, "decoded stereo PCM changed");
    assert!(active.aac == dry.aac, "AAC elementary packets changed");
}

fn distinguish_donor(active: &Output, dry: &Output, first: usize, donor: usize) {
    same_sound(active, dry);
    assert_ne!(
        dry.middle(first),
        dry.middle(donor),
        "independent chart lacks a distinct donor"
    );
    assert_eq!(
        active.middle(first),
        dry.middle(donor),
        "genuine decoded Freeze donor"
    );
}

fn distinguish(active: &Output, dry: &Output, first: usize, donor: usize, last: usize) {
    distinguish_donor(active, dry, first, donor);
    assert!(
        active.frame(last) == dry.frame(last),
        "decoded image changed outside the Freeze window"
    );
}

#[test]
fn actual_legacy_routes_never_inherit_first_active_freeze_square_aspect() -> Result<()> {
    let tools = MediaTools::discover().context("FFmpeg/ffprobe for native Freeze controls")?;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();

    let square = make_original(&tools, &dir.join("known square.mov"), SMALL, Input::Proved)?;
    let mut split = timeline(SMALL, &[(&square, 0, 500), (&square, 500, 1000)])?;
    let dry = render(&tools, dir, "split-dry", &split, None)?;
    assert_eq!(dry.report["streams"][0]["sample_aspect_ratio"], "1:1");
    assert_eq!(dry.report["streams"][0]["display_aspect_ratio"], "12:7");
    freeze(&mut split, 1, 625, 875, 500, 1.0)?;
    let late = render(&tools, dir, "later-matrix-only", &split, None)?;
    assert_eq!(late.report["streams"][0]["sample_aspect_ratio"], "1:1");
    assert_eq!(late.report["streams"][0]["color_space"], "bt709");
    distinguish(&late, &dry, 15, 12, 21);
    for n in 0..FRAMES {
        late.small_rails(n, n);
    }
    let mut zero_first = split.clone();
    freeze(&mut zero_first, 0, 125, 375, 0, 0.0)?;
    let zero = render(&tools, dir, "later-plus-zero-first", &zero_first, None)?;
    assert!(
        zero.container == late.container,
        "zero first must keep the original later path"
    );

    // Sole recipient #0 is itself the donor. A real later brush cannot
    // authorize setting SAR for this first, spooled non-effective Freeze.
    let mut self_first = split.clone();
    freeze(&mut self_first, 0, 0, 1, 0, 1.0)?;
    let self_late = render(&tools, dir, "later-plus-self-first", &self_first, None)?;
    self_late.none_sar()?;
    distinguish(&self_late, &dry, 15, 12, 21);
    for n in 0..FRAMES {
        self_late.small_rails(n, n);
    }
    let mut tiny_first = split.clone();
    freeze(&mut tiny_first, 0, 125, 375, 0, 0.001)?; // maximum alpha .255 rounds to zero
    let tiny_late = render(
        &tools,
        dir,
        "later-plus-quantized-zero-first",
        &tiny_first,
        None,
    )?;
    tiny_late.none_sar()?;
    distinguish(&tiny_late, &dry, 15, 12, 21);

    let mut self_only = timeline(SMALL, &[(&square, 0, 1000)])?;
    let single_dry = render(&tools, dir, "single-dry", &self_only, None)?;
    freeze(&mut self_only, 0, 0, 1, 0, 1.0)?;
    let self_only = render(&tools, dir, "first-self-only", &self_only, None)?;
    self_only.none_sar()?;
    same_sound(&self_only, &single_dry);
    for n in 0..FRAMES {
        self_only.small_rails(n, n);
        assert_eq!(
            self_only.middle(n),
            single_dry.middle(n),
            "self-only changed picture order"
        );
    }

    let unknown = make_original(
        &tools,
        &dir.join("unknown color.mov"),
        SMALL,
        Input::Unknown,
    )?;
    let nonsquare = make_original(
        &tools,
        &dir.join("4 by 3 pixel SAR.mov"),
        SMALL,
        Input::NonSquare,
    )?;
    let pq10 = make_original(&tools, &dir.join("PQ and 10 bit.mov"), SMALL, Input::Pq10)?;
    for (name, source) in [
        ("unknown", &unknown),
        ("anamorphic", &nonsquare),
        ("pq10", &pq10),
    ] {
        let mut cut = timeline(SMALL, &[(source, 0, 1000)])?;
        let untreated = render(&tools, dir, &format!("{name}-dry"), &cut, None)?;
        freeze(&mut cut, 0, 125, 375, 0, 1.0)?;
        let strict = prepare_temporal_freeze_coverage(
            &tools,
            &cut,
            cut.base.clips[0].id,
            STROKE,
            3,
            &AtomicBool::new(false),
        );
        assert!(
            strict.is_err(),
            "unsupported original {name} passed strict proof"
        );
        let filtered = render(&tools, dir, &format!("{name}-first-active"), &cut, None)?;
        filtered.none_sar()?;
        if name == "pq10" {
            // Already unsupported, so no promise of legacy 10→8 picture
            // conversion parity with its untreated graph. The paired
            // incumbent/candidate receipts still compare every output byte.
            same_sound(&filtered, &untreated);
            assert!(filtered.middle(3).abs_diff(untreated.middle(0)) <= 4);
            assert!(filtered.middle(3).abs_diff(untreated.middle(3)) >= 120);
        } else {
            distinguish(&filtered, &untreated, 3, 0, 10);
        }
    }

    for (name, first, second) in [
        ("known-then-unknown", &square, &unknown),
        ("unknown-then-known", &unknown, &square),
    ] {
        let mut cut = timeline(SMALL, &[(first, 0, 500), (second, 500, 1000)])?;
        let untreated = render(&tools, dir, &format!("{name}-dry"), &cut, None)?;
        freeze(&mut cut, 0, 125, 375, 0, 1.0)?;
        let filtered = render(&tools, dir, &format!("{name}-first-active"), &cut, None)?;
        // A later normal clip can provide square SAR via legacy concat.
        // That is not proof of homogeneous TV/709 originals. Preserve its
        // existing whole-file receipt; don't require absent aspect here.
        let has_complete_signal = |entry: &Value| {
            entry["color_range"] == "tv"
                && ["color_space", "color_transfer", "color_primaries"]
                    .into_iter()
                    .all(|field| entry[field] == "bt709")
        };
        assert!(!has_complete_signal(&filtered.report["streams"][0]));
        for frame in clock(&filtered.report, SMALL)? {
            assert!(!has_complete_signal(frame));
        }
        // Old mixed-profile concat can change sample codes outside the
        // brush compared with its same-project dry render. Verify the
        // physical donor and both source rails here; the full paired
        // receipt above protects actual old-versus-new encoded bytes.
        distinguish_donor(&filtered, &untreated, 3, 0);
        for n in 0..FRAMES {
            let first_is_unknown = name == "unknown-then-known";
            let unknown_chart = if n < 12 {
                first_is_unknown
            } else {
                !first_is_unknown
            };
            filtered.small_rails(n, n + if unknown_chart { 64 } else { 0 });
        }
    }

    let large = make_original(
        &tools,
        &dir.join("known native 640 square.mov"),
        AUTHORED,
        Input::Proved,
    )?;
    // The ordinary native 540pt fitter produces exactly 512x288 on this
    // authored 16:9 canvas; use the real original-source Draft entry, not a
    // fake 512x288 source that could qualify as full raster.
    let mut draft = timeline(DRAFT, &[(&large, 0, 1000)])?;
    let draft_dry = render(&tools, dir, "scaled-draft-dry", &draft, Some(AUTHORED))?;
    freeze(&mut draft, 0, 125, 375, 0, 1.0)?;
    let draft_live = render(&tools, dir, "scaled-draft-active", &draft, Some(AUTHORED))?;
    draft_live.none_sar()?;
    same_sound(&draft_live, &draft_dry);
    // Actual Draft is stock CRF17 rather than the test's configured CRF0.
    // Compare the true donor with limited encoder error, never claim that
    // independently encoded lossy pictures are byte-comparable to dry.
    let y = draft_live.middle(3);
    assert!(y.abs_diff(draft_dry.middle(0)) <= 4 && y.abs_diff(draft_dry.middle(3)) >= 120);
    Ok(())
}
