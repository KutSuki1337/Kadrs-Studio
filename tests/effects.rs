use kadrs::effects::{Ease, Keyframe, Mask, MaskShape, VisualFx, MAX_KEYFRAMES};

fn key(at_ms: u64, v: f32, ease: Ease) -> Keyframe {
    Keyframe {
        at_ms,
        x: v,
        y: 1.0 - v,
        opacity: v,
        ease,
    }
}

#[test]
fn absolute_keys_sample_linear_smooth_and_outgoing_hold() {
    let baseline = [0.6, 0.7, 0.8];
    let mut fx = VisualFx::default();
    assert_eq!(fx.sample(150, baseline), baseline);
    for key in [
        key(900, 0.6, Ease::Hold),
        key(100, 0.0, Ease::Linear),
        key(500, 1.0, Ease::Smooth),
        key(1000, 0.2, Ease::Linear),
    ] {
        fx.set_key(key).unwrap();
    }
    fx.validate(1000).unwrap();
    assert_eq!(fx.sample(0, baseline), [0.0, 1.0, 0.0]);
    assert_eq!(fx.sample(300, baseline), [0.5, 0.5, 0.5]);
    assert!((fx.sample(600, baseline)[0] - 0.9375).abs() < 0.0001);
    assert_eq!(fx.sample(999, baseline)[2], 0.6);
    assert_eq!(fx.sample(1000, baseline)[2], 0.2);
    assert_eq!(fx.sample(1200, baseline)[2], 0.2);
    fx.set_key(key(500, 0.8, Ease::Linear)).unwrap();
    assert_eq!(fx.keys.len(), 4);
    assert_eq!(fx.sample(500, baseline)[2], 0.8);
}

#[test]
fn validation_rejects_unsorted_duplicate_oob_or_nonfinite_and_enforces_cap() {
    let mut fx = VisualFx {
        keys: vec![key(600, 0.4, Ease::Linear), key(100, 0.3, Ease::Linear)],
        mask: None,
    };
    assert!(fx.validate(700).is_err());
    fx.keys.push(key(100, 0.9, Ease::Hold));
    fx.keys.push(key(400, 0.8, Ease::Linear));
    fx.normalize(400);
    assert_eq!(
        fx.keys,
        vec![key(100, 0.9, Ease::Hold), key(400, 0.8, Ease::Linear)]
    );
    assert!(fx.validate(400).is_ok());
    assert!(fx.validate(399).is_err());
    assert!(fx.set_key(key(300, f32::NAN, Ease::Linear)).is_err());

    let mut full = VisualFx::default();
    for at in 0..MAX_KEYFRAMES {
        full.set_key(key(at as u64, 0.4, Ease::Linear)).unwrap();
    }
    assert!(full
        .set_key(key(MAX_KEYFRAMES as u64, 0.5, Ease::Linear))
        .is_err());
    full.set_key(key(0, 0.5, Ease::Linear)).unwrap();
    full.keys.push(key(MAX_KEYFRAMES as u64, 0.4, Ease::Linear));
    assert!(full.validate(u64::MAX).is_err());
}

#[test]
fn masks_cover_bbox_coordinates_and_roundtrip_without_losing_ease() {
    let mut mask = Mask {
        shape: MaskShape::Rectangle,
        width: 0.4,
        height: 0.4,
        feather: 0.5,
        ..Mask::default()
    };
    assert_eq!(mask.coverage(0.5, 0.5), 1.0);
    assert!((mask.coverage(0.35, 0.5) - 0.5).abs() < 0.0001);
    assert_eq!(mask.coverage(0.1, 0.5), 0.0);
    mask.shape = MaskShape::Ellipse;
    assert_eq!(mask.coverage(0.32, 0.32), 0.0);
    mask.invert = true;
    assert_eq!(mask.coverage(0.32, 0.32), 1.0);
    assert_eq!(mask.coverage(0.5, 0.5), 0.0);

    let fx = VisualFx {
        keys: vec![key(250, 0.8, Ease::Smooth)],
        mask: Some(mask),
    };
    let encoded = serde_json::to_string(&fx).unwrap();
    let decoded: VisualFx = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, fx);
    let missing: VisualFx = serde_json::from_str("{}").unwrap();
    assert_eq!(missing, VisualFx::default());

    mask.width = 0.0;
    assert!(mask.validate().is_err());
    mask.width = 0.4;
    mask.center_x = f32::INFINITY;
    assert!(mask.validate().is_err());
}
