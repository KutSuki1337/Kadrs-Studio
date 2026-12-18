//! Impact V2: explicit local presets and an immutable Review/Apply plan over
//! already authored Rhythm markers. Every time here is an integer 48 kHz
//! programme sample, not a frame number or rounded UI millisecond.

use crate::{
    impact::{
        self, ImpactPreset, ImpactPulse, IMPACT_PRESET_VERSION, IMPACT_SAMPLE_RATE,
        MAX_IMPACT_PULSES, MAX_IMPACT_SAMPLE,
    },
    impact_duck_offset::ImpactDuckOffset,
    motion_impact::{motion_acceleration_peaks, visible_motion_span, MotionPeak},
    timeline::{Timeline, TrackKind},
    track_locks::Lane,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{Read, Write},
    path::Path,
};

const PRESET_FORMAT: &str = "kadrs.impact";
const MAX_PRESET_BYTES: usize = 4 * 1024;
const PRESET_FX_VERSION: u32 = 2;
const PRESET_MANUAL_DUCK_VERSION: u32 = 3;
const MAX_BEAT_STRIDE: u8 = 16;
pub const MAX_CHROMA_AMOUNT: u8 = 12;
pub const MAX_CHROMA_OFFSET_SAMPLES: i32 = 9_600;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactChromaDirection {
    Left,
    #[default]
    Right,
}

/// Maximum horizontal shift in 4:2:0 chroma samples. The main marker's
/// envelope is evaluated at sample minus offset; positive offsets act later.
/// Absence, not an amount of zero, represents an inactive configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImpactChroma {
    pub amount: u8,
    pub direction: ImpactChromaDirection,
    pub offset_samples: i32,
}

impl ImpactChroma {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_CHROMA_AMOUNT).contains(&self.amount),
            "Impact chroma amount must be between 1 and {MAX_CHROMA_AMOUNT} chroma samples"
        );
        ensure!(
            (-MAX_CHROMA_OFFSET_SAMPLES..=MAX_CHROMA_OFFSET_SAMPLES).contains(&self.offset_samples),
            "Impact chroma offset must be within ±{MAX_CHROMA_OFFSET_SAMPLES} programme samples"
        );
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ImpactPresetFx {
    pub shape: ImpactPreset,
    pub chroma: Option<ImpactChroma>,
}

impl ImpactPresetFx {
    pub fn validate(&self) -> Result<()> {
        self.shape.validate()?;
        if let Some(chroma) = self.chroma {
            chroma.validate()?;
        }
        Ok(())
    }
}

/// Manual presets can additionally carry an exact Duck timing. Keeping this
/// separate from ImpactPresetFx prevents unattended Beat/Motion/Catalog
/// workflows from quietly discarding a channel they do not author.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ImpactManualPreset {
    pub fx: ImpactPresetFx,
    pub duck_offset: Option<ImpactDuckOffset>,
}

impl ImpactManualPreset {
    pub fn validate(&self) -> Result<()> {
        self.fx.validate()?;
        if let Some(offset) = self.duck_offset {
            offset.validate()?;
        }
        Ok(())
    }
}

fn present_duck_offset<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ImpactDuckOffset>, D::Error> {
    ImpactDuckOffset::deserialize(deserializer).map(Some)
}

fn present_chroma<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ImpactChroma>, D::Error> {
    ImpactChroma::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadPreset {
    format: String,
    version: u32,
    shape: ImpactPreset,
    #[serde(default, deserialize_with = "present_chroma")]
    chroma: Option<ImpactChroma>,
    #[serde(default, deserialize_with = "present_duck_offset")]
    duck_offset_samples: Option<ImpactDuckOffset>,
}

#[derive(Serialize)]
struct WritePreset<'a> {
    format: &'static str,
    version: u32,
    shape: &'a ImpactPreset,
    chroma: &'a ImpactChroma,
}

#[derive(Serialize)]
struct WriteManualPreset<'a> {
    format: &'static str,
    version: u32,
    shape: &'a ImpactPreset,
    #[serde(skip_serializing_if = "Option::is_none")]
    chroma: Option<&'a ImpactChroma>,
    duck_offset_samples: ImpactDuckOffset,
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

fn check_input(metadata: &Metadata) -> Result<()> {
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_PRESET_BYTES as u64,
        "Expected a regular .kimpact file no more than 4 KiB"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "Expected a .kimpact file, not a reparse point"
        );
    }
    Ok(())
}

/// Read a single old v1 or extended v2 .kimpact. A v1 file has no chroma
/// property; v2 must explicitly include a validated chroma object.
pub fn read_impact_preset_fx(path: &Path) -> Result<ImpactPresetFx> {
    let preset = read_impact_manual_preset(path)?;
    ensure!(
        preset.duck_offset.is_none(),
        ".kimpact v3 требует ручной редактор Impact; автоматический план не импортирует сдвиг приглушения"
    );
    Ok(preset.fx)
}

/// Read the strict manual v1/v2/v3 format. v3 requires a bounded nonzero
/// offset in integer 48 kHz sample pairs; chroma remains separately optional.
pub fn read_impact_manual_preset(path: &Path) -> Result<ImpactManualPreset> {
    check_extension(path)?;
    check_input(&fs::symlink_metadata(path).context("Cannot inspect the .kimpact preset")?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .context("Cannot open the .kimpact preset")?;
    check_input(&file.metadata()?)?;
    let mut bytes = Vec::new();
    file.take(MAX_PRESET_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("Cannot read the .kimpact preset")?;
    ensure!(
        bytes.len() <= MAX_PRESET_BYTES,
        "Impact preset exceeds 4 KiB"
    );
    let ReadPreset {
        format,
        version,
        shape,
        chroma,
        duck_offset_samples,
    } = serde_json::from_slice(&bytes).context("Invalid .kimpact preset JSON")?;
    ensure!(format == PRESET_FORMAT, "This is not a Kadrs Impact preset");
    match version {
        IMPACT_PRESET_VERSION => ensure!(
            chroma.is_none() && duck_offset_samples.is_none(),
            ".kimpact v1 cannot contain chroma or duck_offset_samples"
        ),
        PRESET_FX_VERSION => ensure!(
            chroma.is_some() && duck_offset_samples.is_none(),
            ".kimpact v2 requires chroma and cannot contain duck_offset_samples"
        ),
        PRESET_MANUAL_DUCK_VERSION => ensure!(
            duck_offset_samples.is_some(),
            ".kimpact v3 requires nonzero duck_offset_samples"
        ),
        _ => bail!("Unsupported .kimpact version {version}; supported versions are 1, 2 and 3"),
    }
    let preset = ImpactManualPreset {
        fx: ImpactPresetFx { shape, chroma },
        duck_offset: duck_offset_samples,
    };
    preset.validate()?;
    Ok(preset)
}

/// Use exactly the existing v1 serialization when no chroma is configured.
/// For v2 use the same bounded envelope and atomic, same-directory no-clobber
/// publication. Neither form contains timeline IDs, times, or media paths.
pub fn write_impact_preset_fx_new(path: &Path, preset: &ImpactPresetFx) -> Result<()> {
    let Some(chroma) = &preset.chroma else {
        return impact::write_preset_new(path, &preset.shape);
    };
    check_extension(path)?;
    preset.validate()?;
    let body = serde_json::to_vec_pretty(&WritePreset {
        format: PRESET_FORMAT,
        version: PRESET_FX_VERSION,
        shape: &preset.shape,
        chroma,
    })
    .context("Cannot encode Impact preset")?;
    publish_impact_preset(path, body)
}

/// A missing shift writes the exact old variant, not a v3 variant with
/// zero. A real signed offset uses the bounded path-free v3 file.
pub fn write_impact_manual_preset_new(path: &Path, preset: &ImpactManualPreset) -> Result<()> {
    let Some(duck_offset_samples) = preset.duck_offset else {
        return write_impact_preset_fx_new(path, &preset.fx);
    };
    check_extension(path)?;
    preset.validate()?;
    let body = serde_json::to_vec_pretty(&WriteManualPreset {
        format: PRESET_FORMAT,
        version: PRESET_MANUAL_DUCK_VERSION,
        shape: &preset.fx.shape,
        chroma: preset.fx.chroma.as_ref(),
        duck_offset_samples,
    })
    .context("Cannot encode manual Impact preset")?;
    publish_impact_preset(path, body)
}

fn publish_impact_preset(path: &Path, mut body: Vec<u8>) -> Result<()> {
    let path = std::path::absolute(path).context("Invalid Impact preset path")?;
    let parent = path
        .parent()
        .context("Impact preset needs a parent folder")?;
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImpactBeatRequest {
    pub start_sample: u64,
    pub end_sample: u64,
    pub stride: u8,
    pub preset: ImpactPresetFx,
}

/// Durable only if applied as one edit. Preview changes a clone and never
/// touches media, files, the caller's timeline, or any Rhythm markers.
#[derive(Debug, Clone)]
pub struct ImpactBeatDraft {
    pub picked_peaks: Vec<u64>,
    pub in_range_count: usize,
    pub skipped_edges: usize,
    base: Timeline,
    new_pulses: Vec<ImpactPulse>,
    chroma: Option<ImpactChroma>,
}

impl ImpactBeatDraft {
    pub fn preview_timeline(&self, current: &Timeline) -> Result<Timeline> {
        ensure!(
            current == &self.base,
            "Impact beat draft is stale; review again from the current timeline"
        );
        ensure!(
            self.picked_peaks
                .iter()
                .copied()
                .eq(self.new_pulses.iter().map(|p| p.peak_sample)),
            "Impact beat draft review peaks have changed; review again before applying"
        );
        let mut candidate = current.clone();
        let mut pulses = current.impact_pulses.clone();
        pulses.extend_from_slice(&self.new_pulses);
        let mut chroma = current.impact_chroma.clone();
        if let Some(settings) = self.chroma {
            chroma.extend(self.new_pulses.iter().map(|p| (p.id, settings)));
        }
        candidate.set_impact_state(pulses, chroma)?;
        Ok(candidate)
    }

    pub fn apply(&self, current: &mut Timeline) -> Result<usize> {
        let candidate = self.preview_timeline(current)?;
        *current = candidate;
        Ok(self.new_pulses.len())
    }
}

#[derive(Clone, Copy)]
struct Window {
    start: i128,
    end: i128,
}

impl Window {
    fn new(peak: u64, shape: ImpactPreset, chroma: Option<ImpactChroma>) -> Self {
        // A negative attack or offset is a real authored edge, not a clock
        // wraparound. Build the conservative hull of the base and shifted
        // windows; distinct events can touch but not cross either boundary.
        let start = i128::from(peak) - i128::from(shape.attack_samples);
        let end =
            i128::from(peak) + i128::from(shape.hold_samples) + i128::from(shape.decay_samples);
        let offset = i128::from(chroma.map_or(0, |c| c.offset_samples));
        Self {
            start: start + offset.min(0),
            end: end + offset.max(0),
        }
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    fn within(self, start: u64, end: u64) -> bool {
        self.start >= i128::from(start) && self.end <= i128::from(end)
    }
}

/// Build a proposal using exactly the committed markers in the requested
/// half-open range. Stride counts from the first in-range mark even if it
/// does not fit; edge skips don't shift the stride or move a pulse.
pub fn plan_impact_from_beats(t: &Timeline, request: ImpactBeatRequest) -> Result<ImpactBeatDraft> {
    request.preset.validate()?;
    let shape = request.preset.shape;
    ensure!(
        shape.intensity > 0.0,
        "Impact beat preset must have positive intensity"
    );
    if shape.flash == 0.0 && shape.duck == 0.0 {
        let chroma = request
            .preset
            .chroma
            .context("Impact beat preset must have an enabled effect")?;
        ensure!(
            f64::from(chroma.amount) * f64::from(shape.intensity) >= 1.0,
            "Impact beat chroma-only preset cannot reach one chroma sample at its peak"
        );
    }
    ensure!(
        (1..=MAX_BEAT_STRIDE).contains(&request.stride),
        "Impact beat stride must be between 1 and {MAX_BEAT_STRIDE}"
    );
    t.validate()
        .context("Invalid timeline for Impact beat review")?;
    let canvas_end = t
        .duration_ms()
        .checked_mul(u64::from(IMPACT_SAMPLE_RATE / 1000))
        .context("Impact programme sample clock overflows")?;
    ensure!(
        request.start_sample < request.end_sample
            && request.end_sample <= canvas_end.min(MAX_IMPACT_SAMPLE),
        "Impact beat range must be nonempty and within the programme canvas and first 24 hours"
    );
    let mut in_range: Vec<_> = t
        .beat_markers
        .iter()
        .map(|marker| marker.sample)
        .filter(|&s| request.start_sample <= s && s < request.end_sample)
        .collect();
    in_range.sort_unstable();
    ensure!(
        !in_range.is_empty(),
        "No committed beat markers in the Impact range"
    );

    let mut windows: Vec<_> = t
        .impact_pulses
        .iter()
        .map(|p| {
            (
                p.peak_sample,
                Window::new(
                    p.peak_sample,
                    p.preset(),
                    t.impact_chroma.get(&p.id).copied(),
                ),
                "existing",
            )
        })
        .collect();
    let mut peaks = Vec::new();
    let mut skipped_edges = 0;
    for &peak in in_range.iter().step_by(usize::from(request.stride)) {
        let support = Window::new(peak, request.preset.shape, request.preset.chroma);
        if !support.within(request.start_sample, request.end_sample) {
            skipped_edges += 1;
            continue;
        }
        if let Some(&(previous, _, kind)) = windows
            .iter()
            .find(|(previous, window, _)| *previous == peak || support.overlaps(*window))
        {
            bail!("Impact beat sample {peak} overlaps {kind} Impact window at sample {previous}");
        }
        ensure!(
            windows.len() < MAX_IMPACT_PULSES,
            "Applying these beats would exceed the {MAX_IMPACT_PULSES} Impact marker project budget"
        );
        windows.push((peak, support, "proposed"));
        peaks.push(peak);
    }
    ensure!(
        !peaks.is_empty(),
        "No Impact beat candidate fits entirely in the requested range ({skipped_edges} edge skips)"
    );

    // Impact markers have their own ID namespace, just like Rhythm
    // markers. Timeline::fresh_id() allocates ordinary timeline items.
    let first = t
        .impact_pulses
        .iter()
        .map(|p| p.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("No more Impact marker IDs are available")?;
    let new_pulses = peaks
        .iter()
        .enumerate()
        .map(|(i, &peak)| {
            let id = first
                .checked_add(i as u64)
                .context("No more Impact marker IDs are available")?;
            ImpactPulse::from_preset(id, peak, request.preset.shape)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ImpactBeatDraft {
        picked_peaks: peaks,
        in_range_count: in_range.len(),
        skipped_edges,
        base: t.clone(),
        new_pulses,
        chroma: request.preset.chroma,
    })
}

/// Review the current editable V2+ reference curve, not the original
/// video or detected audio. The scanner interprets only enabled X/Y.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImpactMotionRequest {
    pub overlay_id: u64,
    pub min_acceleration: f64,
    pub min_separation_samples: u64,
    pub preset: ImpactPresetFx,
}

#[derive(Debug, Clone)]
pub struct ImpactMotionDraft {
    pub picked_peaks: Vec<MotionPeak>,
    pub insufficient_windows: usize,
    pub skipped_edges: usize,
    base: Timeline,
    reviewed: MotionReview,
    new_pulses: Vec<ImpactPulse>,
    chroma: Option<ImpactChroma>,
}

#[derive(Debug, Clone)]
struct MotionReview {
    peaks: Vec<MotionPeak>,
    insufficient_windows: usize,
    skipped_edges: usize,
}

impl ImpactMotionDraft {
    pub fn preview_timeline(&self, current: &Timeline) -> Result<Timeline> {
        ensure!(
            current == &self.base,
            "Impact motion draft is stale; review again from the current timeline"
        );
        ensure!(
            self.picked_peaks == self.reviewed.peaks
                && self.insufficient_windows == self.reviewed.insufficient_windows
                && self.skipped_edges == self.reviewed.skipped_edges,
            "Impact motion draft review details have changed; review again before applying"
        );
        let mut candidate = current.clone();
        let mut pulses = current.impact_pulses.clone();
        pulses.extend_from_slice(&self.new_pulses);
        let mut chroma = current.impact_chroma.clone();
        if let Some(settings) = self.chroma {
            chroma.extend(self.new_pulses.iter().map(|p| (p.id, settings)));
        }
        candidate.set_impact_state(pulses, chroma)?;
        Ok(candidate)
    }

    pub fn apply(&self, current: &mut Timeline) -> Result<usize> {
        let candidate = self.preview_timeline(current)?;
        *current = candidate;
        Ok(self.new_pulses.len())
    }
}

/// Suggest at most the scanner's bounded peak set from the selected visible
/// editable V2+ layer. The exact programme position is retained; neither
/// clip source offsets nor Rhythm guides are interpreted as a clock shift.
pub fn plan_impact_from_motion(
    t: &Timeline,
    request: ImpactMotionRequest,
) -> Result<ImpactMotionDraft> {
    request.preset.validate()?;
    let shape = request.preset.shape;
    ensure!(
        shape.intensity > 0.0,
        "Impact motion preset must have positive intensity"
    );
    if shape.flash == 0.0 && shape.duck == 0.0 {
        let chroma = request
            .preset
            .chroma
            .context("Impact motion preset must have an enabled effect")?;
        ensure!(
            f64::from(chroma.amount) * f64::from(shape.intensity) >= 1.0,
            "Impact motion chroma-only preset cannot reach one chroma sample at its peak"
        );
    }
    t.validate()
        .context("Invalid timeline for Impact motion review")?;
    let overlay = t
        .overlays
        .iter()
        .find(|o| o.id == request.overlay_id)
        .context("Choose an existing V2+ overlay for Impact motion review")?;
    let lane = t.overlay_track(overlay.id);
    ensure!(
        t.is_track_enabled(TrackKind::Video, lane),
        "Impact motion requires a visible V2+ track"
    );
    ensure!(
        !t.track_locks.is_edit_locked(Lane::Video(lane)),
        "Impact motion requires an editable (unlocked) V2+ track"
    );
    // Match the programme's base opacity override: once position/opacity
    // keys exist they own opacity. This does not claim to infer occlusion
    // by other layers, pixels hidden by a mask, or physical camera motion.
    let has_opacity = t
        .visual_fx
        .get(&overlay.id)
        .filter(|fx| !fx.keys.is_empty())
        .map_or(overlay.opacity > 0.0, |fx| {
            fx.keys.iter().any(|key| key.opacity > 0.0)
        });
    ensure!(
        has_opacity,
        "Impact motion requires a visible overlay, not zero opacity throughout"
    );
    let binding = t
        .motion_binding(overlay.id)
        .context("The selected overlay has no Motion DNA similarity binding")?;
    let fps = t.base.fps;
    let length = overlay.duration_ms();
    let (first_frame, end_frame) = visible_motion_span(overlay.start_ms, length, fps)?;
    let rate = u64::from(IMPACT_SAMPLE_RATE);
    let programme_sample = |ms: u64| {
        ms.checked_mul(rate / 1000)
            .context("Impact programme sample clock overflows")
    };
    let authored_start = programme_sample(overlay.start_ms)?;
    let authored_end = programme_sample(
        overlay
            .start_ms
            .checked_add(length)
            .context("Impact motion layer end overflows")?,
    )?;
    let canvas_end = programme_sample(t.duration_ms())?;
    // All supported programme rates exactly divide the 48 kHz clock;
    // this is distinct from the scanner's rational in-between frame phase.
    let sample_rate_divisor = u64::from(fps);
    ensure!(
        sample_rate_divisor > 0 && rate % sample_rate_divisor == 0,
        "Unsupported Impact motion frame rate"
    );
    let frame_sample = |frame: u64| {
        frame
            .checked_mul(rate / sample_rate_divisor)
            .context("Impact motion frame sample overflows")
    };
    let start = authored_start.max(frame_sample(first_frame)?);
    let end = authored_end
        .min(frame_sample(end_frame)?)
        .min(canvas_end)
        .min(MAX_IMPACT_SAMPLE);
    ensure!(
        start < end,
        "Impact motion layer has no usable programme coverage inside the first 24 hours"
    );

    let scan = motion_acceleration_peaks(
        binding,
        overlay.start_ms,
        length,
        fps,
        request.min_acceleration,
        request.min_separation_samples,
    )?;
    ensure!(
        !scan.peaks.is_empty(),
        "No reliable Impact motion peak on the current X/Y curve ({} insufficient seven-row windows)",
        scan.insufficient_windows
    );
    let mut windows: Vec<_> = t
        .impact_pulses
        .iter()
        .map(|p| {
            (
                p.peak_sample,
                Window::new(
                    p.peak_sample,
                    p.preset(),
                    t.impact_chroma.get(&p.id).copied(),
                ),
                "existing",
            )
        })
        .collect();
    let mut picked_peaks = Vec::with_capacity(scan.peaks.len());
    let mut skipped_edges = 0;
    for peak in scan.peaks {
        let support = Window::new(peak.sample, shape, request.preset.chroma);
        if !support.within(start, end) {
            skipped_edges += 1;
            continue;
        }
        if let Some(&(previous, _, kind)) = windows
            .iter()
            .find(|(previous, window, _)| *previous == peak.sample || support.overlaps(*window))
        {
            bail!(
                "Impact motion sample {} overlaps {kind} Impact window at sample {previous}",
                peak.sample
            );
        }
        ensure!(
            windows.len() < MAX_IMPACT_PULSES,
            "Applying these motion peaks would exceed the {MAX_IMPACT_PULSES} Impact marker project budget"
        );
        windows.push((peak.sample, support, "proposed"));
        picked_peaks.push(peak);
    }
    ensure!(
        !picked_peaks.is_empty(),
        "No Impact motion peak fits entirely in the authored and visible layer ({skipped_edges} edge skips)"
    );

    let first = t
        .impact_pulses
        .iter()
        .map(|p| p.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("No more Impact marker IDs are available")?;
    let new_pulses = picked_peaks
        .iter()
        .enumerate()
        .map(|(i, peak)| {
            let id = first
                .checked_add(i as u64)
                .context("No more Impact marker IDs are available")?;
            ImpactPulse::from_preset(id, peak.sample, shape)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ImpactMotionDraft {
        reviewed: MotionReview {
            peaks: picked_peaks.clone(),
            insufficient_windows: scan.insufficient_windows,
            skipped_edges,
        },
        picked_peaks,
        insufficient_windows: scan.insufficient_windows,
        skipped_edges,
        base: t.clone(),
        new_pulses,
        chroma: request.preset.chroma,
    })
}

#[cfg(test)]
mod manual_preset_tests {
    use super::*;

    #[test]
    fn manual_offset_format_preserves_exact_old_presets_and_v3_round_trips_signed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let chroma = ImpactChroma {
            amount: 3,
            direction: ImpactChromaDirection::Left,
            offset_samples: 79,
        };
        for old_chroma in [None, Some(chroma)] {
            let old_p = dir
                .path()
                .join(format!("old-{}.kimpact", old_chroma.is_some()));
            let new_p = dir
                .path()
                .join(format!("new-{}.kimpact", old_chroma.is_some()));
            let fx = ImpactPresetFx {
                shape: ImpactPreset::default(),
                chroma: old_chroma,
            };
            write_impact_preset_fx_new(&old_p, &fx)?;
            let legacy = ImpactManualPreset {
                fx,
                duck_offset: None,
            };
            write_impact_manual_preset_new(&new_p, &legacy)?;
            assert_eq!(fs::read(&old_p)?, fs::read(&new_p)?);
            assert_eq!(read_impact_manual_preset(&old_p)?, legacy);
            assert_eq!(read_impact_preset_fx(&new_p)?, fx);
            for n in [-9600, -1, 1, 9600] {
                let p = dir
                    .path()
                    .join(format!("v3-{n}-{}.kimpact", old_chroma.is_some()));
                let preset = ImpactManualPreset {
                    fx,
                    duck_offset: Some(ImpactDuckOffset::new(n)?),
                };
                write_impact_manual_preset_new(&p, &preset)?;
                assert_eq!(read_impact_manual_preset(&p)?, preset);
                assert!(read_impact_preset_fx(&p).is_err());
                let orig = fs::read(&p)?;
                let v: serde_json::Value = serde_json::from_slice(&orig)?;
                assert_eq!(v["version"], 3);
                assert_eq!(v["duck_offset_samples"], n);
                assert_eq!(v.get("chroma").is_some(), old_chroma.is_some());
                assert!(write_impact_manual_preset_new(&p, &legacy).is_err());
                assert_eq!(fs::read(&p)?, orig);
            }
        }
        Ok(())
    }

    #[test]
    fn manual_presets_reject_version_mismatch_and_noncanonical_offset() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("bad.kimpact");
        let shape = serde_json::to_string(&ImpactPreset::default())?;
        let chroma = r#","chroma":{"amount":3,"direction":"left","offset_samples":0}"#;
        for (version, extra) in [
            (1, r#","duck_offset_samples":1"#),
            (
                2,
                r#","chroma":{"amount":3,"direction":"left","offset_samples":0},"duck_offset_samples":-1"#,
            ),
            (3, r#""#),
            (3, r#","duck_offset_samples":0"#),
            (3, r#","duck_offset_samples":null"#),
            (3, r#","duck_offset_samples":-9601"#),
            (3, r#","duck_offset_samples":9601"#),
            (3, r#","duck_offset_samples":"1""#),
            (3, r#","duck_offset_samples":1.0"#),
            (3, r#","duck_offset_samples":1,"duck_offset_samples":-1"#),
            (3, r#","duck_offset_samples":1,"chroma":null"#),
            (3, r#","duck_offset_samples":1,"peak_sample":1"#),
            (4, r#","duck_offset_samples":1"#),
        ] {
            let bad = format!(
                r#"{{"format":"kadrs.impact","version":{version},"shape":{shape}{extra}}}"#
            );
            fs::write(&p, &bad)?;
            assert!(read_impact_manual_preset(&p).is_err(), "{bad}");
            assert_eq!(fs::read_to_string(&p)?, bad);
        }
        let p = dir.path().join("large.kimpact");
        let line = format!(
            r#"{{"format":"kadrs.impact","version":3,"shape":{shape}{chroma},"duck_offset_samples":1}}"#
        );
        fs::write(&p, format!("{line}{}", " ".repeat(MAX_PRESET_BYTES)))?;
        assert!(read_impact_manual_preset(&p).is_err());
        Ok(())
    }
}
