use kadrs::{
    motion_dna::{
        self, MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample,
    },
    motion_dna_decode::{DecodedMotion, DecodedMotionPts},
    motion_dna_similarity_fit::{fit, fit_pts},
};
use serde_json::{json, Value};
use std::{fs, sync::atomic::AtomicBool};
use tempfile::tempdir;

fn profile() -> MotionProfile {
    let neutral = SimilaritySample {
        log2_zoom: 0.0,
        roll_deg: 0.0,
    };
    MotionProfile {
        samples: [0, 84, 209, 334]
            .into_iter()
            .enumerate()
            .map(|(i, at_ms)| MotionSample {
                at_ms,
                x: i as f32 / 32.0,
                y: -(i as f32 / 64.0),
                quality: if i == 0 {
                    MotionQuality::Anchor
                } else {
                    MotionQuality::Measured
                },
                confidence: if i == 0 { 1.0 } else { 0.87 },
            })
            .collect(),
        similarity: Some(MotionSimilarity {
            samples: vec![neutral; 4],
            translation_enabled: true,
            zoom_enabled: false,
            roll_enabled: true,
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 6_000,
                first_pts: 91,
                ticks: vec![0, 501, 1252, 2001],
            }),
        }),
    }
}

fn read_json(dir: &std::path::Path, value: &Value) -> anyhow::Result<MotionProfile> {
    let file = dir.join("hand-authored.kmotion");
    fs::write(&file, serde_json::to_vec(value).unwrap()).unwrap();
    motion_dna::read(&file)
}

#[test]
fn observed_rational_clock_preserves_first_pts_labels_and_exact_gap_at_limit() {
    let p = profile();
    p.validate().unwrap();
    assert_eq!(p.source_clock().unwrap().first_pts, 91);
    assert_eq!(
        (0..4).map(|i| p.curve_tick(i)).collect::<Vec<_>>(),
        [0, 501, 1252, 2001]
    );
    assert_eq!(
        p.samples.iter().map(|x| x.at_ms).collect::<Vec<_>>(),
        [0, 84, 209, 334]
    );
    // The two differences have the same displayed 125ms. Exact rational
    // arithmetic sees 751 and 749 / 6000 seconds, respectively.
    assert!(!p.gap_at_most_ms(1, 2, 125));
    assert!(p.gap_at_most_ms(2, 3, 125));
    assert!(!p.gap_at_most_ms(2, 3, 124));
    assert!(!p.gap_at_most_ms(3, 2, 1000));
    assert!(!p.gap_at_most_ms(0, 4, 1000));

    let mut historical = p.clone();
    historical.similarity.as_mut().unwrap().source_clock = None;
    assert_eq!(
        (0..4).map(|i| historical.curve_tick(i)).collect::<Vec<_>>(),
        [0, 84, 209, 334]
    );
    assert!(historical.gap_at_most_ms(1, 2, 125));
    assert!(historical.gap_at_most_ms(2, 3, 125));

    let mut bound = p;
    bound.samples.truncate(2);
    bound.samples[1].at_ms = 8000;
    let sim = bound.similarity.as_mut().unwrap();
    sim.samples.truncate(2);
    sim.source_clock = Some(MotionSourceClock {
        time_base_num: 1,
        time_base_den: i32::MAX as u32,
        first_pts: 0,
        ticks: vec![0, 8 * u64::from(i32::MAX as u32)],
    });
    bound.validate().unwrap();
    bound
        .similarity
        .as_mut()
        .unwrap()
        .source_clock
        .as_mut()
        .unwrap()
        .ticks[1] += 1;
    assert!(
        bound.validate().is_err(),
        "an exact fraction over 8s may round back to 8000 but still must fail"
    );
}

#[test]
fn v3_envelope_is_strict_old_versions_stay_byte_stable_and_cannot_drop_clock() {
    let dir = tempdir().unwrap();
    let expected = profile();
    let path = dir.path().join("Observed.KMOTION");
    motion_dna::write_new(&path, &expected).unwrap();
    assert_eq!(motion_dna::read(&path).unwrap(), expected);
    let original = fs::read(&path).unwrap();
    let mut document: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(document["version"], 3);
    assert_eq!(
        document["profile"]["similarity"]["source_clock"]["first_pts"],
        91
    );
    assert_eq!(
        document["profile"]["similarity"]["source_clock"]
            .as_object()
            .unwrap()
            .len(),
        4
    );
    assert!(motion_dna::write_new(&path, &expected).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);

    document["version"] = json!(2);
    assert!(
        format!("{:#}", read_json(dir.path(), &document).unwrap_err())
            .contains("expected version 3")
    );
    document["version"] = json!(3);
    document["profile"]["similarity"]
        .as_object_mut()
        .unwrap()
        .remove("source_clock");
    assert!(
        format!("{:#}", read_json(dir.path(), &document).unwrap_err())
            .contains("expected version 2")
    );
    document["version"] = json!(2);

    let reconstruct_legacy_preset = |p: &MotionProfile, expected_version: u32| {
        let raw = dir
            .path()
            .join(format!("legacy-{expected_version}.kmotion"));
        // Independent construction of the historical ordered envelope.
        let compatible = format!(
            "{{\n  \"format\": \"kadrs.motion-dna\",\n  \"version\": {expected_version},\n  \"profile\": {}\n}}\n",
            serde_json::to_string_pretty(p).unwrap().replace('\n',"\n  "),
        );
        fs::write(&raw, compatible.as_bytes()).unwrap();
        let after = motion_dna::read(&raw).unwrap();
        let roundtrip = dir
            .path()
            .join(format!("rewritten-{expected_version}.kmotion"));
        motion_dna::write_new(&roundtrip, &after).unwrap();
        assert_eq!(fs::read(roundtrip).unwrap(), compatible.as_bytes());
        assert!(after.source_clock().is_none());
        after
    };
    let v2 = read_json(dir.path(), &document).unwrap();
    assert!(reconstruct_legacy_preset(&v2, 2).similarity.is_some());
    let mut v1 = v2;
    v1.similarity = None;
    assert!(reconstruct_legacy_preset(&v1, 1).similarity.is_none());
}

#[test]
fn observes_strict_clock_wire_bounds_alignment_and_duplicate_rejection() {
    let dir = tempdir().unwrap();
    let p = profile();
    let base = json!({"format":"kadrs.motion-dna","version":3,"profile":p});
    let mutate = |field: &str, value: Value| {
        let mut x = base.clone();
        x["profile"]["similarity"]["source_clock"][field] = value;
        x
    };
    for invalid in [
        mutate("time_base_num", json!(0)),
        mutate("time_base_num", json!(2_147_483_648u32)),
        mutate("time_base_den", json!(0)),
        mutate("time_base_den", json!(2_147_483_648u32)),
        mutate("first_pts", json!(-1)),
        mutate("first_pts", json!(i64::MAX)),
        mutate("first_pts", json!(47_000)), // first + relative final > 8 seconds
        mutate("ticks", json!([1, 501, 1252, 2001])),
        mutate("ticks", json!([0, 501, 501, 2001])),
        mutate("ticks", json!([0, 501, 192, 2001])),
        mutate("ticks", json!([0, 501, 1252])),
        mutate("ticks", json!([0, 501, 1252, u64::MAX])),
        mutate("ticks", json!([0, 501, 1252, 47_935])),
        mutate("ticks", json!((0..98).collect::<Vec<_>>())),
        mutate("source_path", json!("secret/reference.mp4")),
        {
            let mut x = base.clone();
            x["profile"]["similarity"]["source_clock"] = Value::Null;
            x
        },
        {
            let mut x = base.clone();
            x["profile"]["samples"][1]["at_ms"] = json!(83);
            x
        },
    ] {
        assert!(
            read_json(dir.path(), &invalid).is_err(),
            "accepted invalid clock {invalid}"
        );
    }
    let path = dir.path().join("duplicate-clock-key.kmotion");
    let duplicate = serde_json::to_string(&base).unwrap().replacen(
        "\"first_pts\":91",
        "\"first_pts\":91,\"first_pts\":91",
        1,
    );
    fs::write(&path, duplicate).unwrap();
    assert!(format!("{:#}", motion_dna::read(&path).unwrap_err()).contains("duplicate field"));
}

fn intensity(x: i32, y: i32) -> u8 {
    let mut z =
        (x as u32).wrapping_mul(0x9e37_79b9) ^ (y as u32).wrapping_mul(0x85eb_ca6b) ^ 0xb2a3_8e91;
    z = (z ^ (z >> 16)).wrapping_mul(0x7feb_352d);
    z = (z ^ (z >> 15)).wrapping_mul(0x846c_a68b);
    ((z ^ (z >> 16)) % 192) as u8 + 28
}

fn moved(w: u32, h: u32, x: i32, y: i32) -> Vec<u8> {
    (0..h as i32)
        .flat_map(|row| (0..w as i32).map(move |col| intensity(col - x, row - y)))
        .collect()
}

fn observed() -> DecodedMotionPts {
    let (width, height) = (160, 96);
    DecodedMotionPts {
        decoded: DecodedMotion {
            width,
            height,
            fps: 12,
            frames: [(0, 0), (2, -2), (6, -4), (18, 4), (20, 6)]
                .into_iter()
                .map(|(x, y)| moved(width, height, x, y))
                .collect(),
        },
        time_base_num: 1,
        time_base_den: 30_000,
        pts: vec![47, 2547, 6297, 10048, 12148],
    }
}

#[test]
fn actual_clock_fit_holds_only_the_long_pair_and_legacy_fit_is_not_retimed() {
    let input = observed();
    let cancel = AtomicBool::new(false);
    let exact = fit_pts(&input, &cancel).unwrap();
    exact.validate().unwrap();
    assert_eq!(exact.source_clock().unwrap().first_pts, 47);
    assert_eq!(
        exact.source_clock().unwrap().ticks,
        [0, 2500, 6250, 10001, 12101]
    );
    assert_eq!(
        exact.samples.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
        [0, 83, 208, 333, 403]
    );
    assert!(exact.gap_at_most_ms(1, 2, 125)); // exactly 125 ms
    assert!(!exact.gap_at_most_ms(2, 3, 125)); // 125.033.. ms, same display distance
    assert_eq!(
        exact.samples.iter().map(|p| p.quality).collect::<Vec<_>>(),
        [
            MotionQuality::Anchor,
            MotionQuality::Measured,
            MotionQuality::Measured,
            MotionQuality::Unreliable,
            MotionQuality::Measured
        ]
    );
    for (p, (x, y)) in exact
        .samples
        .iter()
        .zip([(0, 0), (2, -2), (6, -4), (6, -4), (8, -2)])
    {
        let error_x = f64::from(p.x) * 160.0 - f64::from(x);
        let error_y = f64::from(p.y) * 96.0 - f64::from(y);
        assert!(
            error_x.abs() < 0.10 && error_y.abs() < 0.10,
            "{p:?} vs {x},{y}: {error_x}, {error_y}"
        );
    }
    assert_eq!(exact.samples[3].confidence, 0.0);
    let sim = &exact.similarity.as_ref().unwrap().samples;
    assert_eq!(sim[2], sim[3]);

    let old = fit(&input.decoded, &cancel).unwrap();
    assert!(old.source_clock().is_none());
    assert_eq!(
        old.samples.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
        [0, 83, 167, 250, 333]
    );
    assert_eq!(old.samples[3].quality, MotionQuality::Measured);
    assert!((f64::from(old.samples[4].x) * 160.0 - 20.0).abs() < 0.10);
}

#[test]
fn refuses_unpaired_nonmonotonic_colliding_display_and_overflow_pts_before_fitting() {
    for (num, den, pts) in [
        (1, 30_000, vec![1, 3]),
        (0, 30_000, vec![1, 2501, 5001, 7501, 10001]),
        (1, 30_000, vec![-1, 2501, 5001, 7501, 10001]),
        (1, 30_000, vec![1, 2501, 2501, 7501, 10001]),
        (1, 30_000, vec![1, 2501, 2001, 7501, 10001]),
        (1, 30_000, vec![1, 2501, 2751, 7501, i64::MAX]),
        (1, 30_000, vec![1, 2, 5001, 7501, 10001]), // same rounded display millisecond
    ] {
        let mut input = observed();
        input.pts = pts;
        input.time_base_num = num;
        input.time_base_den = den;
        assert!(fit_pts(&input, &AtomicBool::new(false)).is_err());
    }
    let cancel = AtomicBool::new(true);
    let error = fit_pts(&observed(), &cancel).unwrap_err();
    assert!(error.to_string().contains("canceled"));
}
