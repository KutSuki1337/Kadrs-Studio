use anyhow::{ensure, Result};
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    impact::ImpactPulse,
    impact_v2::{ImpactChroma, ImpactChromaDirection},
    media::{command, MediaTools},
    model::Media,
    motion_dna::{
        self, MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        SimilaritySample, MAX_LOG2_ZOOM, MAX_MOTION_SAMPLES, MAX_ROLL_DEG,
    },
    motion_dna_decode::{decode_motion, decode_motion_similarity},
    recovery::RecoveryStore,
    timeline::{Overlay, Timeline},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path, sync::atomic::AtomicBool};

fn profile(v2: bool) -> MotionProfile {
    MotionProfile {
        samples: vec![
            MotionSample {
                at_ms: 0,
                x: 0.0,
                y: 0.0,
                confidence: 1.0,
                quality: MotionQuality::Anchor,
            },
            MotionSample {
                at_ms: 417,
                x: 0.27,
                y: -0.19,
                confidence: 0.82,
                quality: MotionQuality::Measured,
            },
            MotionSample {
                at_ms: 1000,
                x: 0.27,
                y: -0.19,
                confidence: 0.0,
                quality: MotionQuality::Cut,
            },
        ],
        similarity: v2.then(|| MotionSimilarity {
            source_clock: None,
            samples: vec![
                SimilaritySample {
                    log2_zoom: 0.0,
                    roll_deg: 0.0,
                },
                SimilaritySample {
                    log2_zoom: 0.43,
                    roll_deg: -28.0,
                },
                SimilaritySample {
                    log2_zoom: 0.43,
                    roll_deg: -28.0,
                },
            ],
            translation_enabled: false,
            zoom_enabled: false,
            roll_enabled: false,
        }),
    }
}

fn binding(v2: bool) -> MotionBinding {
    MotionBinding {
        profile: profile(v2),
        strength: 1.25,
    }
}

fn timeline(path: &Path) -> Result<Timeline> {
    let mut t = Timeline::default();
    let media = Media {
        path: path.to_owned(),
        duration_ms: 2_000,
        has_audio: false,
    };
    t.append_video(media.clone())?;
    t.overlays.push(Overlay {
        id: 2,
        media,
        in_ms: 200,
        out_ms: 1750,
        start_ms: 250,
        x: 0.4,
        y: 0.32,
        width: 0.5,
        opacity: 0.7,
    });
    Ok(t)
}

fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[test]
fn frozen_v1_kmotion_bytes_and_exact_v2_payload_switch() -> Result<()> {
    #[derive(Serialize)]
    struct V1Profile<'a> {
        samples: &'a [MotionSample],
    }
    #[derive(Serialize)]
    struct V1Preset<'a> {
        format: &'a str,
        version: u32,
        profile: V1Profile<'a>,
    }

    let dir = tempfile::tempdir()?;
    let v1 = dir.path().join("Прежние.KMOTION");
    let v2 = dir.path().join("Подобие.kmotion");
    let old = profile(false);
    let mut old_bytes = serde_json::to_vec_pretty(&V1Preset {
        format: "kadrs.motion-dna",
        version: 1,
        profile: V1Profile {
            samples: &old.samples,
        },
    })?;
    old_bytes.push(b'\n');
    motion_dna::write_new(&v1, &old)?;
    assert_eq!(fs::read(&v1)?, old_bytes);
    assert_eq!(motion_dna::read(&v1)?, old);

    let new = profile(true);
    motion_dna::write_new(&v2, &new)?;
    let new_bytes = fs::read(&v2)?;
    let parsed = read_json(&v2)?;
    assert_eq!(parsed["version"], 2);
    let prior_wire: Value = serde_json::from_slice(&old_bytes)?;
    assert_eq!(
        parsed["profile"]["samples"],
        prior_wire["profile"]["samples"]
    );
    assert_eq!(motion_dna::read(&v2)?, new);
    assert!(motion_dna::write_new(&v2, &new).is_err());
    assert_eq!(fs::read(&v2)?, new_bytes);

    let invalid = dir.path().join("Неверная версия.kmotion");
    for version in [1, u32::MAX] {
        let mut forged = parsed.clone();
        forged["version"] = json!(version);
        fs::write(&invalid, serde_json::to_vec(&forged)?)?;
        assert!(format!("{:#}", motion_dna::read(&invalid).unwrap_err())
            .contains("Unsupported .kmotion version"));
    }
    for null in [false, true] {
        let mut forged = parsed.clone();
        if null {
            forged["profile"]["similarity"] = Value::Null;
        } else {
            forged["profile"]
                .as_object_mut()
                .unwrap()
                .remove("similarity");
        }
        fs::write(&invalid, serde_json::to_vec(&forged)?)?;
        assert!(motion_dna::read(&invalid).is_err());
    }
    Ok(())
}

#[test]
fn typed_bounds_evidence_and_switches_hold_the_authored_profile() -> Result<()> {
    let mut t = binding(true);
    t.validate()?;
    assert!(!t.is_active());
    let coefficients = t.profile.similarity.as_ref().unwrap().samples.clone();
    for axis in 0..3 {
        let settings = t.profile.similarity.as_mut().unwrap();
        settings.translation_enabled = axis == 0;
        settings.zoom_enabled = axis == 1;
        settings.roll_enabled = axis == 2;
        assert!(t.is_active());
        assert_eq!(t.profile.similarity.as_ref().unwrap().samples, coefficients);
    }
    t.strength = 0.0;
    assert!(!t.is_active());
    assert_eq!(t.profile.similarity.as_ref().unwrap().samples, coefficients);
    let mut edited = profile(true);
    edited.similarity.as_mut().unwrap().samples[2].roll_deg = 11.0;
    edited.validate()?; // Authors can edit a Cut/Unreliable point without relabeling it.
    assert_eq!(edited.samples[2].quality, MotionQuality::Cut);

    let mut bad = profile(true);
    bad.samples[1].confidence = 0.0;
    assert!(!bad.has_measurement());
    assert!(MotionBinding {
        profile: bad,
        strength: 1.0
    }
    .validate()
    .is_err());
    let mut bad = profile(true);
    bad.similarity.as_mut().unwrap().samples.pop();
    assert!(bad.validate().is_err());
    let mut bad = profile(true);
    bad.similarity.as_mut().unwrap().samples[0].log2_zoom = 0.1;
    assert!(bad.validate().is_err());
    for (log2_zoom, roll_deg) in [
        (MAX_LOG2_ZOOM + 0.001, 0.0),
        (0.0, -MAX_ROLL_DEG - 0.001),
        (f32::NAN, 0.0),
        (0.0, f32::INFINITY),
    ] {
        let mut bad = profile(true);
        bad.similarity.as_mut().unwrap().samples[1] = SimilaritySample {
            log2_zoom,
            roll_deg,
        };
        assert!(bad.validate().is_err());
    }
    let valid = serde_json::to_value(profile(true))?;
    for (field, value) in [
        ("log2_zoom", json!(1.00000001f64)),
        ("roll_deg", json!(-60.0000001f64)),
        ("extra", json!(0)),
    ] {
        let mut bad = valid.clone();
        bad["similarity"]["samples"][1][field] = value;
        assert!(serde_json::from_value::<MotionProfile>(bad).is_err());
    }
    let mut oversized = valid.clone();
    oversized["similarity"]["samples"] = json!(vec![coefficients[0]; MAX_MOTION_SAMPLES + 1]);
    assert!(serde_json::from_value::<MotionProfile>(oversized).is_err());
    let mut oversized = valid;
    oversized["samples"] = json!(vec![profile(false).samples[0]; MAX_MOTION_SAMPLES + 1]);
    assert!(serde_json::from_value::<MotionProfile>(oversized).is_err());
    Ok(())
}

#[test]
fn disabled_similarity_still_needs_v26_and_clearing_it_restores_exact_v10_or_v25() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = dir.path().join("Формат ДНК.kadrs");
    let mut older = timeline(&dir.path().join("source.mkv"))?;
    older.set_motion_binding(2, Some(binding(false)))?;
    let mut mixed = older.clone();
    mixed.set_impact_state(
        vec![ImpactPulse {
            id: 1,
            peak_sample: 25_000,
            attack_samples: 100,
            hold_samples: 100,
            decay_samples: 1200,
            intensity: 0.8,
            flash: 0.25,
            duck: 0.0,
        }],
        BTreeMap::from([(
            1,
            ImpactChroma {
                amount: 3,
                direction: ImpactChromaDirection::Right,
                offset_samples: -500,
            },
        )]),
    )?;

    for (mut t, version) in [(older, 10), (mixed, 25)] {
        let previous = t.clone();
        t.save(&project)?;
        let legacy = fs::read(&project)?;
        let wire = read_json(&project)?;
        assert_eq!(wire["version"], version);
        assert!(wire["timeline"]["motion_bindings"]["2"]["profile"]
            .get("similarity")
            .is_none());
        let mut disabled = binding(true);
        disabled.strength = 0.0;
        t.set_motion_binding(2, Some(disabled.clone()))?;
        assert!(t.has_motion_similarity());
        assert!(!t.motion_binding(2).unwrap().is_active());
        assert_eq!(t.duration_ms(), previous.duration_ms());
        assert_eq!(t.overlays, previous.overlays);
        assert_eq!(t.impact_chroma, previous.impact_chroma);
        t.save(&project)?;
        assert_eq!(read_json(&project)?["version"], 26);
        assert_eq!(Timeline::load(&project)?, t);
        assert_eq!(Timeline::load(&project)?.motion_binding(2), Some(&disabled));
        t.set_motion_binding(2, Some(binding(false)))?;
        t.save(&project)?;
        assert_eq!(t, previous);
        assert_eq!(fs::read(&project)?, legacy);
    }
    Ok(())
}

#[test]
fn lower_version_smuggling_and_invalid_v26_overlays_fail_without_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = dir.path().join("Повреждённый формат.kadrs");
    let mut t = timeline(&dir.path().join("source.mkv"))?;
    let old = t.clone();
    assert!(t.set_motion_binding(1, Some(binding(true))).is_err());
    assert_eq!(t, old);
    t.set_motion_binding(2, Some(binding(true)))?;
    t.save(&project)?;
    let wire = read_json(&project)?;
    for v in [2, 9, 10, 13, 14, 20, 23, 24, 25] {
        let mut forged = wire.clone();
        forged["version"] = json!(v);
        let bytes = serde_json::to_vec(&forged)?;
        fs::write(&project, &bytes)?;
        assert!(format!("{:#}", Timeline::load(&project).unwrap_err())
            .contains("Motion DNA similarity requires timeline version 26"));
        assert_eq!(fs::read(&project)?, bytes);
    }
    let v1 = json!({"version":1,"project":t.base,"timeline":wire["timeline"]});
    fs::write(&project, serde_json::to_vec(&v1)?)?;
    assert!(format!("{:#}", Timeline::load(&project).unwrap_err())
        .contains("Motion DNA bindings are not supported by timeline version 1"));
    let mut wrong = wire.clone();
    wrong["timeline"]["motion_bindings"]["2"] = serde_json::to_value(binding(false))?;
    fs::write(&project, serde_json::to_vec(&wrong)?)?;
    assert!(format!("{:#}", Timeline::load(&project).unwrap_err())
        .contains("Timeline version 26 requires Motion DNA similarity"));

    let raw = serde_json::to_string(&wire)?;
    let entry = serde_json::to_string(&wire["timeline"]["motion_bindings"]["2"])?;
    let key = format!("\"motion_bindings\":{{\"2\":{entry}}}");
    assert!(raw.contains(&key));
    let duplicate = raw.replacen(
        &key,
        &format!("\"motion_bindings\":{{\"2\":{entry},\"2\":{entry}}}"),
        1,
    );
    fs::write(&project, duplicate.as_bytes())?;
    assert!(format!("{:#}", Timeline::load(&project).unwrap_err())
        .contains("Duplicate or zero Motion DNA overlay ID"));
    let mut orphan = wire;
    orphan["timeline"]["motion_bindings"] = json!({"70":binding(true)});
    fs::write(&project, serde_json::to_vec(&orphan)?)?;
    assert!(
        format!("{:#}", Timeline::load(&project).unwrap_err()).contains("missing V2+ overlay 70")
    );
    Ok(())
}

#[test]
fn v26_branch_recovery_portable_keep_one_source_and_old_snapshot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("Repeated original.mkv");
    let tools = MediaTools::discover()?;
    create_source(&tools, &source, "160x90", "1")?;
    let original = fs::read(&source)?;
    let mut t = timeline(&source)?;
    let project = dir.path().join("Живой ДНК.kadrs");
    t.set_motion_binding(2, Some(binding(false)))?;
    t.save(&project)?;
    let old_contents = fs::read(&project)?;
    let v10 = t.clone();
    let store = BranchStore::for_project(&project)?;
    let old = store.snapshot("Legacy XY", &t)?;
    t.set_motion_binding(2, Some(binding(true)))?;
    let v26 = store.snapshot("Подобие", &t)?;
    assert_eq!(store.load(v26.id)?.1, t);
    assert_eq!(store.restore(old.id, &t)?.timeline, v10);
    assert_eq!(store.restore(v26.id, &v10)?.timeline, t);
    let recovery = RecoveryStore::for_project(&project)?;
    recovery.snapshot(&t)?;
    assert_eq!(recovery.load()?.unwrap(), t);

    let target = dir.path().join("Переносимый проект");
    let cancel = AtomicBool::new(false);
    let portable = write_portable_copy(&t, &target, &cancel)?;
    assert_eq!(portable.assets, 1);
    assert_eq!(verify_portable_copy(&target, &cancel)?.assets, 1);
    assert_eq!(read_json(&portable.project_file)?["version"], 26);
    let relocated = Timeline::load(&portable.project_file)?;
    assert_eq!(relocated.motion_bindings, t.motion_bindings);
    assert_eq!(
        relocated.base.clips[0].media.path,
        relocated.overlays[0].media.path
    );
    assert_ne!(relocated.overlays[0].media.path, source);
    assert_eq!(fs::read(&relocated.overlays[0].media.path)?, original);
    assert_eq!(fs::read(&source)?, original);
    assert_eq!(fs::read(&project)?, old_contents);

    let branch_file = store
        .directory()
        .join(format!("revision-{:04}.kbranch", v26.id.get()));
    let checkpoint = dir.path().join("Живой ДНК.kadrs.autosave/latest.json");
    for file in [&branch_file, &checkpoint] {
        let original = fs::read(file)?;
        let mut forged = read_json(file)?;
        assert_eq!(forged["timeline_version"], 26);
        forged["timeline_version"] = json!(25);
        let bytes = serde_json::to_vec(&forged)?;
        fs::write(file, &bytes)?;
        let err = if file == &branch_file {
            store.load(v26.id).unwrap_err()
        } else {
            recovery.load().unwrap_err()
        };
        assert!(format!("{err:#}").contains("Motion DNA similarity requires timeline version 26"));
        assert_eq!(fs::read(file)?, bytes);
        fs::write(file, original)?;
    }
    Ok(())
}

#[test]
fn actual_v2_decoder_preserves_portrait_and_anamorphic_extents_and_rejects_extreme_sar(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let cancel = AtomicBool::new(false);
    for (i, size, sar, expected) in [
        (0, "160x90", "1", Some((320, 180))),
        (1, "180x320", "1", Some((101, 180))),
        (2, "180x144", "64/45", Some((320, 180))),
        (3, "800x80", "1", None),
        (4, "160x90", "20/1", None),
    ] {
        let path = dir.path().join(format!("source-{i}.mkv"));
        create_source(&tools, &path, size, sar)?;
        let media = tools.probe(&path)?;
        let legacy = decode_motion(&tools, &media, 100, 300, &cancel)?;
        assert_eq!(
            (legacy.width, legacy.height, legacy.fps, legacy.frames.len()),
            (320, 180, 12, 4)
        );
        let v2 = decode_motion_similarity(&tools, &media, 100, 300, &cancel);
        if let Some((width, height)) = expected {
            let got = v2?;
            assert_eq!(
                (got.width, got.height, got.fps, got.frames.len()),
                (width, height, 12, 4)
            );
            assert!(got
                .frames
                .iter()
                .all(|f| f.len() == (width * height) as usize));
        } else {
            assert!(format!("{:#}", v2.unwrap_err())
                .contains("Unsupported Motion DNA display aspect or SAR"));
        }
    }
    Ok(())
}

fn create_source(tools: &MediaTools, path: &Path, size: &str, sar: &str) -> Result<()> {
    let lavfi = format!("testsrc2=s={size}:r=24:d=2,setsar={sar}:max=1000");
    let got = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &lavfi,
            "-an",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
        ])
        .arg(path)
        .output()?;
    ensure!(
        got.status.success(),
        "{}",
        String::from_utf8_lossy(&got.stderr)
    );
    Ok(())
}
