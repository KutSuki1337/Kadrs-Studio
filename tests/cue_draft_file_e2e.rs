//! Real-file library contract, not GUI automation: FFprobe independent
//! physical timestamps, a compatible same-size edited container, and actual
//! native composition before/after explicit draft file transactions.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose,
    cue_draft::{read_draft, stage_draft, DraftDocument, DraftRow, DraftSetup},
    cue_draft_source::verify_draft_source,
    killfeed_cue::Roi,
    killfeed_source::Stamp,
    media::{command, MediaTools},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
    sync::atomic::AtomicBool,
};
const STOP: AtomicBool = AtomicBool::new(false);
const TAG: &str = "KADRS V052 asset guard A";

fn checked(cmd: &mut Command) -> Result<Output> {
    let output = cmd.output().with_context(|| format!("{cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn make(t: &MediaTools, target: &Path, vfr: bool) -> Result<()> {
    let mut ff = command(t.ffmpeg());
    ff.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=480x270:rate=30:duration=1.6",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.19*sin(2*PI*437*t)|0.21*sin(2*PI*641*t):s=48000:d=1.6",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-vf",
    ])
    .arg(if vfr {
        "select='not(mod(n,2))+eq(mod(n,7),2)',setsar=1"
    } else {
        "setsar=1"
    });
    if vfr {
        ff.args(["-fps_mode", "vfr"]);
    }
    ff.args([
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-bf",
        "3",
        "-g",
        "40",
        "-threads",
        "1",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-video_track_timescale",
        "30000",
        "-metadata",
    ])
    .arg(format!("comment={TAG}"))
    .arg(target);
    checked(&mut ff)?;
    Ok(())
}

fn oracle(t: &MediaTools, source: &Path) -> Result<Vec<Stamp>> {
    let beside = t
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let bin = if beside.is_file() {
        beside.as_path()
    } else {
        Path::new("ffprobe")
    };
    let out = checked(
        command(bin)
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
            .arg(source),
    )?;
    let j: Value = serde_json::from_slice(&out.stdout)?;
    let (a, b) = j["streams"][0]["time_base"]
        .as_str()
        .context("missing stream clock")?
        .split_once('/')
        .context("non-rational clock")?;
    let (num, den) = (a.parse()?, b.parse()?);
    let fs = j["frames"].as_array().context("no decoded source frames")?;
    assert!(fs.iter().any(|f| f["pict_type"] == "B"));
    fs.iter()
        .enumerate()
        .map(|(i, f)| {
            Ok(Stamp {
                ordinal: i as u32,
                pts: f["pts"].as_i64().context("missing physical PTS")?,
                num,
                den,
            })
        })
        .collect()
}

fn run_witness(vfr: bool) -> Result<()> {
    let t = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let original = dir.path().join("Оригинальный кадр 52.mp4");
    make(&t, &original, vfr)?;
    let media = t.probe(&original)?;
    assert!(media.has_audio);
    let file_input = fs::read(&original)?;
    let native = oracle(&t, &original)?;
    assert!(native.len() >= 25);
    let unequal = native
        .windows(3)
        .any(|w| (w[1].pts - w[0].pts) != (w[2].pts - w[1].pts));
    assert_eq!(vfr, unequal);
    let mut timeline = Timeline::default();
    timeline.base.width = 480;
    timeline.base.height = 270;
    timeline.base.fps = 30;
    timeline.base.append(media.clone())?;
    let proj = dir.path().join("Сцена 52.kadrs");
    timeline.save(&proj)?;
    let project_bytes = fs::read(&proj)?;
    let before = dir.path().join("antes.mp4");
    compose::render(&t, &timeline, &before, |_| {})?;

    // Late positive example is outside the actual report range but must
    // still be proven against a real source stamp when explicitly reopening.
    let prefix = 22;
    let bound = verify_draft_source(&t, &media, None, prefix, &STOP)?;
    assert_eq!(bound.stamps, native[..prefix as usize]);
    assert_eq!(bound.seal.bytes, file_input.len() as u64);
    assert_eq!(bound.seal.sha256.len(), 64);
    let doc = DraftDocument {
        source: bound.seal.clone(),
        setup: DraftSetup {
            roi: Roi {
                x: 324,
                y: 20,
                width: 120,
                height: 36,
            },
            absent: native[2],
            present: native[21],
            begin: 4,
            end: 20,
        },
        examined: 20,
        uncertain: 2,
        rows: vec![
            DraftRow {
                stamp: native[8],
                label: "Метка №1".into(),
                score: Some(971),
            },
            DraftRow {
                stamp: native[12],
                label: "Исправлено вручную".into(),
                score: None,
            },
        ],
    };
    assert_eq!(doc.required_prefix()?, prefix);
    doc.validate_timeline(&bound.stamps)?;

    let destination = dir.path().join("Проверенный черновик.kevents");
    let staged = stage_draft(&destination, &doc)?;
    assert!(!destination.exists());
    staged.publish()?;
    let bytes = fs::read(&destination)?;
    assert!(bytes.len() < 128 * 1024);
    let str_json = String::from_utf8(bytes.clone())?;
    assert!(
        !str_json.contains("Оригинальный кадр")
            && !str_json.contains(".mp4")
            && !str_json.contains("Сцена 52")
    );
    assert_eq!(read_draft(&destination)?, doc);
    assert!(stage_draft(&destination, &doc)
        .and_then(|staged| staged.publish())
        .is_err());
    assert_eq!(fs::read(&destination)?, bytes);

    let staging_race = dir.path().join("Race.kevents");
    let staged = stage_draft(&staging_race, &doc)?;
    fs::write(&staging_race, b"must survive atomic noclobber")?;
    assert!(staged.publish().is_err());
    assert_eq!(fs::read(&staging_race)?, b"must survive atomic noclobber");
    let canceled_name = dir.path().join("Never published.kevents");
    drop(stage_draft(&canceled_name, &doc)?);
    assert!(!canceled_name.exists());

    let portable = dir.path().join("новая папка");
    fs::create_dir(&portable)?;
    let relocated = portable.join("relative-video.mp4");
    fs::copy(&original, &relocated)?;
    let rela = portable.join("Companion.kevents");
    fs::copy(&destination, &rela)?;
    let moved = t.probe(&relocated)?;
    let copied = read_draft(&rela)?;
    let exact = verify_draft_source(
        &t,
        &moved,
        Some(&copied.source),
        copied.required_prefix()?,
        &STOP,
    )?;
    exact.witness.revalidate(&moved)?;
    copied.validate_timeline(&exact.stamps)?;
    assert_eq!(doc, copied);

    let mut spoof = copied.clone();
    spoof.rows[0].stamp.pts += 1;
    assert!(spoof.validate_timeline(&exact.stamps).is_err());
    let mut duplicates = copied.clone();
    duplicates.rows[1].stamp = duplicates.rows[0].stamp;
    assert!(duplicates.validate().is_err());
    let mut obj: Value = serde_json::from_slice(&bytes)?;
    obj.as_object_mut()
        .context("unversioned top-level draft")?
        .insert(
            "unexpected_path".into(),
            Value::String("no embedded src".into()),
        );
    let contaminated = dir.path().join("Extra field.kevents");
    fs::write(&contaminated, serde_json::to_vec(&obj)?)?;
    assert!(read_draft(&contaminated).is_err());

    // Mutate only a harmless container comment. Same byte length, encoded
    // data, exact video PTS, and playable original audio; digest must differ.
    let mut changed = file_input.clone();
    let matches = changed
        .windows(TAG.len())
        .enumerate()
        .filter(|(_, b)| *b == TAG.as_bytes())
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    assert_eq!(matches.len(), 1);
    changed[matches[0] + TAG.len() - 1] = b'B';
    fs::write(&relocated, &changed)?;
    assert_eq!(changed.len(), file_input.len());
    assert_eq!(oracle(&t, &relocated)?, native);
    assert!(exact.witness.revalidate(&moved).is_err());
    assert!(verify_draft_source(&t, &moved, Some(&copied.source), prefix, &STOP).is_err());
    let stop = AtomicBool::new(true);
    assert!(verify_draft_source(&t, &media, Some(&copied.source), prefix, &stop).is_err());

    let after = dir.path().join("después.mp4");
    compose::render(&t, &Timeline::load(&proj)?, &after, |_| {})?;
    let prior = fs::read(before)?;
    assert!(!prior.is_empty());
    assert_eq!(prior, fs::read(after)?);
    assert_eq!(fs::read(&proj)?, project_bytes);
    assert_eq!(fs::read(&original)?, file_input);
    assert_eq!(fs::read(&destination)?, bytes);
    Ok(())
}

#[test]
fn explicit_draft_change_none_in_program_on_real_cfr_and_vfr() -> Result<()> {
    run_witness(false)?;
    run_witness(true)
}
