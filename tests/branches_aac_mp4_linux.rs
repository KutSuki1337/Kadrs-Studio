//! Independent packet, physical frame, and post-AAC Program oracle for
//! flat isom Branch Audio. Uses real authored media, never playback/device mocks.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    audio_range::AudioLevels,
    branches::{BranchStore, RevisionId},
    branches_audio::{prepare_branch_audio, Side},
    catalog_assets::sha256_hex,
    compose::{render, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const RATE: u64 = 48_000;
const WHOLE: u64 = 204_000;
const CUES: [(usize, usize); 5] = [(15101, 0), (40937, 1), (91271, 0), (178243, 1), (200951, 0)];
static LIVE: AtomicBool = AtomicBool::new(false);

fn command(tools: &MediaTools) -> Command {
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
    let out = c.output().with_context(|| format!("launch {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(Command::new(bin)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(p))?)?)
}

fn number(x: &Value) -> Result<i64> {
    x.as_i64()
        .or_else(|| x.as_str()?.parse().ok())
        .with_context(|| format!("expected a clock number here: {x}"))
}

fn chirp(i: isize, ch: usize) -> f64 {
    if i.abs() >= 620 {
        return 0.;
    }
    let t = (i + 620) as f64 / 48000.;
    (std::f64::consts::PI * (i + 620) as f64 / 1240.)
        .sin()
        .powi(2)
        * (std::f64::consts::TAU * ([1120., 2490.][ch] * t + 0.5 * [62500., -38500.][ch] * t * t))
            .sin()
}

fn rail(n: usize, k: usize, lower: bool) -> bool {
    (match k {
        0 => true,
        1 => false,
        2..=10 => n & (1 << (k - 2)) != 0,
        _ => n & (1 << (k - 11)) == 0,
    }) ^ lower
}

fn original(tools: &MediaTools, path: &Path, fps: u32, count: u64, front: bool) -> Result<()> {
    let raw = path.with_extension("s16");
    let mut audio = BufWriter::new(File::create(&raw)?);
    for i in 0..(count * RATE / u64::from(fps)) as usize {
        for ch in 0..2 {
            let mut s = [0.059, 0.047][ch]
                * (std::f64::consts::TAU * [367., 731.][ch] * i as f64 / 48000.).sin();
            for (at, c) in CUES {
                if c == ch {
                    s += [0.34, 0.26][ch] * chirp(i as isize - at as isize, ch);
                }
            }
            audio.write_all(&((s * 32768.).round() as i16).to_le_bytes())?;
        }
    }
    audio.flush()?;
    drop(audio);
    let mut proc=command(tools).args([
        "-f","rawvideo","-pix_fmt","yuv420p","-s","160x96","-r",&fps.to_string(),"-i","pipe:0",
        "-f","s16le","-ar","48000","-ac","2","-channel_layout","stereo","-i",
    ]).arg(&raw).args([
        "-map","0:v:0","-map","1:a:0","-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v","libx264","-crf","12","-preset","fast","-threads:v","1","-bf","2","-video_track_timescale","120000",
        "-movflags",if front {"+faststart+write_colr"} else {"+write_colr"},
        "-c:a","aac","-profile:a","aac_low","-b:a","192k",
    ]).arg(path).stdin(Stdio::piped()).stderr(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    let write = (|| -> Result<()> {
        let mut pipe = proc.stdin.take().context("native plate encoder stdin")?;
        let mut b = vec![0; Y * 3 / 2];
        b[Y..Y + Y / 4].fill(97);
        b[Y + Y / 4..].fill(156);
        for n in 0..count as usize {
            b[..Y].fill(100 + (n % 31) as u8);
            for (j, y) in [8, 76].into_iter().enumerate() {
                for bit in 0..20 {
                    let x = 9 + 7 * bit;
                    for row in y..y + 10 {
                        b[row * WIDTH + x..row * WIDTH + x + 7].fill(if rail(n, bit, j > 0) {
                            219
                        } else {
                            27
                        });
                    }
                }
            }
            pipe.write_all(&b)?;
        }
        Ok(())
    })();
    let done = proc.wait_with_output()?;
    ensure!(
        done.status.success(),
        "native fixture encode: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    write?;
    fs::remove_file(raw)?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Atom {
    k: [u8; 4],
    data: usize,
    end: usize,
}
fn u32_at(b: &[u8], p: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        b.get(p..p + 4)
            .context("truncated fixture u32")?
            .try_into()?,
    ))
}
fn scan(b: &[u8], mut p: usize, end: usize) -> Result<Vec<Atom>> {
    let mut v = Vec::new();
    while p < end {
        ensure!(end - p >= 8 && v.len() < 128, "bad fixture box header");
        let size = u32_at(b, p)? as usize;
        ensure!((8..=end - p).contains(&size), "bad fixture box length");
        v.push(Atom {
            k: b[p + 4..p + 8].try_into()?,
            data: p + 8,
            end: p + size,
        });
        p += size;
    }
    Ok(v)
}
fn inside(b: &[u8], a: Atom) -> Result<Vec<Atom>> {
    scan(b, a.data, a.end)
}
fn get(v: &[Atom], k: &[u8; 4]) -> Result<Atom> {
    let mut q = v.iter().filter(|a| &a.k == k);
    let item = *q
        .next()
        .with_context(|| format!("fixture box {:?} missing", k))?;
    ensure!(q.next().is_none(), "duplicate fixture box");
    Ok(item)
}
fn audio_track(b: &[u8]) -> Result<(Atom, Atom)> {
    let movie = get(&scan(b, 0, b.len())?, b"moov")?;
    for track in inside(b, movie)?.into_iter().filter(|a| &a.k == b"trak") {
        let media = get(&inside(b, track)?, b"mdia")?;
        let handler = get(&inside(b, media)?, b"hdlr")?;
        if b.get(handler.data + 8..handler.data + 12) == Some(b"soun") {
            return Ok((track, media));
        }
    }
    anyhow::bail!("fixture audio track missing")
}
fn edit(b: &[u8]) -> Result<(u32, i32, usize)> {
    let (a, _) = audio_track(b)?;
    let list = get(&inside(b, get(&inside(b, a)?, b"edts")?)?, b"elst")?;
    assert_eq!((b[list.data], u32_at(b, list.data + 4)?), (0, 1));
    assert_eq!(u32_at(b, list.data + 16)?, 0x0001_0000);
    Ok((
        u32_at(b, list.data + 8)?,
        u32_at(b, list.data + 12)? as i32,
        list.data + 12,
    ))
}

fn exact_video(tools: &MediaTools, p: &Path, fps: u32, count: u64, src: bool) -> Result<Value> {
    let j=probe(tools,p,&[
        "-select_streams","v:0","-show_frames","-show_streams","-show_entries",
        "stream=codec_name,pix_fmt,width,height,start_pts,duration_ts,time_base:frame=pts,best_effort_timestamp,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries",
    ])?;
    let stream = &j["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["pix_fmt"], "yuv420p");
    assert_eq!(
        (number(&stream["width"])?, number(&stream["height"])?),
        (160, 96)
    );
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("rational video time base")?;
    let (a, b): (i64, i64) = (a.parse()?, b.parse()?);
    assert_eq!(number(&stream["start_pts"])?, 0);
    assert_eq!(
        number(&stream["duration_ts"])? * a * i64::from(fps),
        count as i64 * b
    );
    let rows = j["frames"]
        .as_array()
        .context("physical video frame report")?;
    assert_eq!(rows.len(), count as usize);
    for (n, f) in rows.iter().enumerate() {
        let p = number(&f["pts"])?;
        assert_eq!(p * a * i64::from(fps), n as i64 * b);
        assert_eq!(number(&f["best_effort_timestamp"])?, p);
        if src {
            assert_eq!(f["sample_aspect_ratio"], "1:1");
            assert_eq!(f["color_range"], "tv");
            for k in ["color_primaries", "color_transfer", "color_space"] {
                assert_eq!(f[k], "bt709");
            }
        }
    }
    Ok(j)
}
fn marks_in_pictures(tools: &MediaTools, p: &Path, rows: [u64; 2], ids: [u64; 2]) -> Result<()> {
    let filter = format!("select='eq(n,{})+eq(n,{})'", rows[0], rows[1]);
    let v = run(command(tools).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-vf",
        &filter,
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(v.len(), Y * 3);
    for (frame, key) in v.chunks_exact(Y * 3 / 2).zip(ids) {
        for (lower, y) in [(false, 13), (true, 81)] {
            for k in 0..20 {
                let code = frame[y * WIDTH + 12 + k * 7];
                assert!(
                    if rail(key as usize, k, lower) {
                        code > 174
                    } else {
                        code < 67
                    },
                    "wrong physical source frame {key}"
                );
            }
        }
    }
    Ok(())
}

fn ledger(tools: &MediaTools, p: &Path, raw: &str) -> Result<Value> {
    probe(tools,p,&[
        "-ignore_editlist",raw,"-select_streams","a:0","-show_streams","-show_packets","-show_data_hash","sha256","-show_entries",
        "stream=codec_name,codec_tag_string,profile,start_pts,duration_ts,time_base,sample_rate,channels,channel_layout:packet=pts,dts,duration,size,pos,data_hash,side_data_list",
    ])
}
fn pcm_bytes(tools: &MediaTools, path: &Path, raw: Option<bool>) -> Result<Vec<u8>> {
    let mut c = command(tools);
    match raw {
        None => {
            c.args(["-ss", "0.000"]);
        }
        Some(raw) => {
            c.args(["-ignore_editlist", if raw { "1" } else { "0" }]);
        }
    }
    run(c.arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))
}
fn pairs(bytes: &[u8]) -> Vec<[f32; 2]> {
    assert_eq!(bytes.len() % 8, 0);
    bytes
        .chunks_exact(8)
        .map(|p| {
            let row = [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ];
            assert!(row.iter().all(|v| v.is_finite()));
            row
        })
        .collect()
}
fn pair_matches(actual: &[[f32; 2]], expected: &[[f32; 2]], level: AudioLevels) -> Result<()> {
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual.len() as u64, level.range.sample_count());
    for (i, (a, b)) in actual.iter().zip(expected).enumerate() {
        ensure!(
            a.map(f32::to_bits) == b.map(f32::to_bits),
            "different stock post-AAC sample pair at relative {i}"
        );
    }
    for ch in 0..2 {
        let mag = || expected.iter().map(|r| f64::from(r[ch]).abs());
        assert_eq!(level.channels[ch].sample_peak, mag().fold(0., f64::max));
        let rms = (mag().map(|v| v * v).sum::<f64>() / expected.len() as f64).sqrt();
        assert!((level.channels[ch].rms - rms).abs() < 2e-13);
        assert_eq!(
            level.channels[ch].full_scale_or_over,
            mag().filter(|n| *n >= 1.).count() as u64
        );
    }
    Ok(())
}
fn cue_lags(p: &[[f32; 2]], origin: usize, naive: bool) -> Vec<isize> {
    let mut out = Vec::new();
    for (source, ch) in CUES {
        let at = source as isize - origin as isize;
        if at < 1700 || at + 1700 >= p.len() as isize {
            continue;
        }
        let score = |lag: isize| {
            let (mut xy, mut xx, mut yy) = (0., 0., 0.);
            for i in -620..620 {
                let a = chirp(i, ch);
                let b = f64::from(p[(at + i + lag) as usize][ch]);
                xy += a * b;
                xx += a * a;
                yy += b * b;
            }
            xy / (xx * yy).sqrt()
        };
        // Decoding raw without consuming priming really moves the physical
        // cue by one whole block. Origin-decoded Program must not do that.
        let center = if naive { 1024 } else { 0 };
        let (lag, quality) = ((center - 20)..=(center + 20))
            .map(|l| (l, score(l)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert!(
            quality > 0.82
                && (lag - center).abs() <= 2
                && quality > score(if naive { 0 } else { 1024 }) + 0.25,
            "cue {source}/{ch}: lag {lag}, correlation {quality}"
        );
        out.push(lag);
    }
    assert!(out.len() >= 3);
    out
}

fn independent_source(tools: &MediaTools, p: &Path, front: bool) -> Result<()> {
    let b = fs::read(p)?;
    let box_rows = scan(&b, 0, b.len())?;
    let fp = get(&box_rows, b"ftyp")?;
    assert_eq!(&b[fp.data..fp.data + 4], b"isom");
    assert_eq!(
        get(&box_rows, b"moov")?.data < get(&box_rows, b"mdat")?.data,
        front
    );
    assert_eq!(edit(&b)?.0, 4250);
    assert_eq!(edit(&b)?.1, 1024);
    let s = ledger(tools, p, "0")?;
    let r = ledger(tools, p, "1")?;
    let a = &s["streams"][0];
    for (f, v) in [
        ("codec_name", "aac"),
        ("codec_tag_string", "mp4a"),
        ("profile", "LC"),
        ("sample_rate", "48000"),
        ("time_base", "1/48000"),
        ("channel_layout", "stereo"),
    ] {
        assert_eq!(a[f], v);
    }
    assert_eq!(
        (
            number(&a["channels"])?,
            number(&a["start_pts"])?,
            number(&a["duration_ts"])?
        ),
        (2, 0, WHOLE as i64)
    );
    let row_s = s["packets"].as_array().context("presented packet ledger")?;
    let row_r = r["packets"].as_array().context("raw packet ledger")?;
    let blocks = WHOLE.div_ceil(1024);
    assert_eq!(
        (row_s.len(), row_r.len()),
        ((blocks + 1) as usize, (blocks + 1) as usize)
    );
    let mut last_end = 0;
    for (i, (present, raw)) in row_s.iter().zip(row_r).enumerate() {
        let c = i as i64 * 1024;
        let len = if i as u64 == blocks {
            (WHOLE % 1024) as i64
        } else {
            1024
        };
        for (row, start) in [(raw, c), (present, c - 1024)] {
            assert_eq!(
                (
                    number(&row["pts"])?,
                    number(&row["dts"])?,
                    number(&row["duration"])?
                ),
                (start, start, len)
            );
        }
        for k in ["size", "pos", "data_hash"] {
            assert_eq!(present[k], raw[k]);
        }
        let pos = number(&raw["pos"])? as usize;
        let size = number(&raw["size"])? as usize;
        assert!(
            pos >= last_end
                && size > 0
                && box_rows
                    .iter()
                    .any(|a| &a.k == b"mdat" && a.data <= pos && pos + size <= a.end)
        );
        last_end = pos + size;
        assert!(raw.get("side_data_list").is_none());
        if i == 0 {
            let skip = &present["side_data_list"][0];
            assert_eq!(skip["side_data_type"], "Skip Samples");
            assert_eq!(skip["skip_samples"], 1024);
            assert_eq!(skip["discard_padding"], 0);
        } else {
            assert!(present.get("side_data_list").is_none());
        }
    }
    let raw = pcm_bytes(tools, p, Some(true))?;
    let presented = pcm_bytes(tools, p, Some(false))?;
    let stock_zero = pcm_bytes(tools, p, None)?;
    assert_eq!(raw.len(), 205824 * 8);
    assert_eq!(presented.len(), 204800 * 8);
    assert!(raw[8192..] == presented && presented == stock_zero);
    let untrimmed = cue_lags(&pairs(&raw), 0, true);
    let actual = cue_lags(&pairs(&presented), 0, false);
    println!("AAC-SOURCE {} flat front={} pairs 204000/204800/205824 raw/origin SHA {} naive/edited marker lags {untrimmed:?}/{actual:?}",p.display(),front,sha256_hex(&presented));
    Ok(())
}

fn timeline(tools: &MediaTools, p: &Path, fps: u32, in_ms: u64, out_ms: u64) -> Result<Timeline> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (160, 96, fps);
    t.append_video(tools.probe(p)?)?;
    t.trim_video(0, in_ms, out_ms)?;
    assert!(t.audio.is_empty());
    Ok(t)
}
fn volume(t: &Timeline, g: f32) -> Timeline {
    let mut r = t.clone();
    r.base.clips[0].volume = g;
    r
}
fn pair(store: &BranchStore, t: &Timeline, label: &str) -> Result<[RevisionId; 2]> {
    let parent = store.snapshot(&format!("{label} parent"), t)?;
    Ok([
        store
            .snapshot_child(&format!("{label} quiet"), &volume(t, 0.25), parent.id)?
            .id,
        store
            .snapshot_child(&format!("{label} unity"), t, parent.id)?
            .id,
    ])
}
fn saved(store: &BranchStore) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fs::read_dir(store.directory())?
        .map(|e| {
            let path = e?.path();
            let b = fs::read(&path)?;
            Ok((path, b))
        })
        .collect()
}

fn dec_yuv420(tools: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    run(command(tools).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-pix_fmt",
        "yuv420p",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

fn same_live_clocks_and_audio(
    tools: &MediaTools,
    before: &Path,
    after: &Path,
    fps: u32,
    frames: u64,
) -> Result<()> {
    // All decoded picture clocks/headers and every lossless Y/U/V code.
    assert_eq!(
        exact_video(tools, before, fps, frames, false)?,
        exact_video(tools, after, fps, frames, false)?
    );
    // Same physical AAC payload sizes/hash/clock/side-data; byte offsets
    // are a consequence of container interleave, not an audio signal.
    let normalized_audio = |p: &Path| -> Result<Value> {
        let mut j = ledger(tools, p, "0")?;
        for row in j["packets"].as_array_mut().context("live AAC packets")? {
            row.as_object_mut()
                .context("live AAC packet object")?
                .remove("pos");
        }
        Ok(j)
    };
    let (a, b) = (normalized_audio(before)?, normalized_audio(after)?);
    assert!(a == b, "live AAC packet payloads or clocks changed");
    let (a, b) = (
        pcm_bytes(tools, before, None)?,
        pcm_bytes(tools, after, None)?,
    );
    assert!(
        a == b,
        "decoded live audio changed: {} != {}",
        sha256_hex(&a),
        sha256_hex(&b)
    );
    Ok(())
}

fn all_native_rail_ids(pixels: &[u8], first: u64, count: u64) {
    assert_eq!(pixels.len() as u64, count * (Y * 3 / 2) as u64);
    for (n, frame) in pixels.chunks_exact(Y * 3 / 2).enumerate() {
        let source_key = first as usize + n;
        for (lower, y) in [(false, 13), (true, 81)] {
            for k in 0..20 {
                let code = frame[y * WIDTH + 12 + k * 7];
                assert!(
                    if rail(source_key, k, lower) {
                        code > 174
                    } else {
                        code < 67
                    },
                    "wrong default Program picture at {n}, expected Source {source_key}"
                );
            }
        }
    }
}

#[test]
fn exact_flat_aac_at_24_60_120_matches_true_stock_post_aac_and_eof() -> Result<()> {
    let tools = MediaTools::discover()?;
    for fps in [24, 60, 120] {
        let d = tempfile::tempdir()?;
        let root = d.path().canonicalize()?;
        let src = root.join("Owned AВ source.mp4");
        let count = u64::from(fps) * 17 / 4;
        original(&tools, &src, fps, count, fps == 60)?;
        let src_bytes = fs::read(&src)?;
        exact_video(&tools, &src, fps, count, true)?;
        independent_source(&tools, &src, fps == 60)?;
        let (input, output) = if fps == 60 { (250, 3750) } else { (750, 4250) };
        let trim = timeline(&tools, &src, fps, input, output)?;
        let live = volume(&trim, 0.61);
        let project = root.join("Existing live third take.kadrs");
        live.save(&project)?;
        let project_bytes = fs::read(&project)?;
        let store = BranchStore::for_project(&project)?;
        let ids = pair(&store, &trim, "AAC test")?;
        let revisions = saved(&store)?;
        // A/B and both independent ordinary references below retain
        // actual stock CRF17/AAC192. For the separate nonmutation control
        // choose lossless stock video to compare every Program code
        // without relying on equality of independently encoded CRF17.
        let live_settings = ExportSettings {
            video_rate: VideoRate::Crf(0),
            ..ExportSettings::from_timeline(&live)
        };
        let live_before = root.join("Live lossless before.mp4");
        let default_before = root.join("Live genuine default before.mp4");
        render(&tools, &live, &default_before, |_| {})?;
        render_with_settings(&tools, &live, &live_before, &live_settings, |_| {})?;
        let frames = 7 * u64::from(fps) / 2;
        let start = u64::from(fps) / 2;
        let mut stock = Vec::new();
        for (i, id) in ids.into_iter().enumerate() {
            let p = root.join(format!("Ordinary independent stock {i}.mp4"));
            render(&tools, &store.load(id)?.1, &p, |_| {})?;
            let order = exact_video(&tools, &p, fps, frames, false)?;
            let original_in = input * u64::from(fps) / 1000;
            marks_in_pictures(
                &tools,
                &p,
                [0, frames - 1],
                [original_in, original_in + frames - 1],
            )?;
            let j = ledger(&tools, &p, "0")?;
            assert_eq!(number(&j["streams"][0]["duration_ts"])?, 168000);
            let pk = j["packets"]
                .as_array()
                .context("stock re-encoded AAC packet ledger")?;
            let mut next = -1024;
            for p in pk {
                assert_eq!((number(&p["pts"])?, number(&p["dts"])?), (next, next));
                next += number(&p["duration"])?;
            }
            assert_eq!(next, 168000);
            let decode = pairs(&pcm_bytes(&tools, &p, None)?);
            assert_eq!(decode.len(), 168960);
            stock.push((order, j, decode));
        }
        assert_eq!(
            stock[0].0, stock[1].0,
            "the saved gains do not change picture timing"
        );
        assert_ne!(
            stock[0].1, stock[1].1,
            "stock gain differences physically change the AAC packets"
        );
        let a = prepare_branch_audio(&tools, &store, ids[0], ids[1], start, frames, &LIVE)?;
        assert_eq!(a.revisions().map(|r| r.id), ids);
        assert_eq!((a.clock().fps(), a.clock().frames()), (fps, frames));
        assert_eq!(
            (a.range().start_frame(), a.range().end_frame()),
            (start, frames)
        );
        assert_eq!(
            (
                a.range().start_sample(),
                a.range().end_sample(),
                a.range().sample_count()
            ),
            (24000, 168000, 144000)
        );
        for (i, side) in [Side::A, Side::B].into_iter().enumerate() {
            assert_eq!(a.gain(side), [0.25, 1.0][i]);
            let got = a.pcm(side);
            let expected = &stock[i].2[24000..168000];
            pair_matches(got, expected, a.levels(side))?;
            let lags = cue_lags(got, (input * 48 + 24000) as usize, false);
            println!("AAC-BRANCH {fps}fps {frames}frames Source[{input},{output}) exact Program[24000,168000) side={i} lag={lags:?} rms={:?}",a.levels(side).channels.map(|c|c.rms));
        }
        for (lo, hi) in a
            .levels(Side::A)
            .channels
            .into_iter()
            .zip(a.levels(Side::B).channels)
        {
            assert!((3.6..4.4).contains(&(hi.rms / lo.rms)));
        }
        a.revalidate_identity(&store)?;
        if fps == 24 {
            // Same bytes, same mtime, new inode: a previous Review cannot
            // use the path as historical proof or start an old audition.
            let next = root.join("same bytes new reviewed original.mp4");
            let old = fs::metadata(&src)?;
            fs::copy(&src, &next)?;
            File::open(&next)?.set_modified(old.modified()?)?;
            fs::rename(next, &src)?;
            assert!(a.revalidate_identity(&store).is_err());
        }
        assert_eq!(fs::read(&src)?, src_bytes);
        assert_eq!(saved(&store)?, revisions);
        assert_eq!(fs::read(&project)?, project_bytes);
        let live_after = root.join("Live lossless after.mp4");
        let default_after = root.join("Live genuine default after.mp4");
        let loaded_live = Timeline::load(&project)?;
        assert_eq!(loaded_live, live);
        render(&tools, &loaded_live, &default_after, |_| {})?;
        render_with_settings(&tools, &loaded_live, &live_after, &live_settings, |_| {})?;
        let first = input * u64::from(fps) / 1000;
        same_live_clocks_and_audio(&tools, &default_before, &default_after, fps, frames)?;
        all_native_rail_ids(&dec_yuv420(&tools, &default_before)?, first, frames);
        all_native_rail_ids(&dec_yuv420(&tools, &default_after)?, first, frames);
        same_live_clocks_and_audio(&tools, &live_before, &live_after, fps, frames)?;
        let (a, b) = (
            dec_yuv420(&tools, &live_before)?,
            dec_yuv420(&tools, &live_after)?,
        );
        assert_eq!(a.len() as u64, frames * (Y * 3 / 2) as u64);
        assert!(
            a == b,
            "lossless live picture changed: {} != {}",
            sha256_hex(&a),
            sha256_hex(&b)
        );
        println!("AAC-LIVE {fps}fps {frames} default physical IDs, CRF17 and CRF0 exact AAC/PTS, CRF0 all YUV {}", sha256_hex(&a));
    }
    Ok(())
}

fn remux(tools: &MediaTools, src: &Path, p: &Path, opts: &[&str]) -> Result<()> {
    run(command(tools)
        .arg("-i")
        .arg(src)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c",
            "copy",
            "-video_track_timescale",
            "120000",
        ])
        .args(opts)
        .arg(p))?;
    Ok(())
}
const SOURCE_LAYOUT: &str = "Для A/B нужен подтверждённый MOV/MP4 с двумя потоками и нулём времени";
const VIDEO_CLOCK: &str =
    "Заголовок исходника не соответствует общему растру, нулю и длительности видеокадров";
const AUDIO_CLOCK: &str =
    "Нужен встроенный стереозвук 48 кГц с нулевым началом и точной длительностью видео";

fn exclude(
    tools: &MediaTools,
    store: &BranchStore,
    ids: [RevisionId; 2],
    label: &str,
    preflight_reasons: &[&str],
    stop: &AtomicBool,
) -> Result<()> {
    let before = saved(store)?;
    let err = prepare_branch_audio(tools, store, ids[0], ids[1], 0, 18, stop)
        .err()
        .with_context(|| format!("unsupported branch AAC accepted: {label}"))?;
    let detail = format!("{err:#}");
    // A case-specific, pre-bake admission diagnostic, not just any Err.
    // Malformed containers may fail clocks/labels before reaching atom proof.
    assert!(
        preflight_reasons
            .iter()
            .any(|reason| detail.contains(reason)),
        "wanted an early source/clock refusal from {preflight_reasons:?}: {label}: {err:#}"
    );
    assert_eq!(saved(store)?, before);
    println!("AAC-BRANCH-DENIED {label}: {detail}");
    Ok(())
}

#[test]
fn aac_source_policy_refuses_real_negative_inputs_before_stock_bakes() -> Result<()> {
    let tools = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let root = d.path().canonicalize()?;
    let good = root.join("Known flat isom 24p.mp4");
    original(&tools, &good, 24, 102, false)?;
    let t = timeline(&tools, &good, 24, 250, 3750)?;
    let project = root.join("Read-only negative controls.kadrs");
    t.save(&project)?;
    let prior = fs::read(&project)?;
    let store = BranchStore::for_project(&project)?;
    let good_ids = pair(&store, &t, "Otherwise eligible original")?;
    exclude(
        &tools,
        &store,
        good_ids,
        "canceled",
        &["Сравнение звука A/B отменено"],
        &AtomicBool::new(true),
    )?;
    let far = timeline(&tools, &good, 24, 2125, 4250)?;
    assert_eq!(far.duration_ms(), 2125); // exact 51 physical frames remain.
    exclude(
        &tools,
        &store,
        pair(
            &store,
            &far,
            "Valid ordinary project with advanced AAC trim",
        )?,
        "Source IN 2125ms requires nonzero stock seek",
        &["вход V1 должен быть не позже 2000 мс"],
        &LIVE,
    )?;
    let expect = |path: &Path, label: &str, preflight_reasons: &[&str]| -> Result<()> {
        // Use the ordinary stored Media as authority for the already-saved
        // project. Preserve metadata when substituting a purpose-authored
        // unsupported current file; only the real file can pass preflight.
        let mut target = t.clone();
        target.base.clips[0].media.path = path.to_path_buf();
        let bytes = fs::read(path)?;
        exclude(
            &tools,
            &store,
            pair(&store, &target, label)?,
            label,
            preflight_reasons,
            &LIVE,
        )?;
        assert_eq!(fs::read(path)?, bytes);
        Ok(())
    };
    let no_edit = root.join("No edit.mp4");
    remux(&tools, &good, &no_edit, &["-use_editlist", "0"])?;
    let (track, _) = audio_track(&fs::read(&no_edit)?)?;
    assert!(!inside(&fs::read(&no_edit)?, track)?
        .iter()
        .any(|a| &a.k == b"edts"));
    assert!(ledger(&tools, &no_edit, "0")?["packets"][0]
        .get("side_data_list")
        .is_none());
    expect(
        &no_edit,
        "genuine no-edit-list AAC",
        &[VIDEO_CLOCK, AUDIO_CLOCK, "В QuickTime нет атома edts"],
    )?;
    let fragment = root.join("Fragmented isom.mp4");
    remux(
        &tools,
        &good,
        &fragment,
        &["-movflags", "+empty_moov+frag_keyframe+default_base_moof"],
    )?;
    let b = fs::read(&fragment)?;
    assert!(scan(&b, 0, b.len())?.iter().any(|a| &a.k == b"moof"));
    expect(
        &fragment,
        "fragmented",
        &[
            SOURCE_LAYOUT,
            VIDEO_CLOCK,
            AUDIO_CLOCK,
            "Фрагментированный или сжатый контейнер MP4 AAC не поддерживается",
        ],
    )?;
    let alternate = root.join("512 sample priming.mp4");
    let mut b = fs::read(&good)?;
    let (ticks, priming, at) = edit(&b)?;
    assert_eq!((ticks, priming), (4250, 1024));
    b[at..at + 4].copy_from_slice(&512_i32.to_be_bytes());
    fs::write(&alternate, b)?;
    let a = ledger(&tools, &alternate, "0")?;
    assert_eq!(number(&a["streams"][0]["duration_ts"])?, 204000);
    assert_eq!(number(&a["packets"][0]["pts"])?, -512);
    assert_eq!(a["packets"][0]["side_data_list"][0]["skip_samples"], 512);
    expect(
        &alternate,
        "real alternate Skip512 with otherwise exact header",
        &["Edit list MP4 AAC обязан начинаться с 1024"],
    )?;
    let off = root.join("Genuine leading audio offset.mp4");
    run(command(&tools)
        .arg("-i")
        .arg(&good)
        .args(["-itsoffset", "0.125", "-i"])
        .arg(&good)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-t",
            "4.25",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&off))?;
    assert!(number(&ledger(&tools, &off, "0")?["streams"][0]["start_pts"])? > 0);
    expect(&off, "real nonzero presented audio origin", &[AUDIO_CLOCK])?;
    let two = root.join("Second AAC track.mp4");
    run(command(&tools)
        .arg("-i")
        .arg(&good)
        .args([
            "-map", "0:v:0", "-map", "0:a:0", "-map", "0:a:0", "-c", "copy",
        ])
        .arg(&two))?;
    assert_eq!(
        probe(&tools, &two, &["-select_streams", "a", "-show_streams"])?["streams"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    expect(
        &two,
        "two real audio tracks",
        &[
            SOURCE_LAYOUT,
            "без дополнительных дорожек",
            "exceeds max_streams parameter",
        ],
    )?;
    let wrong_rate = root.join("Actual AAC 44.1k stereo.mp4");
    run(command(&tools)
        .arg("-i")
        .arg(&good)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-ar",
            "44100",
            "-video_track_timescale",
            "120000",
            "-movflags",
            "+write_colr",
        ])
        .arg(&wrong_rate))?;
    assert_eq!(
        ledger(&tools, &wrong_rate, "0")?["streams"][0]["sample_rate"],
        "44100"
    );
    expect(
        &wrong_rate,
        "genuine 44.1k AAC stereo",
        &["AAC-LC mp4a с точным тактом 48 кГц", AUDIO_CLOCK],
    )?;
    for (tag, vf) in [
        ("Different physical SAR", "setsar=4/3"),
        (
            "Missing SDR signal",
            "setparams=range=limited:color_primaries=unknown:color_trc=unknown:colorspace=unknown",
        ),
    ] {
        let path = root.join(format!("{tag}.mp4"));
        let mut c = command(&tools);
        c.arg("-i").arg(&good).args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c:a",
            "copy",
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-vf",
            vf,
        ]);
        if tag == "Missing SDR signal" {
            c.args([
                "-colorspace",
                "unknown",
                "-color_trc",
                "unknown",
                "-color_primaries",
                "unknown",
            ]);
        }
        run(c
            .args([
                "-video_track_timescale",
                "120000",
                "-movflags",
                "+write_colr",
            ])
            .arg(&path))?;
        let meta = probe(
            &tools,
            &path,
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=sample_aspect_ratio,color_space",
            ],
        )?;
        let video = &meta["streams"][0];
        if tag == "Different physical SAR" {
            assert_eq!(video["sample_aspect_ratio"], "4:3");
        } else {
            assert!(video["color_space"].is_null() || video["color_space"] == "unknown");
        }
        let reason = if tag == "Different physical SAR" {
            "явные квадратные пиксели (SAR 1:1)"
        } else {
            "явные теги BT.709 (matrix/transfer/primaries)"
        };
        expect(&path, tag, &[reason])?;
    }
    let non_isom = root.join("Ordinary AAC in brand mp42.mp4");
    remux(
        &tools,
        &good,
        &non_isom,
        &["-brand", "mp42", "-movflags", "+write_colr"],
    )?;
    let b = fs::read(&non_isom)?;
    let fp = get(&scan(&b, 0, b.len())?, b"ftyp")?;
    assert_eq!(&b[fp.data..fp.data + 4], b"mp42");
    expect(
        &non_isom,
        "non-isom major brand without a codec change",
        &[
            SOURCE_LAYOUT,
            "Требуется плоский ISO MP4: ftyp major brand isom",
        ],
    )?;
    let mut wrong = t.clone();
    wrong.base.width = 162;
    exclude(
        &tools,
        &store,
        pair(&store, &wrong, "Wrong project raster")?,
        "proven source doesn't match requested native raster",
        &[VIDEO_CLOCK],
        &LIVE,
    )?;
    wrong = t.clone();
    wrong.base.fps = 60;
    exclude(
        &tools,
        &store,
        pair(&store, &wrong, "Wrong project rate")?,
        "true 24p source isn't a proven native 60p original",
        &[VIDEO_CLOCK, "точным CFR и SAR 1:1"],
        &LIVE,
    )?;
    let mov = root.join("Same ordinary AAC in QuickTime.mov");
    remux(&tools, &good, &mov, &[])?;
    let b = fs::read(&mov)?;
    let fp = get(&scan(&b, 0, b.len())?, b"ftyp")?;
    assert_eq!(&b[fp.data..fp.data + 4], b"qt  ");
    expect(
        &mov,
        "AAC MOV is not part of this lane",
        &["QuickTime MOV по-прежнему нужен встроенный PCM s16le"],
    )?;

    // Keep an otherwise normal isom box, but remove the audio URL's
    // self-contained flag (no external path is added or ever requested).
    let mut b = fs::read(&good)?;
    let (_, md) = audio_track(&b)?;
    let minf = get(&inside(&b, md)?, b"minf")?;
    let dinf = get(&inside(&b, minf)?, b"dinf")?;
    let dref = get(&inside(&b, dinf)?, b"dref")?;
    assert_eq!(u32_at(&b, dref.data + 4)?, 1);
    let url = get(&scan(&b, dref.data + 8, dref.end)?, b"url ")?;
    assert_eq!(u32_at(&b, url.data)?, 1);
    b[url.data..url.data + 4].copy_from_slice(&[0; 4]);
    let unresolved = root.join("Non-self-contained without a locator.mp4");
    fs::write(&unresolved, b)?;
    expect(
        &unresolved,
        "unresolved non-self-contained audio dref",
        &["MP4 AAC не поддерживает внешний или неоднозначный источник данных дорожки"],
    )?;

    // True 251 frames @60, physical 200800 pairs; ordinary default
    // movie scale 1000 cannot encode its fractional 4183 1/3 ms edit.
    let rounded = root.join("Default rounded edit 251 frames.mp4");
    original(&tools, &rounded, 60, 251, false)?;
    let b = fs::read(&rounded)?;
    exact_video(&tools, &rounded, 60, 251, true)?;
    let (ticks, priming, _) = edit(&b)?;
    assert_eq!((ticks, priming), (4183, 1024));
    assert_eq!(
        number(&ledger(&tools, &rounded, "0")?["streams"][0]["duration_ts"])?,
        200784
    );
    let rounded_cut = timeline(&tools, &rounded, 60, 250, 3750)?;
    assert_eq!(rounded_cut.base.clips[0].media.duration_ms, 4184);
    exclude(
        &tools,
        &store,
        pair(&store, &rounded_cut, "Rounded movie clock")?,
        "real 60p/251 frames but rounded audio edit omits 16 pairs",
        &[
            AUDIO_CLOCK,
            "Часы mvhd не соответствуют точной длительности MP4 AAC",
        ],
        &LIVE,
    )?;
    assert_eq!(fs::read(&project)?, prior);
    Ok(())
}
