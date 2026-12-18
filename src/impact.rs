//! Kadrs Impact V1: authored pulse markers on the 48 kHz project clock.
//!
//! The marker is the peak, not the beginning. Attack anticipates it, hold
//! sustains the peak, and decay returns linearly to zero. This module never
//! extends a timeline; renderers ignore markers with peaks outside authored
//! content and evaluate all other pulses only inside that content. A preset
//! carries one reusable shape, never a marker ID or peak time.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

pub const IMPACT_SAMPLE_RATE: u32 = 48_000;
pub const MAX_IMPACT_PULSES: usize = 16;
pub const MAX_IMPACT_SPAN_SAMPLES: u32 = IMPACT_SAMPLE_RATE * 10;
/// Exclusive last possible active sample, exactly 24 hours on the authored clock.
pub const MAX_IMPACT_SAMPLE: u64 = 24 * 60 * 60 * IMPACT_SAMPLE_RATE as u64;
pub const IMPACT_PRESET_VERSION: u32 = 1;
const PRESET_FORMAT: &str = "kadrs.impact";
const MAX_PRESET_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImpactPulse {
    pub id: u64,
    pub peak_sample: u64,
    pub attack_samples: u32,
    pub hold_samples: u32,
    pub decay_samples: u32,
    pub intensity: f32,
    pub flash: f32,
    pub duck: f32,
}

/// The exact portable shape of one Impact pulse. Changing the time or ID of a
/// pulse has no effect on a saved preset. Sample lengths are always at 48 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImpactPreset {
    pub attack_samples: u32,
    pub hold_samples: u32,
    pub decay_samples: u32,
    pub intensity: f32,
    pub flash: f32,
    pub duck: f32,
}

/// Three original Flash + Ducking starting points, editable after application.
/// The strongest visual and strongest audio variant are intentionally different.
pub const BUILTIN_IMPACT_PRESETS: [(&str, ImpactPreset); 3] = [
    (
        "Лёгкая вспышка",
        ImpactPreset {
            attack_samples: 192,  // 4 ms
            hold_samples: 288,    // 6 ms
            decay_samples: 4_416, // 92 ms
            intensity: 0.70,
            flash: 0.38,
            duck: 0.14,
        },
    ),
    (
        "Чёткий акцент",
        ImpactPreset {
            attack_samples: 528,  // 11 ms
            hold_samples: 672,    // 14 ms
            decay_samples: 8_640, // 180 ms
            intensity: 0.86,
            flash: 0.68,
            duck: 0.34,
        },
    ),
    (
        "Глубокий удар",
        ImpactPreset {
            attack_samples: 1_152, // 24 ms
            hold_samples: 2_016,   // 42 ms
            decay_samples: 13_920, // 290 ms
            intensity: 0.80,
            flash: 0.27,
            duck: 0.62,
        },
    ),
];

impl Default for ImpactPreset {
    fn default() -> Self {
        BUILTIN_IMPACT_PRESETS[1].1
    }
}

impl ImpactPreset {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.attack_samples <= MAX_IMPACT_SPAN_SAMPLES,
            "Impact attack must be between 0 and 10 seconds"
        );
        ensure!(
            self.hold_samples <= MAX_IMPACT_SPAN_SAMPLES,
            "Impact hold must be between 0 and 10 seconds"
        );
        ensure!(
            (1..=MAX_IMPACT_SPAN_SAMPLES).contains(&self.decay_samples),
            "Impact decay must be between one sample and 10 seconds"
        );
        for (name, value) in [
            ("intensity", self.intensity),
            ("flash", self.flash),
            ("duck", self.duck),
        ] {
            ensure!(
                value.is_finite() && (0.0..=1.0).contains(&value),
                "Impact {name} must be finite and between 0 and 1"
            );
        }
        Ok(())
    }
}

impl ImpactPulse {
    pub fn from_preset(id: u64, peak_sample: u64, preset: ImpactPreset) -> Result<Self> {
        let pulse = Self {
            id,
            peak_sample,
            attack_samples: preset.attack_samples,
            hold_samples: preset.hold_samples,
            decay_samples: preset.decay_samples,
            intensity: preset.intensity,
            flash: preset.flash,
            duck: preset.duck,
        };
        pulse.validate()?;
        Ok(pulse)
    }

    pub fn preset(&self) -> ImpactPreset {
        ImpactPreset {
            attack_samples: self.attack_samples,
            hold_samples: self.hold_samples,
            decay_samples: self.decay_samples,
            intensity: self.intensity,
            flash: self.flash,
            duck: self.duck,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.id != 0, "Impact marker ID cannot be zero");
        self.preset().validate()?;
        let tail = u64::from(self.hold_samples) + u64::from(self.decay_samples);
        ensure!(
            self.peak_sample
                .checked_add(tail)
                .is_some_and(|end| end <= MAX_IMPACT_SAMPLE),
            "Impact peak and decay end must be within the first 24 hours"
        );
        Ok(())
    }

    /// Raw envelope shape in [0, 1], before intensity and effect depths.
    /// A renderer samples audio at integer sample indices and maps output
    /// video frame times to this exact clock. Attack starts at zero; both
    /// peak and the first decay point (at end of hold) are full amplitude.
    /// At the end of decay the weight is zero. An attack crossing the project
    /// start loses its earlier part instead of changing its slope. An invalid
    /// pulse or sample position is defensively inactive.
    pub fn weight_at_sample(&self, sample: f64) -> f64 {
        if !sample.is_finite() || sample < 0.0 || self.validate().is_err() {
            return 0.0;
        }
        let peak = self.peak_sample as f64;
        let hold_end = peak + f64::from(self.hold_samples);
        if sample < peak {
            let distance = peak - sample;
            let attack = f64::from(self.attack_samples);
            if distance >= attack {
                0.0
            } else {
                1.0 - distance / attack
            }
        } else if sample <= hold_end {
            1.0
        } else {
            let decay = f64::from(self.decay_samples);
            let end = hold_end + decay;
            if sample >= end {
                0.0
            } else {
                (end - sample) / decay
            }
        }
    }

    /// `(flash mix, attenuate-by duck)` after applying intensity. A duck value
    /// of 0.25 would attenuate the sample by 25% (gain 0.75).
    pub fn effect_at_sample(&self, sample: f64) -> (f32, f32) {
        let weight = self.weight_at_sample(sample);
        if weight == 0.0 || self.intensity == 0.0 {
            return (0.0, 0.0);
        }
        let intensity = f64::from(self.intensity) * weight;
        (
            (intensity * f64::from(self.flash)) as f32,
            (intensity * f64::from(self.duck)) as f32,
        )
    }
}

/// Validate project-wide shape, time and identity without changing marker order.
pub fn validate_pulses(pulses: &[ImpactPulse]) -> Result<()> {
    ensure!(
        pulses.len() <= MAX_IMPACT_PULSES,
        "Impact supports at most {MAX_IMPACT_PULSES} markers per project"
    );
    for (i, pulse) in pulses.iter().enumerate() {
        pulse
            .validate()
            .with_context(|| format!("Invalid Impact marker {}", i + 1))?;
        ensure!(
            !pulses[..i].iter().any(|previous| previous.id == pulse.id),
            "Impact marker ID {} is repeated",
            pulse.id
        );
    }
    Ok(())
}

/// Combine validated pulses per channel by maximum, not by summing or choosing
/// one winning marker. Pass only markers active in the authored canvas.
pub fn effects_at_sample(pulses: &[ImpactPulse], sample: f64) -> (f32, f32) {
    pulses
        .iter()
        .fold((0.0, 0.0), |(max_flash, max_duck), pulse| {
            let (flash, duck) = pulse.effect_at_sample(sample);
            (f32::max(max_flash, flash), f32::max(max_duck, duck))
        })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    format: String,
    version: u32,
    shape: T,
}

/// Read exactly one bounded, versioned `.kimpact` shape. Unknown fields,
/// including marker IDs, peak time, paths and media, are rejected.
pub fn read_preset(path: &Path) -> Result<ImpactPreset> {
    check_extension(path)?;
    let metadata = fs::symlink_metadata(path).context("Cannot inspect the .kimpact preset")?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_PRESET_BYTES as u64,
        "Expected a regular .kimpact file no more than 4 KiB"
    );
    let mut bytes = Vec::new();
    File::open(path)
        .context("Cannot open the .kimpact preset")?
        .take(MAX_PRESET_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("Cannot read the .kimpact preset")?;
    ensure!(
        bytes.len() <= MAX_PRESET_BYTES,
        "Impact preset exceeds 4 KiB"
    );
    let file: Envelope<ImpactPreset> =
        serde_json::from_slice(&bytes).context("Invalid .kimpact preset JSON")?;
    ensure!(
        file.format == PRESET_FORMAT,
        "This is not a Kadrs Impact preset"
    );
    ensure!(
        file.version == IMPACT_PRESET_VERSION,
        "Unsupported .kimpact version {}; supported version is {IMPACT_PRESET_VERSION}",
        file.version
    );
    file.shape.validate()?;
    Ok(file.shape)
}

/// Stage in the output directory and atomically publish a new preset. Never
/// overwrite an existing file, including when another writer wins the race.
pub fn write_preset_new(path: &Path, preset: &ImpactPreset) -> Result<()> {
    check_extension(path)?;
    preset.validate()?;
    let path = std::path::absolute(path).context("Invalid Impact preset path")?;
    let parent = path
        .parent()
        .context("Impact preset needs a parent folder")?;
    let mut body = serde_json::to_vec_pretty(&Envelope {
        format: PRESET_FORMAT.to_owned(),
        version: IMPACT_PRESET_VERSION,
        shape: preset,
    })
    .context("Cannot encode Impact preset")?;
    body.push(b'\n');
    ensure!(
        body.len() <= MAX_PRESET_BYTES,
        "Impact preset exceeds 4 KiB"
    );
    let mut staged =
        tempfile::NamedTempFile::new_in(parent).context("Cannot stage Impact preset")?;
    staged
        .write_all(&body)
        .context("Cannot write Impact preset")?;
    staged
        .as_file()
        .sync_all()
        .context("Cannot sync Impact preset")?;
    staged.persist_noclobber(&path).with_context(|| {
        format!(
            "Cannot publish {} without replacing an existing file",
            path.display()
        )
    })?;
    Ok(())
}

fn check_extension(path: &Path) -> Result<()> {
    ensure!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kimpact")),
        "Expected a .kimpact preset"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape() -> ImpactPreset {
        ImpactPreset {
            attack_samples: 480,
            hold_samples: 240,
            decay_samples: 960,
            intensity: 0.5,
            flash: 0.75,
            duck: 0.5,
        }
    }

    #[test]
    fn attack_hold_decay_and_fractional_sample_boundaries() {
        let pulse = ImpactPulse::from_preset(1, 4_800, shape()).unwrap();
        for (at, expected) in [
            (4_319.5, (0.0, 0.0)),
            (4_320.0, (0.0, 0.0)),
            (4_560.0, (0.1875, 0.125)),
            (4_800.0, (0.375, 0.25)),
            (5_039.5, (0.375, 0.25)),
            (5_040.0, (0.375, 0.25)),
            (5_280.0, (0.28125, 0.1875)),
            (5_520.0, (0.1875, 0.125)),
            (6_000.0, (0.0, 0.0)),
            (6_100.0, (0.0, 0.0)),
        ] {
            assert_eq!(pulse.effect_at_sample(at), expected, "at {at}");
        }
        assert!(pulse.effect_at_sample(4_320.5).0 > 0.0);
        assert!(pulse.effect_at_sample(5_999.5).0 > 0.0);
        for at in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(pulse.effect_at_sample(at), (0.0, 0.0));
        }
        // 0.100 s is a video sample at 60 and 120 fps, and the same audio
        // sample; no frame rate is stored in this marker or its presets.
        for (frame, fps) in [(6.0, 60.0), (12.0, 120.0)] {
            assert_eq!(
                pulse.effect_at_sample(frame * f64::from(IMPACT_SAMPLE_RATE) / fps),
                (0.375, 0.25)
            );
        }
    }

    #[test]
    fn zero_attack_hold_and_clipped_left_side_are_exact() {
        let mut preset = shape();
        preset.attack_samples = 0;
        preset.hold_samples = 0;
        preset.decay_samples = 2;
        let step = ImpactPulse::from_preset(1, 2, preset).unwrap();
        assert_eq!(step.effect_at_sample(1.999), (0.0, 0.0));
        assert_eq!(step.effect_at_sample(2.0), (0.375, 0.25));
        assert_eq!(step.effect_at_sample(3.0), (0.1875, 0.125));
        assert_eq!(step.effect_at_sample(4.0), (0.0, 0.0));
        // An attack that started -240 samples ago is already half-complete at 0.
        let clipped = ImpactPulse::from_preset(2, 240, shape()).unwrap();
        assert_eq!(clipped.effect_at_sample(-0.5), (0.0, 0.0));
        assert_eq!(clipped.effect_at_sample(0.0), (0.1875, 0.125));
    }

    #[test]
    fn simultaneous_channels_max_separately_and_do_not_clip() {
        let a = ImpactPulse::from_preset(
            1,
            100,
            ImpactPreset {
                intensity: 0.75,
                flash: 1.0,
                duck: 0.125,
                ..shape()
            },
        )
        .unwrap();
        let b = ImpactPulse::from_preset(
            2,
            100,
            ImpactPreset {
                intensity: 0.875,
                flash: 0.125,
                duck: 1.0,
                ..shape()
            },
        )
        .unwrap();
        assert_eq!(effects_at_sample(&[a, b], 100.0), (0.75, 0.875));
        assert_eq!(effects_at_sample(&[b, a], 100.0), (0.75, 0.875));
        assert_eq!(effects_at_sample(&[], 100.0), (0.0, 0.0));
    }

    #[test]
    fn project_counts_unique_ids_and_bounds_are_strict() {
        let mut pulses: Vec<_> = (1..=MAX_IMPACT_PULSES as u64)
            .map(|id| ImpactPulse::from_preset(id, 1_000 + id, shape()).unwrap())
            .collect();
        validate_pulses(&pulses).unwrap();
        pulses.push(ImpactPulse {
            id: 20,
            ..pulses[0]
        });
        assert!(validate_pulses(&pulses).is_err());
        pulses.pop();
        pulses[1].id = pulses[0].id;
        assert!(validate_pulses(&pulses).is_err());
        assert!(ImpactPulse::from_preset(0, 1, shape()).is_err());
        let exact_end = MAX_IMPACT_SAMPLE - u64::from(shape().hold_samples + shape().decay_samples);
        assert!(ImpactPulse::from_preset(1, exact_end, shape()).is_ok());
        for later in [exact_end + 1, MAX_IMPACT_SAMPLE, u64::MAX] {
            assert!(ImpactPulse::from_preset(1, later, shape()).is_err());
        }
        for invalid in [
            ImpactPreset {
                intensity: f32::NAN,
                ..shape()
            },
            ImpactPreset {
                flash: f32::INFINITY,
                ..shape()
            },
            ImpactPreset {
                duck: -0.01,
                ..shape()
            },
            ImpactPreset {
                intensity: 1.1,
                ..shape()
            },
            ImpactPreset {
                decay_samples: 0,
                ..shape()
            },
            ImpactPreset {
                attack_samples: MAX_IMPACT_SPAN_SAMPLES + 1,
                ..shape()
            },
            ImpactPreset {
                hold_samples: MAX_IMPACT_SPAN_SAMPLES + 1,
                ..shape()
            },
            ImpactPreset {
                decay_samples: MAX_IMPACT_SPAN_SAMPLES + 1,
                ..shape()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
        let zero = ImpactPulse::from_preset(
            1,
            200,
            ImpactPreset {
                intensity: 0.0,
                ..shape()
            },
        )
        .unwrap();
        assert_eq!(zero.weight_at_sample(200.0), 1.0);
        assert_eq!(zero.effect_at_sample(200.0), (0.0, 0.0));
    }

    #[test]
    fn builtins_are_three_distinct_valid_flash_and_duck_shapes() {
        for (i, (name, preset)) in BUILTIN_IMPACT_PRESETS.iter().enumerate() {
            assert!(!name.trim().is_empty());
            assert!(preset.flash > 0.0 && preset.duck > 0.0);
            assert!(BUILTIN_IMPACT_PRESETS[..i]
                .iter()
                .all(|(other_name, other_shape)| other_name != name && other_shape != preset));
            let marker = ImpactPulse::from_preset((i + 1) as u64, 48_000, *preset).unwrap();
            assert_eq!(marker.preset(), *preset);
        }
    }

    #[test]
    fn portable_v1_and_noclobber_are_exact() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Акцент #1.KIMPACT");
        let stored = ImpactPreset {
            intensity: f32::from_bits(0x3f7f_ffff),
            duck: f32::from_bits(0x3eaa_aaab),
            flash: f32::from_bits(1),
            ..shape()
        };
        let at_a = ImpactPulse::from_preset(9, 48_000, stored).unwrap();
        write_preset_new(&file, &at_a.preset()).unwrap();
        let body = fs::read(&file).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["format"], PRESET_FORMAT);
        assert_eq!(json["version"], IMPACT_PRESET_VERSION);
        assert_eq!(json.as_object().unwrap().len(), 3);
        assert_eq!(json["shape"].as_object().unwrap().len(), 6);
        let at_b = ImpactPulse::from_preset(1, 96_000, read_preset(&file).unwrap()).unwrap();
        assert_eq!(at_b.preset(), at_a.preset());
        assert_ne!(at_b.id, at_a.id);
        assert_ne!(at_b.peak_sample, at_a.peak_sample);
        assert!(write_preset_new(&file, &ImpactPreset::default()).is_err());
        assert_eq!(fs::read(&file).unwrap(), body);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn malformed_future_oversize_and_metadata_presets_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.kimpact");
        let mut json = serde_json::json!({"format":PRESET_FORMAT,"version":2,"shape":shape()});
        fs::write(&file, json.to_string()).unwrap();
        assert!(format!("{:#}", read_preset(&file).unwrap_err()).contains("Unsupported"));
        json["version"] = serde_json::json!(1);
        json["shape"]["peak_sample"] = serde_json::json!(48_000);
        fs::write(&file, json.to_string()).unwrap();
        assert!(read_preset(&file).is_err());
        json["shape"] = serde_json::json!(shape());
        json["path"] = serde_json::json!("other.mp4");
        fs::write(&file, json.to_string()).unwrap();
        assert!(read_preset(&file).is_err());
        json.as_object_mut().unwrap().remove("path");
        json["shape"]["intensity"] = serde_json::json!(2);
        fs::write(&file, json.to_string()).unwrap();
        assert!(read_preset(&file).is_err());
        fs::write(&file, vec![b' '; MAX_PRESET_BYTES + 1]).unwrap();
        assert!(read_preset(&file).is_err());
        assert!(read_preset(&dir.path().join("test.json")).is_err());
    }
}
