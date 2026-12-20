//! Independent exact-interval branch audition oracle through real stock MP4s.
//! No device, service or playback mock: the public Review preparation returns
//! two measured post-AAC signals, not guessed PCM from the original.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    audio_range::AudioLevels,
    branches::{BranchStore, RevisionId},
    branches_audio::{prepare_branch_audio, Side},
    catalog_assets::sha256_hex,
    compose::render,
    grade::ColorGrade,
    media::MediaTools,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const RATE: u64 = 48_000;
const SOURCE_MS: u64 = 4_000;
const TRIM: (u64, u64) = (250, 3500);
const PROGRAM_PAIRS: usize = 156_000;
const MARKS: [(usize, usize); 4] = [(24_731, 0), (59_147, 1), (102_371, 0), (164_409, 1)];
const HALF_MARK: isize = 640;
static LIVE: AtomicBool = AtomicBool::new(false);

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

fn n(v: &Value) -> Result<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .with_context(|| format!("expected unsigned clock number, got {v}"))
}

fn signed(v: &Value) -> Result<i64> {
    v.as_i64()
        .or_else(|| v.as_str()?.parse().ok())
        .with_context(|| format!("expected signed clock number, got {v}"))
}

fn chirp(i: isize, ch: usize) -> f64 {
    if i.abs() >= HALF_MARK {
        return 0.0;
    }
    let t = (i + HALF_MARK) as f64 / RATE as f64;
    let envelope = (std::f64::consts::PI * (i + HALF_MARK) as f64 / (2 * HALF_MARK) as f64)
        .sin()
        .powi(2);
    let beta = [58000., -39000.][ch];
    envelope * (std::f64::consts::TAU * ([930., 2670.][ch] * t + 0.5 * beta * t * t)).sin()
}

fn original_code(i: usize, ch: usize) -> i16 {
    let phase = std::f64::consts::TAU * [433., 691.][ch] * i as f64 / RATE as f64;
    let mut x = [0.060, 0.047][ch] * phase.sin();
    for (center, mark_ch) in MARKS {
        if mark_ch == ch {
            x += [0.35, 0.28][ch] * chirp(i as isize - center as isize, ch);
        }
    }
    (x * 32768.0).round() as i16
}

fn make_original(tools: &MediaTools, root: &Path, fps: u32) -> Result<PathBuf> {
    let pcm = root.join("fixture little-endian pairs.pcm");
    let mut samples = BufWriter::new(File::create(&pcm)?);
    for i in 0..(RATE * SOURCE_MS / 1000) as usize {
        for ch in 0..2 {
            samples.write_all(&original_code(i, ch).to_le_bytes())?;
        }
    }
    samples.flush()?;
    drop(samples);
    let path = root.join("One strict original AВ.mov");
    let mut child=ffmpeg(tools).args([
        "-f","rawvideo","-pix_fmt","yuv420p","-video_size","160x96","-framerate",&fps.to_string(),"-i","pipe:0",
        "-f","s16le","-ar","48000","-ac","2","-channel_layout","stereo","-i",
    ]).arg(&pcm).args([
        "-map","0:v:0","-map","1:a:0","-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v","libx264","-qp","0","-preset","ultrafast","-threads:v","1","-bf","0",
        "-video_track_timescale","120000","-movflags","+write_colr","-c:a","pcm_s16le","-channel_layout:a","stereo",
    ]).arg(&path).stdin(Stdio::piped()).stderr(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    let write = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("encoder stdin")?;
        let mut image = vec![128; Y * 3 / 2];
        for ordinal in 0..4 * fps as usize {
            image[..Y].fill(105 + (ordinal % 17) as u8);
            for (row, y) in [9usize, 77].into_iter().enumerate() {
                for bit in 0..20 {
                    let x = 10 + 7 * bit;
                    for y in y..y + 9 {
                        image[y * W + x..y * W + x + 7].fill(if rail(ordinal, bit, row != 0) {
                            218
                        } else {
                            30
                        });
                    }
                }
            }
            writer.write_all(&image)?;
        }
        Ok(())
    })();
    let done = child.wait_with_output()?;
    ensure!(
        done.status.success(),
        "authored source: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    write?;
    fs::remove_file(pcm)?;
    Ok(path)
}

fn rail(ordinal: usize, bit: usize, lower: bool) -> bool {
    (match bit {
        0 => true,
        1 => false,
        2..=10 => ordinal & (1 << (bit - 2)) != 0,
        _ => ordinal & (1 << (bit - 11)) == 0,
    }) ^ lower
}

fn exact_video_clock(
    tools: &MediaTools,
    path: &Path,
    fps: u32,
    count: u64,
    src: bool,
) -> Result<Value> {
    let report=probe(tools,path,&[
        "-select_streams","v:0","-show_packets","-show_frames","-show_streams","-show_data_hash","sha256","-show_entries",
        "stream=codec_name,pix_fmt,width,height,nb_frames,duration_ts,time_base,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries:frame=pts,best_effort_timestamp,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries:packet=pts,data_hash",
    ])?;
    let s = &report["streams"][0];
    assert_eq!(s["codec_name"], "h264");
    assert_eq!(s["pix_fmt"], "yuv420p");
    assert_eq!((n(&s["width"])?, n(&s["height"])?), (W as u64, H as u64));
    assert_eq!(n(&s["nb_frames"])?, count);
    let (a, b) = s["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("rational video clock")?;
    let (a, b): (u64, u64) = (a.parse()?, b.parse()?);
    assert_eq!(n(&s["duration_ts"])? * a * u64::from(fps), b * count);
    let tags = |row: &Value| {
        assert_eq!(row["sample_aspect_ratio"], "1:1");
        assert_eq!(row["color_range"], "tv");
        for k in ["color_primaries", "color_transfer", "color_space"] {
            assert_eq!(row[k], "bt709");
        }
    };
    if src {
        assert_eq!((a, b), (1, 120000));
        tags(s);
    }
    let (mut pts, mut packets) = (Vec::new(), Vec::new());
    for row in report["packets_and_frames"]
        .as_array()
        .context("physical decoded video")?
    {
        let v = n(&row["pts"])?;
        match row["type"].as_str() {
            Some("frame") => {
                assert_eq!(v, n(&row["best_effort_timestamp"])?);
                if src {
                    tags(row);
                }
                pts.push(v);
            }
            Some("packet") => {
                assert!(row["data_hash"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("SHA256:")));
                packets.push(v);
            }
            _ => anyhow::bail!("unknown ffprobe row"),
        }
    }
    packets.sort_unstable();
    assert_eq!(pts.len(), count as usize);
    assert_eq!(pts, packets);
    for (i, p) in pts.into_iter().enumerate() {
        assert_eq!(p * a * u64::from(fps), i as u64 * b);
    }
    Ok(report)
}

fn physical_endpoints(
    tools: &MediaTools,
    path: &Path,
    ordinals: [u64; 2],
    ids: [u64; 2],
) -> Result<()> {
    let select = format!("select='eq(n,{})+eq(n,{})'", ordinals[0], ordinals[1]);
    let yuv = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-vf",
        &select,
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
    assert_eq!(yuv.len(), 3 * Y);
    for (ordinal, frame) in ids.into_iter().zip(yuv.chunks_exact(3 * Y / 2)) {
        for (lower, y) in [(false, 13), (true, 81)] {
            for bit in 0..20 {
                let code = frame[y * W + 13 + 7 * bit];
                assert!(if rail(ordinal as usize, bit, lower) {
                    code > 175
                } else {
                    code < 65
                });
            }
        }
    }
    Ok(())
}

fn prove_source_pcm(tools: &MediaTools, path: &Path) -> Result<()> {
    let packet_table = |mode| {
        probe(tools,path,&[
        "-ignore_editlist",mode,"-select_streams","a","-show_streams","-show_packets","-show_entries",
        "stream=codec_name,sample_rate,channels,channel_layout,start_pts,duration_ts,time_base:packet=pts,dts,duration,size,pos",
    ])
    };
    let played = packet_table("0")?;
    assert_eq!(
        played,
        packet_table("1")?,
        "no hidden raw audio offset, trim or alternate packet list"
    );
    assert_eq!(
        played["streams"]
            .as_array()
            .context("original audio header")?
            .len(),
        1
    );
    let s = &played["streams"][0];
    assert_eq!(s["codec_name"], "pcm_s16le");
    assert_eq!(s["sample_rate"], "48000");
    assert_eq!(s["channels"], 2);
    assert_eq!(s["channel_layout"], "stereo");
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(n(&s["start_pts"])?, 0);
    let pairs = SOURCE_MS * RATE / 1000;
    assert_eq!(n(&s["duration_ts"])?, pairs);
    let mut next = 0;
    for packet in played["packets"]
        .as_array()
        .context("PCM source packet list")?
    {
        assert_eq!((n(&packet["pts"])?, n(&packet["dts"])?), (next, next));
        let len = n(&packet["duration"])?;
        assert!(len > 0);
        assert_eq!(n(&packet["size"])?, 4 * len);
        assert!(n(&packet["pos"])? > 0);
        next += len;
    }
    assert_eq!(next, pairs);
    let raw = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert_eq!(raw.len(), pairs as usize * 4);
    for (i, s) in raw.chunks_exact(4).enumerate() {
        for ch in 0..2 {
            assert_eq!(
                i16::from_le_bytes([s[2 * ch], s[2 * ch + 1]]),
                original_code(i, ch)
            );
        }
    }
    Ok(())
}

struct Bake {
    pcm: Vec<[f32; 2]>,
    aa: Value,
}

fn stock_audio(tools: &MediaTools, path: &Path) -> Result<Bake> {
    let aa=probe(tools,path,&[
        "-select_streams","a:0","-show_streams","-show_packets","-show_data_hash","sha256","-show_entries",
        "stream=codec_name,sample_rate,channels,time_base,start_pts,duration_ts:packet=pts,dts,duration,size,data_hash,side_data_list",
    ])?;
    let s = &aa["streams"][0];
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(s["sample_rate"], "48000");
    assert_eq!(s["channels"], 2);
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(n(&s["start_pts"])?, 0);
    assert_eq!(n(&s["duration_ts"])?, PROGRAM_PAIRS as u64);
    let mut next = -1024;
    for (i, p) in aa["packets"]
        .as_array()
        .context("AAC packet list")?
        .iter()
        .enumerate()
    {
        assert_eq!((signed(&p["pts"])?, signed(&p["dts"])?), (next, next));
        let len = signed(&p["duration"])?;
        assert!((1..=1024).contains(&len));
        if i == 0 {
            assert_eq!(p["side_data_list"][0]["skip_samples"], 1024);
        }
        assert!(p["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:")));
        next += len;
    }
    assert_eq!(next, PROGRAM_PAIRS as i64);
    // Independently decode the entire stream from Program origin, with no
    // seek, atempo, normalization or production range extraction filter.
    let raw = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?;
    assert_eq!(raw.len(), PROGRAM_PAIRS.div_ceil(1024) * 1024 * 8);
    let mut pcm = Vec::with_capacity(raw.len() / 8);
    for row in raw.chunks_exact(8) {
        pcm.push([
            f32::from_le_bytes(row[..4].try_into()?),
            f32::from_le_bytes(row[4..].try_into()?),
        ]);
    }
    assert!(pcm.iter().flatten().all(|v| v.is_finite()));
    Ok(Bake { pcm, aa })
}

fn compare_pcm(actual: &[[f32; 2]], slice: &[[f32; 2]], levels: AudioLevels) -> Result<()> {
    assert_eq!(actual.len(), slice.len());
    assert_eq!(actual.len(), levels.range.sample_count() as usize);
    for (i, (a, b)) in actual.iter().zip(slice).enumerate() {
        ensure!(
            a.map(f32::to_bits) == b.map(f32::to_bits),
            "different post-AAC stereo pair at {i}: {a:?} != {b:?}"
        );
    }
    for ch in 0..2 {
        let mags = || slice.iter().map(|p| f64::from(p[ch]).abs());
        let peak = mags().fold(0., f64::max);
        let rms = (mags().map(|v| v * v).sum::<f64>() / slice.len() as f64).sqrt();
        assert_eq!(levels.channels[ch].sample_peak, peak);
        assert!((levels.channels[ch].rms - rms).abs() < 2e-13);
        assert_eq!(
            levels.channels[ch].full_scale_or_over,
            mags().filter(|v| *v >= 1.).count() as u64
        );
    }
    Ok(())
}

fn physical_marks(pcm: &[[f32; 2]], first_source_pair: usize) -> Vec<isize> {
    MARKS
        .into_iter()
        .map(|(center, ch)| {
            let position = (center - first_source_pair) as isize;
            let score = |lag: isize| {
                let (mut cross, mut a, mut b) = (0., 0., 0.);
                for i in -HALF_MARK..HALF_MARK {
                    let obs = f64::from(pcm[(position + i + lag) as usize][ch]);
                    let expected = chirp(i, ch);
                    cross += obs * expected;
                    a += obs * obs;
                    b += expected * expected;
                }
                cross / (a * b).sqrt()
            };
            let (lag, match_quality) = (-24..=24)
                .map(|lag| (lag, score(lag)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap();
            assert!(
                match_quality > 0.82 && lag.abs() <= 2,
                "wrong physical {ch} marker {center}: lag={lag}, correlation={match_quality}"
            );
            lag
        })
        .collect()
}

fn timeline(tools: &MediaTools, path: &Path, fps: u32) -> Result<Timeline> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, fps);
    let m = tools.probe(path)?;
    assert_eq!(m.duration_ms, SOURCE_MS);
    assert!(m.has_audio);
    t.append_video(m)?;
    t.trim_video(0, TRIM.0, TRIM.1)?;
    assert!(
        t.audio.is_empty(),
        "audio is original embedded V1, never A1"
    );
    Ok(t)
}

fn gain(t: &Timeline, v: f32) -> Timeline {
    let mut x = t.clone();
    x.base.clips[0].volume = v;
    x
}

fn child_pair(store: &BranchStore, t: &Timeline, label: &str) -> Result<[RevisionId; 2]> {
    let p = store.snapshot(&format!("{label} parent"), t)?;
    Ok([
        store
            .snapshot_child(&format!("{label} quiet"), &gain(t, 0.25), p.id)?
            .id,
        store.snapshot_child(&format!("{label} unity"), t, p.id)?.id,
    ])
}

fn read_store(store: &BranchStore) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fs::read_dir(store.directory())?
        .map(|e| {
            let p = e?.path();
            ensure!(p.is_file(), "unexpected branch sidecar {p:?}");
            let b = fs::read(&p)?;
            Ok((p, b))
        })
        .collect()
}

fn replace_same_bytes(p: &Path, tmp: &Path) -> Result<()> {
    let m = fs::metadata(p)?;
    fs::copy(p, tmp)?;
    File::open(tmp)?.set_modified(m.modified()?)?;
    fs::rename(tmp, p)?;
    let new = fs::metadata(p)?;
    assert_ne!((m.dev(), m.ino()), (new.dev(), new.ino()));
    assert_eq!((m.len(), m.modified()?), (new.len(), new.modified()?));
    Ok(())
}

#[test]
fn exact_stereo_reviews_match_independent_stock_decodes_at_24_60_120() -> Result<()> {
    let tools = MediaTools::discover()?;
    for fps in [24, 60, 120] {
        let d = tempfile::tempdir()?;
        let root = d.path().canonicalize()?;
        let original = make_original(&tools, &root, fps)?;
        let source_bytes = fs::read(&original)?;
        exact_video_clock(&tools, &original, fps, 4 * u64::from(fps), true)?;
        prove_source_pcm(&tools, &original)?;
        let t = timeline(&tools, &original, fps)?;
        let live = gain(&t, 0.58);
        let project = root.join("Existing unrelated live take.kadrs");
        live.save(&project)?;
        let saved = fs::read(&project)?;
        let store = BranchStore::for_project(&project)?;
        let parent = store.snapshot("Confirmed source parent", &t)?;
        let left = store.snapshot_child("Low A", &gain(&t, 0.25), parent.id)?;
        let right = store.snapshot_child("Full B", &t, parent.id)?;
        let silent = store.snapshot_child("Deliberately silent", &gain(&t, 0.0), parent.id)?;
        let before = read_store(&store)?;
        let a = root.join("Stock reference A.mp4");
        let b = root.join("Stock reference B.mp4");
        let before_export = root.join("Unchanged live before.mp4");
        render(&tools, &Timeline::load(&project)?, &before_export, |_| {})?;
        render(&tools, &store.load(left.id)?.1, &a, |_| {})?;
        render(&tools, &store.load(right.id)?.1, &b, |_| {})?;
        let picture_count = u64::from(fps) * 13 / 4;
        let f = u64::from(fps) / 4;
        assert_eq!(
            exact_video_clock(&tools, &a, fps, picture_count, false)?,
            exact_video_clock(&tools, &b, fps, picture_count, false)?,
            "a gain-only child changes no picture packet or timing"
        );
        physical_endpoints(
            &tools,
            &a,
            [0, picture_count - 1],
            [f, picture_count + f - 1],
        )?;
        let aa = stock_audio(&tools, &a)?;
        let bb = stock_audio(&tools, &b)?;
        assert_ne!(aa.aa, bb.aa, "two genuine differently encoded signals");
        let review =
            prepare_branch_audio(&tools, &store, left.id, right.id, f, picture_count, &LIVE)?;
        assert_eq!(review.revisions().map(|r| r.id), [left.id, right.id]);
        assert_eq!(
            review.revisions().map(|r| r.name.as_str()),
            ["Low A", "Full B"]
        );
        assert_eq!(
            (review.clock().fps(), review.clock().frames()),
            (fps, picture_count)
        );
        let r = review.range();
        assert_eq!((r.start_frame(), r.end_frame()), (f, picture_count));
        assert_eq!(
            (r.start_sample(), r.end_sample(), r.sample_count()),
            (12000, 156000, 144000)
        );
        assert_eq!((review.gain(Side::A), review.gain(Side::B)), (0.25, 1.0));
        assert_eq!(review.levels(Side::A).range, r);
        assert_eq!(review.levels(Side::B).range, r);
        compare_pcm(
            review.pcm(Side::A),
            &aa.pcm[12000..PROGRAM_PAIRS],
            review.levels(Side::A),
        )?;
        compare_pcm(
            review.pcm(Side::B),
            &bb.pcm[12000..PROGRAM_PAIRS],
            review.levels(Side::B),
        )?;
        assert_ne!(review.pcm(Side::A), review.pcm(Side::B));
        let lags_a = physical_marks(review.pcm(Side::A), 24000);
        let lags_b = physical_marks(review.pcm(Side::B), 24000);
        for (low, high) in review
            .levels(Side::A)
            .channels
            .into_iter()
            .zip(review.levels(Side::B).channels)
        {
            assert!(low.rms > 0.005 && (3.6..4.4).contains(&(high.rms / low.rms)));
        }
        review.revalidate_identity(&store)?;
        println!("BRANCH-AUDIO {fps}fps {picture_count}frames 144000pairs at [12000,156000) origin PCM mark lags {lags_a:?}/{lags_b:?}; low/high rms {:?}/{:?}; stock a={} b={}",
            review.levels(Side::A).channels.map(|c|c.rms),review.levels(Side::B).channels.map(|c|c.rms),sha256_hex(&fs::read(&a)?),sha256_hex(&fs::read(&b)?));
        if fps == 24 {
            // Exactly a quarter second, and order is caller intent. Zero
            // gain is a legitimate audible-vs-silent saved child, not no-track.
            let minimum =
                prepare_branch_audio(&tools, &store, silent.id, left.id, f, 2 * f, &LIVE)?;
            let s = root.join("Stock silence.mp4");
            render(&tools, &store.load(silent.id)?.1, &s, |_| {})?;
            let silent_ref = stock_audio(&tools, &s)?;
            assert_eq!(minimum.revisions().map(|r| r.id), [silent.id, left.id]);
            assert_eq!((minimum.gain(Side::A), minimum.gain(Side::B)), (0.0, 0.25));
            assert_eq!(minimum.range().sample_count(), 12000);
            compare_pcm(
                minimum.pcm(Side::A),
                &silent_ref.pcm[12000..24000],
                minimum.levels(Side::A),
            )?;
            compare_pcm(
                minimum.pcm(Side::B),
                &aa.pcm[12000..24000],
                minimum.levels(Side::B),
            )?;
            assert!(minimum.pcm(Side::A).iter().flatten().all(|v| *v == 0.0));
            assert!(minimum
                .pcm(Side::B)
                .iter()
                .flatten()
                .any(|v| v.abs() > 0.03));

            for (lo, hi) in [
                (f, 2 * f - 1),
                (f - 1, picture_count),
                (f, picture_count + 1),
                (f, f),
                (u64::MAX, u64::MAX),
            ] {
                assert!(
                    prepare_branch_audio(&tools, &store, left.id, right.id, lo, hi, &LIVE).is_err()
                );
            }
            assert!(prepare_branch_audio(
                &tools,
                &store,
                left.id,
                right.id,
                f,
                picture_count,
                &AtomicBool::new(true)
            )
            .is_err());
            assert_eq!(read_store(&store)?, before);
            // Only a test-owned, already rendered file is replaced. Bytes
            // and nanosecond mtime are unchanged; retained identities differ.
            let picked = store
                .directory()
                .join(format!("revision-{:04}.kbranch", right.id.get()));
            replace_same_bytes(&picked, &root.join("same bytes new branch inode"))?;
            assert_eq!(read_store(&store)?, before);
            assert!(review.revalidate_identity(&store).is_err());
            minimum.revalidate_identity(&store)?; // different selected right
            replace_same_bytes(&original, &root.join("same bytes new original inode"))?;
            assert!(minimum.revalidate_identity(&store).is_err());
            let held = root.join("Missing original held out.mov");
            fs::rename(&original, &held)?;
            assert!(prepare_branch_audio(
                &tools,
                &store,
                left.id,
                right.id,
                f,
                picture_count,
                &LIVE
            )
            .is_err());
            fs::rename(held, &original)?;
        }
        assert_eq!(read_store(&store)?, before);
        assert_eq!(fs::read(&project)?, saved);
        assert_eq!(fs::read(&original)?, source_bytes);
        let after_export = root.join("Unchanged live after.mp4");
        render(&tools, &Timeline::load(&project)?, &after_export, |_| {})?;
        assert_eq!(fs::read(after_export)?, fs::read(before_export)?);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Bad {
    Aac,
    TwoTracks,
    Nonsquare,
    Untagged,
    Vfr,
    WrongRate,
    Offset,
}

fn prove_bad(tools: &MediaTools, original: &Path, p: &Path, bad: Bad) -> Result<()> {
    let mut c = ffmpeg(tools);
    if matches!(bad, Bad::Offset) {
        c.arg("-i")
            .arg(original)
            .args(["-itsoffset", "0.125", "-i"])
            .arg(original)
            .args(["-map", "0:v:0", "-map", "1:a:0", "-t", "4"]);
    } else {
        c.arg("-i")
            .arg(original)
            .args(["-map", "0:v:0", "-map", "0:a:0"]);
    }
    if matches!(bad, Bad::TwoTracks) {
        c.args(["-map", "0:a:0"]);
    }
    if matches!(bad, Bad::Nonsquare | Bad::Untagged) {
        c.args([
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-bf",
            "0",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:120000",
            "-vf",
        ]);
        c.arg(match bad {
            Bad::Nonsquare=>"setsar=4/3",
            Bad::Untagged=>"setparams=range=limited:color_primaries=unknown:color_trc=unknown:colorspace=unknown",
            _=>unreachable!("only physical colour/aspect controls are re-encoded"),
        });
        if matches!(bad, Bad::Untagged) {
            c.args([
                "-color_primaries",
                "unknown",
                "-color_trc",
                "unknown",
                "-colorspace",
                "unknown",
            ]);
        }
    } else {
        c.args(["-c:v", "copy"]);
        if matches!(bad, Bad::Vfr) {
            // Shift one presentation timestamp, not the decode clock,
            // compressed pictures, declared average or true last duration.
            c.args(["-bsf:v", r"setts=pts=if(eq(N\,10)\,PTS+1000\,PTS)"]);
        }
    }
    match bad {
        Bad::Aac => {
            c.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        Bad::WrongRate => {
            c.args(["-c:a", "pcm_s16le", "-ar", "44100"]);
        }
        _ => {
            c.args(["-c:a", "copy"]);
        }
    }
    run(c
        .args([
            "-video_track_timescale",
            "120000",
            "-movflags",
            "+write_colr",
        ])
        .arg(p))?;
    let data=probe(tools,p,&[
        "-show_streams","-show_entries","stream=codec_type,codec_name,start_pts,duration_ts,time_base,sample_rate,sample_aspect_ratio,color_space,color_transfer,color_primaries,r_frame_rate,avg_frame_rate,nb_frames",
    ])?;
    let streams = data["streams"]
        .as_array()
        .context("negative source physical streams")?;
    let video = &streams[0];
    let audio = &streams[1];
    match bad {
        Bad::Aac => assert_eq!(audio["codec_name"], "aac"),
        Bad::TwoTracks => assert_eq!(
            streams
                .iter()
                .filter(|s| s["codec_type"] == "audio")
                .count(),
            2
        ),
        Bad::Nonsquare => assert_eq!(video["sample_aspect_ratio"], "4:3"),
        Bad::Untagged => {
            assert!(video["color_space"].is_null() || video["color_space"] == "unknown")
        }
        Bad::Vfr => {
            let frames = probe(
                tools,
                p,
                &[
                    "-select_streams",
                    "v:0",
                    "-show_frames",
                    "-show_packets",
                    "-show_entries",
                    "frame=pts,duration:packet=pts,dts,duration",
                ],
            )?;
            assert_eq!(video["time_base"], "1/120000");
            assert_eq!(video["r_frame_rate"], "24/1");
            assert_eq!(video["avg_frame_rate"], "24/1");
            assert_eq!(n(&video["start_pts"])?, 0);
            assert_eq!(n(&video["duration_ts"])?, 480000);
            assert_eq!(n(&video["nb_frames"])?, 96);
            let records = frames["packets_and_frames"]
                .as_array()
                .context("physical jitter report")?;
            for kind in ["frame", "packet"] {
                let mut pictures = records.iter().filter(|row| row["type"] == kind);
                for i in 0..96 {
                    let row = pictures.next().context("complete jitter control")?;
                    assert_eq!(n(&row["pts"])?, i * 5000 + if i == 10 { 1000 } else { 0 });
                    if i == 95 {
                        assert_eq!(n(&row["duration"])?, 5000);
                    }
                }
                assert!(pictures.next().is_none());
            }
        }
        Bad::WrongRate => assert_eq!(audio["sample_rate"], "44100"),
        Bad::Offset => assert!(
            n(&audio["start_pts"])? > 0,
            "genuine audio edit-list offset"
        ),
    }
    Ok(())
}

#[test]
fn unsupported_originals_shapes_ancestry_and_ranges_are_read_only_refusals() -> Result<()> {
    let tools = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let root = d.path().canonicalize()?;
    let original = make_original(&tools, &root, 24)?;
    let t = timeline(&tools, &original, 24)?;
    let project = root.join("Current unmodified.kadrs");
    t.save(&project)?;
    let bytes = fs::read(&project)?;
    let store = BranchStore::for_project(&project)?;
    let p = store.snapshot("Clean parent", &t)?;
    let good = store
        .snapshot_child("Permitted sibling", &gain(&t, 0.7), p.id)?
        .id;
    let unanchored = store.snapshot("No ancestry", &gain(&t, 0.6))?.id;
    let separate = child_pair(&store, &t, "Same picture in another parent")?;
    let same_gain = store
        .snapshot_child("Same gain duplicate", &gain(&t, 0.7), p.id)?
        .id;
    let mut altered = t.clone();
    altered.set_color_grade(
        altered.base.clips[0].id,
        ColorGrade {
            brightness: 0.1,
            ..Default::default()
        },
    )?;
    let wrong_shape = store
        .snapshot_child("Visit a Grade-only branch", &altered, p.id)?
        .id;
    let mut off_grid = t.clone();
    off_grid.trim_video(0, 251, 3501)?;
    let wrong_trim = child_pair(&store, &off_grid, "Off-grid originals")?;
    let mut wrong_canvas = t.clone();
    wrong_canvas.base.width = 162;
    let wrong_raster = child_pair(&store, &wrong_canvas, "Different project raster")?;
    let mut wrong_fps = t.clone();
    wrong_fps.base.fps = 60;
    let wrong_rate = child_pair(&store, &wrong_fps, "Different project clock")?;
    for (a, b) in [
        (good, good),
        (good, unanchored),
        (good, separate[0]),
        (good, same_gain),
        (good, wrong_shape),
        (wrong_trim[0], wrong_trim[1]),
        (wrong_raster[0], wrong_raster[1]),
        (wrong_rate[0], wrong_rate[1]),
    ] {
        assert!(prepare_branch_audio(&tools, &store, a, b, 6, 12, &LIVE).is_err());
    }
    for (label, bad) in [
        ("aac", Bad::Aac),
        ("second audio", Bad::TwoTracks),
        ("non-square", Bad::Nonsquare),
        ("unlabelled", Bad::Untagged),
        ("cfr-looking jitter", Bad::Vfr),
        ("44k1", Bad::WrongRate),
        ("audio starts late", Bad::Offset),
    ] {
        let path = root.join(format!("{label}.mov"));
        prove_bad(&tools, &original, &path, bad)?;
        let pair = child_pair(&store, &timeline(&tools, &path, 24)?, label)?;
        let before = read_store(&store)?;
        let media = fs::read(&path)?;
        assert!(
            prepare_branch_audio(&tools, &store, pair[0], pair[1], 6, 12, &LIVE).is_err(),
            "accepted real {label}"
        );
        assert_eq!(read_store(&store)?, before);
        assert_eq!(fs::read(&path)?, media);
        println!("BRANCH-AUDIO-DENIED {label}");
    }
    // A final symlink is not silently resolved to the same eligible bytes.
    let actual = root.join("Kept regular original.mov");
    fs::rename(&original, &actual)?;
    std::os::unix::fs::symlink(&actual, &original)?;
    let before = read_store(&store)?;
    assert!(prepare_branch_audio(&tools, &store, separate[0], separate[1], 6, 12, &LIVE).is_err());
    assert_eq!(read_store(&store)?, before);
    assert_eq!(fs::read(&project)?, bytes);
    Ok(())
}
