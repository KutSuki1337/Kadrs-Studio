//! Independent byte/raster/PCM and rational clock oracle for standalone cue
//! placement. The default tests synthesize their own files with real FFmpeg;
//! the optional private runner compares the exact shipped .52 binary/library
//! baseline with reproducibly identical CFR source bytes.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose,
    cue_draft::{read_draft, stage_draft, DraftDocument, DraftRow, DraftSetup, SourceSeal},
    cue_placement::PlacementPlan,
    event_markers::EventMarker,
    killfeed_cue::Roi,
    killfeed_source::Stamp,
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::NativeV1,
    recovery::RecoveryStore,
    retime::Retime,
    timeline::{Timeline, TransitionKind},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
};
use tempfile::{tempdir, TempDir};

static GO: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(true);
const W: usize = 192;
const H: usize = 108;
const PROGRAM_TIME_BASE: u32 = 120_000;
const SOURCE_IN: u64 = 250;
const SOURCE_OUT: u64 = 1500;
const START: u64 = 500;
const TARGET: u64 = 22;
const LEAD: u64 = 11;
const ROI: Roi = Roi {
    x: 325,
    y: 20,
    width: 120,
    height: 40,
};

fn checked(c: &mut Command) -> Result<Output> {
    let output = c.output().with_context(|| format!("{c:?}"))?;
    ensure!(
        output.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn ff(t: &MediaTools) -> Command {
    let mut c = command(t.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}

fn probe(t: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let next = t.ffmpeg().with_file_name("ffprobe");
    let bin = if next.is_file() {
        next.as_path()
    } else {
        Path::new("ffprobe")
    };
    let o = checked(
        command(bin)
            .args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(p),
    )?;
    Ok(serde_json::from_slice(&o.stdout)?)
}

fn sha(p: &Path) -> Result<String> {
    Ok(
        String::from_utf8(checked(Command::new("sha256sum").arg(p))?.stdout)?
            .split_whitespace()
            .next()
            .context("missing SHA-256")?
            .to_string(),
    )
}

fn seal(p: &Path) -> Result<SourceSeal> {
    Ok(SourceSeal {
        bytes: p.metadata()?.len(),
        sha256: sha(p)?,
    })
}

fn int(v: &Value) -> Result<i64> {
    if let Some(i) = v.as_i64() {
        Ok(i)
    } else {
        Ok(v.as_str()
            .context("missing presentation integer")?
            .parse()?)
    }
}

fn stamp_ledger(t: &MediaTools, p: &Path) -> Result<(Vec<Stamp>, usize)> {
    let r = probe(
        t,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base:frame=pts,best_effort_timestamp,pict_type",
        ],
    )?;
    let (a, b) = r["streams"][0]["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("missing real container video timebase")?;
    let (a, b) = (a.parse::<u32>()?, b.parse::<u32>()?);
    let r = r["frames"].as_array().context("missing physical frames")?;
    let b_frames = r.iter().filter(|v| v["pict_type"] == "B").count();
    let stamps = r
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let pts = int(&v["pts"])?;
            assert_eq!(pts, int(&v["best_effort_timestamp"])?);
            Ok(Stamp {
                ordinal: i.try_into()?,
                pts,
                num: a,
                den: b,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(stamps[0].pts, 0);
    assert!(stamps.windows(2).all(|a| a[0].pts < a[1].pts));
    Ok((stamps, b_frames))
}

fn rgb(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    Ok(checked(ff(t).args(["-threads", "1", "-i"]).arg(p).args([
        "-an",
        "-map",
        "0:v:0",
        "-vf",
        "format=rgb24",
        "-enc_time_base",
        "filter",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout)
}

fn pcm(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    Ok(checked(ff(t).args(["-threads", "1", "-i"]).arg(p).args([
        "-vn",
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?
    .stdout)
}

fn av_ledger(t: &MediaTools, p: &Path) -> Result<Value> {
    probe(
        t,
        p,
        &[
            "-show_streams", "-show_packets", "-show_entries",
            "stream=codec_name,codec_type,time_base,start_pts,duration_ts,sample_rate,channels:packet=stream_index,pts,dts,duration,size",
        ],
    )
}

fn rgb_ids(data: &[u8]) -> Vec<u16> {
    assert_eq!(data.len() % (W * H * 3), 0);
    data.chunks_exact(W * H * 3)
        .map(|p| {
            let bit = |b: usize| {
                let at = (90 * W + 12 + 12 * b + 4) * 3;
                let col = &p[at..at + 3];
                assert!(
                    col.iter().all(|v| *v > 175) || col.iter().all(|v| *v < 75),
                    "barcode not legible: {col:?}"
                );
                col[0] > 160
            };
            assert!(bit(0));
            assert!(!bit(10));
            (1..=9).map(|j| u16::from(bit(j)) << (j - 1)).sum::<u16>()
        })
        .collect()
}

fn rectangle(picture: &mut [u8], x: usize, y: usize, w: usize, h: usize, value: u8) {
    for row in y..y + h {
        picture[row * W + x..row * W + x + w].fill(value);
    }
}

fn authored_video(
    t: &MediaTools,
    dir: &Path,
    out: &Path,
    rate: u32,
    lead: bool,
    omitted: Option<u32>,
) -> Result<()> {
    let image = dir.join("private-raster.yuv");
    let audio = dir.join("private-audio.s16le");
    let mut f = BufWriter::new(File::create(&image)?);
    let blank = vec![128u8; W * H / 2];
    let count = if lead { rate / 2 } else { rate * 2 };
    for n in 0..count {
        let id = (if lead { 256 } else { 0 }) + n;
        let mut y = vec![57 + (n % 41) as u8; W * H];
        rectangle(&mut y, 23 + n as usize % 108, 38, 42, 30, 106);
        rectangle(&mut y, 130, 8, 48, 16, 36);
        if !lead && n >= rate / 4 && n < rate / 2 {
            rectangle(&mut y, 132, 9, 44, 14, 224);
            rectangle(&mut y, 135, 12, 8, 8, 42);
            rectangle(&mut y, 147, 11, 26, 3, 39);
            rectangle(&mut y, 147, 17, 19, 3, 49);
        }
        for j in 0..=10 {
            let bit = j == 0 || (j != 10 && id & (1 << (j - 1)) != 0);
            rectangle(&mut y, 12 + 12 * j, 84, 8, 12, if bit { 231 } else { 19 });
        }
        f.write_all(&y)?;
        f.write_all(&blank)?;
    }
    f.flush()?;
    drop(f);
    if !lead {
        let mut p = BufWriter::new(File::create(&audio)?);
        for s in 0..96_000u32 {
            let t = f64::from(s) / 48_000.;
            let burst = |from: f64, duration: f64, value: f64, gain: f64| {
                let elapsed = t - from;
                if elapsed >= 0. && elapsed < duration {
                    let ramp = (elapsed / 0.004).min((duration - elapsed) / 0.004).min(1.);
                    (gain * ramp * (std::f64::consts::TAU * value * elapsed).sin()).round() as i16
                } else {
                    0
                }
            };
            let l = burst(0.75, 0.11, 437., 13_000.) + burst(1.20, 0.12, 823., 9_000.);
            let r = burst(0.80, 0.12, 659., 10_500.) + burst(1.26, 0.13, 991., 8_000.);
            p.write_all(&l.to_le_bytes())?;
            p.write_all(&r.to_le_bytes())?;
        }
        p.flush()?;
    }
    let mut c = ff(t);
    c.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv420p",
        "-video_size",
        "192x108",
        "-framerate",
    ])
    .arg(rate.to_string())
    .arg("-i")
    .arg(&image);
    if !lead {
        c.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(audio);
    }
    let filt = omitted.map_or_else(
        || "setsar=1".to_string(),
        |d| format!(r"select=not(eq(n\,{d})),setsar=1"),
    );
    c.args(["-map", "0:v:0", "-vf"]).arg(filt).args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "9",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-bf",
        "2",
        "-video_track_timescale",
        "120000",
        "-movie_timescale",
        "48000",
        "-fps_mode",
        "passthrough",
        "-enc_time_base",
        "1:120000",
        "-movflags",
        "+faststart",
    ]);
    if !lead {
        c.args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "160k"]);
    }
    checked(c.arg(out))?;
    Ok(())
}

struct Inputs {
    dir: TempDir,
    released: Option<PathBuf>,
}
impl Inputs {
    fn new() -> Result<Self> {
        let released = std::env::var_os("KADRS53_QA_ROOT").map(PathBuf::from);
        if let Some(p) = &released {
            assert_eq!(
                p,
                &std::env::current_dir()?.join("kadrs-v53-release/independent"),
                "private exact path"
            );
        }
        Ok(Self {
            dir: tempdir()?,
            released,
        })
    }
    fn media(
        &self,
        t: &MediaTools,
        stem: &str,
        rate: u32,
        lead: bool,
        omitted: Option<u32>,
    ) -> Result<PathBuf> {
        if let Some(p) = &self.released {
            return Ok(p.join("media").join(format!("{stem}.mp4")).canonicalize()?);
        }
        let p = self.dir.path().join(format!("{stem}.mp4"));
        if !p.exists() {
            authored_video(t, self.dir.path(), &p, rate, lead, omitted)?;
        }
        Ok(p)
    }
}

fn cut(t: &MediaTools, lead: &Path, source: &Path, fps: u32) -> Result<Timeline> {
    let lead = t.probe(lead)?;
    let source = t.probe(source)?;
    assert!(!lead.has_audio && source.has_audio);
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = fps;
    cut.base.clips.extend([
        Clip {
            id: LEAD,
            media: lead,
            in_ms: 0,
            out_ms: START,
            blur_frames: 0,
            volume: 1.0,
        },
        Clip {
            id: TARGET,
            media: source,
            in_ms: SOURCE_IN,
            out_ms: SOURCE_OUT,
            blur_frames: 0,
            volume: 1.0,
        },
    ]);
    cut.validate()?;
    Ok(cut)
}

fn picks(rate: u32) -> [u32; 4] {
    [rate / 4, 3 * rate / 4 + 1, 3 * rate / 2 - 1, 3 * rate / 2]
}

fn doc(p: &Path, stamps: &[Stamp], rate: u32, ords: &[u32]) -> Result<DraftDocument> {
    Ok(DraftDocument {
        source: seal(p)?,
        setup: DraftSetup {
            roi: ROI,
            absent: stamps[1],
            present: stamps[(rate / 4 + 2) as usize],
            begin: 0,
            end: stamps.len().try_into()?,
        },
        examined: stamps.len().try_into()?,
        uncertain: 0,
        rows: ords
            .iter()
            .enumerate()
            .map(|(i, &n)| DraftRow {
                stamp: stamps[n as usize],
                label: format!("Ручная исходная отметка {}", i + 1),
                score: None,
            })
            .collect(),
    })
}

fn legacy_schema(p: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}

fn check_clip_barcode_and_clock(
    t: &MediaTools,
    out: &Path,
    fps: u32,
    output: &[u16],
) -> Result<Vec<Stamp>> {
    let output_rasters = rgb(t, out)?;
    assert_eq!(rgb_ids(&output_rasters), output);
    let (stamps, _) = stamp_ledger(t, out)?;
    assert_eq!(stamps.len(), output.len());
    assert!(stamps
        .iter()
        .all(|s| s.pts as u128 * u128::from(s.num) * u128::from(fps)
            == u128::from(s.ordinal) * u128::from(s.den)));
    Ok(stamps)
}

fn tone(p: &[u8], seconds: [f64; 2], channel: usize, frequency: f64) -> f64 {
    let [a, b] = seconds.map(|t| (t * 48_000.).round() as usize);
    let data = &p[a * 4..b * 4];
    let (x, y) = data
        .chunks_exact(4)
        .enumerate()
        .fold((0., 0.), |(x, y), (i, row)| {
            let s = i16::from_le_bytes([row[channel * 2], row[channel * 2 + 1]]) as f64;
            let angle = std::f64::consts::TAU * frequency * i as f64 / 48_000.;
            (x + s * angle.cos(), y + s * angle.sin())
        });
    2. * x.hypot(y) / (b - a) as f64
}

#[test]
fn actual_24_60_120_physically_exact_marker_coordinates_and_export_parity() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    for rate in [24, 60, 120] {
        let original = i.media(&t, &format!("picture-id-{rate}"), rate, false, None)?;
        let first = i.media(&t, &format!("preceding-id-{rate}"), rate, true, None)?;
        let (src, reordered) = stamp_ledger(&t, &original)?;
        assert!(reordered > 0, "test requires native B-frame reorder");
        assert_eq!(src.len(), rate as usize * 2);
        assert!(src.iter().all(|s| s.pts * i64::from(rate)
            == i64::from(s.ordinal) * i64::from(PROGRAM_TIME_BASE)
            && (s.num, s.den) == (1, PROGRAM_TIME_BASE)));
        let true_ids = rgb_ids(&rgb(&t, &original)?);
        assert_eq!(true_ids, (0..(2 * rate) as u16).collect::<Vec<_>>());

        let picked = picks(rate);
        let document = doc(&original, &src, rate, &picked)?;
        document.validate_timeline(&src)?;
        let companion = i.dir.path().join(format!("case-{rate}.kevents"));
        if let Some(p) = &i.released {
            let existing = p.join("media").join(format!("picture-id-{rate}.kevents"));
            fs::copy(existing, &companion)?;
        } else {
            stage_draft(&companion, &document)?.publish()?;
        }
        let companion_bytes = fs::read(&companion)?;
        let d = read_draft(&companion)?;
        assert_eq!(d, document);
        let mut timeline = cut(&t, &first, &original, rate)?;
        let before = timeline.clone();
        let m = timeline.base.clips[1].media.clone();
        let whole: Vec<_> = d.rows.iter().map(|r| r.stamp).collect();
        let inputs = &whole[..3];
        let before_project = i.dir.path().join(format!("before-{rate}.kadrs"));
        let after_project = i.dir.path().join(format!("after-{rate}.kadrs"));
        let before_mp4 = i.dir.path().join(format!("before-{rate}.mp4"));
        let after_mp4 = i.dir.path().join(format!("after-{rate}.mp4"));
        timeline.save(&before_project)?;
        let original_project = fs::read(&before_project)?;
        assert!(legacy_schema(&before_project)?["version"].as_u64().unwrap() < 34);
        assert!(legacy_schema(&before_project)?["timeline"]
            .get("event_markers")
            .is_none());
        compose::render(&t, &timeline, &before_mp4, |_| {})?;

        assert!(
            PlacementPlan::new(&timeline, TARGET, &m, &d.source, &whole)
                .and_then(|p| p.verify(&t, &GO))
                .is_err(),
            "source out is not included"
        );
        assert_eq!(timeline, before);
        let plan = PlacementPlan::new(&timeline, TARGET, &m, &d.source, inputs)?;
        assert_eq!(
            plan,
            PlacementPlan::new(&timeline, TARGET, &m, &d.source, inputs)?
        );
        assert!(plan.verify(&t, &STOP).is_err());
        let v = plan.verify(&t, &GO)?;
        v.witness.revalidate(&m)?;
        let predicted: Vec<_> = picked[..3]
            .iter()
            .map(|n| u64::from(*n + rate / 4))
            .collect();
        assert_eq!(v.markers.len(), 3);
        for ((marker, stamp), &answer) in v.markers.iter().zip(inputs).zip(&predicted) {
            assert_eq!(
                (marker.frame, marker.fps, marker.stamp),
                (answer, rate, *stamp)
            );
            assert_eq!(marker.source, d.source);
        }
        assert_eq!(timeline, before);
        timeline.insert_event_markers(&v.markers)?;
        assert_eq!(timeline.event_markers(), v.markers);
        let frozen = timeline.clone();
        assert!(timeline.insert_event_markers(&v.markers).is_err());
        assert_eq!(timeline, frozen);
        timeline.save(&after_project)?;
        let saved = legacy_schema(&after_project)?;
        assert_eq!(saved["version"], 34);
        assert_eq!(
            saved["timeline"]["event_markers"].as_array().unwrap().len(),
            3
        );
        let mut erase = saved.clone();
        erase["version"] = legacy_schema(&before_project)?["version"].clone();
        erase["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("event_markers");
        assert_eq!(erase, legacy_schema(&before_project)?);
        let reopened = Timeline::load(&after_project)?;
        assert_eq!(reopened, timeline);
        compose::render(&t, &reopened, &after_mp4, |_| {})?;

        let before_bytes = fs::read(&before_mp4)?;
        assert_eq!(before_bytes, fs::read(&after_mp4)?);
        assert_eq!(av_ledger(&t, &before_mp4)?, av_ledger(&t, &after_mp4)?);
        let pixels = rgb(&t, &after_mp4)?;
        assert_eq!(pixels, rgb(&t, &before_mp4)?);
        let expected = (256..(256 + rate / 2) as u16)
            .chain((rate / 4) as u16..(3 * rate / 2) as u16)
            .collect::<Vec<_>>();
        let output_stamps = check_clip_barcode_and_clock(&t, &after_mp4, rate, &expected)?;
        for (marker, source) in v.markers.iter().zip(inputs) {
            let find = output_stamps[marker.frame as usize];
            assert_eq!(
                u128::try_from(find.pts)? * u128::from(find.num) * u128::from(rate),
                u128::from(marker.frame) * u128::from(find.den)
            );
            assert_eq!(expected[marker.frame as usize], source.ordinal as u16);
        }

        let sound = pcm(&t, &after_mp4)?;
        assert_eq!(sound, pcm(&t, &before_mp4)?);
        let a_l = tone(&sound, [1.02, 1.08], 0, 437.);
        let a_r = tone(&sound, [1.07, 1.14], 1, 659.);
        let b_l = tone(&sound, [1.48, 1.53], 0, 823.);
        let b_r = tone(&sound, [1.53, 1.57], 1, 991.);
        let quiet = tone(&sound, [0.65, 0.80], 0, 437.);
        assert!(
            quiet < 25. && (a_l > 8000. && a_r > 6000. && b_l > 6000. && b_r > 5000.),
            "physical stereo event missing: {a_l}/{a_r}/{b_l}/{b_r}/{quiet}"
        );
        if let Some(p) = &i.released {
            let base = p.join("baseline-0.52").join(format!("legacy-{rate}"));
            assert_eq!(fs::read(base.with_extension("kadrs"))?, original_project);
            let old = base.with_extension("mp4");
            assert_eq!(fs::read(&old)?, before_bytes);
            assert_eq!(rgb(&t, &old)?, pixels);
            assert_eq!(pcm(&t, &old)?, sound);
            assert_eq!(av_ledger(&t, &old)?, av_ledger(&t, &after_mp4)?);
        }
        assert_eq!(fs::read(before_project)?, original_project);
        assert_eq!(fs::read(companion)?, companion_bytes);
        assert_eq!(seal(&original)?, d.source);
        eprintln!("clock {rate}: source {} B frames/{} physical RGB ids → Program {} exact RGB/PTS ids; cues {picked:?}->{predicted:?} (out excluded), {} full MP4 bytes / {} decoded stereo frames byte-identical, tones L437/R659/L823/R991={a_l:.1}/{a_r:.1}/{b_l:.1}/{b_r:.1}, no unrelated edit, SHA {}",
             reordered,src.len(),output_stamps.len(),before_bytes.len(),sound.len()/4,sha(&after_mp4)?);

        if rate == 24 {
            let active = i.dir.path().join("active-snapshot.kadrs");
            let anchor = before
                .save_with_recovery_anchor(&active)?
                .context("missing base recovery anchor")?;
            let active_bytes = fs::read(&active)?;
            let side = RecoveryStore::for_project(&active)?;
            side.snapshot_anchored(&anchor, &timeline)?;
            assert_eq!(
                side.review(false)?.context("missing journal")?.timeline,
                timeline
            );
            assert_eq!(fs::read(&active)?, active_bytes);
            let branch = BranchStore::for_project(&active)?;
            let saved = branch.snapshot("Observations", &timeline)?;
            assert_eq!(branch.load(saved.id)?.1, timeline);
            let row_plan = MergePlan::compare(Some(&before), &before, &timeline)?;
            assert!(row_plan
                .rows()
                .iter()
                .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
            assert!(row_plan.apply(&before, &[MergeKey::Other]).is_err());

            let dest = i.dir.path().join("ordinary-portable");
            let receipt = write_portable_copy(&timeline, &dest, &GO)?;
            assert_eq!(receipt.assets, 2);
            assert_eq!(verify_portable_copy(&dest, &GO)?, receipt);
            let loaded = Timeline::load(&receipt.project_file)?;
            assert_eq!(loaded.event_markers(), timeline.event_markers());
            let json = fs::read_to_string(&receipt.manifest_file)?;
            assert!(!json.contains(".kevents"));
            let marker = &v.markers[0];
            let mut unrelated = timeline.clone();
            unrelated.remove_event_marker(marker.frame, marker.fps)?;
            assert_eq!(unrelated.event_markers(), &timeline.event_markers()[1..]);
            assert_eq!(timeline, frozen);
        }
    }
    Ok(())
}

fn clean_and_changed(t: &MediaTools, i: &Inputs, original: &Path) -> Result<(PathBuf, PathBuf)> {
    if i.released.is_some() {
        return Ok((
            i.media(t, "same-clock-original", 60, false, None)?,
            i.media(t, "same-clock-different-bytes", 60, false, None)?,
        ));
    }
    let mut bytes = fs::read(original)?;
    let start = bytes.len();
    let extra = 4 * 1024 * 1024usize;
    bytes.extend_from_slice(&(extra as u32).to_be_bytes());
    bytes.extend_from_slice(b"free");
    bytes.resize(start + extra, 0);
    let clean = i.dir.path().join("padded-good.mp4");
    fs::write(&clean, &bytes)?;
    bytes[start + extra / 2] = 0x57;
    let dirty = i.dir.path().join("padded-dirty.mp4");
    fs::write(&dirty, &bytes)?;
    Ok((clean, dirty))
}

fn checked_target<'a>(cut: &'a Timeline) -> &'a Media {
    let v = &cut.base.clips[1];
    assert_eq!(v.id, TARGET);
    &v.media
}

#[test]
fn rejects_stale_identity_altered_interior_bytes_and_vfr_even_at_first_after_out() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let lead = i.media(&t, "preceding-id-60", 60, true, None)?;
    let main = i.media(&t, "picture-id-60", 60, false, None)?;
    let (a, b) = clean_and_changed(&t, &i, &main)?;
    let (marks, _) = stamp_ledger(&t, &a)?;
    let original = seal(&a)?;
    let changed = seal(&b)?;
    let good = fs::read(&a)?;
    let (bad, left) = (fs::read(&b)?, 1_048_576);
    assert_eq!(original.bytes, changed.bytes);
    assert_ne!(original.sha256, changed.sha256);
    assert_eq!(&good[..left], &bad[..left]);
    assert_eq!(&good[good.len() - left..], &bad[bad.len() - left..]);
    assert_eq!(good.iter().zip(&bad).filter(|(l, r)| l != r).count(), 1);
    assert_eq!(marks, stamp_ledger(&t, &b)?.0);
    assert_eq!(rgb(&t, &a)?, rgb(&t, &b)?);
    assert_eq!(pcm(&t, &a)?, pcm(&t, &b)?);

    let selected = [marks[15], marks[46], marks[89]];
    let good_cut = cut(&t, &lead, &a, 60)?;
    let dirty_cut = cut(&t, &lead, &b, 60)?;
    let p = PlacementPlan::new(
        &good_cut,
        TARGET,
        checked_target(&good_cut),
        &original,
        &selected,
    )?;
    assert_eq!(p.verify(&t, &GO)?.markers.len(), 3);
    assert!(PlacementPlan::new(
        &good_cut,
        TARGET,
        checked_target(&dirty_cut),
        &original,
        &selected
    )
    .is_err());
    let dirty_plan = PlacementPlan::new(
        &dirty_cut,
        TARGET,
        checked_target(&dirty_cut),
        &original,
        &selected,
    )?;
    let reason = format!("{:#}", dirty_plan.verify(&t, &GO).unwrap_err());
    assert!(reason.contains("SHA-256"), "wrong-content reason: {reason}");
    assert_eq!(
        PlacementPlan::new(
            &dirty_cut,
            TARGET,
            checked_target(&dirty_cut),
            &changed,
            &selected
        )?
        .verify(&t, &GO)?
        .markers
        .len(),
        3,
        "clock itself remains eligible under its actual seal"
    );

    let switch = i.dir.path().join("path-observed.mp4");
    let replacement = i.dir.path().join("replacement-same-bytes.mp4");
    fs::copy(&a, &switch)?;
    let live = cut(&t, &lead, &switch, 60)?;
    let job = PlacementPlan::new(&live, TARGET, checked_target(&live), &original, &selected)?;
    let verified = job.verify(&t, &GO)?;
    fs::copy(&switch, &replacement)?;
    fs::rename(&replacement, &switch)?;
    assert_eq!(seal(&switch)?, original);
    assert!(verified.witness.revalidate(checked_target(&live)).is_err());
    assert!(
        live.event_markers().is_empty(),
        "stale application never commits"
    );
    assert_eq!(job.verify(&t, &GO)?.markers, verified.markers);
    let new_path = i.dir.path().join("bytes-match-but-not-selected.mp4");
    fs::copy(&a, &new_path)?;
    let moved = t.probe(&new_path)?;
    assert_eq!(moved.duration_ms, checked_target(&live).duration_ms);
    assert_eq!(seal(&new_path)?, original);
    assert!(PlacementPlan::new(&live, TARGET, &moved, &original, &selected).is_err());

    for (name, index) in [("interior", 20usize), ("first-after-out", 90usize)] {
        let vfr = i.media(&t, &format!("vfr-{name}"), 60, false, Some(index as u32))?;
        let (seen, _) = stamp_ledger(&t, &vfr)?;
        let ids = rgb_ids(&rgb(&t, &vfr)?);
        assert!(seen[..index]
            .iter()
            .all(|s| s.pts == i64::from(s.ordinal) * 2000));
        assert_eq!(seen[index].pts, ((index + 1) * 2000) as i64);
        assert_eq!(ids[index], (index + 1) as u16);
        let source = cut(&t, &lead, &vfr, 60)?;
        // IN is unchanged and individually valid. Only inspecting the chosen
        // row would accept it; the whole supported prefix must be proved.
        let draft = doc(&vfr, &seen, 60, &[15])?;
        let job = PlacementPlan::new(
            &source,
            TARGET,
            checked_target(&source),
            &draft.source,
            &[seen[15]],
        )?;
        let why = format!("{:#}", job.verify(&t, &GO).unwrap_err());
        assert!(
            why.contains("не доказана постоянная частота")
                || why.contains("Не доказана постоянная частота"),
            "{why}"
        );
        assert!(why.contains(&format!("кадре {index}")), "{why}");
        assert!(source.event_markers().is_empty());
        eprintln!(
            "true VFR {name}: physical ordinal {index} has barcode {}, raw pts {} instead of {}",
            ids[index],
            seen[index].pts,
            index * 2000
        );
    }
    assert_eq!(seal(&a)?, original);
    assert_eq!(seal(&b)?, changed);
    eprintln!("full SHA alternate same byte count + all native PTS/RGB/PCM refused, stale byte-identical replaced inode refused on prior witness; renamed path cannot satisfy preselected V1");
    Ok(())
}

#[test]
fn atomic_range_duplicate_rational_time_and_unsupported_geometry() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let main = i.media(&t, "picture-id-60", 60, false, None)?;
    let lead = i.media(&t, "preceding-id-60", 60, true, None)?;
    let base = cut(&t, &lead, &main, 60)?;
    let (s, _) = stamp_ledger(&t, &main)?;
    let sealed = seal(&main)?;
    let one = s[15];
    let row = [one];
    let check = |cut: &Timeline, stamps: &[Stamp]| {
        PlacementPlan::new(cut, TARGET, checked_target(cut), &sealed, stamps)
    };
    let snapshot = base.clone();
    for invalid in [vec![], vec![s[14], one], vec![one, s[90]], vec![one, one]] {
        assert!(
            check(&base, &invalid).is_err(),
            "unexpected selection admissible: {invalid:?}"
        );
    }
    let mut one_tick = one;
    one_tick.pts += 1;
    assert!(check(&base, &[one_tick]).is_err());
    let mut different_base = one;
    different_base.pts /= 2;
    different_base.den /= 2;
    assert_eq!(
        different_base.pts * i64::from(one.den),
        one.pts * i64::from(different_base.den)
    );
    assert_ne!(different_base, one);
    let alternate = check(&base, &[different_base])?;
    assert!(alternate.verify(&t, &GO).is_err());
    let mut bad_fps = base.clone();
    bad_fps.base.fps = 25;
    assert!(check(&bad_fps, &row).is_err());

    let mut prior = base.clone();
    prior.base.clips[0].out_ms = 499;
    assert!(
        check(&prior, &row).is_err(),
        "non-common Program start admitted"
    );
    let mut input = base.clone();
    input.base.clips[1].in_ms = 251;
    assert!(
        check(&input, &row).is_err(),
        "non-common source IN admitted"
    );
    let mut output = base.clone();
    output.base.clips[1].out_ms = 1501;
    assert!(
        check(&output, &row).is_err(),
        "non-common source OUT admitted"
    );

    let mut shifted = base.clone();
    shifted.set_gap_before(TARGET, 250)?;
    let later = check(&shifted, &row)?;
    assert_ne!(later, check(&base, &row)?);
    assert_eq!(later.verify(&t, &GO)?.markers[0].frame, 45);
    let mut locked = base.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    assert!(check(&locked, &row).is_err());
    let mut reversed = base.clone();
    reversed.set_primary_retime(TARGET, Retime::Reverse { speed: 1.0 })?;
    assert!(check(&reversed, &row).is_err());
    let mut retimed = base.clone();
    retimed.set_primary_retime(TARGET, Retime::Forward { speed: 0.75 })?;
    assert!(check(&retimed, &row).is_err());
    let mut seam = base.clone();
    seam.set_transition(LEAD, Some((TransitionKind::Dissolve, 250)))?;
    assert!(check(&seam, &row).is_err());
    let mut trail = base.clone();
    trail.base.clips[1].blur_frames = 3;
    trail.validate()?;
    assert!(check(&trail, &row).is_err());
    let mut native = base.clone();
    let clock = NativeV1::from_legacy(&native)?;
    clock.apply_projection(&mut native)?;
    native.native_v1 = Some(clock);
    native.validate()?;
    assert!(check(&native, &row).is_err());

    let mut existing = base.clone();
    existing.insert_event_markers(&[EventMarker {
        frame: 12,
        fps: 24,
        source: sealed.clone(),
        stamp: Stamp {
            ordinal: 6,
            pts: 30_000,
            num: 1,
            den: 120_000,
        },
    }])?;
    assert_eq!(existing.event_markers().len(), 1);
    let prev = existing.clone();
    assert!(
        check(&existing, &[s[15], s[46]]).is_err(),
        "duplicate rational time at different fps"
    );
    let v = check(&base, &[s[15], s[46]])?.verify(&t, &GO)?;
    assert!(existing.insert_event_markers(&v.markers).is_err());
    assert_eq!(existing, prev);
    assert_eq!(base, snapshot);
    eprintln!("exact rational conflict 12/24 = 30/60, all rejected atomically; unsupported fps/common boundaries/transition/native/reverse/retime/trail/locked and visible range guard exercised");
    Ok(())
}
