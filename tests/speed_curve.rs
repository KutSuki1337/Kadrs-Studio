use kadrs::speed_curve::{CurveEase, SpeedCurve, SpeedKey, MAX_CURVE_SOURCE_MS, MAX_SPEED_KEYS};

fn key(source_ms: u64, speed: f32, ease: CurveEase) -> SpeedKey {
    SpeedKey {
        source_ms,
        speed,
        ease,
    }
}

fn near(a: f64, b: f64, tolerance: f64) {
    assert!(
        (a - b).abs() <= tolerance,
        "{a} vs {b} (tolerance {tolerance})"
    );
}

#[test]
fn identity_constant_hold_and_exact_linear_integrals() {
    let identity = SpeedCurve::default();
    let identity_plan = identity.plan(123_456).unwrap();
    assert!(identity.is_identity() && identity_plan.is_identity());
    assert_eq!(identity_plan.constant_speed(), Some(1.0));
    assert_eq!(identity_plan.duration_ms(), 123_456);
    assert_eq!(identity_plan.output_at(7.5), 7.5);

    let constant = SpeedCurve {
        keys: vec![key(250, 2.0, CurveEase::Linear)],
    };
    let plan = constant.plan(1001).unwrap();
    assert_eq!(plan.duration_ms(), 501);
    near(plan.output_duration_ms_exact(), 500.5, 1e-12);
    near(plan.source_at(270.25), 540.5, 1e-12);
    assert_eq!(plan.audio_commands(25), vec![(0, 2.0)]);

    let hold = SpeedCurve {
        keys: vec![
            key(200, 0.5, CurveEase::Hold),
            key(500, 2.0, CurveEase::Linear),
        ],
    };
    let plan = hold.plan(1000).unwrap();
    assert_eq!(plan.duration_ms(), 1250);
    assert_eq!(plan.output_at(500.0), 1000.0);
    assert_eq!(plan.speed_at(499.999), 0.5);
    assert_eq!(plan.speed_at(500.0), 2.0);

    let linear = SpeedCurve {
        keys: vec![
            key(0, 0.5, CurveEase::Linear),
            key(1000, 2.0, CurveEase::Linear),
        ],
    };
    let plan = linear.plan(1000).unwrap();
    let expected = 1000.0 * 4.0_f64.ln() / 1.5;
    near(plan.output_duration_ms_exact(), expected, 1e-10);
    near(plan.output_at(500.0), 1000.0 * 2.5_f64.ln() / 1.5, 1e-10);
    near(plan.speed_at(500.0), 1.25, 1e-12);
    near(plan.source_at(expected), 1000.0, 1e-10);
}

#[test]
fn smooth_speed_is_continuous_monotonic_and_invertible_with_shared_clock() {
    let curve = SpeedCurve {
        keys: vec![
            key(100, 0.5, CurveEase::Smooth),
            key(900, 2.0, CurveEase::Smooth),
            key(1600, 0.75, CurveEase::Linear),
            key(1700, 0.750_001, CurveEase::Hold),
        ],
    };
    let plan = curve.plan(2300).unwrap();
    assert_eq!(plan.source_duration_ms(), 2300);
    near(plan.speed_at(300.0), 0.734375, 1e-12);
    near(plan.speed_at(500.0), 1.25, 1e-12);
    near(plan.speed_at(900.0 - 0.00001), plan.speed_at(900.0), 1e-7);
    near(plan.speed_at(900.0 + 0.00001), plan.speed_at(900.0), 1e-7);
    let mut previous = -1.0;
    for x in 0..=23_000 {
        let source = f64::from(x) / 10.0;
        let output = plan.output_at(source);
        assert!(output > previous);
        near(plan.source_at(output), source, 1e-8);
        previous = output;
    }
    near(
        plan.output_at(2300.0),
        plan.output_duration_ms_exact(),
        1e-10,
    );
    assert_eq!(plan.output_at(f64::NAN), 0.0);
    assert_eq!(plan.source_at(f64::NEG_INFINITY), 0.0);
    assert_eq!(plan.source_at(f64::INFINITY), 2300.0);
}

#[test]
fn audio_windows_use_integral_equivalent_tempo_and_keep_hold_jumps() {
    let curve = SpeedCurve {
        keys: vec![
            key(0, 0.5, CurveEase::Smooth),
            key(199, 1.25, CurveEase::Hold),
            key(523, 1.75, CurveEase::Linear),
            key(1000, 2.0, CurveEase::Hold),
        ],
    };
    let plan = curve.plan(1000).unwrap();
    let points = plan.audio_commands(71);
    assert_eq!(points[0].0, 0);
    assert_eq!(points.iter().filter(|point| point.0 == 523).count(), 1);
    let mut output = 0.0;
    for (index, &(start, tempo)) in points.iter().enumerate() {
        near(output, plan.output_at(start as f64), 1e-8);
        let end = points.get(index + 1).map_or(1000, |point| point.0);
        assert!((0.5..=2.0).contains(&tempo));
        output += (end - start) as f64 / tempo;
    }
    near(output, plan.output_duration_ms_exact(), 1e-8);
}

#[test]
fn invalid_inputs_key_cap_duration_and_serialization() {
    let mut curve = SpeedCurve {
        keys: vec![
            key(500, 0.8, CurveEase::Hold),
            key(250, 0.7, CurveEase::Linear),
            key(250, 1.3, CurveEase::Smooth),
        ],
    };
    assert!(curve.validate(600).is_err());
    curve.normalize(250);
    assert_eq!(curve.keys, vec![key(250, 1.3, CurveEase::Smooth)]);
    assert!(curve.validate(249).is_err());
    curve.validate(250).unwrap();
    assert!(curve.validate(MAX_CURVE_SOURCE_MS + 1).is_err());
    assert!(curve.set_key(key(0, f32::NAN, CurveEase::Linear)).is_err());
    assert!(curve
        .set_key(key(0, f32::INFINITY, CurveEase::Linear))
        .is_err());
    assert!(curve.set_key(key(0, 0.49, CurveEase::Linear)).is_err());
    assert!(curve.set_key(key(0, 2.01, CurveEase::Linear)).is_err());

    let mut many = SpeedCurve::default();
    for at in 0..MAX_SPEED_KEYS {
        many.set_key(key(at as u64, 1.0, CurveEase::Smooth))
            .unwrap();
    }
    assert!(many
        .set_key(key(MAX_SPEED_KEYS as u64, 1.0, CurveEase::Linear))
        .is_err());
    many.set_key(key(0, 2.0, CurveEase::Hold)).unwrap();
    many.validate(120).unwrap();
    let encoded = serde_json::to_string(&many).unwrap();
    let decoded: SpeedCurve = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, many);
    let empty: SpeedCurve = serde_json::from_str("{}").unwrap();
    assert!(empty.is_identity());
    assert_eq!(empty.duration_ms(0), 1);
}
