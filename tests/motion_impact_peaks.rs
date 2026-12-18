use kadrs::{
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        SimilaritySample,
    },
    motion_impact::{
        motion_acceleration_peaks, DEFAULT_ACCELERATION_THRESHOLD, DEFAULT_SEPARATION_SAMPLES,
        MAX_MOTION_PEAKS,
    },
};

// Independently authored continuous normalized XY curve: slow baseline
// velocity plus exact changes of velocity at supplied source times.
fn curve(times: &[u32], velocity_steps: &[(u32, f64, f64)], strength: f32) -> MotionBinding {
    let mut samples = Vec::with_capacity(times.len());
    for &ms in times {
        let seconds = f64::from(ms) / 1000.0;
        let (mut x, mut y) = (0.06 * seconds, -0.035 * seconds);
        for &(at, vx, vy) in velocity_steps {
            let since = seconds - f64::from(at) / 1000.0;
            if since > 0.0 {
                x += vx * since;
                y += vy * since;
            }
        }
        samples.push(MotionSample {
            at_ms: ms,
            x: x as f32,
            y: y as f32,
            confidence: if ms == 0 { 1.0 } else { 0.92 },
            quality: if ms == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            },
        });
    }
    MotionBinding {
        profile: MotionProfile {
            samples,
            similarity: Some(MotionSimilarity {
                source_clock: None,
                samples: times
                    .iter()
                    .map(|_| SimilaritySample {
                        log2_zoom: 0.0,
                        roll_deg: 0.0,
                    })
                    .collect(),
                translation_enabled: true,
                zoom_enabled: true,
                roll_enabled: true,
            }),
        },
        strength,
    }
}

fn irregular() -> MotionBinding {
    let times = [0, 47, 110, 187, 269, 352, 441, 534, 618, 715, 802, 881, 977];
    let mut c = curve(&times, &[(269, 0.62, -0.31), (618, -0.22, 0.71)], 0.75);
    c.profile.samples[2].confidence = 0.65;
    c.profile.samples[7].confidence = 0.72;
    c
}

#[test]
fn irregular_signed_xy_peaks_match_real_visible_clock_and_acceleration_at_native_rates() {
    let c = irregular();
    for (fps, samples, truth) in [
        (24, [40_287, 79_580], [1.145355334, 1.119605588]),
        (30, [40_437, 80_445], [1.104815014, 1.079976691]),
        (60, [41_017, 80_739], [1.120768815, 1.095571820]),
        (120, [41_127, 80_992], [1.112749029, 1.087732333]),
    ] {
        // Authored 213–2550 ms. Independent compose start/last-frame
        // pairs are 5/60, 6/76, 13/152, and 26/305 respectively. A velocity
        // kink is exactly at source t=269/618 ms. The truth magnitude is
        // 2 * ||delta-v|| / (0.165 or 0.181) * strength, with the square
        // of the continuous source-second / visible-programme-second ratio.
        let scan = motion_acceleration_peaks(
            &c,
            213,
            2337,
            fps,
            DEFAULT_ACCELERATION_THRESHOLD,
            DEFAULT_SEPARATION_SAMPLES,
        )
        .unwrap();
        assert_eq!(
            scan.insufficient_windows, 1,
            "anchor window should be excluded"
        );
        assert_eq!(scan.peaks.len(), 2, "{fps} fps: {scan:?}");
        for (i, p) in scan.peaks.iter().enumerate() {
            assert_eq!(p.sample, samples[i], "{fps} fps");
            assert_eq!(p.source_at_ms, [269, 618][i]);
            assert_eq!(p.min_confidence, [0.65, 0.72][i]);
            assert!(
                (p.acceleration - truth[i]).abs() < 3.0e-6,
                "{fps} fps {p:?}"
            );
            assert_ne!(p.sample % 48, 0, "must not round through milliseconds");
        }
        let later = motion_acceleration_peaks(
            &c,
            1213,
            2337,
            fps,
            DEFAULT_ACCELERATION_THRESHOLD,
            DEFAULT_SEPARATION_SAMPLES,
        )
        .unwrap();
        for (a, b) in scan.peaks.iter().zip(later.peaks) {
            assert_eq!(b.sample, a.sample + 48_000);
            assert_eq!(b.acceleration, a.acceleration);
            assert_eq!(b.source_at_ms, a.source_at_ms);
        }
    }
}

#[test]
fn quantizes_one_half_sample_up_and_uses_strength_but_not_zoom_or_roll() {
    let mut c = curve(
        &[0, 10, 21, 27, 52, 71, 88, 96, 128],
        &[(52, 0.01, -0.02)],
        0.25,
    );
    let initial = motion_acceleration_peaks(&c, 132, 16, 120, 1.0, 4800).unwrap();
    assert_eq!(initial.peaks.len(), 1);
    let first = initial.peaks[0];
    // The 16–17 inclusive output frames map to [6400,6800] samples.
    // The 52/128 phase gives 6400 + 162.5 samples, to round to 6563.
    assert_eq!((first.source_at_ms, first.sample), (52, 6563));
    c.strength = 0.5;
    for (i, value) in c
        .profile
        .similarity
        .as_mut()
        .unwrap()
        .samples
        .iter_mut()
        .enumerate()
        .skip(1)
    {
        value.log2_zoom = if i % 2 == 0 { -0.7 } else { 0.9 };
        value.roll_deg = if i % 2 == 0 { 55.0 } else { -51.0 };
    }
    let twice = motion_acceleration_peaks(&c, 132, 16, 120, 1.0, 4800).unwrap();
    assert_eq!(twice.peaks[0].sample, first.sample);
    assert!((twice.peaks[0].acceleration - first.acceleration * 2.0).abs() < 1.0e-10);
    let one_frame = motion_acceleration_peaks(&c, 133, 1, 120, 1.0, 4800).unwrap();
    assert!(one_frame.peaks.is_empty());
}

#[test]
fn silence_constant_speed_plateau_and_below_threshold_do_not_emit() {
    let times = [0, 49, 112, 179, 251, 315, 389, 480, 540, 621, 709];
    let static_curve = {
        let mut c = curve(&times, &[], 1.0);
        for p in &mut c.profile.samples {
            p.x = 0.0;
            p.y = 0.0;
        }
        c
    };
    let velocity = curve(&times, &[], 1.0);
    let mut plateau = curve(&times, &[], 1.0);
    for p in &mut plateau.profile.samples {
        let t = f64::from(p.at_ms) / 1000.0;
        // Constant nonzero two-axis second derivative; no unique accent.
        p.x = (0.11 * t + 0.67 * t * t) as f32;
        p.y = (0.05 * t - 0.38 * t * t) as f32;
    }
    let weak = curve(&times, &[(315, 0.01, -0.02)], 0.5);
    for (label, binding) in [
        ("static", static_curve),
        ("constant speed", velocity),
        ("plateau", plateau),
        ("below threshold", weak),
    ] {
        let out = motion_acceleration_peaks(&binding, 517, 1111, 60, 0.1, 4800).unwrap();
        assert!(out.peaks.is_empty(), "unexpected {label}: {out:?}");
        assert_eq!(out.insufficient_windows, 1, "{label}");
    }
}

#[test]
fn rejects_evidence_gap_cut_unreliable_and_low_confidence_across_all_seven_rows() {
    let mut c = irregular();
    // The extra third row before the center is required too.
    c.profile.samples[1].confidence = 0.649;
    let got = motion_acceleration_peaks(&c, 213, 2337, 60, 1.0, 4800).unwrap();
    assert_eq!(
        got.peaks.iter().map(|p| p.source_at_ms).collect::<Vec<_>>(),
        [618]
    );
    assert_eq!(got.insufficient_windows, 2); // windows starting at 0, 1
    let mut c = irregular();
    c.profile.samples[10].quality = MotionQuality::Cut;
    c.profile.samples[10].confidence = 0.0;
    let got = motion_acceleration_peaks(&c, 213, 2337, 60, 1.0, 4800).unwrap();
    assert_eq!(
        got.peaks.iter().map(|p| p.source_at_ms).collect::<Vec<_>>(),
        [269]
    );
    assert_eq!(got.insufficient_windows, 4); // anchor plus windows starting at 4,5,6
    c.profile.samples[10].quality = MotionQuality::Unreliable;
    let unreliable = motion_acceleration_peaks(&c, 213, 2337, 60, 1.0, 4800).unwrap();
    assert_eq!(unreliable, got);

    // This 150 ms gap must prevent both mathematical neighboring
    // derivatives near the gap from being used, even with quality=Measured.
    let gap = curve(
        &[0, 65, 130, 205, 355, 435, 505, 590, 650],
        &[(355, 0.8, 0.5)],
        1.0,
    );
    let result = motion_acceleration_peaks(&gap, 0, 650, 60, 1.0, 4800).unwrap();
    assert!(result.peaks.is_empty());
    assert_eq!(result.insufficient_windows, 3);
    let short = curve(&[0, 50, 100, 150], &[(100, 0.8, 1.0)], 1.0);
    let result = motion_acceleration_peaks(&short, 0, 650, 60, 1.0, 4800).unwrap();
    assert!(result.peaks.is_empty());
    assert_eq!(result.insufficient_windows, 0);
}

#[test]
fn strongest_first_nms_earliest_numerical_tie_and_equality_at_exact_separation() {
    let times: Vec<_> = (0..=20).map(|i| i * 50).collect();
    let tie = curve(&times, &[(300, 0.35, 0.0), (400, 0.35, 0.0)], 1.0);
    let matched = motion_acceleration_peaks(&tie, 0, 1008, 120, 0.1, 4800).unwrap();
    assert_eq!(
        matched.peaks.iter().map(|p| p.sample).collect::<Vec<_>>(),
        [14_400, 19_200]
    );
    // Move one overlay frame, not one millisecond, closer together.
    let compressed = motion_acceleration_peaks(&tie, 0, 1000, 120, 0.1, 4800).unwrap();
    assert_eq!(
        compressed
            .peaks
            .iter()
            .map(|p| p.source_at_ms)
            .collect::<Vec<_>>(),
        [300]
    );
    let stronger_second = curve(&times, &[(300, 0.35, 0.0), (400, 0.61, 0.0)], 1.0);
    let winner = motion_acceleration_peaks(&stronger_second, 0, 1000, 120, 0.1, 4800).unwrap();
    assert_eq!(
        winner
            .peaks
            .iter()
            .map(|p| p.source_at_ms)
            .collect::<Vec<_>>(),
        [400]
    );
}

#[test]
fn at_most_eight_retained_strongest_then_returned_chronologically() {
    let times: Vec<_> = (0..=42).map(|i| 75 * i).collect();
    let steps: Vec<_> = (0..10)
        .map(|i| {
            let signed = if i % 2 == 0 { 1.0 } else { -1.0 };
            (225 + i * 300, signed * (0.083 + f64::from(i) * 0.017), 0.02)
        })
        .collect();
    let binding = curve(&times, &steps, 0.9);
    let peaks = motion_acceleration_peaks(&binding, 333, 4050, 30, 0.1, 4800)
        .unwrap()
        .peaks;
    assert_eq!(peaks.len(), MAX_MOTION_PEAKS);
    assert_eq!(
        peaks.iter().map(|p| p.source_at_ms).collect::<Vec<_>>(),
        steps[2..].iter().map(|p| p.0).collect::<Vec<_>>(),
    );
    assert!(peaks.windows(2).all(|p| p[0].sample < p[1].sample));
}

#[test]
fn validates_mode_clock_and_thresholds_before_processing() {
    let original = irregular();
    for bad in [f64::NAN, f64::INFINITY, -0.2, 0.099, 30.01] {
        assert!(motion_acceleration_peaks(&original, 0, 1000, 120, bad, 4800).is_err());
    }
    for sep in [0, 4799, 48_001, u64::MAX] {
        assert!(motion_acceleration_peaks(&original, 0, 1000, 120, 0.1, sep).is_err());
    }
    for (start, duration, fps) in [
        (0, 0, 24),
        (0, 1000, 25),
        (0, 1000, 0),
        (u64::MAX - 10, 20, 60),
        (u64::MAX / 10, 50, 120),
    ] {
        assert!(motion_acceleration_peaks(&original, start, duration, fps, 0.1, 4800).is_err());
    }
    for c in [
        {
            let mut c = original.clone();
            c.strength = 0.0;
            c
        },
        {
            let mut c = original.clone();
            c.profile.similarity = None;
            c
        },
        {
            let mut c = original.clone();
            c.profile.similarity.as_mut().unwrap().translation_enabled = false;
            c
        },
    ] {
        let error = motion_acceleration_peaks(&c, 0, 1000, 24, 0.1, 4800).unwrap_err();
        assert!(error
            .to_string()
            .contains("XY enabled and positive strength"));
    }
    assert!(motion_acceleration_peaks(&original, 0, 1000, 24, 30.0, 48_000).is_ok());
    let mut bad_curve = original;
    bad_curve.profile.samples[3].x = f32::NAN;
    assert!(motion_acceleration_peaks(&bad_curve, 0, 1000, 24, 0.1, 4800).is_err());
}

#[test]
fn period_three_frame_selection_refuses_spurious_speed_peaks_but_keeps_a_real_hinge() {
    // Authored physical 24p source frames: analytical positions are sampled
    // at ordinals 0,2,5,6,8,11,... but Motion DNA records the separate 12 Hz
    // display grid. This reproduces an observed, decoded 2/3/1 cadence
    // mismatch without inventing uncertainty in the Measured labels.
    let sample_ord = |i: u32| (i / 3) * 6 + [0, 2, 5][(i % 3) as usize];
    let times: Vec<u32> = (0..=24).map(|i| (i * 1000 + 6) / 12).collect();
    let mut constant = curve(&times, &[], 1.0);
    for (i, row) in constant.profile.samples.iter_mut().enumerate() {
        let physical_s = f64::from(sample_ord(i as u32)) / 24.0;
        row.x = (0.42 * physical_s) as f32;
        row.y = (-0.07 * physical_s) as f32;
    }
    let apparent = |i: usize| {
        let points = &constant.profile.samples[i - 1..=i + 1];
        let (a, b) = (
            f64::from(points[1].at_ms - points[0].at_ms) / 1000.0,
            f64::from(points[2].at_ms - points[1].at_ms) / 1000.0,
        );
        2.0 * ((f64::from(points[2].x) - f64::from(points[1].x)) / b
            - (f64::from(points[1].x) - f64::from(points[0].x)) / a)
            .abs()
            / (a + b)
    };
    assert!(
        apparent(11) > 4.9,
        "the original narrow estimator would see a false peak"
    );
    assert!(apparent(10) < apparent(11) && apparent(12) < apparent(11));
    let refused = motion_acceleration_peaks(&constant, 750, 2020, 120, 1.0, 14400).unwrap();
    assert!(
        refused.peaks.is_empty(),
        "physical speed is constant: {refused:?}"
    );
    assert_eq!(
        refused.insufficient_windows, 1,
        "no missing evidence apart from anchor"
    );

    let mut hinge = constant;
    let hinge_source_time = f64::from(sample_ord(11)) / 24.0;
    for (i, row) in hinge.profile.samples.iter_mut().enumerate() {
        let elapsed = (f64::from(sample_ord(i as u32)) / 24.0 - hinge_source_time).max(0.0);
        row.x = (f64::from(row.x) - 0.95 * elapsed) as f32;
        row.y = (f64::from(row.y) + 0.20 * elapsed) as f32;
    }
    let accepted = motion_acceleration_peaks(&hinge, 750, 2020, 120, 1.0, 14400).unwrap();
    assert_eq!(accepted.peaks.len(), 1, "{accepted:?}");
    let p = accepted.peaks[0];
    // 36000 + round((331 - 90) * 400 * 917 / 2000) = 80199.
    assert_eq!((p.source_at_ms, p.sample), (917, 80_199));
    assert!(p.acceleration > 8.0);
}

#[test]
fn broad_direction_can_veto_even_a_sharp_narrow_peak() {
    let times: Vec<u32> = (0..=10).map(|i| i * 80).collect();
    let mut curve = curve(&times, &[], 1.0);
    // Around row 5 the short X acceleration is negative. A matching
    // wider witness initially agrees; reversing only the wider endpoints
    // must veto the local maximum even though the magnitude stays strong.
    for (row, x) in curve.profile.samples.iter_mut().zip([
        0.0, 0.0, 0.31, 0.12, 0.0, -0.05, 0.0, 0.11, 0.32, 0.31, 0.29,
    ]) {
        row.x = -x;
        row.y = 0.0;
    }
    let same = motion_acceleration_peaks(&curve, 0, 1008, 120, 1.0, 4800).unwrap();
    assert!(same.peaks.iter().any(|p| p.source_at_ms == 400), "{same:?}");
    // Mirror the wider endpoints; short-window data are untouched.
    curve.profile.samples[2].x = 0.31;
    curve.profile.samples[8].x = 0.32;
    let out = motion_acceleration_peaks(&curve, 0, 1008, 120, 1.0, 4800).unwrap();
    assert!(!out.peaks.iter().any(|p| p.source_at_ms == 400), "{out:?}");
}
