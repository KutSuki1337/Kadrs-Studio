use kadrs::effects::Ease;
use kadrs::transform::{Crop, TransformFx, TransformKey, MAX_SCALE, MAX_TRANSFORM_KEYS, MIN_SCALE};

fn key(at_ms: u64, scale: f32, angle: f32, ease: Ease) -> TransformKey {
    TransformKey {
        at_ms,
        scale,
        rotation_deg: angle,
        ease,
        ..TransformKey::default()
    }
}

#[test]
fn absolute_transform_sampling_holds_endpoints_and_turns_directly() {
    let mut fx = TransformFx::default();
    let identity = fx.sample(100);
    assert_eq!(
        identity,
        TransformKey {
            at_ms: 100,
            ..TransformKey::default()
        }
    );
    fx.set_key(key(1100, 1.9, -170.0, Ease::Hold)).unwrap();
    fx.set_key(key(100, 0.5, 170.0, Ease::Linear)).unwrap();
    fx.set_key(key(1200, 0.1, 180.0, Ease::Smooth)).unwrap();
    fx.validate(1200).unwrap();
    assert_eq!(fx.sample(0).rotation_deg, 170.0);
    assert!((fx.sample(600).scale - 1.2).abs() < 0.0001);
    assert_eq!(fx.sample(600).rotation_deg, 0.0);
    assert_eq!(fx.sample(1199).rotation_deg, -170.0);
    assert_eq!(fx.sample(1200).rotation_deg, 180.0);
    assert_eq!(fx.sample(1550).rotation_deg, 180.0);
    assert_eq!(fx.sample(1550).at_ms, 1550);
}

#[test]
fn smooth_easing_and_crop_insets_animate_together() {
    let mut fx = TransformFx::default();
    fx.set_key(TransformKey {
        scale: 1.0,
        rotation_deg: 0.0,
        ease: Ease::Smooth,
        ..TransformKey::default()
    })
    .unwrap();
    fx.set_key(TransformKey {
        at_ms: 1000,
        scale: 2.0,
        rotation_deg: 180.0,
        crop: Crop {
            left: 0.5,
            bottom: 0.25,
            ..Crop::default()
        },
        ..TransformKey::default()
    })
    .unwrap();
    let at = fx.sample(250);
    assert!((at.scale - 1.15625).abs() < 0.0001);
    assert!((at.rotation_deg - 28.125).abs() < 0.0001);
    assert!((at.crop.left - 0.078125).abs() < 0.0001);
    assert!((at.crop.bottom - 0.0390625).abs() < 0.0001);
    at.crop.validate().unwrap();
    assert!(fx.has_crop());
}

#[test]
fn transform_constraints_are_checked_and_timelines_normalize_without_clamping() {
    let mut fx = TransformFx::default();
    assert!(fx
        .set_key(key(0, MIN_SCALE / 2.0, 0.0, Ease::Linear))
        .is_err());
    assert!(fx
        .set_key(key(0, MAX_SCALE + 0.1, 0.0, Ease::Linear))
        .is_err());
    assert!(fx.set_key(key(0, 1.0, f32::NAN, Ease::Linear)).is_err());
    assert!(fx.set_key(key(0, 1.0, -180.1, Ease::Linear)).is_err());
    assert!(Crop {
        left: 0.9,
        right: 0.1,
        ..Crop::default()
    }
    .validate()
    .is_err());
    assert!(Crop {
        top: 0.25,
        bottom: 0.8,
        ..Crop::default()
    }
    .validate()
    .is_err());
    assert!(Crop {
        top: f32::INFINITY,
        ..Crop::default()
    }
    .validate()
    .is_err());
    assert!(Crop {
        left: -0.01,
        ..Crop::default()
    }
    .validate()
    .is_err());

    fx.keys = vec![
        key(900, 0.5, 0.0, Ease::Linear),
        key(400, 0.8, 20.0, Ease::Hold),
        key(400, 1.2, 25.0, Ease::Smooth),
        key(800, 1.8, 35.0, Ease::Linear),
    ];
    assert!(fx.validate(900).is_err());
    fx.normalize(800);
    assert_eq!(fx.keys.len(), 2);
    assert_eq!(fx.keys[0].scale, 1.2);
    assert!(fx.validate(799).is_err());
    fx.validate(800).unwrap();
    fx.set_key(key(400, 1.6, 90.0, Ease::Hold)).unwrap();
    assert_eq!(fx.keys.len(), 2);
    assert_eq!(fx.keys[0].rotation_deg, 90.0);
}

#[test]
fn transform_roundtrip_and_maximum_key_count() {
    let mut fx = TransformFx::default();
    for at in 0..MAX_TRANSFORM_KEYS {
        fx.set_key(key(at as u64, 1.0, -(at as f32), Ease::Smooth))
            .unwrap();
    }
    assert!(fx
        .set_key(key(MAX_TRANSFORM_KEYS as u64, 1.0, 0.0, Ease::Smooth))
        .is_err());
    fx.set_key(key(0, 0.75, 120.0, Ease::Hold)).unwrap();
    let encoded = serde_json::to_string(&fx).unwrap();
    let decoded: TransformFx = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, fx);
    decoded.validate(MAX_TRANSFORM_KEYS as u64).unwrap();
    assert_eq!(
        serde_json::from_str::<TransformFx>("{}").unwrap(),
        TransformFx::default()
    );
}
