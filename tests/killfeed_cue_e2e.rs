//! Independent authored visual cue and native stream integers. FFprobe is
//! the clock oracle; project export and the detector's frame math aren't.
use anyhow::{ensure, Context, Result};
use kadrs::{
    killfeed_cue::{analyze_cue, CueConfig, Roi},
    killfeed_source::{inspect_frame, scan_frames, SourceWitness, Stamp, HEIGHT, WIDTH},
    media::{command, MediaTools},
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    process::{Command, Output},
    sync::atomic::AtomicBool,
};

const WIDTH_PX: usize = 480;
const HEIGHT_PX: usize = 270;
const RAW_COUNT: usize = 100;
const SIGNAL: Roi = Roi {
    x: 310,
    y: 30,
    width: 110,
    height: 48,
};
const STOP: AtomicBool = AtomicBool::new(false);

fn run(c: &mut Command) -> Result<Output> {
    let output = c.output().with_context(|| format!("{c:?}"))?;
    ensure!(
        output.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn authored(n: usize) -> bool {
    (20..40).contains(&n) || (62..84).contains(&n) || n == 52
}

fn raw(path: &Path) -> Result<()> {
    let mut dst = BufWriter::new(File::create(path)?);
    let mut y_plane = vec![48_u8; WIDTH_PX * HEIGHT_PX];
    let neutral = vec![128_u8; WIDTH_PX * HEIGHT_PX / 2];
    for n in 0..RAW_COUNT {
        for y in 0..HEIGHT_PX {
            for x in 0..WIDTH_PX {
                let mut v = (36 + (x / 8 + y / 12 + n / 3) % 40) as u8;
                if (310..420).contains(&x) && (30..78).contains(&y) {
                    let (u, w) = (x - 310, y - 30);
                    v = 41 + ((u + 2 * w + n) % 7) as u8;
                    if authored(n) {
                        let cross = ((16..21).contains(&u) && (9..37).contains(&w))
                            || ((7..30).contains(&u) && (19..25).contains(&w));
                        let bars = ((36..62).contains(&u) && matches!(w, 8..=12|19..=23|30..=35))
                            || ((71..102).contains(&u) && matches!(w, 9..=14|21..=25|32..=38));
                        let stamp = ((84..90).contains(&u) || (95..100).contains(&u))
                            && (12..37).contains(&w);
                        if cross || bars || stamp {
                            v = 224;
                        }
                    }
                }
                // Outside the HUD, carry physical frame identity across VFR.
                let bit_x = (10..74).contains(&x).then(|| (x - 10) / 8);
                if (226..247).contains(&y) {
                    if let Some(b) = bit_x {
                        v = if n & (1 << b) != 0 { 210 } else { 30 };
                    }
                }
                y_plane[y * WIDTH_PX + x] = v;
            }
        }
        dst.write_all(&y_plane)?;
        dst.write_all(&neutral)?;
    }
    dst.flush()?;
    Ok(())
}

fn make(t: &MediaTools, src: &Path, out: &Path, vfr: bool) -> Result<()> {
    let mut c = command(t.ffmpeg());
    c.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv420p",
        "-video_size",
        "480x270",
        "-framerate",
        "30",
        "-i",
    ])
    .arg(src);
    if vfr {
        c.args([
            "-vf",
            "select='not(mod(n,2))+eq(mod(n,7),2)',setsar=1",
            "-fps_mode",
            "vfr",
        ]);
    } else {
        c.args(["-vf", "setsar=1"]);
    }
    c.args([
        "-an",
        "-c:v",
        "libx264",
        "-threads",
        "1",
        "-crf",
        "15",
        "-bf",
        "3",
        "-g",
        "55",
        "-video_track_timescale",
        "30000",
    ])
    .arg(out);
    run(&mut c)?;
    Ok(())
}

fn metadata(t: &MediaTools, path: &Path) -> Result<(Vec<Stamp>, usize)> {
    let alongside = t
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let bin = if alongside.is_file() {
        alongside.as_path()
    } else {
        Path::new("ffprobe")
    };
    let out = run(command(bin)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "frame=pts,pict_type:stream=time_base",
            "-of",
            "json",
        ])
        .arg(path))?;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    let (a, b) = v["streams"][0]["time_base"]
        .as_str()
        .context("oracle clock")?
        .split_once('/')
        .context("rational oracle")?;
    let (num, den) = (a.parse()?, b.parse()?);
    let frames = v["frames"].as_array().context("no decoded oracle frames")?;
    let count_b = frames.iter().filter(|f| f["pict_type"] == "B").count();
    let stamps = frames
        .iter()
        .enumerate()
        .map(|(ordinal, f)| {
            Ok(Stamp {
                ordinal: ordinal as u32,
                pts: f["pts"].as_i64().context("physical PTS missing")?,
                num,
                den,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((stamps, count_b))
}

fn id(gray: &[u8]) -> usize {
    (0..8)
        .map(|i| usize::from(gray[236 * WIDTH_PX + 13 + 8 * i] > 128) << i)
        .sum()
}

fn run_witness(vfr: bool) -> Result<()> {
    assert_eq!((WIDTH, HEIGHT), (480, 270));
    let t = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let yuv = dir.path().join("original.yuv");
    let mp4 = dir.path().join("Сцена 51 - Cue source.mp4");
    raw(&yuv)?;
    make(&t, &yuv, &mp4, vfr)?;
    let files_before = fs::read(&mp4)?;
    let media = t.probe(&mp4)?;
    let (oracle, count_b) = metadata(&t, &mp4)?;
    assert!(count_b > 0);
    assert_eq!(oracle.first().context("empty asset")?.pts, 0);
    let gaps: std::collections::BTreeSet<_> =
        oracle.windows(2).map(|w| w[1].pts - w[0].pts).collect();
    if vfr {
        assert!(gaps.len() > 1);
    } else {
        assert_eq!(gaps.len(), 1);
    }
    let ids: Vec<_> = (0..RAW_COUNT)
        .filter(|n| !vfr || n % 2 == 0 || n % 7 == 2)
        .collect();
    assert_eq!(oracle.len(), ids.len());
    let mut seen = Vec::new();
    let count = scan_frames(&t, &media, oracle.len() as u32 + 3, &STOP, |stamp, gray| {
        assert_eq!(gray.len(), WIDTH_PX * HEIGHT_PX);
        assert_eq!(stamp, oracle[seen.len()]);
        assert_eq!(id(gray), ids[seen.len()]);
        seen.push(stamp);
        Ok(())
    })?;
    assert_eq!(count as usize, oracle.len());
    for x in [0, 5, 21, 52, oracle.len() - 1] {
        let f = inspect_frame(&t, &media, x as u32, &STOP)?;
        assert_eq!(f.stamp, oracle[x]);
        assert_eq!(id(&f.gray), ids[x]);
    }
    let ref_a = ids.iter().position(|&n| n == 0).unwrap();
    let ref_p = ids.iter().position(|&n| n == 24).unwrap();
    let config = CueConfig {
        roi: SIGNAL,
        absent: ref_a as u32,
        present: ref_p as u32,
        begin: 0,
        end: oracle.len() as u32,
    };
    let report = analyze_cue(&t, &media, config, &STOP)?;
    let expected: Vec<_> = [20, 62]
        .into_iter()
        .map(|n| oracle[ids.iter().position(|&x| x >= n).unwrap()])
        .collect();
    assert_eq!(
        report.events.iter().map(|d| d.onset).collect::<Vec<_>>(),
        expected
    );
    assert!(report.events.iter().all(|d| (1..=1000).contains(&d.score)));
    assert_eq!(report.stamps, oracle);
    // isolated one-frame fake signal within genuinely clean observations
    let no_begin = ids.iter().position(|&n| n >= 42).unwrap();
    let no_end = ids.iter().position(|&n| n >= 58).unwrap();
    assert!(analyze_cue(
        &t,
        &media,
        CueConfig {
            begin: no_begin as u32,
            end: no_end as u32,
            ..config
        },
        &STOP
    )?
    .events
    .is_empty());
    assert!(analyze_cue(
        &t,
        &media,
        CueConfig {
            present: config.absent,
            ..config
        },
        &STOP
    )
    .is_err());
    let canceled = AtomicBool::new(true);
    assert!(analyze_cue(&t, &media, config, &canceled).is_err());
    assert!(scan_frames(&t, &media, 2, &canceled, |_, _| panic!(
        "cancelled frame published"
    ))
    .is_err());
    assert_eq!(fs::read(&mp4)?, files_before);
    let witness = SourceWitness::capture(&media)?;
    let replaced = dir.path().join("replacement-copy.mp4");
    fs::write(&replaced, files_before)?;
    fs::remove_file(&mp4)?;
    fs::rename(replaced, mp4)?;
    assert!(witness.revalidate(&media).is_err());
    Ok(())
}

#[test]
fn h264_actual_positive_negative_and_false_transient_cfr_and_vfr() -> Result<()> {
    run_witness(false)?;
    run_witness(true)
}
