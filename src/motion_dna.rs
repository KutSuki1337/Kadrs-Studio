//! Motion DNA plain-data profiles and local analyze/preset entry points.
//! No source paths, media bytes, arbitrary commands, or renderer expressions in a preset.
use crate::{
    media::MediaTools, model::Media, motion_dna_decode, motion_dna_fit, motion_dna_similarity_fit,
};
use anyhow::{ensure, Context, Result};
use serde::{
    de::{Error as _, IgnoredAny, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{
    fmt,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    marker::PhantomData,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

pub const PRESET_VERSION: u32 = 1;
pub const SIMILARITY_PRESET_VERSION: u32 = 2;
pub const SOURCE_CLOCK_PRESET_VERSION: u32 = 3;
pub const MAX_MOTION_SAMPLES: usize = 97;
pub const MAX_MOTION_MS: u32 = 8_000;
pub const MAX_MOTION_AXIS: f32 = 2.0;
pub const MAX_STRENGTH: f32 = 2.0;
pub const MAX_LOG2_ZOOM: f32 = 1.0;
pub const MAX_ROLL_DEG: f32 = 60.0;
const PRESET_FORMAT: &str = "kadrs.motion-dna";
const MAX_PRESET_BYTES: usize = 64 * 1024;
const MAX_SOURCE_TIME_BASE: u32 = i32::MAX as u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionQuality {
    /// The coordinate origin, not a measured sample.
    Anchor,
    Measured,
    Unreliable,
    Cut,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionSample {
    /// Display milliseconds: the old CFR grid, or rounded time since the
    /// first observed frame. Use MotionProfile::curve_tick for exact phase.
    pub at_ms: u32,
    /// Accumulated previous→current displacement as fractions of source axes.
    pub x: f32,
    pub y: f32,
    /// 0..=1 support of this pair. Anchor 1 by convention, not a measurement.
    pub confidence: f32,
    pub quality: MotionQuality,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionProfile {
    #[serde(deserialize_with = "read_samples")]
    pub samples: Vec<MotionSample>,
    #[serde(
        default,
        deserialize_with = "present_similarity",
        skip_serializing_if = "Option::is_none"
    )]
    pub similarity: Option<MotionSimilarity>,
}

/// V2 coefficients are aligned 1:1 with the base source times and evidence
/// labels. Axis switches never change the stored measured/authored values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionSimilarity {
    #[serde(deserialize_with = "read_samples")]
    pub samples: Vec<SimilaritySample>,
    pub translation_enabled: bool,
    pub zoom_enabled: bool,
    pub roll_enabled: bool,
    #[serde(
        default,
        deserialize_with = "present_source_clock",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_clock: Option<MotionSourceClock>,
}

/// Exact selected-frame timestamps in one decoder time base, without a
/// source path. first_pts is relative to the requested seek window, not the
/// original container's epoch. Curve ticks are relative to the first row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MotionSourceClock {
    pub time_base_num: u32,
    pub time_base_den: u32,
    pub first_pts: i64,
    pub ticks: Vec<u64>,
}

impl<'de> Deserialize<'de> for MotionSourceClock {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            time_base_num: u32,
            time_base_den: u32,
            first_pts: i64,
            #[serde(deserialize_with = "read_samples")]
            ticks: Vec<u64>,
        }
        let wire = Wire::deserialize(d)?;
        let clock = Self {
            time_base_num: wire.time_base_num,
            time_base_den: wire.time_base_den,
            first_pts: wire.first_pts,
            ticks: wire.ticks,
        };
        clock.validate_layout().map_err(D::Error::custom)?;
        Ok(clock)
    }
}

impl MotionSourceClock {
    pub(crate) fn from_observed_pts(num: u32, den: u32, pts: &[i64]) -> Result<Self> {
        ensure!(
            (2..=MAX_MOTION_SAMPLES).contains(&pts.len()),
            "Motion source clock requires 2 to {MAX_MOTION_SAMPLES} observed frames"
        );
        let first_pts = pts[0];
        ensure!(
            first_pts >= 0,
            "Motion source clock first PTS must be nonnegative"
        );
        let ticks = pts
            .iter()
            .map(|&pts| {
                pts.checked_sub(first_pts)
                    .and_then(|delta| u64::try_from(delta).ok())
                    .context("Observed motion PTS precedes its first frame or overflows")
            })
            .collect::<Result<Vec<_>>>()?;
        let clock = Self {
            time_base_num: num,
            time_base_den: den,
            first_pts,
            ticks,
        };
        clock.validate_layout()?;
        Ok(clock)
    }

    fn valid_time_base(&self) -> bool {
        (1..=MAX_SOURCE_TIME_BASE).contains(&self.time_base_num)
            && (1..=MAX_SOURCE_TIME_BASE).contains(&self.time_base_den)
    }

    fn validate_layout(&self) -> Result<()> {
        ensure!(
            self.valid_time_base(),
            "Motion source time base components must be positive signed-32-bit integers"
        );
        ensure!(
            (2..=MAX_MOTION_SAMPLES).contains(&self.ticks.len()),
            "Motion source clock requires 2 to {MAX_MOTION_SAMPLES} observed frames"
        );
        ensure!(
            self.first_pts >= 0,
            "Motion source clock first PTS must be nonnegative"
        );
        ensure!(
            self.ticks[0] == 0 && self.ticks.windows(2).all(|p| p[0] < p[1]),
            "Motion source ticks must start at zero and be strictly increasing"
        );
        let last = i64::try_from(*self.ticks.last().expect("nonempty clock"))
            .ok()
            .and_then(|tick| self.first_pts.checked_add(tick))
            .context("Motion source PTS sum overflows")?;
        ensure!(
            u128::from(last as u64) * u128::from(self.time_base_num) * 1000
                <= u128::from(MAX_MOTION_MS) * u128::from(self.time_base_den),
            "Motion source clock must fit the first {MAX_MOTION_MS} ms of its seek window"
        );
        Ok(())
    }

    /// Rounded half-up once, only for the stored/UI millisecond labels.
    /// A checked positive time base and an in-bounds row are required.
    pub(crate) fn display_ms(&self, index: usize) -> u32 {
        let den = u128::from(self.time_base_den);
        ((u128::from(self.ticks[index]) * u128::from(self.time_base_num) * 1000 + den / 2) / den)
            as u32
    }

    pub(crate) fn gap_at_most_ms(&self, left: usize, right: usize, limit: u32) -> bool {
        if left > right || !self.valid_time_base() {
            return false;
        }
        self.ticks
            .get(right)
            .zip(self.ticks.get(left))
            .and_then(|(&r, &l)| r.checked_sub(l))
            .is_some_and(|gap| {
                u128::from(gap) * u128::from(self.time_base_num) * 1000
                    <= u128::from(limit) * u128::from(self.time_base_den)
            })
    }
}

/// Accumulated log2-scale and screen-clockwise roll (image Y points down).
/// Actual transferred scale is exp2(log2_zoom * strength).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimilaritySample {
    #[serde(deserialize_with = "read_log2_zoom")]
    pub log2_zoom: f32,
    #[serde(deserialize_with = "read_roll")]
    pub roll_deg: f32,
}

fn present_similarity<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<MotionSimilarity>, D::Error> {
    MotionSimilarity::deserialize(d).map(Some)
}

fn present_source_clock<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<MotionSourceClock>, D::Error> {
    MotionSourceClock::deserialize(d).map(Some)
}

fn read_log2_zoom<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    read_bounded_axis(d, MAX_LOG2_ZOOM, "log2 zoom")
}

fn read_roll<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    read_bounded_axis(d, MAX_ROLL_DEG, "roll degrees")
}

fn read_bounded_axis<'de, D: Deserializer<'de>>(
    d: D,
    bound: f32,
    name: &str,
) -> Result<f32, D::Error> {
    let value = f64::deserialize(d)?;
    let limit = f64::from(bound);
    if !(-limit..=limit).contains(&value) {
        return Err(D::Error::custom(format!(
            "Motion similarity {name} must be finite and within ±{bound}"
        )));
    }
    Ok(value as f32)
}

fn read_samples<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Vec<T>, D::Error> {
    struct Samples<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Samples<T> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a motion sample array with at most {MAX_MOTION_SAMPLES} items"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            let hint = a.size_hint().unwrap_or(0);
            if hint > MAX_MOTION_SAMPLES {
                return Err(A::Error::invalid_length(hint, &self));
            }
            let mut result = Vec::with_capacity(hint);
            for _ in 0..MAX_MOTION_SAMPLES {
                match a.next_element()? {
                    Some(sample) => result.push(sample),
                    None => return Ok(result),
                }
            }
            if a.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::invalid_length(MAX_MOTION_SAMPLES + 1, &self));
            }
            Ok(result)
        }
    }
    d.deserialize_seq(Samples(PhantomData))
}

impl MotionProfile {
    pub fn source_clock(&self) -> Option<&MotionSourceClock> {
        self.similarity
            .as_ref()
            .and_then(|s| s.source_clock.as_ref())
    }

    /// Exact relative curve tick of a validated row. Old presets use their
    /// unchanged authored millisecond coordinates as ticks. Like indexing
    /// the profile rows, this requires an in-bounds index.
    pub fn curve_tick(&self, index: usize) -> u64 {
        self.source_clock().map_or_else(
            || u64::from(self.samples[index].at_ms),
            |clock| clock.ticks[index],
        )
    }

    /// Check a nonnegative interval against an exact millisecond limit,
    /// rather than subtracting rounded labels from observed-PTS profiles.
    pub fn gap_at_most_ms(&self, left: usize, right: usize, limit: u32) -> bool {
        if left > right || right >= self.samples.len() {
            return false;
        }
        if let Some(clock) = self.source_clock() {
            clock.gap_at_most_ms(left, right, limit)
        } else {
            self.samples[right]
                .at_ms
                .checked_sub(self.samples[left].at_ms)
                .is_some_and(|delta| delta <= limit)
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (2..=MAX_MOTION_SAMPLES).contains(&self.samples.len()),
            "Motion profile requires 2 to {MAX_MOTION_SAMPLES} samples"
        );
        let zero = self.samples[0];
        ensure!(
            zero.at_ms == 0
                && zero.x == 0.0
                && zero.y == 0.0
                && zero.confidence == 1.0
                && zero.quality == MotionQuality::Anchor,
            "Motion profile must begin with a fixed zero anchor"
        );
        ensure!(
            self.samples.last().unwrap().at_ms <= MAX_MOTION_MS
                && self.samples.windows(2).all(|p| p[0].at_ms < p[1].at_ms),
            "Motion profile times must increase strictly within {MAX_MOTION_MS} ms"
        );
        for p in &self.samples[1..] {
            ensure!(
                p.quality != MotionQuality::Anchor,
                "Only the first motion sample can be an anchor"
            );
            ensure!(
                (-MAX_MOTION_AXIS..=MAX_MOTION_AXIS).contains(&p.x)
                    && (-MAX_MOTION_AXIS..=MAX_MOTION_AXIS).contains(&p.y),
                "Motion offset at {} ms must be finite and within ±{MAX_MOTION_AXIS} source axis lengths",
                p.at_ms
            );
            ensure!(
                (0.0..=1.0).contains(&p.confidence)
                    && (p.quality == MotionQuality::Measured || p.confidence == 0.0),
                "Invalid motion confidence at {} ms",
                p.at_ms
            );
        }
        if let Some(similarity) = &self.similarity {
            ensure!(
                similarity.samples.len() == self.samples.len(),
                "Motion similarity must have one zoom/roll sample per source sample"
            );
            let anchor = similarity.samples[0];
            ensure!(
                anchor.log2_zoom == 0.0 && anchor.roll_deg == 0.0,
                "Motion similarity must begin at zero zoom and roll"
            );
            for (base, value) in self.samples.iter().zip(&similarity.samples) {
                ensure!(
                    (-MAX_LOG2_ZOOM..=MAX_LOG2_ZOOM).contains(&value.log2_zoom)
                        && (-MAX_ROLL_DEG..=MAX_ROLL_DEG).contains(&value.roll_deg),
                    "Invalid motion similarity at {} ms: log2 zoom ±{MAX_LOG2_ZOOM}, roll ±{MAX_ROLL_DEG}°",
                    base.at_ms
                );
            }
            if let Some(clock) = &similarity.source_clock {
                clock.validate_layout()?;
                ensure!(
                    clock.ticks.len() == self.samples.len(),
                    "Motion source clock must have one exact tick per motion sample"
                );
                for (i, row) in self.samples.iter().enumerate() {
                    ensure!(
                        row.at_ms == clock.display_ms(i),
                        "Motion sample {} display time does not match its exact source PTS",
                        i + 1
                    );
                }
            }
        }
        Ok(())
    }

    pub fn has_measurement(&self) -> bool {
        self.samples.iter().any(|sample| {
            sample.quality == MotionQuality::Measured
                && (self.similarity.is_none() || sample.confidence > 0.0)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionBinding {
    pub profile: MotionProfile,
    /// 1 = exchange equal normalized active-axis motion, not equal source pixel counts.
    pub strength: f32,
}

impl MotionBinding {
    pub fn validate(&self) -> Result<()> {
        self.profile.validate()?;
        ensure!(
            self.profile.has_measurement(),
            "No motion pair was measured reliably; choose a different reference range"
        );
        ensure!(
            (0.0..=MAX_STRENGTH).contains(&self.strength),
            "Motion amount must be finite and between 0 and 200 percent"
        );
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        if self.strength <= 0.0 || !self.strength.is_finite() {
            return false;
        }
        let similarity = self.profile.similarity.as_ref();
        let translation = similarity.is_none_or(|s| s.translation_enabled)
            && self
                .profile
                .samples
                .iter()
                .any(|p| p.x != 0.0 || p.y != 0.0);
        translation
            || similarity.is_some_and(|s| {
                s.samples.iter().any(|p| {
                    (s.zoom_enabled && p.log2_zoom != 0.0) || (s.roll_enabled && p.roll_deg != 0.0)
                })
            })
    }
}

pub fn analyze(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    let frames = motion_dna_decode::decode_motion(tools, media, start_ms, duration_ms, cancel)?;
    let result = motion_dna_fit::fit(&frames, cancel)?;
    result
        .validate()
        .context("Motion analysis returned an invalid profile")?;
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    Ok(result)
}

/// Analyze an aspect-preserving square-pixel source rectangle for V2.
pub fn analyze_similarity(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    let frames =
        motion_dna_decode::decode_motion_similarity(tools, media, start_ms, duration_ms, cancel)?;
    let result = motion_dna_similarity_fit::fit(&frames, cancel)?;
    ensure!(
        result.similarity.is_some(),
        "Similarity analysis returned no typed V2 data"
    );
    result
        .validate()
        .context("Motion similarity analysis returned an invalid profile")?;
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    Ok(result)
}

/// Analyze only genuine selected pictures with their observed rational PTS.
/// Explicitly separate from the unchanged historical CFR analysis API.
pub fn analyze_similarity_pts(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    Ok(analyze_similarity_pts_with_extent(tools, media, start_ms, duration_ms, cancel)?.0)
}

/// Return the observed profile and the actual square-pixel grayscale
/// [width, height] from the same decode, after SAR and display rotation.
/// The extent describes this measurement only; it is not preset metadata.
pub fn analyze_similarity_pts_with_extent(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<(MotionProfile, [u32; 2])> {
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    let frames = motion_dna_decode::decode_motion_similarity_pts(
        tools,
        media,
        start_ms,
        duration_ms,
        cancel,
    )?;
    let result = motion_dna_similarity_fit::fit_pts(&frames, cancel)?;
    ensure!(
        result.source_clock().is_some(),
        "Motion similarity analysis returned no observed source clock"
    );
    result
        .validate()
        .context("Observed Motion similarity returned an invalid profile")?;
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    Ok((result, [frames.decoded.width, frames.decoded.height]))
}

/// Opt-in local measurement against the textured frame perimeter. Only
/// measured motion survives as a v3 profile; this is not segmentation.
/// The legacy whole-frame analyzers above do not use this fitter or gate.
pub fn analyze_similarity_background_pts(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    Ok(
        analyze_similarity_background_pts_with_extent(tools, media, start_ms, duration_ms, cancel)?
            .0,
    )
}

/// Return the perimeter profile and the same decode's [width, height] in
/// square pixels. Only an analysis that passes the existing support gate
/// also returns its extent.
pub fn analyze_similarity_background_pts_with_extent(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    cancel: &AtomicBool,
) -> Result<(MotionProfile, [u32; 2])> {
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    let frames = motion_dna_decode::decode_motion_similarity_pts(
        tools,
        media,
        start_ms,
        duration_ms,
        cancel,
    )?;
    let result = motion_dna_similarity_fit::fit_background_pts(&frames, cancel)?;
    ensure!(
        result.source_clock().is_some(),
        "Background Motion DNA returned no observed source clock"
    );
    result
        .validate()
        .context("Background Motion DNA returned an invalid profile")?;
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    check_background_coverage(&result.samples)?;
    Ok((result, [frames.decoded.width, frames.decoded.height]))
}

fn check_background_coverage(samples: &[MotionSample]) -> Result<()> {
    // Count only non-anchor observations with actual perimeter support.
    // A measurable zero is evidence; a blind hold/cut is not.
    let pairs = samples.len().saturating_sub(1);
    let supported = samples
        .iter()
        .skip(1)
        .filter(|p| p.quality == MotionQuality::Measured && p.confidence > 0.0)
        .count();
    ensure!(
        supported >= 3 && supported >= pairs.div_ceil(2),
        "Недостаточно согласованных краёв: подтверждено {supported} из {pairs} пар. Выберите более текстурный фрагмент или обычный анализ."
    );
    Ok(())
}

fn preset_version(profile: &MotionProfile) -> u32 {
    if profile.source_clock().is_some() {
        SOURCE_CLOCK_PRESET_VERSION
    } else if profile.similarity.is_some() {
        SIMILARITY_PRESET_VERSION
    } else {
        PRESET_VERSION
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<P> {
    format: String,
    version: u32,
    profile: P,
}

/// Read a bounded, plain-data preset. Bad or newer data never replaces the UI's current profile.
pub fn read(path: &Path) -> Result<MotionProfile> {
    check_extension(path)?;
    let data = fs::symlink_metadata(path).context("Cannot inspect the .kmotion preset")?;
    ensure!(
        data.is_file() && data.len() <= MAX_PRESET_BYTES as u64,
        "Expected a regular .kmotion file no more than 64 KiB"
    );
    let file = File::open(path).context("Cannot open the .kmotion preset")?;
    let mut bytes = vec![];
    BufReader::new(file)
        .take(MAX_PRESET_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("Cannot read the .kmotion preset")?;
    ensure!(
        bytes.len() <= MAX_PRESET_BYTES,
        "Motion preset exceeds 64 KiB"
    );
    let envelope: Envelope<MotionProfile> =
        serde_json::from_slice(&bytes).context("Invalid .kmotion preset JSON")?;
    ensure!(
        envelope.format == PRESET_FORMAT,
        "This is not a Kadrs Motion DNA preset"
    );
    let required = preset_version(&envelope.profile);
    ensure!(
        envelope.version == required,
        "Unsupported .kmotion version {} for this profile; expected version {required}",
        envelope.version
    );
    envelope.profile.validate()?;
    Ok(envelope.profile)
}

/// Publish a new .kmotion preset or fail without touching an existing file.
pub fn write_new(path: &Path, profile: &MotionProfile) -> Result<()> {
    check_extension(path)?;
    profile.validate()?;
    let path = std::path::absolute(path).context("Invalid motion preset location")?;
    let parent = path
        .parent()
        .context("Motion preset needs a parent folder")?;
    let body = serde_json::to_vec_pretty(&Envelope {
        format: PRESET_FORMAT.into(),
        version: preset_version(profile),
        profile,
    })
    .context("Cannot encode motion preset")?;
    ensure!(
        body.len() < MAX_PRESET_BYTES,
        "Motion preset exceeds 64 KiB"
    );
    let mut temp = tempfile::NamedTempFile::new_in(parent).context("Cannot stage motion preset")?;
    {
        let mut out = BufWriter::new(temp.as_file_mut());
        out.write_all(&body)?;
        out.write_all(b"\n")?;
        out.flush().context("Cannot flush motion preset")?;
    }
    temp.as_file()
        .sync_all()
        .context("Cannot sync motion preset")?;
    temp.persist_noclobber(&path).with_context(|| {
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
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kmotion")),
        "Expected a .kmotion preset"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> MotionProfile {
        MotionProfile {
            similarity: None,
            samples: vec![
                MotionSample {
                    at_ms: 0,
                    x: 0.0,
                    y: 0.0,
                    confidence: 1.0,
                    quality: MotionQuality::Anchor,
                },
                MotionSample {
                    at_ms: 83,
                    x: -0.2,
                    y: 0.12,
                    confidence: 0.76,
                    quality: MotionQuality::Measured,
                },
                MotionSample {
                    at_ms: 167,
                    x: -0.2,
                    y: 0.12,
                    confidence: 0.0,
                    quality: MotionQuality::Cut,
                },
            ],
        }
    }

    #[test]
    fn background_gate_counts_pairs_and_treats_measured_zero_as_evidence() {
        let orig = profile();
        let anchor = orig.samples[0];
        let good = MotionSample {
            x: 0.0,
            y: 0.0,
            ..orig.samples[1]
        };
        let rejected = MotionSample {
            quality: MotionQuality::Unreliable,
            ..orig.samples[2]
        };
        let no_confidence = MotionSample {
            confidence: 0.0,
            ..good
        };
        assert!(check_background_coverage(&[anchor, good, good]).is_err());
        assert!(check_background_coverage(&[
            anchor, good, good, good, rejected, rejected, rejected
        ])
        .is_ok());
        assert!(check_background_coverage(&[
            anchor,
            good,
            good,
            good,
            rejected,
            rejected,
            rejected,
            no_confidence
        ])
        .is_err());
        assert!(check_background_coverage(&[anchor, rejected, no_confidence, rejected]).is_err());
    }

    #[test]
    fn versioned_preset_is_portable_exclusive_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("Движение.KMOTION");
        let orig = profile();
        write_new(&p, &orig).unwrap();
        assert_eq!(read(&p).unwrap(), orig);
        let bytes = fs::read(&p).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["format"], PRESET_FORMAT);
        assert_eq!(parsed["version"], PRESET_VERSION);
        assert!(write_new(&p, &orig).is_err());
        assert_eq!(fs::read(&p).unwrap(), bytes);
        assert!(read(&dir.path().join("Движение.json")).is_err());
    }

    #[test]
    fn rejects_unknown_extra_fields_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("invalid.kmotion");
        let mut document =
            serde_json::json!({"format":PRESET_FORMAT,"version":2,"profile":profile()});
        fs::write(&p, document.to_string()).unwrap();
        assert!(format!("{:#}", read(&p).unwrap_err()).contains("Unsupported"));
        document["version"] = 1.into();
        document["profile"]["source_path"] = "/outside/data".into();
        fs::write(&p, document.to_string()).unwrap();
        assert!(read(&p).is_err());
        fs::write(&p, vec![b' '; MAX_PRESET_BYTES + 1]).unwrap();
        assert!(read(&p).is_err());
    }

    #[test]
    fn profile_validation_rejects_nonfinite_duplicate_times_missing_evidence_and_bad_strength() {
        let mut cut = profile();
        let mut baseline = MotionBinding {
            profile: cut.clone(),
            strength: 1.0,
        };
        assert!(baseline.validate().is_ok());
        assert!(baseline.is_active());
        baseline.strength = 0.0;
        assert!(baseline.validate().is_ok());
        assert!(!baseline.is_active());
        baseline.strength = f32::NAN;
        assert!(baseline.validate().is_err());
        cut.samples[1].x = f32::INFINITY;
        assert!(cut.validate().is_err());
        cut = profile();
        cut.samples[2].at_ms = 83;
        assert!(cut.validate().is_err());
        cut = profile();
        cut.samples[1].quality = MotionQuality::Unreliable;
        cut.samples[1].confidence = 0.0;
        assert!(cut.validate().is_ok());
        assert!(!cut.has_measurement());
        assert!(MotionBinding {
            profile: cut,
            strength: 1.0
        }
        .validate()
        .is_err());
    }
}
