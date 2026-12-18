use kadrs::grade::{
    ColorGrade, BRIGHTNESS_MAX, BRIGHTNESS_MIN, CONTRAST_MAX, CONTRAST_MIN, GAMMA_MAX, GAMMA_MIN,
    SATURATION_MAX, SATURATION_MIN,
};

#[test]
fn identity_is_default_and_partial_json_only_changes_explicit_controls() {
    let identity = ColorGrade {
        brightness: 0.0,
        contrast: 1.0,
        saturation: 1.0,
        gamma: 1.0,
    };
    assert_eq!(ColorGrade::default(), identity);
    assert!(identity.is_identity());
    assert!(identity.validate().is_ok());
    let partial: ColorGrade = serde_json::from_str("{\"saturation\":0.0}").unwrap();
    assert_eq!(
        partial,
        ColorGrade {
            saturation: 0.0,
            ..identity
        }
    );
    assert!(!partial.is_identity());
    partial.validate().unwrap();
    let defaults: ColorGrade = serde_json::from_str("{}").unwrap();
    assert_eq!(identity, defaults);
}

#[test]
fn boundaries_are_inclusive_and_grade_roundtrips_exactly() {
    for grade in [
        ColorGrade {
            brightness: BRIGHTNESS_MIN,
            contrast: CONTRAST_MIN,
            saturation: SATURATION_MIN,
            gamma: GAMMA_MIN,
        },
        ColorGrade {
            brightness: BRIGHTNESS_MAX,
            contrast: CONTRAST_MAX,
            saturation: SATURATION_MAX,
            gamma: GAMMA_MAX,
        },
        ColorGrade {
            brightness: 0.17,
            contrast: 0.72,
            saturation: 1.42,
            gamma: 1.63,
        },
    ] {
        grade.validate().unwrap();
        let encoded = serde_json::to_string(&grade).unwrap();
        let decoded: ColorGrade = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, grade);
    }
}

#[test]
fn invalid_saved_values_are_rejected_not_silently_normalized() {
    let base = ColorGrade::default();
    for invalid in [
        ColorGrade {
            brightness: f32::NAN,
            ..base
        },
        ColorGrade {
            brightness: BRIGHTNESS_MAX + 0.001,
            ..base
        },
        ColorGrade {
            contrast: CONTRAST_MIN - 0.001,
            ..base
        },
        ColorGrade {
            saturation: SATURATION_MAX + 0.001,
            ..base
        },
        ColorGrade {
            gamma: GAMMA_MIN - 0.001,
            ..base
        },
        ColorGrade {
            gamma: f32::INFINITY,
            ..base
        },
    ] {
        assert!(!invalid.is_identity());
        assert!(invalid.validate().is_err(), "{invalid:?}");
    }
    let from_disk: ColorGrade = serde_json::from_str("{\"brightness\":0.57}").unwrap();
    assert!(from_disk.validate().is_err());
}
