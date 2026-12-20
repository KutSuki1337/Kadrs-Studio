//! Independent authored-timing oracle for the tagged, ordinary Freeze+Follow
//! export route. The two v29 trajectories are exact fixture truth, not a
//! claim that the Motion DNA estimators returned these particular values.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::{render_cancelable, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    motion_dna::{
        MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample,
    },
    motion_transition::SourceStamp,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::TemporalFollow,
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

const WIDTH: usize = 192;
const HEIGHT: usize = 108;
const AREA: usize = WIDTH * HEIGHT;
const UV: usize = AREA / 4;
const FRAME: usize = AREA + 2 * UV;
const TB: i64 = 120_000;
const STROKE: u64 = 17;
const TRIM_IN: u64 = 250;
const TRIM_OUT: u64 = 1_750;
const COLOR: &str =
    "setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709";
const TAGS: [(&str, &str); 4] = [
    ("color_range", "tv"),
    ("color_space", "bt709"),
    ("color_primaries", "bt709"),
    ("color_transfer", "bt709"),
];
// Independent crop hull: 30p floor donor at 250 ms + 7/30 s and
// 120p last painted recipient at 250 ms + 119/120 s; both ±250 ms.
const SEEK: i64 = 233;
const WINDOW: i64 = 1259;
const CX: i32 = 96;
const CY: i32 = 54;
const DONOR: [u8; 2] = [92, 188];
const LIVE: [u8; 2] = [154, 108];

#[derive(Clone, Copy)]
enum Trajectory {
    Subject,
    Global,
}

impl Trajectory {
    fn sign(self) -> i32 {
        match self {
            Self::Subject => 1,
            Self::Global => -1,
        }
    }
    fn displaced(self, tick120: i32) -> i32 {
        self.sign() * (tick120 - 120)
    }
    fn name(self) -> &'static str {
        match self {
            Self::Subject => "Subject-like",
            Self::Global => "Global-like",
        }
    }
    fn donor_y(self) -> u8 {
        match self {
            Self::Subject => 130,
            Self::Global => 95,
        }
    }
}

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let output = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        output.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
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

fn probe(tools: &MediaTools, media: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(command(bin)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(media))?)?)
}

fn number(frame_field: &Value) -> Result<i64> {
    if let Some(number) = frame_field.as_i64() {
        Ok(number)
    } else {
        Ok(frame_field
            .as_str()
            .context("missing physical integer clock")?
            .parse()?)
    }
}

fn swatch(x: i32, y: i32, tick: i32) -> u8 {
    if (y - CY).abs() <= 18 {
        for t in [Trajectory::Subject, Trajectory::Global] {
            if (x - (CX + t.displaced(tick))).abs() <= 18 {
                return if tick == 60 {
                    t.donor_y()
                } else {
                    (153 + tick % 11) as u8
                };
            }
        }
    }
    // A repeatable low-cost procedural field with its own leftward motion.
    let shifted_x = x + tick;
    (40 + ((shifted_x / 4) * 29 + (y / 5) * 17 + shifted_x * y % 13).rem_euclid(92)) as u8
}

fn source_movie(tools: &MediaTools, output: &Path, fps: u32) -> Result<()> {
    let mut c = ffmpeg(tools);
    c.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv420p",
        "-video_size",
        "192x108",
        "-framerate",
    ])
    .arg(fps.to_string())
    .args([
        "-i",
        "pipe:0",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.25*sin(2*PI*521*t)|0.1*sin(2*PI*733*t):s=48000:d=2:c=stereo",
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-vf",
    ])
    .arg(format!("setsar=1,{COLOR}"))
    .args([
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-qp",
        "0",
        "-bf",
        "0",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-colorspace",
        "bt709",
        "-color_range",
        "tv",
        "-color_trc",
        "bt709",
        "-color_primaries",
        "bt709",
        "-video_track_timescale",
        "120000",
        "-movie_timescale",
        "48000",
        "-movflags",
        "+write_colr",
        "-c:a",
        "pcm_s16le",
    ])
    .arg(output)
    .stdin(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let written = (|| -> Result<()> {
        let mut input = child
            .stdin
            .take()
            .context("synthetic original raster pipe")?;
        let mut frame = vec![0; FRAME];
        for i in 0..2 * fps {
            let time = (i * 120 / fps) as i32;
            for (p, value) in frame[..AREA].iter_mut().enumerate() {
                *value = swatch((p % WIDTH) as i32, (p / WIDTH) as i32, time);
            }
            let [cb, cr] = if time == 60 { DONOR } else { LIVE };
            frame[AREA..AREA + UV].fill(cb);
            frame[AREA + UV..].fill(cr);
            for (top, code) in [(6, i), (92, 255 - i)] {
                for j in 0..10 {
                    let bright = match j {
                        0 => true,
                        1 => false,
                        _ => (code >> (j - 2)) & 1 == 1,
                    };
                    let x = 25 + 10 * j;
                    for y in top..top + 8 {
                        frame[y * WIDTH + x..y * WIDTH + x + 8].fill(if bright { 212 } else { 23 });
                    }
                }
            }
            input.write_all(&frame)?;
        }
        Ok(())
    })();
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "original encoding: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    written
}

fn frame_id(frame: &[u8], y: usize) -> usize {
    let at = |i: usize| {
        let y = frame[y * WIDTH + 29 + 10 * i];
        assert!(
            y < 70 || y > 172,
            "unreadable original physical ordinal code {y}"
        );
        y > 172
    };
    assert!(at(0));
    assert!(!at(1));
    (0..8).fold(0, |id, i| id | (usize::from(at(i + 2)) << i))
}

fn yuv(tools: &MediaTools, media: &Path, count: usize) -> Result<Vec<u8>> {
    let data = run(ffmpeg(tools).arg("-i").arg(media).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(data.len(), count * FRAME);
    Ok(data)
}

fn check_yuv_clock(
    tools: &MediaTools,
    path: &Path,
    fps: u32,
    count: usize,
    original: bool,
) -> Result<Vec<i64>> {
    let j = probe(tools, path, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        concat!(
            "stream=codec_name,field_order,time_base,start_pts,duration_ts,width,height,pix_fmt,",
            "sample_aspect_ratio,display_aspect_ratio,color_range,color_space,color_transfer,color_primaries:",
            "frame=pts,best_effort_timestamp,duration,pkt_duration,width,height,pix_fmt,",
            "interlaced_frame,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries"
        ),
    ])?;
    let row = &j["streams"][0];
    assert_eq!(row["codec_name"], "h264");
    assert_eq!(row["field_order"], "progressive");
    assert_eq!(row["display_aspect_ratio"], "16:9", "{path:?}");
    let header = |v: &Value| -> Result<()> {
        assert_eq!(
            (number(&v["width"])?, number(&v["height"])?),
            (WIDTH as i64, HEIGHT as i64)
        );
        assert_eq!(v["pix_fmt"], "yuv420p");
        assert_eq!(v["sample_aspect_ratio"], "1:1", "{path:?}");
        for (k, tag) in TAGS {
            assert_eq!(v[k], tag, "{path:?} {k}");
        }
        Ok(())
    };
    header(row)?;
    let (a, b) = row["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("real video time base")?;
    let (a, b) = (a.parse::<i64>()?, b.parse::<i64>()?);
    assert!(a > 0 && b > 0);
    if original {
        assert_eq!((a, b), (1, TB));
    }
    assert_eq!(number(&row["start_pts"])?, 0);
    let scale = a * i64::from(fps);
    assert_eq!(number(&row["duration_ts"])? * scale, count as i64 * b);
    let frames = j["frames"].as_array().context("decoded video frames")?;
    assert_eq!(frames.len(), count);
    frames
        .iter()
        .enumerate()
        .map(|(i, v)| {
            header(v)?;
            let p = number(&v["pts"])?;
            assert_eq!(p, number(&v["best_effort_timestamp"])?);
            assert_eq!(p * scale, i as i64 * b, "{path:?} ordinal {i}");
            assert_eq!(
                number(v.get("duration").unwrap_or(&v["pkt_duration"]))? * scale,
                b
            );
            assert_eq!(number(&v["interlaced_frame"])?, 0);
            Ok(p)
        })
        .collect()
}

fn check_sps(tools: &MediaTools, media: &Path) -> Result<()> {
    let output = ffmpeg(tools)
        .args(["-loglevel", "info", "-i"])
        .arg(media)
        .args([
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-bsf:v",
            "trace_headers",
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ])
        .output()?;
    let log = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.success(),
        "SPS trace failed for {media:?}: {log}"
    );
    for (field, expected) in [
        ("aspect_ratio_info_present_flag", 1),
        ("aspect_ratio_idc", 1),
        ("video_signal_type_present_flag", 1),
        ("video_full_range_flag", 0),
        ("colour_description_present_flag", 1),
        ("colour_primaries", 1),
        ("transfer_characteristics", 1),
        ("matrix_coefficients", 1),
    ] {
        let points: Vec<i64> = log
            .lines()
            .filter(|l| l.split_ascii_whitespace().any(|token| token == field))
            .map(|line| -> Result<_> {
                Ok(line
                    .rsplit_once('=')
                    .context("trace value")?
                    .1
                    .trim()
                    .parse()?)
            })
            .collect::<Result<_>>()?;
        assert!(
            !points.is_empty() && points.iter().all(|&value| value == expected),
            "{media:?} {field}={points:?}"
        );
    }
    Ok(())
}

fn atoms(mut bytes: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    let mut children = Vec::new();
    while !bytes.is_empty() {
        ensure!(bytes.len() >= 8, "truncated MP4 atom header");
        let (size, head) = match u32::from_be_bytes(bytes[..4].try_into()?) {
            0 => (bytes.len(), 8),
            1 => (
                usize::try_from(u64::from_be_bytes(
                    bytes.get(8..16).context("large atom")?.try_into()?,
                ))?,
                16,
            ),
            count => (count as usize, 8),
        };
        ensure!(
            (head..=bytes.len()).contains(&size),
            "MP4 atom extends beyond its parent"
        );
        children.push((bytes[4..8].try_into()?, &bytes[head..size]));
        bytes = &bytes[size..];
    }
    Ok(children)
}

fn child<'a>(container: &'a [u8], name: &[u8; 4]) -> Result<&'a [u8]> {
    atoms(container)?
        .into_iter()
        .find_map(|(n, payload)| (&n == name).then_some(payload))
        .context("missing MP4 child")
}

fn inspect_container(path: &Path) -> Result<()> {
    let file = fs::read(path)?;
    let mut tracks = 0;
    for (_, track) in atoms(child(&file, b"moov")?)?
        .into_iter()
        .filter(|(name, _)| name == b"trak")
    {
        let stsd = child(
            child(child(child(track, b"mdia")?, b"minf")?, b"stbl")?,
            b"stsd",
        )?;
        for (name, entry) in atoms(stsd.get(8..).context("sample descriptions")?)? {
            if &name != b"avc1" {
                continue;
            }
            tracks += 1;
            let fields = atoms(entry.get(78..).context("AVC visual sample entry")?)?;
            let colr = fields
                .iter()
                .find(|(name, _)| name == b"colr")
                .context("BT.709 colour atom")?
                .1;
            assert_eq!(
                &colr[..11],
                b"nclx\0\x01\0\x01\0\x01\0",
                "{path:?} MP4 colour components/full-range flag"
            );
            for (_, pasp) in fields.into_iter().filter(|(name, _)| name == b"pasp") {
                assert_eq!(pasp.len(), 8);
                assert_eq!(pasp[..4], pasp[4..]);
                assert_ne!(pasp[..4], [0; 4]);
            }
        }
    }
    assert_eq!(tracks, 1, "{path:?}");
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Audio {
    packets: Value,
    pcm: Vec<u8>,
}

fn audio(tools: &MediaTools, media: &Path) -> Result<Audio> {
    let j = probe(tools, media, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts:packet=pts,dts,duration,size,data_hash,side_data_list:packet_side_data=side_data_type,skip_samples,discard_padding",
    ])?;
    let s = &j["streams"][0];
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(number(&s["sample_rate"])?, 48_000);
    assert_eq!(number(&s["channels"])?, 2);
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(number(&s["start_pts"])?, 0);
    assert_eq!(number(&s["duration_ts"])?, 72_000);
    let packets = j["packets"].as_array().context("physical AAC packets")?;
    for (i, p) in packets.iter().enumerate() {
        assert_eq!(number(&p["pts"])?, (i as i64 - 1) * 1024);
        assert_eq!(p["pts"], p["dts"]);
        assert!(p["data_hash"].as_str().is_some_and(|s| s.len() == 71));
    }
    assert_eq!(
        number(&packets[0]["side_data_list"][0]["skip_samples"])?,
        1024
    );
    let pcm = run(ffmpeg(tools).arg("-i").arg(media).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?;
    assert_eq!(pcm.len() % 8, 0);
    assert!((72_000..73_024).contains(&(pcm.len() / 8)));
    assert!(pcm.chunks_exact(8).any(|p| {
        let l = f32::from_le_bytes(p[..4].try_into().unwrap());
        let r = f32::from_le_bytes(p[4..].try_into().unwrap());
        l.abs() > 0.1 && (l - r).abs() > 0.1
    }));
    Ok(Audio { packets: j, pcm })
}

fn authored_v29(
    dry: &Timeline,
    clip: u64,
    timestamps: &[i64],
    mode: Trajectory,
) -> Result<Timeline> {
    let mut candidate = dry.clone();
    let stroke = TemporalStroke {
        id: STROKE,
        start_ms: 750,
        end_ms: 1_250,
        mode: TemporalMode::Freeze { anchor_ms: 500 },
        points: vec![BrushPoint {
            x: (CX as f32 + 0.5) / WIDTH as f32,
            y: (CY as f32 + 0.5) / HEIGHT as f32,
        }],
        radius: 0.125,
        feather: 0.0,
        strength: 1.0,
    };
    candidate.set_temporal_strokes(clip, vec![stroke.clone()])?;
    // Enumerate source FFprobe timestamps by half-open 12 Hz bucket, no
    // generated PTS grid. Both trajectory signs are known fixture truth.
    let mut buckets = std::collections::BTreeMap::new();
    for &ts in timestamps {
        let relative = ts - SEEK * (TB / 1000);
        if (0..WINDOW * (TB / 1000)).contains(&relative) {
            buckets.entry(relative * 12 / TB).or_insert(relative);
        }
    }
    let raw: Vec<i64> = buckets.into_values().collect();
    let first = *raw.first().context("real trajectory anchor")?;
    let ticks: Vec<u64> = raw.iter().map(|ts| (ts - first) as u64).collect();
    assert!(ticks.windows(2).all(|p| p[1] - p[0] == 10_000));
    let samples = ticks
        .iter()
        .enumerate()
        .map(|(i, &t)| MotionSample {
            at_ms: ((t + 60) / 120) as u32,
            x: (t as f32 / 1000.0) * (mode.sign() as f32 / WIDTH as f32),
            y: 0.0,
            confidence: 1.0,
            quality: if i == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            },
        })
        .collect();
    let shape = vec![
        SimilaritySample {
            log2_zoom: 0.0,
            roll_deg: 0.0
        };
        ticks.len()
    ];
    let follow = TemporalFollow {
        clip_id: clip,
        stroke_id: STROKE,
        trim_in_ms: TRIM_IN,
        trim_out_ms: TRIM_OUT,
        stroke_start_ms: stroke.start_ms,
        stroke_end_ms: stroke.end_ms,
        mode: stroke.mode,
        reference_ms: 1_000,
        seek_ms: SEEK as u64,
        window_ms: WINDOW as u64,
        fit_width: 320,
        fit_height: 180,
        strength: 1.0,
        profile: MotionProfile {
            samples,
            similarity: Some(MotionSimilarity {
                samples: shape,
                translation_enabled: true,
                zoom_enabled: false,
                roll_enabled: false,
                source_clock: Some(MotionSourceClock {
                    time_base_num: 1,
                    time_base_den: TB as u32,
                    first_pts: first,
                    ticks,
                }),
            }),
        },
        source: SourceStamp::read(&candidate.base.clips[0].media.path)?,
    };
    follow.validate()?;
    candidate.set_temporal_follow(clip, STROKE, Some(follow))?;
    Ok(candidate)
}

fn probe_color(
    tools: &MediaTools,
    media: &Path,
    recipient: usize,
    x: i32,
    y: i32,
    forced_709: bool,
) -> Result<[u8; 3]> {
    let mut filter = format!("select='eq(n,{recipient})'");
    if forced_709 {
        filter.push_str(",scale=w=iw:h=ih:flags=bilinear+full_chroma_int+accurate_rnd:in_color_matrix=bt709:in_range=tv:out_range=pc");
    }
    filter.push_str(",format=rgb24");
    let bytes = run(ffmpeg(tools).arg("-i").arg(media).args([
        "-map",
        "0:v:0",
        "-an",
        "-vf",
        &filter,
        "-frames:v",
        "1",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "rgb24",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(bytes.len(), AREA * 3);
    let p = (y as usize * WIDTH + x as usize) * 3;
    Ok(bytes[p..p + 3].try_into()?)
}

fn independent_rgb(y: u8, u: u8, v: u8, kr: f64, kb: f64) -> [u8; 3] {
    let y = (f64::from(y) - 16.0) * 255.0 / 219.0;
    let cb = (f64::from(u) - 128.0) * 255.0 / 224.0;
    let cr = (f64::from(v) - 128.0) * 255.0 / 224.0;
    let red = y + 2.0 * (1.0 - kr) * cr;
    let blue = y + 2.0 * (1.0 - kb) * cb;
    let green = (y - kr * red - kb * blue) / (1.0 - kr - kb);
    [red, green, blue].map(|v| v.round().clamp(0.0, 255.0) as u8)
}

fn max_diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    a.into_iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(y))
        .max()
        .unwrap()
}

fn expected_view(dry: &[u8], result: &[u8], rate: usize, tagged_way: Trajectory) -> usize {
    let source_in = rate / 4;
    let donor = &dry[source_in * FRAME..(source_in + 1) * FRAME];
    let mut changed = 0;
    for (k, (before, frame)) in dry
        .chunks_exact(FRAME)
        .zip(result.chunks_exact(FRAME))
        .enumerate()
    {
        assert_eq!(frame_id(frame, 10), source_in + k);
        assert_eq!(frame_id(frame, 94), 255 - source_in - k);
        if !(rate / 2..rate).contains(&k) {
            assert!(
                frame == before,
                "all exterior Program pictures must retain their exact YUV codes"
            );
            continue;
        }
        let tick = ((source_in + k) * 120 / rate) as i32;
        let center = CX + tagged_way.displaced(tick);
        let source_dx = tagged_way.displaced(60) - tagged_way.displaced(tick);
        for (p, &luma) in frame[..AREA].iter().enumerate() {
            let (x, y) = ((p % WIDTH) as i32, (p / WIDTH) as i32);
            // Exact known radius 108/8 = 13.5 px, independent of painter.
            let expected = if 4 * ((x - center).pow(2) + (y - CY).pow(2)) <= 27 * 27 {
                donor[y as usize * WIDTH + (x + source_dx) as usize]
            } else {
                before[p]
            };
            assert_eq!(
                luma,
                expected,
                "{rate}p {} Program {k} luma ({x},{y})",
                tagged_way.name()
            );
            changed += usize::from(luma != before[p]);
        }
        for (channel, (off, donor)) in [AREA, AREA + UV].into_iter().zip(DONOR).enumerate() {
            for (p, &v) in frame[off..off + UV].iter().enumerate() {
                let x = 2 * (p % (WIDTH / 2)) as i32;
                let y = 2 * (p / (WIDTH / 2)) as i32;
                let d2 = (x - center).pow(2) + (y - CY).pow(2);
                // Chroma subsampling support at the edge is not guessed.
                if d2 <= 7 * 7 {
                    assert_eq!(v, donor, "true {rate}p chroma donor {channel}/{k}");
                }
                if d2 >= 22 * 22 {
                    assert_eq!(v, before[off + p], "outer {rate}p chroma {channel}/{k}");
                }
            }
        }
    }
    changed
}

fn export(tools: &MediaTools, cut: &Timeline, dst: &Path) -> Result<()> {
    let mut s = ExportSettings::from_timeline(cut);
    s.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, cut, dst, &s, |_| {})
}

#[test]
fn active_follow_freeze_transports_known_709_tv_and_square_sar_without_changing_samples(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let tools = MediaTools::discover()?;
    let stop = AtomicBool::new(false);
    for fps in [24, 60, 120] {
        let stage = root.join(format!("Native-{fps}"));
        fs::create_dir(&stage)?;
        let original = stage.join("Own cameras and chroma patches.mov");
        source_movie(&tools, &original, fps)?;
        let from = fs::read(&original)?;
        let f = fps as usize;
        let count = f * 3 / 2;
        let source_pts = check_yuv_clock(&tools, &original, fps, 2 * f, true)?;
        let physical_input = yuv(&tools, &original, 2 * f)?;
        assert!(physical_input
            .chunks_exact(FRAME)
            .map(|frame| frame_id(frame, 10))
            .eq(0..2 * f));

        let mut dry = Timeline::default();
        (dry.base.width, dry.base.height, dry.base.fps) = (WIDTH as u32, HEIGHT as u32, fps);
        let media = tools.probe(&original)?;
        assert_eq!(media.duration_ms, 2_000);
        assert!(media.has_audio);
        let clip = dry.append_video(media)?;
        dry.trim_video(0, TRIM_IN, TRIM_OUT)?;
        let dry_file = stage.join("Dry CRF0.mp4");
        export(&tools, &dry, &dry_file)?;
        let baseline = yuv(&tools, &dry_file, count)?;
        let old_audio = audio(&tools, &dry_file)?;
        let program = check_yuv_clock(&tools, &dry_file, fps, count, false)?;
        assert!(baseline == physical_input[(f / 4) * FRAME..(f / 4 + count) * FRAME]);

        for route in [Trajectory::Subject, Trajectory::Global] {
            let saved = stage.join(format!("{} v29.kadrs", route.name()));
            authored_v29(&dry, clip, &source_pts, route)?.save(&saved)?;
            let project_bytes = fs::read(&saved)?;
            let wire: Value = serde_json::from_slice(&project_bytes)?;
            assert_eq!(wire["version"], 29);
            let restored = Timeline::load(&saved)?;
            let held = restored
                .temporal_follow(clip, STROKE)
                .context("persisted old Follow")?;
            assert!(held.matches_timeline(&restored, clip, STROKE));
            assert!(held.sources_match(&restored.base.clips[0]));

            let output = stage.join(format!("{} CRF0.mp4", route.name()));
            export(&tools, &restored, &output)?;
            let actual = yuv(&tools, &output, count)?;
            let changed = expected_view(&baseline, &actual, f, route);
            assert!(
                changed > f / 2 * 500,
                "actual translated donor was not active"
            );
            assert!(old_audio == audio(&tools, &output)?);
            assert_eq!(
                program,
                check_yuv_clock(&tools, &output, fps, count, false)?
            );
            check_sps(&tools, &output)?;
            inspect_container(&output)?;

            let painted = f / 2; // at source 750 ms, masks are 60 px apart
            let x = CX + route.displaced(90);
            let expected = independent_rgb(route.donor_y(), DONOR[0], DONOR[1], 0.2126, 0.0722);
            let wrong_matrix = independent_rgb(route.donor_y(), DONOR[0], DONOR[1], 0.299, 0.114);
            let auto = probe_color(&tools, &output, painted, x, CY, false)?;
            let forced = probe_color(&tools, &output, painted, x, CY, true)?;
            assert!(
                max_diff(auto, expected) <= 3,
                "{} auto RGB {auto:?} vs {expected:?}",
                route.name()
            );
            assert!(max_diff(forced, expected) <= 3);
            assert!(max_diff(auto, forced) <= 3 && max_diff(auto, wrong_matrix) >= 7);

            if matches!(route, Trajectory::Subject) {
                // Normal Full uses this public compositor at the fitted
                // authored raster; its ordinary CRF17 is genuinely lossy.
                let full = stage.join("Full original raster.mp4");
                render_cancelable(&tools, &restored, &full, &stop, |_| {})?;
                assert_eq!(program, check_yuv_clock(&tools, &full, fps, count, false)?);
                let full = yuv(&tools, &full, count)?;
                let plane = &full[painted * FRAME..(painted + 1) * FRAME];
                assert_eq!(frame_id(plane, 10), 3 * f / 4);
                assert!(plane[CY as usize * WIDTH + x as usize].abs_diff(route.donor_y()) <= 6);
            }
            assert_eq!(fs::read(&saved)?, project_bytes);
            eprintln!("{fps}p {} matched {changed} changed native Y codes, independent 709 RGB {auto:?}, exact protected AAC/PCM and rational PTS", route.name());
        }
        assert_eq!(fs::read(&original)?, from);
        fs::remove_dir_all(&stage)?;
    }
    Ok(())
}
