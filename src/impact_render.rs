//! Sample-clock Impact FFmpeg stages. Only validated numeric pulse data is
//! encoded; labels are internal to the compositor, never project text.

use crate::impact::{ImpactPulse, MAX_IMPACT_PULSES};
use crate::impact_duck_offset::ImpactDuckOffset;
use crate::impact_flash_offset::ImpactFlashOffset;
use crate::impact_v2::{ImpactChroma, ImpactChromaDirection};
use std::collections::BTreeMap;

const SAMPLE_RATE: u32 = 48_000;
const VIDEO_BRIGHTNESS: f64 = 0.25;
const VIDEO_LABEL: &str = "impact_video";
const AUDIO_LABEL: &str = "impact_audio";

#[derive(Clone, Copy)]
struct WeightedPulse {
    start: i128,
    peak: i128,
    hold_end: i128,
    end: i128,
    gate_end: i128,
    attack: u32,
    decay: u32,
    weight: f64,
}

impl WeightedPulse {
    fn new(pulse: &ImpactPulse, channel: f32, scale: f64) -> Option<Self> {
        let weight = f64::from(pulse.intensity) * f64::from(channel) * scale;
        if !weight.is_finite() || weight <= 0.0 {
            return None;
        }
        let peak = i128::from(pulse.peak_sample);
        Some(Self::at_peak(pulse, peak, weight.min(scale)))
    }

    fn at_peak(pulse: &ImpactPulse, peak: i128, weight: f64) -> Self {
        let hold_end = peak + i128::from(pulse.hold_samples);
        let end = hold_end + i128::from(pulse.decay_samples);
        Self {
            // The nominal attack can start before sample zero. Do not
            // shorten the ramp: sample 0 sees its in-progress weight.
            start: (peak - i128::from(pulse.attack_samples)).max(0),
            peak,
            hold_end,
            end,
            gate_end: end,
            attack: pulse.attack_samples,
            decay: pulse.decay_samples,
            weight,
        }
    }

    /// Clip only the integer evaluation support. The affine ramp continues
    /// to use the original signed peak and decay end, even across either
    /// program boundary. An endpoint whose weight is zero needs no work.
    fn in_audio(mut self, samples: u64) -> Option<Self> {
        let first = if self.attack == 0 {
            self.peak
        } else {
            self.peak - i128::from(self.attack) + 1
        };
        self.start = first.max(0);
        self.gate_end = (self.end - 1).min(i128::from(samples) - 1);
        (self.start <= self.gate_end).then_some(self)
    }

    /// Rational video needs its own support test. Rounding to integer
    /// samples (like `in_audio`) would discard valid fractional frames.
    fn has_video_sample(self, fps: u32, frames: u64) -> bool {
        if fps == 0 || frames == 0 {
            return false;
        }
        let rate = i128::from(fps);
        let unit = i128::from(SAMPLE_RATE);
        let first = if self.attack == 0 {
            (self.peak * rate + unit - 1).div_euclid(unit)
        } else {
            ((self.peak - i128::from(self.attack)) * rate).div_euclid(unit) + 1
        }
        .max(0);
        first < i128::from(frames) && first * unit < self.end * rate
    }

    fn weight_at_frame(self, fps: u32, frame: u64) -> f64 {
        let rate = i128::from(fps);
        let clock = i128::from(frame) * i128::from(SAMPLE_RATE);
        let peak = self.peak * rate;
        let hold_end = self.hold_end * rate;
        let end = self.end * rate;
        let shape = if clock < peak {
            let attack = i128::from(self.attack) * rate;
            let distance = peak - clock;
            if distance >= attack {
                return 0.0;
            }
            // Match the existing FFmpeg-facing form `1 - distance/attack`
            // as well as its shape, so exact catalogue ties remain ties.
            1.0 - distance as f64 / attack as f64
        } else if clock <= hold_end {
            1.0
        } else if clock < end {
            (end - clock) as f64 / (i128::from(self.decay) * rate) as f64
        } else {
            return 0.0;
        };
        self.weight * shape
    }

    fn envelope(self, clock: &str) -> String {
        let Self {
            peak,
            hold_end,
            end,
            attack,
            decay,
            weight,
            ..
        } = self;
        let before_peak = if attack == 0 {
            "0".into()
        } else {
            format!("clip(1-({peak}-{clock})/{attack},0,1)")
        };
        let after_hold = if decay == 0 {
            "0".into()
        } else {
            format!("clip(({end}-{clock})/{decay},0,1)")
        };
        format!(
            "({weight})*if(lt({clock},{peak}),{before_peak},if(lte({clock},{hold_end}),1,{after_hold}))"
        )
    }
}

/// Balanced max (not addition) with a temporal gate on each subtree.
/// Commands cost very little away from an enabled pulse, and this avoids
/// constructing a parser-depth chain when several short pulses are present.
fn maximum_curve(clock: &str, ordered: &[WeightedPulse]) -> String {
    debug_assert!(!ordered.is_empty());
    let start = ordered[0].start;
    let end = ordered
        .iter()
        .map(|pulse| pulse.gate_end)
        .max()
        .unwrap_or(start);
    let envelope = if let [pulse] = ordered {
        pulse.envelope(clock)
    } else {
        let middle = ordered.len() / 2;
        let left = maximum_curve(clock, &ordered[..middle]);
        let right = maximum_curve(clock, &ordered[middle..]);
        format!("max({left},{right})")
    };
    format!("if(between({clock},{start},{end}),{envelope},0)")
}

fn channel_curve(
    pulses: &[ImpactPulse],
    clock: &str,
    active_channel: impl Fn(&ImpactPulse) -> f32,
    scale: f64,
) -> Option<String> {
    let mut scene = pulses
        .iter()
        .filter_map(|pulse| WeightedPulse::new(pulse, active_channel(pulse), scale))
        .collect::<Vec<_>>();
    if scene.is_empty() {
        return None;
    }
    scene.sort_by_key(|pulse| (pulse.start, pulse.peak, pulse.end));
    Some(maximum_curve(clock, &scene))
}

/// Apply only to the zero-based normalized CFR picture, before titles and
/// captions; n is the original output-frame ordinal. Pass only enabled
/// pulses whose peaks lie inside the authored timeline, not a render tail.
pub(crate) fn apply_impact_video(
    graph: &mut Vec<String>,
    input: &str,
    pulses: &[ImpactPulse],
    fps: u32,
) -> Option<String> {
    if fps == 0 {
        return None;
    }
    // n*48000/fps in the original sample domain; no timestamp string
    // rounding and no integer floor for frames between sample positions.
    let clock = format!("(n*{SAMPLE_RATE}/{fps})");
    let brightness = channel_curve(pulses, &clock, |pulse| pulse.flash, VIDEO_BRIGHTNESS)?;
    Some(append_flash(graph, input, &brightness))
}

/// Move only Flash on the same originally enabled, authored-active pulses
/// as the old picture route. The support test governs graph inclusion; it
/// does not truncate/rephase the original signed peak or either slope.
pub(crate) fn apply_impact_video_shifted(
    graph: &mut Vec<String>,
    input: &str,
    pulses: &[ImpactPulse],
    offsets: &BTreeMap<u64, ImpactFlashOffset>,
    fps: u32,
    total_frames: u64,
) -> Option<String> {
    if offsets.is_empty() {
        return apply_impact_video(graph, input, pulses, fps);
    }
    if fps == 0 || total_frames == 0 {
        return None;
    }
    let mut affected_video = false;
    let mut scene = Vec::with_capacity(pulses.len());
    for pulse in pulses {
        let Some(ordinary) = WeightedPulse::new(pulse, pulse.flash, VIDEO_BRIGHTNESS) else {
            continue;
        };
        if let Some(offset) = offsets.get(&pulse.id) {
            let shifted = WeightedPulse::at_peak(
                pulse,
                offset.shifted_peak(pulse.peak_sample),
                ordinary.weight,
            );
            if shifted.has_video_sample(fps, total_frames) {
                scene.push(shifted);
                affected_video = true;
            } else {
                // A visible Flash moved wholly outside does not revert to
                // legacy timing. A wholly inert offset does use the old graph.
                affected_video |= ordinary.has_video_sample(fps, total_frames);
            }
        } else {
            scene.push(ordinary);
        }
    }
    if !affected_video {
        return apply_impact_video(graph, input, pulses, fps);
    }
    if scene.is_empty() {
        return None;
    }
    scene.sort_by_key(|pulse| (pulse.start, pulse.peak, pulse.end));
    let clock = format!("(n*{SAMPLE_RATE}/{fps})");
    let brightness = maximum_curve(&clock, &scene);
    Some(append_flash(graph, input, &brightness))
}

/// Normalized Flash amplitude for catalogue selection, before the common
/// brightness scale. Pulse eligibility/physical frame count belong to its
/// caller, just as for `apply_impact_video_shifted`.
pub(crate) fn impact_flash_weight_at_frame(
    pulse: &ImpactPulse,
    offset: Option<ImpactFlashOffset>,
    fps: u32,
    frame: u64,
) -> f64 {
    if fps == 0 {
        return 0.0;
    }
    let Some(offset) = offset else {
        let sample = (i128::from(frame) * i128::from(SAMPLE_RATE)) as f64 / f64::from(fps);
        // Keep the existing unshifted catalogue scoring and tie behavior.
        return f64::from(pulse.intensity)
            * f64::from(pulse.flash)
            * pulse.weight_at_sample(sample);
    };
    let Some(ordinary) = WeightedPulse::new(pulse, pulse.flash, 1.0) else {
        return 0.0;
    };
    WeightedPulse::at_peak(
        pulse,
        offset.shifted_peak(pulse.peak_sample),
        ordinary.weight,
    )
    .weight_at_frame(fps, frame)
}

fn append_flash(graph: &mut Vec<String>, input: &str, brightness: &str) -> String {
    graph.push(format!(
        "[{input}]eq=brightness='{brightness}':eval=frame[{VIDEO_LABEL}]"
    ));
    VIDEO_LABEL.to_owned()
}

const CHROMA_LABEL: &str = "impact_chroma";
const CHROMA_FILTER: &str = "chromashift@kadrs_impact_v2";
const CHROMA_Q: u128 = 1 << 27;

#[derive(Clone, Copy)]
struct ChromaEnvelope {
    first: u64,
    last: u64,
    peak: i128,
    hold_end: i128,
    end: i128,
    attack: i128,
    decay: i128,
    weight: u128,
    direction: ImpactChromaDirection,
}

impl ChromaEnvelope {
    fn new(pulse: &ImpactPulse, fx: &ImpactChroma, fps: u32, frames: u64) -> Option<Self> {
        pulse.validate().ok()?;
        fx.validate().ok()?;
        let weight = f64::from(pulse.intensity) * f64::from(fx.amount);
        if weight < 1.0 {
            return None;
        }
        // Amplitudes that can ever reach one texel have intensity >= 1/12.
        // Their original nonnegative f32 significand and integer gain are
        // represented *exactly* in Q27. Keeping the sample clock rational
        // also makes equal-magnitude opposing ramps compare exactly.
        let weight = (weight * CHROMA_Q as f64) as u128;
        let rate = i128::from(fps);
        let sample_rate = i128::from(SAMPLE_RATE);
        let peak = (i128::from(pulse.peak_sample) + i128::from(fx.offset_samples)) * rate;
        let attack = i128::from(pulse.attack_samples) * rate;
        let decay = i128::from(pulse.decay_samples) * rate;
        let hold_end = peak + i128::from(pulse.hold_samples) * rate;
        let end = hold_end + decay;
        if end < 0 {
            return None;
        }
        let first = u64::try_from(((peak - attack).max(0) + sample_rate - 1) / sample_rate).ok()?;
        let last = u64::try_from(end / sample_rate).ok()?.min(frames - 1);
        (first <= last).then_some(Self {
            first,
            last,
            peak,
            hold_end,
            end,
            attack,
            decay,
            weight,
            direction: fx.direction,
        })
    }

    fn at(self, frame: u64) -> ShiftMagnitude {
        if !(self.first..=self.last).contains(&frame) {
            return ShiftMagnitude::ZERO;
        }
        let clock = i128::from(frame) * i128::from(SAMPLE_RATE);
        if clock < self.peak {
            let elapsed = clock - (self.peak - self.attack);
            if self.attack != 0 && elapsed > 0 {
                return ShiftMagnitude(self.weight * elapsed as u128, self.attack as u128);
            }
        } else if clock <= self.hold_end {
            return ShiftMagnitude(self.weight, 1);
        } else if clock < self.end {
            return ShiftMagnitude(self.weight * (self.end - clock) as u128, self.decay as u128);
        }
        ShiftMagnitude::ZERO
    }
}

/// Positive, nonnegative magnitude in Q27 numerator / denominator.
#[derive(Clone, Copy)]
struct ShiftMagnitude(u128, u128);

impl ShiftMagnitude {
    const ZERO: Self = Self(0, 1);

    fn less(self, other: Self) -> bool {
        self.0 * other.1 < other.0 * self.1
    }

    fn floor(self) -> i32 {
        (self.0 / (self.1 * CHROMA_Q)) as i32
    }
}

#[derive(Default)]
struct ChromaSchedule {
    changes: Vec<(u64, i32)>,
    enabled: Vec<(u64, u64)>,
}

fn chroma_schedule(
    active: &[(ImpactPulse, ImpactChroma)],
    fps: u32,
    frames: u64,
) -> ChromaSchedule {
    if !(1..=240).contains(&fps) || frames == 0 || active.len() > MAX_IMPACT_PULSES {
        return ChromaSchedule::default();
    }
    let mut effects = active
        .iter()
        .filter_map(|(pulse, fx)| ChromaEnvelope::new(pulse, fx, fps, frames))
        .collect::<Vec<_>>();
    effects.sort_unstable_by_key(|item| item.first);
    let mut windows: Vec<(u64, u64)> = Vec::new();
    for effect in &effects {
        if let Some((_, last)) = windows
            .last_mut()
            .filter(|(_, last)| effect.first <= *last + 1)
        {
            *last = (*last).max(effect.last);
        } else {
            windows.push((effect.first, effect.last));
        }
    }
    let mut schedule = ChromaSchedule::default();
    // At most 16 * (30 s * 240 FPS + 1) frame positions, independent of
    // the programme duration or dead space between pulses. Commands are
    // emitted only for changed integer shifts. Each pulse crosses at most
    // 12 integer thresholds in each direction and each opposing pair's
    // affine segments have bounded crossing count.
    for (first, last) in windows {
        let mut prior = 0;
        let mut enabled_at = None;
        for frame in first..=last {
            let (mut left, mut right) = (ShiftMagnitude::ZERO, ShiftMagnitude::ZERO);
            for effect in &effects {
                let strength = effect.at(frame);
                let maximum = match effect.direction {
                    ImpactChromaDirection::Left => &mut left,
                    ImpactChromaDirection::Right => &mut right,
                };
                if maximum.less(strength) {
                    *maximum = strength;
                }
            }
            let shift = if right.less(left) {
                -left.floor()
            } else {
                right.floor()
            };
            if shift != prior {
                schedule.changes.push((frame, shift));
                prior = shift;
            }
            if shift == 0 {
                if let Some(start) = enabled_at.take() {
                    schedule.enabled.push((start, frame - 1));
                }
            } else if enabled_at.is_none() {
                enabled_at = Some(frame);
            }
        }
        if let Some(start) = enabled_at {
            schedule.enabled.push((start, last));
            if last + 1 < frames {
                schedule.changes.push((last + 1, 0));
            }
        }
    }
    schedule
}

/// Exact changes to the signed, quantized shift used by the compositor.
/// Read-only for catalogue comparison; the normal filter path is unchanged.
pub(crate) fn impact_chroma_changes(
    active: &[(ImpactPulse, ImpactChroma)],
    fps: u32,
    frames: u64,
) -> Vec<(u64, i32)> {
    chroma_schedule(active, fps, frames).changes
}

/// Built-in planar chromashift is frame-local. Gate it off entirely when
/// the quantized displacement is zero. The two planes use the same
/// integer displacement (positive right) and edge texel replication.
/// Only trusted schedule numerals/label reach FFmpeg; no media paths or
/// text enter this graph. Input is the zero-based composed CFR YUV420p.
pub(crate) fn apply_impact_chroma(
    graph: &mut Vec<String>,
    input: &str,
    active: &[(ImpactPulse, ImpactChroma)],
    fps: u32,
    total_frames: u64,
) -> Option<String> {
    let schedule = chroma_schedule(active, fps, total_frames);
    if schedule.enabled.is_empty() {
        return None;
    }
    let mut commands = Vec::with_capacity(schedule.changes.len());
    for (frame, shift) in schedule.changes {
        // sendcmd accepts integer-microsecond starts via duration syntax.
        // The midpoint to the preceding frame is a scheduling guard
        // against FFmpeg's timestamp rescale; the effect value itself was
        // calculated at the exact integer ordinal above, not this midpoint.
        let boundary_us =
            (2 * u128::from(frame)).saturating_sub(1) * 1_000_000 / (2 * u128::from(fps));
        commands.push(format!(
            "{boundary_us}us {CHROMA_FILTER} cbh {shift},{CHROMA_FILTER} crh {shift}"
        ));
    }
    let enabled = schedule
        .enabled
        .into_iter()
        .map(|(start, end)| format!("between(n,{start},{end})"))
        .collect::<Vec<_>>()
        .join("+");
    graph.push(format!(
        "[{input}]format=yuv420p,sendcmd=c='{}',{CHROMA_FILTER}=edge=smear:enable='{enabled}'[{CHROMA_LABEL}]",
        commands.join(";")
    ));
    Some(CHROMA_LABEL.to_owned())
}

/// Use the continuous sample ordinal on the normalized zero-based stereo
/// 48 kHz master after the limiter. No timestamps, sampling rate, layout,
/// channels, sample count, or routing are changed by the envelope itself.
pub(crate) fn apply_impact_audio(
    graph: &mut Vec<String>,
    input: &str,
    pulses: &[ImpactPulse],
) -> Option<String> {
    let duck = channel_curve(pulses, "n", |pulse| pulse.duck, 1.0)?;
    Some(append_duck(graph, input, &duck))
}

/// Change only Duck on the same validated, authored-active pulses and
/// zero-based 48 kHz master. An independently shifted peak can be negative
/// or beyond the last physical audio sample; only the remaining slope is
/// evaluated. Zero/absent or wholly inert offsets take the old graph path.
pub(crate) fn apply_impact_audio_shifted(
    graph: &mut Vec<String>,
    input: &str,
    pulses: &[ImpactPulse],
    offsets: &BTreeMap<u64, ImpactDuckOffset>,
    samples: u64,
) -> Option<String> {
    if offsets.is_empty() {
        return apply_impact_audio(graph, input, pulses);
    }
    let mut affected_audio = false;
    let mut scene = Vec::with_capacity(pulses.len());
    for pulse in pulses {
        let Some(ordinary) = WeightedPulse::new(pulse, pulse.duck, 1.0) else {
            continue;
        };
        let slice = if let Some(offset) = offsets.get(&pulse.id) {
            let shifted = WeightedPulse::at_peak(
                pulse,
                offset.shifted_peak(pulse.peak_sample),
                ordinary.weight,
            )
            .in_audio(samples);
            // Moving an originally audible curve completely outside must
            // remove it, not reactivate the old unshifted envelope.
            affected_audio |= shifted.is_some() || ordinary.in_audio(samples).is_some();
            shifted
        } else {
            ordinary.in_audio(samples)
        };
        if let Some(slice) = slice {
            scene.push(slice);
        }
    }
    if !affected_audio {
        return apply_impact_audio(graph, input, pulses);
    }
    if scene.is_empty() {
        return None;
    }
    scene.sort_by_key(|pulse| (pulse.start, pulse.peak, pulse.end));
    let duck = maximum_curve("n", &scene);
    Some(append_duck(graph, input, &duck))
}

fn append_duck(graph: &mut Vec<String>, input: &str, duck: &str) -> String {
    // In FFmpeg 7.1 aeval can expose an unspecified "2 channels" layout
    // even with c=stereo; the AAC encoder rejects that. Restore the labels
    // explicitly without inserting an audio sample-rate conversion.
    graph.push(format!(
        "[{input}]aeval=exprs='val(0)*(1-({duck}))|val(1)*(1-({duck}))':c=stereo,aformat=channel_layouts=stereo[{AUDIO_LABEL}]"
    ));
    AUDIO_LABEL.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn pulse(peak_sample: u64) -> ImpactPulse {
        ImpactPulse {
            id: peak_sample.saturating_add(1),
            peak_sample,
            attack_samples: 0,
            hold_samples: 0,
            decay_samples: 1,
            intensity: 1.0,
            flash: 1.0,
            duck: 1.0,
        }
    }

    fn fixture(
        tools: &MediaTools,
        source: &str,
        graph: &[String],
        out: &str,
        args: &[&str],
    ) -> Vec<u8> {
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-filter_complex_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                source,
                "-filter_complex",
                &graph.join(";"),
                "-map",
                &format!("[{out}]"),
            ])
            .args(args)
            .arg("pipe:1")
            .output()
            .expect("start FFmpeg");
        assert!(
            output.status.success(),
            "Impact graph failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn disabled_or_zero_weight_channels_do_not_add_graph_nodes() {
        let mut graph = vec!["preexisting".into()];
        let duck = ImpactPulse {
            flash: 0.0,
            ..pulse(0)
        };
        let flash = ImpactPulse {
            duck: 0.0,
            ..pulse(0)
        };
        let muted = ImpactPulse {
            intensity: 0.0,
            ..pulse(0)
        };
        assert_eq!(apply_impact_video(&mut graph, "v", &[], 120), None);
        assert_eq!(
            apply_impact_video(&mut graph, "v", &[duck, muted], 120),
            None
        );
        assert_eq!(apply_impact_audio(&mut graph, "a", &[flash, muted]), None);
        assert_eq!(graph, ["preexisting"]);
        let malformed = ImpactPulse {
            intensity: f32::NAN,
            ..pulse(0)
        };
        assert_eq!(apply_impact_audio(&mut graph, "a", &[malformed]), None);
    }

    #[test]
    fn real_video_uses_exact_120_frame_clock_and_max_without_chroma_changes() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Impact tests");
        let primary = ImpactPulse {
            attack_samples: 800,
            hold_samples: 400,
            decay_samples: 800,
            flash: 0.8,
            intensity: 0.5,
            ..pulse(1200)
        };
        let lighter = ImpactPulse {
            flash: 0.10,
            ..pulse(1200)
        };
        primary.validate().unwrap();
        lighter.validate().unwrap();
        let mut graph = Vec::new();
        let label = apply_impact_video(&mut graph, "0:v", &[primary, lighter], 120).unwrap();
        let bytes = fixture(
            &tools,
            "nullsrc=s=32x18:r=120:d=0.075,format=yuv420p,geq=lum=80:cb=121:cr=136",
            &graph,
            &label,
            &[
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "rawvideo",
            ],
        );
        let area = 32 * 18;
        let pictures = bytes.chunks_exact(area * 3 / 2).collect::<Vec<_>>();
        assert_eq!(pictures.len(), 9);
        let lift = pictures
            .iter()
            .map(|frame| i16::from(frame[0]) - 80)
            .collect::<Vec<_>>();
        assert_eq!([lift[0], lift[1], lift[6], lift[7], lift[8]], [0; 5]);
        assert!(
            (24..=26).contains(&lift[3]),
            "expected maximum, not add: {lift:?}"
        );
        assert_eq!(lift[3], lift[4]);
        assert_eq!(lift[2], lift[5]);
        assert!((lift[3] - 2 * lift[2]).abs() <= 2);
        for picture in pictures {
            assert!(picture[area..area + area / 4].iter().all(|&u| u == 121));
            assert!(picture[area + area / 4..].iter().all(|&v| v == 136));
        }
    }

    #[test]
    fn flash_offset_preserves_exact_legacy_graph_when_absent_or_inert() {
        let visible = pulse(0);
        let between = pulse(44);
        let duck_only = ImpactPulse {
            id: 3,
            flash: 0.0,
            ..visible
        };
        let scene = [visible, between, duck_only];
        let mut legacy = vec!["prior".to_owned()];
        let label = apply_impact_video(&mut legacy, "v", &scene, 120);
        for map in [
            BTreeMap::new(),
            BTreeMap::from([
                (between.id, ImpactFlashOffset::new(19).unwrap()),
                (duck_only.id, ImpactFlashOffset::new(-19).unwrap()),
            ]),
        ] {
            let mut graph = vec!["prior".to_owned()];
            assert_eq!(
                apply_impact_video_shifted(&mut graph, "v", &scene, &map, 120, 4),
                label
            );
            assert_eq!(graph, legacy);
        }

        let map = BTreeMap::from([(visible.id, ImpactFlashOffset::new(1_600).unwrap())]);
        let mut graph = vec!["prior".to_owned()];
        assert_eq!(
            apply_impact_video_shifted(&mut graph, "v", &[visible], &map, 120, 4),
            None
        );
        assert_eq!(graph, ["prior"]); // moved from frame zero to exclusive EOF
    }

    #[test]
    fn flash_offset_signed_support_matches_sampled_positive_ordinals() {
        let pulse = pulse(0);
        for fps in [24, 29, 60, 120, 240] {
            for frames in [0, 1, 2, 7] {
                for peak in [-4_001, -1, 0, 1, 399, 400, 1_655, 1_656, 4_399, 9_600] {
                    for (attack_samples, hold_samples, decay_samples) in [
                        (0, 0, 1),
                        (440, 0, 720),
                        (1, 1, 1),
                        (4_400, 0, 1),
                        (0, 40, 4_400),
                    ] {
                        let pulse = ImpactPulse {
                            attack_samples,
                            hold_samples,
                            decay_samples,
                            ..pulse
                        };
                        let weighted = WeightedPulse::at_peak(&pulse, peak, 1.0);
                        assert_eq!(
                            weighted.has_video_sample(fps, frames),
                            (0..frames).any(|frame| weighted.weight_at_frame(fps, frame) > 0.0),
                            "{fps} FPS, frames={frames}, peak={peak}, {pulse:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn real_shifted_flash_handles_fractional_29_fps_and_both_signed_programme_edges() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Impact tests");
        let narrow = pulse(1_654);
        let left = ImpactPulse {
            id: 2,
            decay_samples: 500,
            ..pulse(10)
        };
        let right = ImpactPulse {
            id: 3,
            attack_samples: 800,
            ..pulse(1_500)
        };
        let overlap = ImpactPulse {
            id: 4,
            flash: 0.25,
            ..pulse(0)
        };
        let sample = |scene: &[ImpactPulse], offsets: &BTreeMap<_, _>, fps, frames| {
            for pulse in scene {
                pulse.validate().unwrap();
            }
            let mut graph = Vec::new();
            let label = apply_impact_video_shifted(&mut graph, "0:v", scene, offsets, fps, frames)
                .expect("a Flash stage for this physical witness");
            let frames_arg = frames.to_string();
            let area = 32 * 18;
            let bytes = fixture(
                &tools,
                &format!("nullsrc=s=32x18:r={fps},format=yuv420p,geq=lum=80:cb=121:cr=136"),
                &graph,
                &label,
                &[
                    "-frames:v",
                    &frames_arg,
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "rawvideo",
                ],
            );
            assert_eq!(bytes.len(), frames as usize * area * 3 / 2);
            bytes
                .chunks_exact(area * 3 / 2)
                .map(|p| {
                    assert!(p[area..area + area / 4].iter().all(|&u| u == 121));
                    assert!(p[area + area / 4..].iter().all(|&v| v == 136));
                    i16::from(p[0]) - 80
                })
                .collect::<Vec<_>>()
        };
        let later = ImpactFlashOffset::new(1).unwrap();
        // Frame #1 is at 48000/29 = 1655.1724… samples, between the
        // shifted peak 1655 and exclusive end 1656. Flooring away the
        // fraction would incorrectly give full gain or discard the frame.
        let witness = impact_flash_weight_at_frame(&narrow, Some(later), 29, 1);
        assert!((witness - 24.0 / 29.0).abs() < 1e-10);
        assert_eq!(sample(&[narrow], &BTreeMap::new(), 29, 3), [0, 0, 0]);
        let shifted = sample(&[narrow], &BTreeMap::from([(narrow.id, later)]), 29, 3);
        assert_eq!([shifted[0], shifted[2]], [0, 0]);
        assert!((48..=54).contains(&shifted[1]), "{shifted:?}");

        // Signed peak -240 leaves a 0.52 decay at the first picture.
        // Signed peak 1600 is at EOF, but its attack retains 0.50 at #3.
        // The unshifted overlapping Flash is 0.25, so it must not add.
        let offsets = BTreeMap::from([
            (left.id, ImpactFlashOffset::new(-250).unwrap()),
            (right.id, ImpactFlashOffset::new(100).unwrap()),
        ]);
        let lift = sample(&[left, right, overlap], &offsets, 120, 4);
        assert!((28..=34).contains(&lift[0]), "{lift:?}");
        assert_eq!([lift[1], lift[2]], [0, 0]);
        assert!((28..=34).contains(&lift[3]), "{lift:?}");
    }

    #[test]
    fn real_stereo_audio_uses_exact_sample_offsets_max_and_constant_length() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Impact tests");
        let bed = ImpactPulse {
            attack_samples: 200,
            hold_samples: 100,
            decay_samples: 300,
            duck: 0.5,
            ..pulse(2_000)
        };
        // At sample 2_100 a second pulse takes over, not adds to the first.
        let overlap = ImpactPulse {
            duck: 0.75,
            ..pulse(2_100)
        };
        let crossing_start = ImpactPulse {
            attack_samples: 20,
            duck: 0.4,
            ..pulse(10)
        };
        for pulse in [bed, overlap, crossing_start] {
            pulse.validate().unwrap();
        }
        let mut graph = Vec::new();
        let label = apply_impact_audio(&mut graph, "0:a", &[bed, overlap, crossing_start]).unwrap();
        let bytes = fixture(
            &tools,
            "aevalsrc=exprs='0.25|0.5':s=48000:d=0.1:c=stereo",
            &graph,
            &label,
            &["-c:a", "pcm_f32le", "-f", "f32le"],
        );
        assert_eq!(bytes.len(), 4_800 * 8);
        let checks = [
            (0, 0.80),
            (10, 0.60),
            (11, 1.0),
            (1800, 1.0),
            (1900, 0.75),
            (2000, 0.50),
            (2099, 0.50),
            (2100, 0.25),
            (2250, 0.75),
            (2400, 1.0),
            (4799, 1.0),
        ];
        for (sample, gain) in checks {
            let at = sample * 8;
            let left = f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let right = f32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap());
            assert!(
                (left - 0.25 * gain).abs() <= 1e-6,
                "sample {sample}: left {left}"
            );
            assert!(
                (right - 0.5 * gain).abs() <= 1e-6,
                "sample {sample}: right {right}"
            );
        }
    }
    #[test]
    fn real_aac_encoder_receives_explicit_stereo_48khz_after_ducking() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Impact tests");
        let duck = ImpactPulse {
            attack_samples: 240,
            hold_samples: 480,
            decay_samples: 960,
            flash: 0.0,
            duck: 0.5,
            ..pulse(1_200)
        };
        duck.validate().unwrap();
        let mut graph = Vec::new();
        let label = apply_impact_audio(&mut graph, "0:a", &[duck]).unwrap();
        let aac = fixture(
            &tools,
            "aevalsrc=exprs='0.25*sin(2*PI*440*t)|0.2*sin(2*PI*770*t)':s=48000:d=0.1:c=stereo",
            &graph,
            &label,
            &["-c:a", "aac", "-b:a", "128k", "-f", "adts"],
        );
        assert!(aac.len() > 7);
        // ADTS sync word, sampling frequency index 3 = 48 kHz, and
        // channel configuration 2 = stereo.
        assert_eq!((aac[0], aac[1] >> 4), (0xff, 0x0f));
        assert_eq!((aac[2] >> 2) & 0x0f, 3);
        assert_eq!(((aac[2] & 1) << 2) | (aac[3] >> 6), 2);
    }

    fn chroma(amount: u8, direction: ImpactChromaDirection, offset_samples: i32) -> ImpactChroma {
        ImpactChroma {
            amount,
            direction,
            offset_samples,
        }
    }

    #[test]
    fn chroma_omits_exactly_zero_and_wholly_off_canvas_stages() {
        let mut graph = vec!["legacy".to_owned()];
        let spec = chroma(12, ImpactChromaDirection::Right, 9_600);
        let ordinary = pulse(2_000);
        let tiny = ImpactPulse {
            intensity: 0.07,
            ..ordinary
        };
        assert_eq!(apply_impact_chroma(&mut graph, "v", &[], 120, 10), None);
        assert_eq!(
            apply_impact_chroma(&mut graph, "v", &[(ordinary, spec)], 120, 10),
            None
        );
        assert_eq!(
            apply_impact_chroma(&mut graph, "v", &[(tiny, spec)], 120, 100),
            None
        );
        assert_eq!(graph, ["legacy"]);
    }

    #[test]
    fn opposed_fractional_strength_and_late_windows_without_a_prefix_scan() {
        use ImpactChromaDirection::{Left, Right};
        let peak = 4_000_000_000;
        let body = ImpactPulse {
            hold_samples: 800,
            ..pulse(peak)
        };
        let lighter = ImpactPulse {
            id: 91,
            intensity: 0.72,
            ..body
        };
        let stronger = ImpactPulse {
            id: 94,
            intensity: 0.73,
            ..body
        };
        let at = peak / 400;
        let both = [
            (lighter, chroma(8, Right, 0)),
            (stronger, chroma(8, Left, 0)),
        ];
        let winner = chroma_schedule(&both, 120, at + 10);
        // Both floor to 5, but the unquantized left strength was larger.
        assert_eq!(winner.changes, [(at, -5), (at + 3, 0)]);
        assert_eq!(winner.enabled, [(at, at + 2)]);
        let both = [
            (stronger, chroma(8, Right, 0)),
            (stronger, chroma(8, Left, 0)),
        ];
        assert_eq!(
            chroma_schedule(&both, 120, at + 10).changes,
            [(at, 5), (at + 3, 0)]
        );

        let head = [
            (ImpactPulse { id: 88, ..pulse(0) }, chroma(12, Right, 0)),
            both[0],
        ];
        let sparse = chroma_schedule(&head, 120, at + 10);
        assert_eq!(sparse.changes.len(), 4);
        assert_eq!(sparse.changes[0], (0, 12));
        assert_eq!(sparse.changes[2], (at, 5));
    }

    #[test]
    fn real_chromashift_matches_every_raw_plane_at_24_29_60_120() {
        use ImpactChromaDirection::{Left, Right};
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for Impact tests");
        let ramp = ImpactPulse {
            attack_samples: 2_801,
            hold_samples: 601,
            decay_samples: 2_900,
            intensity: 1.0,
            flash: 0.0,
            duck: 0.0,
            ..pulse(6503)
        };
        let opponent = ImpactPulse { id: 2, ..ramp };
        let cross_zero = ImpactPulse {
            id: 3,
            attack_samples: 1000,
            hold_samples: 100,
            decay_samples: 1200,
            intensity: 0.75,
            ..pulse(120)
        };
        let later = ImpactPulse {
            id: 4,
            attack_samples: 721,
            hold_samples: 1800,
            decay_samples: 2700,
            intensity: 0.6,
            ..pulse(17_824)
        };
        let active = [
            (ramp, chroma(12, Right, 457)),
            (opponent, chroma(12, Left, 457)),
            (cross_zero, chroma(12, Left, -200)),
            (later, chroma(12, Left, -771)),
        ];
        let mut axes = [0usize; 3];
        for fps in [24, 29, 60, 120] {
            let frames = (6 * u64::from(fps)).div_ceil(10);
            let (width, height) = (40, 16);
            let area = width * height;
            let cstride = width / 2;
            let stride = area * 3 / 2;
            let source = format!("nullsrc=s={width}x{height}:r={fps}:d=0.8,format=yuv420p,geq=lum='60+X+Y+mod(N,13)':cb='40+5*X+Y+mod(N,7)':cr='170-4*X-Y-mod(N,5)'");
            let frames_arg = frames.to_string();
            let flags = [
                "-frames:v",
                &frames_arg,
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "rawvideo",
            ];
            let legacy = fixture(
                &tools,
                &source,
                &["[0:v]null[raw]".to_owned()],
                "raw",
                &flags,
            );
            let mut graph = Vec::new();
            let out = apply_impact_chroma(&mut graph, "0:v", &active, fps, frames).unwrap();
            let actual = fixture(&tools, &source, &graph, &out, &flags);
            assert_eq!(actual.len(), stride * frames as usize);
            assert_eq!(legacy.len(), actual.len());
            for (n, (a, b)) in actual
                .chunks_exact(stride)
                .zip(legacy.chunks_exact(stride))
                .enumerate()
            {
                let sample = n as f64 * 48_000.0 / f64::from(fps);
                let maxima = |direction| {
                    active
                        .iter()
                        .filter(|(_, fx)| fx.direction == direction)
                        .map(|(p, fx)| {
                            let t = sample - f64::from(fx.offset_samples) - p.peak_sample as f64;
                            let amplitude = if t < 0.0 {
                                if p.attack_samples == 0 {
                                    0.0
                                } else {
                                    1.0 + t / f64::from(p.attack_samples)
                                }
                            } else {
                                1.0 - (t - f64::from(p.hold_samples)).max(0.0)
                                    / f64::from(p.decay_samples)
                            };
                            amplitude.clamp(0.0, 1.0)
                                * f64::from(p.intensity)
                                * f64::from(fx.amount)
                        })
                        .fold(0.0, f64::max)
                };
                let (left, right) = (maxima(Left), maxima(Right));
                let shift = if left > right {
                    -(left.floor() as i32)
                } else {
                    right.floor() as i32
                };
                axes[(shift.signum() + 1) as usize] += 1;
                assert_eq!(a[..area], b[..area], "luma changed at {fps}fps n={n}");
                for plane in 0..2 {
                    for y in 0..height / 2 {
                        let start = area + plane * area / 4 + y * cstride;
                        for x in 0..cstride {
                            let from = (x as i32 - shift).clamp(0, cstride as i32 - 1) as usize;
                            assert_eq!(
                                a[start + x],
                                b[start + from],
                                "{fps}fps n={n}, x={x}, y={y}, plane={plane}, shift={shift}"
                            );
                        }
                    }
                }
            }
        }
        assert!(axes.into_iter().all(|count| count > 0));
    }

    #[test]
    fn maximum_shift_replicates_edges_even_wider_than_the_chroma_plane() {
        let tools = MediaTools::discover().expect("local FFmpeg/FFprobe");
        for width in [2, 4, 12] {
            let height = 4;
            let area = width * height;
            for d in [ImpactChromaDirection::Left, ImpactChromaDirection::Right] {
                let source=format!("nullsrc=s={width}x{height}:r=24:d=0.05,format=yuv420p,geq=lum='32+X+Y':cb='40+10*X+Y':cr='90+4*X+Y'");
                let mut graph = vec![];
                let out =
                    apply_impact_chroma(&mut graph, "0:v", &[(pulse(0), chroma(12, d, 0))], 24, 1)
                        .unwrap();
                let data = fixture(
                    &tools,
                    &source,
                    &graph,
                    &out,
                    &[
                        "-frames:v",
                        "1",
                        "-c:v",
                        "rawvideo",
                        "-threads:v",
                        "1",
                        "-pix_fmt",
                        "yuv420p",
                        "-f",
                        "rawvideo",
                    ],
                );
                assert_eq!(data.len(), area * 3 / 2);
                let cx = if d == ImpactChromaDirection::Left {
                    width / 2 - 1
                } else {
                    0
                };
                for y in 0..height / 2 {
                    let u = area + y * width / 2;
                    let v = area + area / 4 + y * width / 2;
                    assert!(data[u..u + width / 2]
                        .iter()
                        .all(|&c| usize::from(c) == 40 + 10 * cx + y));
                    assert!(data[v..v + width / 2]
                        .iter()
                        .all(|&c| usize::from(c) == 90 + 4 * cx + y));
                }
            }
        }
    }
}
