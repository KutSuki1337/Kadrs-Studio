//! Persistent Temporal Brush V1 strokes, independent of render time and FPS.
//!
//! The authored stroke interval and Freeze anchor are absolute source
//! milliseconds. Trimming derives a new, clip-local render view without
//! altering the authored points/times. Exact frame modes store physical frame ordinals
//! and uses checked millisecond shadows only for authoring compatibility.
//! This module does not decode or render
//! frames, change duration, or decide which clip retimes are eligible.

use anyhow::{ensure, Context, Result};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;
use std::ops::Range;

pub const MAX_TEMPORAL_STROKES_PER_CLIP: usize = 8;
pub const MAX_TEMPORAL_POINTS: usize = 64;
pub const MAX_TEMPORAL_TIME_MS: u64 = 24 * 60 * 60 * 1_000;
pub const MAX_TEMPORAL_DELAY_MS: u64 = 1_000;
pub const MAX_TEMPORAL_REVERSE_CLIP_MS: u64 = 12_000;
pub const MAX_TEMPORAL_HALF_SPEED_CLIP_MS: u64 = MAX_TEMPORAL_REVERSE_CLIP_MS;
pub const MAX_TEMPORAL_DOUBLE_SPEED_CLIP_MS: u64 = MAX_TEMPORAL_REVERSE_CLIP_MS;
pub const MAX_TEMPORAL_FRAME_ECHO_CLIP_MS: u64 = MAX_TEMPORAL_REVERSE_CLIP_MS;
pub const MIN_FRAME_ECHO_DELAY_FRAMES: u8 = 1;
pub const MAX_FRAME_ECHO_DELAY_FRAMES: u8 = 8;
pub const MIN_FRAME_ECHO_MIX_PERMILLE: u16 = 1;
pub const MAX_FRAME_ECHO_MIX_PERMILLE: u16 = 1000;
pub const MIN_TEMPORAL_RADIUS: f32 = 0.002;
pub const MAX_TEMPORAL_RADIUS: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrushPoint {
    /// Canvas x, from its left edge (0) to its right edge (1).
    pub x: f32,
    /// Canvas y, from its top edge (0) to its bottom edge (1).
    pub y: f32,
}

impl BrushPoint {
    pub fn validate(self) -> Result<()> {
        ensure!(
            unit(self.x) && unit(self.y),
            "Temporal Brush coordinates must be finite and between 0 and 1"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum TemporalMode {
    /// Hold one frame of this same clip, potentially on either side of the
    /// active interval. The renderer clamps it to the currently visible trim.
    Freeze { anchor_ms: u64 },
    /// Use the earlier frame of this same clip. At the leading edge, keep
    /// sampling the trim's first visible frame, never a neighbor clip.
    Delay { delay_ms: u64 },
    /// Reverse in this brush only. Zero-based decoded ordinal interval on
    /// the authored integer-CFR original; in a render copy, clip-local.
    ReverseFrames {
        fps: u32,
        start_frame: u64,
        end_frame: u64,
    },
    /// Move forward one physical donor frame for every two output frames.
    /// The exact half-open interval is authored in source frame ordinals.
    #[serde(deserialize_with = "deserialize_half_speed_frames")]
    HalfSpeedFrames {
        fps: u32,
        start_frame: u64,
        end_frame: u64,
    },
    /// Visit every second physical frame, reaching the last included donor
    /// even for an even-length window, then hold it until exclusive OUT.
    #[serde(deserialize_with = "deserialize_double_speed_frames")]
    DoubleSpeedFrames {
        fps: u32,
        start_frame: u64,
        end_frame: u64,
    },
    /// Blend one earlier unpainted source frame and the current frame
    /// inside the brush. If the trim excludes the donor, keep current.
    #[serde(deserialize_with = "deserialize_frame_echo")]
    FrameEcho {
        fps: u32,
        start_frame: u64,
        end_frame: u64,
        delay_frames: u8,
        mix_permille: u16,
        /// Optional mix at the last included physical frame. Absence is the
        /// original constant mode; a present endpoint is never serialized null.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mix_end_permille: Option<u16>,
    },
}

impl TemporalMode {
    pub const fn is_reverse(self) -> bool {
        matches!(self, Self::ReverseFrames { .. })
    }

    pub const fn is_half_speed(self) -> bool {
        matches!(self, Self::HalfSpeedFrames { .. })
    }

    pub const fn is_double_speed(self) -> bool {
        matches!(self, Self::DoubleSpeedFrames { .. })
    }

    pub const fn is_frame_echo(self) -> bool {
        matches!(self, Self::FrameEcho { .. })
    }

    pub const fn is_exact_frame_mode(self) -> bool {
        self.is_reverse() || self.is_half_speed() || self.is_double_speed() || self.is_frame_echo()
    }
}

type FrameShadow = fn(u32, u64, u64) -> Result<(u64, u64)>;

// Only the local speed variants use this named-only path.
fn deserialize_half_speed_frames<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<(u32, u64, u64), D::Error> {
    deserialize_speed_frames(d, half_speed_frame_shadow, "half-speed")
}

fn deserialize_double_speed_frames<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<(u32, u64, u64), D::Error> {
    deserialize_speed_frames(d, double_speed_frame_shadow, "double-speed")
}

fn deserialize_speed_frames<'de, D: Deserializer<'de>>(
    d: D,
    shadow: FrameShadow,
    label: &'static str,
) -> std::result::Result<(u32, u64, u64), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        fps: u32,
        start_frame: u64,
        end_frame: u64,
    }
    struct Named(FrameShadow, &'static str);
    impl<'de> Visitor<'de> for Named {
        type Value = (u32, u64, u64);

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a named Temporal Brush {} frame interval", self.1)
        }

        fn visit_map<M: MapAccess<'de>>(
            self,
            map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let wire = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
            (self.0)(wire.fps, wire.start_frame, wire.end_frame).map_err(de::Error::custom)?;
            Ok((wire.fps, wire.start_frame, wire.end_frame))
        }
    }
    d.deserialize_map(Named(shadow, label))
}

type FrameEchoWire = (u32, u64, u64, u8, u16, Option<u16>);

fn present_frame_echo_mix_end<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<u16>, D::Error> {
    // Omission uses field default. An explicit null is not a u16 and must
    // not silently turn an authored ramp back into a legacy constant.
    u16::deserialize(d).map(Some)
}

fn deserialize_frame_echo<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<FrameEchoWire, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        fps: u32,
        start_frame: u64,
        end_frame: u64,
        delay_frames: u8,
        mix_permille: u16,
        #[serde(default, deserialize_with = "present_frame_echo_mix_end")]
        mix_end_permille: Option<u16>,
    }
    struct Named;
    impl<'de> Visitor<'de> for Named {
        type Value = FrameEchoWire;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a named Temporal Brush Frame Echo")
        }

        fn visit_map<M: MapAccess<'de>>(
            self,
            map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let w = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
            frame_echo_frame_shadow_with_ramp(
                w.fps,
                w.start_frame,
                w.end_frame,
                w.delay_frames,
                w.mix_permille,
                w.mix_end_permille,
            )
            .map_err(de::Error::custom)?;
            Ok((
                w.fps,
                w.start_frame,
                w.end_frame,
                w.delay_frames,
                w.mix_permille,
                w.mix_end_permille,
            ))
        }
    }
    d.deserialize_map(Named)
}

/// Outward-compatible millisecond display for a legacy constant Echo.
/// Visible-trim containment is checked separately.
pub fn frame_echo_frame_shadow(
    fps: u32,
    start: u64,
    end: u64,
    delay_frames: u8,
    mix_permille: u16,
) -> Result<(u64, u64)> {
    frame_echo_frame_shadow_with_ramp(fps, start, end, delay_frames, mix_permille, None)
}

/// Validate the full Echo shape and obtain its outward millisecond shadow.
/// Donor positions and mix animation never use this rounded display value.
pub fn frame_echo_frame_shadow_with_ramp(
    fps: u32,
    start: u64,
    end: u64,
    delay_frames: u8,
    mix_permille: u16,
    mix_end_permille: Option<u16>,
) -> Result<(u64, u64)> {
    ensure!(
        matches!(fps, 24 | 60 | 120),
        "Эхо кадра поддерживает только 24, 60 и 120 кадров/с"
    );
    let length = end
        .checked_sub(start)
        .context("Source OUT должен быть позже Source IN для эха кадра")?;
    let limit = u64::from(fps);
    ensure!(
        (2..=limit).contains(&length),
        "Эхо кадра требует от 2 до {limit} кадров (не более 1 секунды)"
    );
    ensure!(
        (MIN_FRAME_ECHO_DELAY_FRAMES..=MAX_FRAME_ECHO_DELAY_FRAMES).contains(&delay_frames),
        "Задержка эха кадра должна быть от {MIN_FRAME_ECHO_DELAY_FRAMES} до {MAX_FRAME_ECHO_DELAY_FRAMES} кадров"
    );
    if mix_end_permille.is_some() {
        ensure!(
            valid_frame_echo_mixes(mix_permille, mix_end_permille),
            "Линейная примесь эха кадра требует разных начального и конечного значений от 0 до {MAX_FRAME_ECHO_MIX_PERMILLE}‰"
        );
    } else {
        ensure!(
            valid_frame_echo_mixes(mix_permille, None),
            "Примесь эха кадра должна быть от {MIN_FRAME_ECHO_MIX_PERMILLE} до {MAX_FRAME_ECHO_MIX_PERMILLE}‰"
        );
    }
    let scale = u128::from(fps);
    let from = u128::from(start) * 1000 / scale;
    let to = (u128::from(end) * 1000).div_ceil(scale);
    ensure!(
        to <= u128::from(MAX_TEMPORAL_TIME_MS),
        "Эхо кадра выходит за первые 24 часа источника"
    );
    Ok((from as u64, to as u64))
}

#[inline]
fn valid_frame_echo_mixes(mix_permille: u16, mix_end_permille: Option<u16>) -> bool {
    if let Some(last) = mix_end_permille {
        mix_permille <= MAX_FRAME_ECHO_MIX_PERMILLE
            && last <= MAX_FRAME_ECHO_MIX_PERMILLE
            && mix_permille != last
    } else {
        (MIN_FRAME_ECHO_MIX_PERMILLE..=MAX_FRAME_ECHO_MIX_PERMILLE).contains(&mix_permille)
    }
}

/// Mix at a physical recipient ordinal on the authored half-open interval.
/// The final key is at end - 1. No-donor frames do not move either key.
/// FPS-specific shape and source bounds are checked by the shadow validator.
pub fn frame_echo_mix_at(
    start: u64,
    end: u64,
    n: u64,
    mix_permille: u16,
    mix_end_permille: Option<u16>,
) -> Option<u16> {
    let len = end.checked_sub(start)?;
    if !(2..=120).contains(&len)
        || !(start..end).contains(&n)
        || !valid_frame_echo_mixes(mix_permille, mix_end_permille)
    {
        return None;
    }
    let Some(last) = mix_end_permille else {
        return Some(mix_permille);
    };
    let span = u128::from(len - 1);
    let elapsed = u128::from(n - start);
    let numerator = u128::from(mix_permille) * (span - elapsed) + u128::from(last) * elapsed;
    Some(((numerator + span / 2) / span) as u16)
}

/// Physical ordinal of the one immutable past donor. All coordinates use
/// the same domain (original, or rebased at trim IN). No donor means keep
/// the live frame: never hold or borrow from outside the visible trim.
/// A valid donor can precede the authored brush interval.
pub fn frame_echo_donor(
    start: u64,
    end: u64,
    k: u64,
    visible_in: u64,
    delay_frames: u8,
) -> Option<u64> {
    if end.checked_sub(start)? < 2
        || !(start..end).contains(&k)
        || !(MIN_FRAME_ECHO_DELAY_FRAMES..=MAX_FRAME_ECHO_DELAY_FRAMES).contains(&delay_frames)
    {
        return None;
    }
    let donor = k.checked_sub(u64::from(delay_frames))?;
    (donor >= visible_in).then_some(donor)
}

/// Mix an unpainted pair of 8-bit plane samples with one half-up rounding.
/// The renderer supplies validated mix and the existing coverage/strength
/// alpha. Zero alpha (or an out-of-contract raw mix) cannot modify a byte.
#[inline]
pub fn frame_echo_blend8(current: u8, donor: u8, alpha: u8, mix_permille: u16) -> u8 {
    if alpha == 0
        || !(MIN_FRAME_ECHO_MIX_PERMILLE..=MAX_FRAME_ECHO_MIX_PERMILLE).contains(&mix_permille)
    {
        return current;
    }
    let scale = 255 * u32::from(MAX_FRAME_ECHO_MIX_PERMILLE);
    let weight = u32::from(alpha) * u32::from(mix_permille);
    let weighted = u32::from(current) * (scale - weight) + u32::from(donor) * weight;
    ((weighted + scale / 2) / scale) as u8
}

/// Compatibility-only outward rounding of an exact source frame window.
/// The donor and recipient ordinals are never inferred from this shadow.
pub fn half_speed_frame_shadow(fps: u32, start: u64, end: u64) -> Result<(u64, u64)> {
    ensure!(
        matches!(fps, 24 | 60 | 120),
        "Локальная кисть ½ поддерживает только 24, 60 и 120 кадров/с"
    );
    let length = end
        .checked_sub(start)
        .context("Source OUT должен быть позже Source IN для локальной кисти ½")?;
    let limit = u64::from(fps);
    ensure!(
        (2..=limit).contains(&length),
        "Локальная кисть ½ требует от 2 до {limit} кадров (не более 1 секунды)"
    );
    let scale = u128::from(fps);
    let from = u128::from(start) * 1000 / scale;
    let to = (u128::from(end) * 1000).div_ceil(scale);
    ensure!(
        to <= u128::from(MAX_TEMPORAL_TIME_MS),
        "Локальная кисть ½ выходит за первые 24 часа источника"
    );
    Ok((from as u64, to as u64))
}

/// Exact physical donor for recipient `k`, or None outside the window.
/// FPS, window limits and containment are checked by authoring/rendering.
pub fn half_speed_donor(start: u64, end: u64, k: u64) -> Option<u64> {
    if end.checked_sub(start)? < 2 || k >= end {
        return None;
    }
    start.checked_add(k.checked_sub(start)? / 2)
}

/// Compatibility-only outward rounding of an exact physical 2× window.
pub fn double_speed_frame_shadow(fps: u32, start: u64, end: u64) -> Result<(u64, u64)> {
    ensure!(
        matches!(fps, 24 | 60 | 120),
        "Локальная кисть 2× поддерживает только 24, 60 и 120 кадров/с"
    );
    let length = end
        .checked_sub(start)
        .context("Source OUT должен быть позже Source IN для локальной кисти 2×")?;
    let limit = u64::from(fps);
    ensure!(
        (3..=limit).contains(&length),
        "Локальная кисть 2× требует от 3 до {limit} кадров (не более 1 секунды)"
    );
    let scale = u128::from(fps);
    let from = u128::from(start) * 1000 / scale;
    let to = (u128::from(end) * 1000).div_ceil(scale);
    ensure!(
        to <= u128::from(MAX_TEMPORAL_TIME_MS),
        "Локальная кисть 2× выходит за первые 24 часа источника"
    );
    Ok((from as u64, to as u64))
}

/// Exact physical donor at `k`, clamped only to the last frame of this
/// window. Outside it (including OUT), None leaves the live frame alone.
/// FPS and trim containment are independent authoring/render guards.
pub fn double_speed_donor(start: u64, end: u64, k: u64) -> Option<u64> {
    let length = end.checked_sub(start)?;
    if length < 3 || k >= end {
        return None;
    }
    let delta = k.checked_sub(start)?;
    start.checked_add(delta.saturating_mul(2).min(length - 1))
}

/// Required distinct donors in ascending order, including the final frame
/// when an even length would otherwise have skipped it.
pub fn double_speed_distinct_donors(start: u64, end: u64) -> Option<u64> {
    let length = end.checked_sub(start)?;
    (length >= 3).then(|| length / 2 + 1)
}

/// Compatibility-only outward rounding of an exact half-open window.
/// Reverse never computes a donor or active ordinal from these shadows.
pub fn reverse_frame_shadow(fps: u32, start: u64, end: u64) -> Result<(u64, u64)> {
    ensure!(
        matches!(fps, 24 | 60 | 120),
        "Реверс кисти поддерживает только 24, 60 и 120 кадров/с"
    );
    let length = end
        .checked_sub(start)
        .context("Source OUT должен быть позже Source IN для реверса кисти")?;
    let limit = u64::from(fps);
    ensure!(
        (2..=limit).contains(&length),
        "Окно реверса должно содержать от 2 до {limit} кадров (не более 1 секунды)"
    );
    let scale = u128::from(fps);
    let from = u128::from(start) * 1000 / scale;
    let to = (u128::from(end) * 1000).div_ceil(scale);
    ensure!(
        to <= u128::from(MAX_TEMPORAL_TIME_MS),
        "Окно реверса кисти выходит за первые 24 часа источника"
    );
    Ok((from as u64, to as u64))
}

/// For the narrow ordinary 1× V1 slice, admit only a trim whose two
/// millisecond marks positively name complete physical CFR ordinals.
pub fn reverse_trim_frames(in_ms: u64, out_ms: u64, fps: u32) -> Result<(u64, u64)> {
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && in_ms < out_ms
            && out_ms <= MAX_TEMPORAL_TIME_MS
            && out_ms - in_ms <= MAX_TEMPORAL_REVERSE_CLIP_MS,
        "Для реверса кисти нужен исходный обрезанный клип до 12 секунд при 24/60/120 FPS"
    );
    let edge = |ms| -> Result<u64> {
        let clock = u128::from(ms) * u128::from(fps);
        ensure!(
            clock % 1000 == 0,
            "Обе границы обрезки V1 должны точно совпадать с кадрами исходника для реверса кисти"
        );
        u64::try_from(clock / 1000).context("Предел номера кадра реверса кисти")
    };
    Ok((edge(in_ms)?, edge(out_ms)?))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemporalStroke {
    pub id: u64,
    /// Absolute source milliseconds delimiting the half-open interval.
    pub start_ms: u64,
    pub end_ms: u64,
    pub mode: TemporalMode,
    /// One point paints a dot; multiple points form a continuous polyline.
    pub points: Vec<BrushPoint>,
    /// Radius as a fraction of the output canvas's shorter edge.
    pub radius: f32,
    /// Fraction of radius used for soft falloff (0 is hard edged).
    pub feather: f32,
    pub strength: f32,
}

impl TemporalStroke {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.id != 0, "Temporal Brush stroke ID cannot be zero");
        ensure!(
            self.start_ms < self.end_ms && self.end_ms <= MAX_TEMPORAL_TIME_MS,
            "Temporal Brush interval must be nonempty and within the first 24 hours"
        );
        match self.mode {
            TemporalMode::Freeze { anchor_ms } => ensure!(
                anchor_ms <= MAX_TEMPORAL_TIME_MS,
                "Temporal Freeze anchor must be within the first 24 hours"
            ),
            TemporalMode::Delay { delay_ms } => ensure!(
                (1..=MAX_TEMPORAL_DELAY_MS).contains(&delay_ms),
                "Temporal Delay must be between 1 and {MAX_TEMPORAL_DELAY_MS} ms"
            ),
            TemporalMode::ReverseFrames {
                fps,
                start_frame,
                end_frame,
            } => ensure!(
                reverse_frame_shadow(fps, start_frame, end_frame)? == (self.start_ms, self.end_ms),
                "Миллисекундное отображение реверса не совпадает с точными кадровыми границами"
            ),
            TemporalMode::HalfSpeedFrames {
                fps,
                start_frame,
                end_frame,
            } => ensure!(
                half_speed_frame_shadow(fps, start_frame, end_frame)?
                    == (self.start_ms, self.end_ms),
                "Миллисекундное отображение кисти ½ не совпадает с точными кадровыми границами"
            ),
            TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame,
                end_frame,
            } => ensure!(
                double_speed_frame_shadow(fps, start_frame, end_frame)?
                    == (self.start_ms, self.end_ms),
                "Миллисекундное отображение кисти 2× не совпадает с точными кадровыми границами"
            ),
            TemporalMode::FrameEcho {
                fps,
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille,
            } => ensure!(
                frame_echo_frame_shadow_with_ramp(
                    fps,
                    start_frame,
                    end_frame,
                    delay_frames,
                    mix_permille,
                    mix_end_permille,
                )? == (self.start_ms, self.end_ms),
                "Миллисекундное отображение эха кадра не совпадает с точными кадровыми границами"
            ),
        }
        ensure!(
            (1..=MAX_TEMPORAL_POINTS).contains(&self.points.len()),
            "Temporal Brush strokes must have 1–{MAX_TEMPORAL_POINTS} points"
        );
        for (i, &point) in self.points.iter().enumerate() {
            point
                .validate()
                .with_context(|| format!("Invalid Temporal Brush point {}", i + 1))?;
        }
        ensure!(
            (MIN_TEMPORAL_RADIUS..=MAX_TEMPORAL_RADIUS).contains(&self.radius),
            "Temporal Brush radius must be finite and 0.2–50% of the shorter canvas edge"
        );
        ensure!(
            unit(self.feather),
            "Temporal Brush feather must be finite and between 0 and 1"
        );
        ensure!(
            unit(self.strength),
            "Temporal Brush strength must be finite and between 0 and 1"
        );
        Ok(())
    }

    /// Intersect a validated authored stroke with the current source trim.
    /// The local speed and Echo modes require a fully visible exact window.
    /// Leading Echo recipients without a donor remain unpainted.
    /// Empty and zero-strength strokes are dormant, not invalid or deleted.
    /// The caller separately determines whether its clip's retime can render it.
    pub fn active_range(&self, trim_in_ms: u64, trim_out_ms: u64) -> Option<Range<u64>> {
        if self.mode.is_half_speed() || self.mode.is_double_speed() {
            self.local_speed_frames(trim_in_ms, trim_out_ms)?;
            return Some(self.start_ms..self.end_ms);
        }
        if self.mode.is_frame_echo() {
            self.local_frame_echo(trim_in_ms, trim_out_ms)?;
            return Some(self.start_ms..self.end_ms);
        }
        let start = self.start_ms.max(trim_in_ms);
        let end = self.end_ms.min(trim_out_ms);
        ((0.0..=1.0).contains(&self.strength) && self.strength > 0.0 && start < end)
            .then_some(start..end)
    }

    fn local_speed_frames(
        &self,
        trim_in_ms: u64,
        trim_out_ms: u64,
    ) -> Option<((u64, u64), TemporalMode)> {
        let (fps, start_frame, end_frame, shadow): (u32, u64, u64, FrameShadow) = match self.mode {
            TemporalMode::HalfSpeedFrames {
                fps,
                start_frame,
                end_frame,
            } => (fps, start_frame, end_frame, half_speed_frame_shadow),
            TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame,
                end_frame,
            } => (fps, start_frame, end_frame, double_speed_frame_shadow),
            _ => return None,
        };
        if !unit(self.strength)
            || self.strength == 0.0
            || shadow(fps, start_frame, end_frame).ok()? != (self.start_ms, self.end_ms)
        {
            return None;
        }
        let (input, output) = reverse_trim_frames(trim_in_ms, trim_out_ms, fps).ok()?;
        if end_frame > output {
            return None;
        }
        let start_frame = start_frame.checked_sub(input)?;
        let end_frame = end_frame.checked_sub(input)?;
        let mode = if self.mode.is_half_speed() {
            TemporalMode::HalfSpeedFrames {
                fps,
                start_frame,
                end_frame,
            }
        } else {
            TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame,
                end_frame,
            }
        };
        Some((shadow(fps, start_frame, end_frame).ok()?, mode))
    }

    fn local_frame_echo(
        &self,
        trim_in_ms: u64,
        trim_out_ms: u64,
    ) -> Option<((u64, u64), TemporalMode)> {
        let TemporalMode::FrameEcho {
            fps,
            start_frame,
            end_frame,
            delay_frames,
            mix_permille,
            mix_end_permille,
        } = self.mode
        else {
            return None;
        };
        if !unit(self.strength)
            || self.strength == 0.0
            || frame_echo_frame_shadow_with_ramp(
                fps,
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille,
            )
            .ok()?
                != (self.start_ms, self.end_ms)
        {
            return None;
        }
        let (input, output) = reverse_trim_frames(trim_in_ms, trim_out_ms, fps).ok()?;
        if end_frame > output {
            return None;
        }
        let start_frame = start_frame.checked_sub(input)?;
        let end_frame = end_frame.checked_sub(input)?;
        // The last recipient necessarily has the latest possible donor.
        // This only checks existence, never rewrites leading recipients.
        frame_echo_donor(
            start_frame,
            end_frame,
            end_frame.checked_sub(1)?,
            0,
            delay_frames,
        )?;
        let shadow = frame_echo_frame_shadow_with_ramp(
            fps,
            start_frame,
            end_frame,
            delay_frames,
            mix_permille,
            mix_end_permille,
        )
        .ok()?;
        Some((
            shadow,
            TemporalMode::FrameEcho {
                fps,
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille,
            },
        ))
    }

    /// A temporary copy for rendering a validated stroke on an eligible clip.
    /// Output times are relative to the visible trim; its Freeze anchor is
    /// clamped to the nearest included source millisecond before rebasing.
    /// Delay is a duration, so it remains unchanged. Never save this copy back
    /// as the authored stroke; narrower trims must not alter persisted data.
    pub fn trimmed_local(&self, trim_in_ms: u64, trim_out_ms: u64) -> Option<Self> {
        if let TemporalMode::ReverseFrames {
            fps,
            start_frame,
            end_frame,
        } = self.mode
        {
            let (input, output) = reverse_trim_frames(trim_in_ms, trim_out_ms, fps).ok()?;
            if !self.strength.is_finite()
                || self.strength <= 0.0
                || self.strength > 1.0
                || end_frame > output
            {
                return None;
            }
            let start_frame = start_frame.checked_sub(input)?;
            let end_frame = end_frame.checked_sub(input)?;
            let (start_ms, end_ms) = reverse_frame_shadow(fps, start_frame, end_frame).ok()?;
            return Some(Self {
                start_ms,
                end_ms,
                mode: TemporalMode::ReverseFrames {
                    fps,
                    start_frame,
                    end_frame,
                },
                ..self.clone()
            });
        }
        if self.mode.is_half_speed() || self.mode.is_double_speed() {
            let ((start_ms, end_ms), mode) = self.local_speed_frames(trim_in_ms, trim_out_ms)?;
            return Some(Self {
                start_ms,
                end_ms,
                mode,
                ..self.clone()
            });
        }
        if self.mode.is_frame_echo() {
            let ((start_ms, end_ms), mode) = self.local_frame_echo(trim_in_ms, trim_out_ms)?;
            return Some(Self {
                start_ms,
                end_ms,
                mode,
                ..self.clone()
            });
        }
        let range = self.active_range(trim_in_ms, trim_out_ms)?;
        let mode = match self.mode {
            TemporalMode::Freeze { anchor_ms } => TemporalMode::Freeze {
                anchor_ms: anchor_ms.clamp(trim_in_ms, trim_out_ms - 1) - trim_in_ms,
            },
            delay @ TemporalMode::Delay { .. } => delay,
            TemporalMode::ReverseFrames { .. }
            | TemporalMode::HalfSpeedFrames { .. }
            | TemporalMode::DoubleSpeedFrames { .. }
            | TemporalMode::FrameEcho { .. } => return None,
        };
        Some(Self {
            start_ms: range.start - trim_in_ms,
            end_ms: range.end - trim_in_ms,
            mode,
            ..self.clone()
        })
    }

    /// Model-clock reference for a source millisecond inside the active range.
    /// This does not quantize to frames; CFR renderers use their output clock.
    pub fn reference_at_ms(
        &self,
        source_ms: u64,
        trim_in_ms: u64,
        trim_out_ms: u64,
    ) -> Option<u64> {
        if !self
            .active_range(trim_in_ms, trim_out_ms)?
            .contains(&source_ms)
        {
            return None;
        }
        Some(match self.mode {
            TemporalMode::Freeze { anchor_ms } => anchor_ms.clamp(trim_in_ms, trim_out_ms - 1),
            TemporalMode::Delay { delay_ms } => source_ms.saturating_sub(delay_ms).max(trim_in_ms),
            TemporalMode::ReverseFrames { .. }
            | TemporalMode::HalfSpeedFrames { .. }
            | TemporalMode::DoubleSpeedFrames { .. }
            | TemporalMode::FrameEcho { .. } => return None,
        })
    }
}

/// Validate authoring data for one source clip, without requiring the current
/// trim, playback mode or project dimensions to render its stored strokes.
pub fn validate_temporal_strokes(strokes: &[TemporalStroke]) -> Result<()> {
    ensure!(
        strokes.len() <= MAX_TEMPORAL_STROKES_PER_CLIP,
        "Temporal Brush supports at most {MAX_TEMPORAL_STROKES_PER_CLIP} strokes per clip"
    );
    for (i, stroke) in strokes.iter().enumerate() {
        stroke
            .validate()
            .with_context(|| format!("Invalid Temporal Brush stroke {}", i + 1))?;
        ensure!(
            !strokes[..i].iter().any(|previous| previous.id == stroke.id),
            "Temporal Brush stroke ID {} is repeated",
            stroke.id
        );
    }
    Ok(())
}

fn unit(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke() -> TemporalStroke {
        TemporalStroke {
            id: 1,
            start_ms: 450,
            end_ms: 1_050,
            mode: TemporalMode::Freeze { anchor_ms: 1_200 },
            points: vec![
                BrushPoint { x: 0.22, y: 0.78 },
                BrushPoint { x: 1.0, y: 0.0 },
            ],
            radius: 0.125,
            feather: 0.5,
            strength: 0.8,
        }
    }

    #[test]
    fn reverse_uses_absolute_then_clip_local_ordinals_without_millisecond_recovery() {
        for (fps, from, to, lim) in [(24, 125, 500, 3), (60, 150, 500, 9), (120, 100, 350, 12)] {
            assert_eq!(reverse_trim_frames(from, to, fps).unwrap().0, lim);
            let edge = lim + 1;
            let (start_ms, end_ms) = reverse_frame_shadow(fps, edge, edge + 3).unwrap();
            let mut item = stroke();
            item.mode = TemporalMode::ReverseFrames {
                fps,
                start_frame: edge,
                end_frame: edge + 3,
            };
            item.start_ms = start_ms;
            item.end_ms = end_ms;
            item.validate().unwrap();
            let persisted = serde_json::to_vec(&item).unwrap();
            let local = item.trimmed_local(from, to).unwrap();
            assert_eq!(
                local.mode,
                TemporalMode::ReverseFrames {
                    fps,
                    start_frame: 1,
                    end_frame: 4
                }
            );
            assert_eq!(
                (local.start_ms, local.end_ms),
                reverse_frame_shadow(fps, 1, 4).unwrap()
            );
            assert_eq!(item.reference_at_ms(start_ms, from, to), None);
            assert!(item.trimmed_local(from + 1, to).is_none());
            assert_eq!(
                serde_json::from_slice::<TemporalStroke>(&persisted).unwrap(),
                item
            );
            item.start_ms += 1;
            assert!(item.validate().is_err());
        }
        assert_eq!(reverse_frame_shadow(120, 13, 16).unwrap(), (108, 134));
        assert!(reverse_frame_shadow(24, 4, 5).is_err());
        assert!(reverse_frame_shadow(24, 4, 29).is_err());
        assert!(reverse_frame_shadow(30, 0, 2).is_err());
        assert!(reverse_frame_shadow(120, u64::MAX - 2, u64::MAX).is_err());
        assert!(reverse_trim_frames(0, 12_025, 120).is_err());
    }

    #[test]
    fn exact_half_open_range_and_trim_clamp_do_not_rebase_authored_data() {
        let s = stroke();
        let authored = serde_json::to_vec(&s).unwrap();
        assert_eq!(s.active_range(500, 930), Some(500..930));
        assert_eq!(s.reference_at_ms(499, 500, 930), None);
        assert_eq!(s.reference_at_ms(500, 500, 930), Some(929));
        assert_eq!(s.reference_at_ms(929, 500, 930), Some(929));
        assert_eq!(s.reference_at_ms(930, 500, 930), None);
        let normalized = s.trimmed_local(500, 930).unwrap();
        assert_eq!((normalized.start_ms, normalized.end_ms), (0, 430));
        assert_eq!(normalized.mode, TemporalMode::Freeze { anchor_ms: 429 });
        assert_eq!(normalized.points, s.points);
        assert_eq!(normalized.radius, s.radius);
        assert_eq!(normalized.feather, s.feather);
        assert_eq!(normalized.strength, s.strength);
        assert_eq!(s.active_range(1_050, 1_700), None);
        assert_eq!(s.trimmed_local(1_050, 1_700), None);
        assert_eq!(s.active_range(900, 900), None);
        assert_eq!(serde_json::to_vec(&s).unwrap(), authored);
        validate_temporal_strokes(&[s]).unwrap();
    }

    #[test]
    fn earlier_and_later_freeze_anchors_and_delay_never_leave_the_clip() {
        let mut s = stroke();
        assert_eq!(s.reference_at_ms(710, 300, 1_600), Some(1_200));
        s.mode = TemporalMode::Freeze { anchor_ms: 25 };
        s.validate().unwrap();
        assert_eq!(
            s.trimmed_local(330, 1_600).unwrap().mode,
            TemporalMode::Freeze { anchor_ms: 0 }
        );
        assert_eq!(s.reference_at_ms(710, 330, 1_600), Some(330));
        s.mode = TemporalMode::Delay { delay_ms: 300 };
        let local = s.trimmed_local(400, 1_600).unwrap();
        assert_eq!((local.start_ms, local.end_ms), (50, 650));
        assert_eq!(local.mode, s.mode);
        assert_eq!(s.reference_at_ms(450, 400, 1_600), Some(400));
        assert_eq!(s.reference_at_ms(700, 400, 1_600), Some(400));
        assert_eq!(s.reference_at_ms(701, 400, 1_600), Some(401));
        assert_eq!(s.reference_at_ms(1_050, 400, 1_600), None);
        s.strength = 0.0;
        s.validate().unwrap();
        assert_eq!(s.trimmed_local(400, 1_600), None);
    }

    #[test]
    fn finite_normalized_coordinates_points_radius_and_feather_are_bounded() {
        let base = stroke();
        let dot = BrushPoint { x: 0.0, y: 1.0 };
        TemporalStroke {
            points: vec![dot; MAX_TEMPORAL_POINTS],
            radius: MIN_TEMPORAL_RADIUS,
            feather: 0.0,
            strength: 1.0,
            ..base.clone()
        }
        .validate()
        .unwrap();
        TemporalStroke {
            points: vec![dot],
            radius: MAX_TEMPORAL_RADIUS,
            feather: 1.0,
            ..base.clone()
        }
        .validate()
        .unwrap();
        for bad in [
            TemporalStroke {
                points: vec![],
                ..base.clone()
            },
            TemporalStroke {
                points: vec![dot; MAX_TEMPORAL_POINTS + 1],
                ..base.clone()
            },
            TemporalStroke {
                points: vec![BrushPoint { x: f32::NAN, ..dot }],
                ..base.clone()
            },
            TemporalStroke {
                points: vec![BrushPoint {
                    y: f32::INFINITY,
                    ..dot
                }],
                ..base.clone()
            },
            TemporalStroke {
                points: vec![BrushPoint { x: -0.01, ..dot }],
                ..base.clone()
            },
            TemporalStroke {
                points: vec![BrushPoint { y: 1.01, ..dot }],
                ..base.clone()
            },
            TemporalStroke {
                radius: 0.0,
                ..base.clone()
            },
            TemporalStroke {
                radius: 0.51,
                ..base.clone()
            },
            TemporalStroke {
                radius: f32::NAN,
                ..base.clone()
            },
            TemporalStroke {
                feather: f32::NAN,
                ..base.clone()
            },
            TemporalStroke {
                feather: 1.1,
                ..base.clone()
            },
            TemporalStroke {
                strength: f32::NEG_INFINITY,
                ..base.clone()
            },
            TemporalStroke {
                strength: 1.01,
                ..base.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn author_clock_modes_counts_and_ids_reject_bad_data() {
        let s = stroke();
        let at_limit = TemporalStroke {
            start_ms: MAX_TEMPORAL_TIME_MS - 1,
            end_ms: MAX_TEMPORAL_TIME_MS,
            mode: TemporalMode::Freeze {
                anchor_ms: MAX_TEMPORAL_TIME_MS,
            },
            ..s.clone()
        };
        at_limit.validate().unwrap();
        for bad in [
            TemporalStroke { id: 0, ..s.clone() },
            TemporalStroke {
                start_ms: s.end_ms,
                ..s.clone()
            },
            TemporalStroke {
                start_ms: s.end_ms + 1,
                ..s.clone()
            },
            TemporalStroke {
                end_ms: MAX_TEMPORAL_TIME_MS + 1,
                ..s.clone()
            },
            TemporalStroke {
                mode: TemporalMode::Freeze {
                    anchor_ms: u64::MAX,
                },
                ..s.clone()
            },
            TemporalStroke {
                mode: TemporalMode::Delay { delay_ms: 0 },
                ..s.clone()
            },
            TemporalStroke {
                mode: TemporalMode::Delay {
                    delay_ms: MAX_TEMPORAL_DELAY_MS + 1,
                },
                ..s.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let mut many: Vec<_> = (1..=MAX_TEMPORAL_STROKES_PER_CLIP as u64)
            .map(|id| TemporalStroke { id, ..s.clone() })
            .collect();
        validate_temporal_strokes(&many).unwrap();
        many.push(TemporalStroke {
            id: 42,
            ..s.clone()
        });
        assert!(validate_temporal_strokes(&many).is_err());
        assert!(validate_temporal_strokes(&[s.clone(), s]).is_err());
    }

    #[test]
    fn stored_serde_modes_coordinates_and_bounds_roundtrip() {
        let strokes = vec![
            stroke(),
            TemporalStroke {
                id: 2,
                mode: TemporalMode::Delay {
                    delay_ms: MAX_TEMPORAL_DELAY_MS,
                },
                ..stroke()
            },
        ];
        let json = serde_json::to_vec_pretty(&strokes).unwrap();
        let reread: Vec<TemporalStroke> = serde_json::from_slice(&json).unwrap();
        assert_eq!(reread, strokes);
        validate_temporal_strokes(&reread).unwrap();
        let mut invalid = serde_json::to_value(&strokes[0]).unwrap();
        invalid["mode"]["Freeze"]["outside"] = serde_json::json!("unrelated.mp4");
        assert!(serde_json::from_value::<TemporalStroke>(invalid).is_err());
    }
}

#[cfg(test)]
mod half_speed_tests {
    use super::*;

    fn item(fps: u32, start_frame: u64, end_frame: u64) -> TemporalStroke {
        let (start_ms, end_ms) = half_speed_frame_shadow(fps, start_frame, end_frame).unwrap();
        TemporalStroke {
            id: 36,
            start_ms,
            end_ms,
            mode: TemporalMode::HalfSpeedFrames {
                fps,
                start_frame,
                end_frame,
            },
            points: vec![BrushPoint { x: 0.2, y: 0.8 }],
            radius: 0.2,
            feather: 0.5,
            strength: 1.0,
        }
    }

    #[test]
    fn every_window_length_maps_to_the_exact_ascending_repeat_bank() {
        let mut checked = 0;
        for fps in [24u32, 60, 120] {
            for length in 2..=u64::from(fps) {
                for start in [0, 1, 119, u64::MAX - 120] {
                    let end = start + length;
                    // Independent construction: each increasing donor is
                    // emitted twice, but the last has only one recipient
                    // when the window length is odd.
                    let mut expected = Vec::new();
                    for donor in start..end {
                        expected.extend([donor, donor]);
                        if expected.len() >= length as usize {
                            expected.truncate(length as usize);
                            break;
                        }
                    }
                    for (recipient, donor) in (start..end).zip(expected) {
                        checked += 1;
                        assert_eq!(half_speed_donor(start, end, recipient), Some(donor));
                    }
                    if start > 0 {
                        assert_eq!(half_speed_donor(start, end, start - 1), None);
                    }
                    assert_eq!(half_speed_donor(start, end, end), None);
                }
            }
        }
        assert_eq!(
            (119..124)
                .map(|k| half_speed_donor(119, 124, k).unwrap())
                .collect::<Vec<_>>(),
            vec![119, 119, 120, 120, 121]
        );
        assert_eq!(half_speed_donor(7, 9, 7), Some(7));
        assert_eq!(half_speed_donor(7, 9, 8), Some(7));
        assert_eq!(half_speed_donor(7, 8, 7), None);
        assert_eq!(half_speed_donor(7, 7, 7), None);
        assert_eq!(half_speed_donor(u64::MAX, 2, 2), None);
        assert_eq!(
            half_speed_donor(u64::MAX - 2, u64::MAX, u64::MAX - 1),
            Some(u64::MAX - 2)
        );
        println!("{checked} exact physical recipient mappings");
    }

    #[test]
    fn exact_outward_shadows_and_24h_boundary_without_overflow() -> Result<()> {
        for fps in [24u32, 60, 120] {
            let scale = u64::from(fps);
            for start in 0..scale {
                for length in 2..=scale {
                    let end = start + length;
                    let (left, right) = half_speed_frame_shadow(fps, start, end)?;
                    assert!(left * scale <= start * 1_000 && (left + 1) * scale > start * 1_000);
                    assert!(right * scale >= end * 1_000 && (right - 1) * scale < end * 1_000);
                }
            }
            let last = MAX_TEMPORAL_TIME_MS / 1_000 * scale;
            let (_, at_end) = half_speed_frame_shadow(fps, last - 2, last)?;
            assert_eq!(at_end, MAX_TEMPORAL_TIME_MS);
            assert!(half_speed_frame_shadow(fps, last - 1, last + 1).is_err());
            for (start, end) in [
                (1, 0),
                (1, 1),
                (5, 6),
                (0, scale + 1),
                (u64::MAX - 2, u64::MAX),
            ] {
                assert!(half_speed_frame_shadow(fps, start, end).is_err());
            }
        }
        for unsupported in [0, 25, 30, 48, 59, 119, 240, u32::MAX] {
            assert!(half_speed_frame_shadow(unsupported, 0, 2).is_err());
        }
        assert_eq!(half_speed_frame_shadow(120, 119, 124)?, (991, 1_034));
        Ok(())
    }

    #[test]
    fn rebase_the_whole_authored_window_or_refuse_without_clamping() -> Result<()> {
        for fps in [24u32, 60, 120] {
            let middle = u64::from(fps / 2);
            let input = u64::from(fps / 4);
            let original = item(fps, middle - 2, middle + 3);
            original.validate()?;
            assert!(!original.mode.is_reverse());
            assert!(original.mode.is_half_speed());
            assert!(original.mode.is_exact_frame_mode());
            let original_wire = serde_json::to_vec(&original)?;
            let rebased = original.trimmed_local(250, 750).unwrap();
            rebased.validate()?;
            let start = middle - 2 - input;
            let end = middle + 3 - input;
            assert_eq!(
                rebased.mode,
                TemporalMode::HalfSpeedFrames {
                    fps,
                    start_frame: start,
                    end_frame: end
                }
            );
            let shadow = half_speed_frame_shadow(fps, start, end)?;
            assert_eq!((rebased.start_ms, rebased.end_ms), shadow);
            assert_eq!(rebased.points, original.points);
            assert_eq!(rebased.radius, original.radius);
            assert_eq!(rebased.feather, original.feather);
            assert_eq!(rebased.strength, original.strength);
            assert_eq!(
                original.active_range(250, 750),
                Some(original.start_ms..original.end_ms)
            );
            for k in start..end {
                assert_eq!(
                    half_speed_donor(start, end, k).map(|d| d + input),
                    half_speed_donor(middle - 2, middle + 3, k + input)
                );
            }
            for (left, right) in [(500, 750), (250, 500), (251, 750), (250, 751), (0, 12_250)] {
                assert!(
                    original.trimmed_local(left, right).is_none(),
                    "{fps}: {left}..{right}"
                );
                assert!(
                    original.active_range(left, right).is_none(),
                    "{fps}: {left}..{right}"
                );
            }
            assert_eq!(original.reference_at_ms(original.start_ms, 250, 750), None);
            assert_eq!(serde_json::to_vec(&original)?, original_wire);
            assert_eq!(
                serde_json::from_slice::<TemporalStroke>(&original_wire)?,
                original
            );
            for strength in [0.0, -0.0, -1.0, 1.001, f32::INFINITY, f32::NAN] {
                let inactive = TemporalStroke {
                    strength,
                    ..original.clone()
                };
                assert!(inactive.trimmed_local(250, 750).is_none());
            }
            let stale = TemporalStroke {
                start_ms: original.start_ms + 1,
                ..original
            };
            assert!(stale.validate().is_err());
            assert!(stale.trimmed_local(250, 750).is_none());
        }
        Ok(())
    }

    #[test]
    fn new_wire_is_named_and_strict_and_previous_wire_is_still_exact() -> Result<()> {
        let active = item(120, 119, 124);
        let good = r#"{"HalfSpeedFrames":{"fps":120,"start_frame":119,"end_frame":124}}"#;
        assert_eq!(serde_json::to_string(&active.mode)?, good);
        assert_eq!(serde_json::from_str::<TemporalMode>(good)?, active.mode);
        assert_eq!(
            serde_json::from_value::<TemporalMode>(serde_json::to_value(active.mode)?)?,
            active.mode,
        );
        for bad in [
            r#"{"HalfSpeedFrames":[120,119,124]}"#,
            r#"{"HalfSpeedFrames":null}"#,
            r#""HalfSpeedFrames""#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":119}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":119,"end_frame":124,"extra":0}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"fps":120,"start_frame":119,"end_frame":124}}"#,
            r#"{"HalfSpeedFrames":{"fps":"120","start_frame":119,"end_frame":124}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":119.0,"end_frame":124}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":-1,"end_frame":124}}"#,
            r#"{"HalfSpeedFrames":{"fps":30,"start_frame":119,"end_frame":124}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":119,"end_frame":120}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":0,"end_frame":121}}"#,
            r#"{"HalfSpeedFrames":{"fps":120,"start_frame":18446744073709551613,"end_frame":18446744073709551615}}"#,
        ] {
            assert!(serde_json::from_str::<TemporalMode>(bad).is_err(), "{bad}");
        }
        for (old, mode) in [
            (
                r#"{"Freeze":{"anchor_ms":7}}"#,
                TemporalMode::Freeze { anchor_ms: 7 },
            ),
            (
                r#"{"Delay":{"delay_ms":12}}"#,
                TemporalMode::Delay { delay_ms: 12 },
            ),
            (
                r#"{"ReverseFrames":{"fps":120,"start_frame":119,"end_frame":124}}"#,
                TemporalMode::ReverseFrames {
                    fps: 120,
                    start_frame: 119,
                    end_frame: 124,
                },
            ),
        ] {
            assert_eq!(serde_json::from_str::<TemporalMode>(old)?, mode);
            assert_eq!(serde_json::to_string(&mode)?, old);
            assert!(!mode.is_half_speed());
            assert_eq!(mode.is_exact_frame_mode(), mode.is_reverse());
        }
        Ok(())
    }
}

#[cfg(test)]
mod double_speed_tests {
    use super::*;

    fn item(fps: u32, start_frame: u64, end_frame: u64) -> TemporalStroke {
        let (start_ms, end_ms) = double_speed_frame_shadow(fps, start_frame, end_frame).unwrap();
        TemporalStroke {
            id: 26,
            start_ms,
            end_ms,
            mode: TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame,
                end_frame,
            },
            points: vec![BrushPoint { x: 0.25, y: 0.75 }],
            radius: 0.15,
            feather: 0.3,
            strength: 1.0,
        }
    }

    #[test]
    fn all_frame_rates_lengths_and_offsets_match_the_independent_bank_and_hold() {
        let mut checked = 0;
        for fps in [24u64, 60, 120] {
            for n in 3..=fps {
                for start in [0, 119, 421, u64::MAX - 120] {
                    let end = start + n;
                    let mut bank = (start..end).step_by(2).collect::<Vec<_>>();
                    if bank.last() != Some(&(end - 1)) {
                        bank.push(end - 1);
                    }
                    assert_eq!(
                        double_speed_distinct_donors(start, end),
                        Some(bank.len() as u64)
                    );
                    let held = bank.iter().copied().chain(std::iter::repeat(end - 1));
                    for (recipient, expected) in (start..end).zip(held) {
                        assert_eq!(double_speed_donor(start, end, recipient), Some(expected));
                        checked += 1;
                    }
                    if start != 0 {
                        assert_eq!(double_speed_donor(start, end, start - 1), None);
                    }
                    assert_eq!(double_speed_donor(start, end, end), None);
                }
            }
        }
        for (end, expected) in [
            (124, vec![119, 121, 123, 123, 123]),
            (125, vec![119, 121, 123, 124, 124, 124]),
        ] {
            assert_eq!(
                (119..end)
                    .map(|k| double_speed_donor(119, end, k).unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(double_speed_distinct_donors(7, 10), Some(2));
        assert_eq!(double_speed_distinct_donors(1, 121), Some(61));
        println!("{checked} physical 2× recipient mappings incl endpoint holds");
    }

    #[test]
    fn odds_evens_and_untrusted_large_ordinals_keep_all_arithmetic_bounded() -> Result<()> {
        for fps in [24u32, 60, 120] {
            let scale = u64::from(fps);
            for start in 0..scale {
                for length in 3..=scale {
                    let end = start + length;
                    let (a, b) = double_speed_frame_shadow(fps, start, end)?;
                    assert!(a * scale <= start * 1000 && (a + 1) * scale > start * 1000);
                    assert!((b - 1) * scale < end * 1000 && b * scale >= end * 1000);
                }
            }
            let boundary = MAX_TEMPORAL_TIME_MS / 1000 * scale;
            assert_eq!(
                double_speed_frame_shadow(fps, boundary - 3, boundary)?.1,
                MAX_TEMPORAL_TIME_MS
            );
            for (s, e) in [
                (u64::MAX - 3, u64::MAX),
                (1, 0),
                (0, scale + 1),
                (0, 2),
                (boundary - 2, boundary + 1),
            ] {
                assert!(double_speed_frame_shadow(fps, s, e).is_err());
            }
        }
        for fps in [0, 25, 30, 48, 240, u32::MAX] {
            assert!(double_speed_frame_shadow(fps, 0, 3).is_err());
        }
        for (s, e) in [(8, 7), (8, 8), (8, 9), (8, 10)] {
            assert!(double_speed_distinct_donors(s, e).is_none());
            assert!(double_speed_donor(s, e, s).is_none());
        }
        // These cannot be authored windows. They exercise the public
        // arithmetic helpers without relying on the small model bounds.
        assert_eq!(
            double_speed_donor(0, u64::MAX, u64::MAX - 1),
            Some(u64::MAX - 1)
        );
        assert_eq!(
            double_speed_donor(u64::MAX - 3, u64::MAX, u64::MAX - 2),
            Some(u64::MAX - 1)
        );
        assert_eq!(
            double_speed_distinct_donors(0, u64::MAX),
            Some(u64::MAX / 2 + 1)
        );
        Ok(())
    }

    #[test]
    fn whole_exact_window_rebases_at_nonzero_trim_and_exact_exclusive_right_edge() -> Result<()> {
        for fps in [24u32, 60, 120] {
            let input = u64::from(fps) / 4;
            let edge = u64::from(fps) * 3 / 4;
            let original = item(fps, edge - 5, edge);
            original.validate()?;
            assert!(original.mode.is_double_speed());
            assert!(original.mode.is_exact_frame_mode());
            assert!(!original.mode.is_reverse());
            assert!(!original.mode.is_half_speed());
            assert_eq!(original.end_ms, 750);
            let wire = serde_json::to_vec(&original)?;
            let local = original.trimmed_local(250, 750).unwrap();
            local.validate()?;
            assert_eq!(
                local.mode,
                TemporalMode::DoubleSpeedFrames {
                    fps,
                    start_frame: edge - input - 5,
                    end_frame: edge - input
                }
            );
            assert_eq!(local.end_ms, 500);
            assert_eq!(local.points, original.points);
            assert_eq!(local.radius, original.radius);
            assert_eq!(local.feather, original.feather);
            assert_eq!(local.strength, original.strength);
            assert!(original.trimmed_local(251, 750).is_none());
            assert!(original.trimmed_local(250, 749).is_none());
            assert!(original.trimmed_local(0, 12_250).is_none());
            assert_eq!(original.reference_at_ms(original.start_ms, 250, 750), None);
            assert_eq!(serde_json::to_vec(&original)?, wire);
            for strength in [0.0, -0.0, -1.0, 1.01, f32::NAN, f32::INFINITY] {
                let inactive = TemporalStroke {
                    strength,
                    ..original.clone()
                };
                assert!(inactive.trimmed_local(250, 750).is_none());
            }
            let split = item(fps, u64::from(fps) / 2 - 2, u64::from(fps) / 2 + 3);
            assert!(split.trimmed_local(500, 750).is_none());
            assert!(split.trimmed_local(250, 500).is_none());
            assert!(split.active_range(250, 500).is_none());
            let invalid = TemporalStroke {
                start_ms: original.start_ms + 1,
                ..original
            };
            assert!(invalid.validate().is_err());
            assert!(invalid.trimmed_local(250, 750).is_none());
        }
        Ok(())
    }

    #[test]
    fn wire_is_strict_for_2x_and_keeps_half_speed_bytes_and_bounds() -> Result<()> {
        let good = r#"{"DoubleSpeedFrames":{"fps":120,"start_frame":119,"end_frame":124}}"#;
        let a: TemporalMode = serde_json::from_str(good)?;
        assert_eq!(a, item(120, 119, 124).mode);
        assert_eq!(serde_json::to_string(&a)?, good);
        assert_eq!(
            serde_json::from_value::<TemporalMode>(serde_json::to_value(a)?)?,
            a
        );
        let half = r#"{"HalfSpeedFrames":{"fps":24,"start_frame":3,"end_frame":5}}"#;
        let half_mode: TemporalMode = serde_json::from_str(half)?;
        assert!(half_mode.is_half_speed());
        assert!(!half_mode.is_double_speed());
        assert_eq!(serde_json::to_string(&half_mode)?, half);
        for invalid in [
            good.replace("120", "30"),
            good.replace("124", "120"),
            good.replace("119", "119.0"),
            good.replace("119", "\"119\""),
            good.replace("119", "-1"),
            good.replace("\"fps\":120,", ""),
            good.replace("\"fps\":120", "\"fps\":120,\"fps\":120"),
            good.replace("\"fps\":120", "\"fps\":120,\"extra\":0"),
            r#"{"DoubleSpeedFrames":[120,119,124]}"#.to_string(),
            r#"{"DoubleSpeedFrames":null}"#.to_string(),
            r#""DoubleSpeedFrames""#.to_string(),
        ] {
            assert!(
                serde_json::from_str::<TemporalMode>(&invalid).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod frame_echo_tests {
    use super::*;

    fn item(
        fps: u32,
        start_frame: u64,
        end_frame: u64,
        delay_frames: u8,
        mix_permille: u16,
    ) -> TemporalStroke {
        item_with_mix(
            fps,
            start_frame,
            end_frame,
            delay_frames,
            mix_permille,
            None,
        )
    }

    pub(super) fn item_with_mix(
        fps: u32,
        start_frame: u64,
        end_frame: u64,
        delay_frames: u8,
        mix_permille: u16,
        mix_end_permille: Option<u16>,
    ) -> TemporalStroke {
        let (start_ms, end_ms) = frame_echo_frame_shadow_with_ramp(
            fps,
            start_frame,
            end_frame,
            delay_frames,
            mix_permille,
            mix_end_permille,
        )
        .unwrap();
        TemporalStroke {
            id: 79,
            start_ms,
            end_ms,
            mode: TemporalMode::FrameEcho {
                fps,
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille,
            },
            points: vec![BrushPoint { x: 0.21, y: 0.82 }],
            radius: 0.15,
            feather: 0.31,
            strength: 0.91,
        }
    }

    #[test]
    fn causal_donor_preserves_leading_live_frames_and_never_uses_painted_feedback() {
        let mut checked = 0;
        for fps in [24u64, 60, 120] {
            for length in 2..=fps {
                for delay in 1..=8u8 {
                    for (start, visible) in
                        [(0, 0), (7, 7), (119, 117), (u64::MAX - 120, u64::MAX - 120)]
                    {
                        let end = start + length;
                        for k in start..end {
                            let absolute = i128::from(k) - i128::from(delay);
                            let expected =
                                (absolute >= i128::from(visible)).then(|| absolute as u64);
                            assert_eq!(frame_echo_donor(start, end, k, visible, delay), expected);
                            checked += 1;
                        }
                        if start > 0 {
                            assert_eq!(
                                frame_echo_donor(start, end, start - 1, visible, delay),
                                None
                            );
                        }
                        assert_eq!(frame_echo_donor(start, end, end, visible, delay), None);
                    }
                }
            }
        }
        assert_eq!(frame_echo_donor(8, 9, 8, 0, 1), None);
        assert_eq!(frame_echo_donor(u64::MAX, 0, 0, 0, 1), None);
        assert_eq!(frame_echo_donor(8, 12, 8, 0, 9), None);
        assert_eq!(frame_echo_donor(8, 12, 8, 0, 0), None);
        let source = [20, 200, 30, 250, 10, 75];
        let mut painted = source;
        for n in 0..source.len() {
            if let Some(d) = frame_echo_donor(0, 5, n as u64, 0, 1) {
                painted[n] = frame_echo_blend8(source[n], source[d as usize], 255, 500);
            }
        }
        assert_eq!(painted, [20, 110, 115, 140, 130, 75]);
        assert_ne!(
            painted[2],
            frame_echo_blend8(source[2], painted[1], 255, 500)
        );
        println!("{checked} exact causal recipient checks, including visible leading bypass and bounded u64 edges");
    }

    #[test]
    fn exact_rebase_preserves_controls_and_refuses_entirely_noncausal_windows() -> Result<()> {
        for fps in [24u32, 60, 120] {
            let input = u64::from(fps) / 4;
            let source = item(fps, input + 1, input + 6, 3, 736);
            source.validate()?;
            assert!(source.mode.is_exact_frame_mode() && source.mode.is_frame_echo());
            assert!(
                !source.mode.is_reverse()
                    && !source.mode.is_half_speed()
                    && !source.mode.is_double_speed()
            );
            let prior = serde_json::to_vec(&source)?;
            let local = source.trimmed_local(250, 750).unwrap();
            assert_eq!(
                local.mode,
                TemporalMode::FrameEcho {
                    fps,
                    start_frame: 1,
                    end_frame: 6,
                    delay_frames: 3,
                    mix_permille: 736,
                    mix_end_permille: None,
                }
            );
            assert_eq!(
                (local.start_ms, local.end_ms),
                frame_echo_frame_shadow(fps, 1, 6, 3, 736)?
            );
            assert_eq!(source.points, local.points);
            assert_eq!(
                (source.radius, source.feather, source.strength),
                (local.radius, local.feather, local.strength)
            );
            assert_eq!(
                source.active_range(250, 750),
                Some(source.start_ms..source.end_ms)
            );
            assert_eq!(source.reference_at_ms(source.start_ms, 250, 750), None);
            assert_eq!(frame_echo_donor(1, 6, 1, 0, 3), None);
            assert_eq!(frame_echo_donor(1, 6, 2, 0, 3), None);
            assert_eq!(frame_echo_donor(1, 6, 3, 0, 3), Some(0)); // donor before brush IN, not before clip IN.
            for k in 1..6 {
                assert_eq!(
                    frame_echo_donor(1, 6, k, 0, 3).map(|d| d + input),
                    frame_echo_donor(input + 1, input + 6, k + input, input, 3)
                );
            }
            assert!(source.trimmed_local(251, 750).is_none());
            assert!(source.trimmed_local(0, 12_250).is_none());
            let delayed_past_whole_window = item(fps, input + 1, input + 3, 8, 500);
            delayed_past_whole_window.validate()?; // only its authoring shape, no bound trim yet.
            assert!(delayed_past_whole_window.trimmed_local(250, 750).is_none());
            assert!(delayed_past_whole_window.active_range(250, 750).is_none());
            let midpoint = u64::from(fps) / 2;
            let trimmed = item(fps, midpoint - 2, midpoint + 2, 1, 1000);
            assert!(trimmed.trimmed_local(250, 500).is_none());
            assert!(trimmed.trimmed_local(500, 750).is_none());
            let inactive = TemporalStroke {
                strength: 0.0,
                ..source.clone()
            };
            inactive.validate()?;
            assert!(inactive.trimmed_local(250, 750).is_none());
            let wrong_shadow = TemporalStroke {
                start_ms: source.start_ms + 1,
                ..source.clone()
            };
            assert!(wrong_shadow.trimmed_local(250, 750).is_none());
            assert!(wrong_shadow.validate().is_err());
            assert_eq!(serde_json::to_vec(&source)?, prior);
        }
        Ok(())
    }

    #[test]
    fn fixed_point_mix_matches_independent_signed_delta_euclidean_rounding() {
        let mut checked = 0;
        let mut ties = 0;
        for current in 0..=255u8 {
            for donor in [0, 1, 7, 31, 63, 128, 201, 245, 254, 255] {
                for alpha in [0, 1, 22, 63, 127, 128, 191, 241, 254, 255] {
                    for m in [1, 17, 499, 500, 501, 735, 998, 999, 1000] {
                        let delta = (i64::from(donor) - i64::from(current))
                            * i64::from(alpha)
                            * i64::from(m);
                        let floor = delta.div_euclid(255_000);
                        let tail = delta.rem_euclid(255_000);
                        let expected = i64::from(current) + floor + i64::from(tail * 2 >= 255_000);
                        let observed = frame_echo_blend8(current, donor, alpha, m);
                        assert_eq!(i64::from(observed), expected);
                        checked += 1;
                        ties += usize::from(tail * 2 == 255_000);
                    }
                }
            }
        }
        assert!(ties > 0);
        assert_eq!(frame_echo_blend8(4, 5, 255, 500), 5);
        assert_eq!(frame_echo_blend8(5, 4, 255, 500), 5);
        // Rounding mix×alpha to alpha=1 first would wrongly produce 1.
        assert_eq!(frame_echo_blend8(0, 128, 1, 500), 0);
        assert_eq!(frame_echo_blend8(0, 128, 1, 1000), 1);
        assert_eq!(frame_echo_blend8(7, 199, 0, 1000), 7);
        assert_eq!(frame_echo_blend8(7, 199, 255, 1000), 199);
        for invalid in [0, 1001, u16::MAX] {
            assert_eq!(frame_echo_blend8(7, 199, 255, invalid), 7);
        }
        println!("{checked} independent 8-bit mixture checks with {ties} exact half-up ties");
    }

    #[test]
    fn strict_named_echo_wire_and_shadow_validate_without_migrating_delay() -> Result<()> {
        let sample = r#"{"FrameEcho":{"fps":120,"start_frame":119,"end_frame":124,"delay_frames":4,"mix_permille":736}}"#;
        let e = serde_json::from_str::<TemporalMode>(sample)?;
        assert_eq!(e, item(120, 119, 124, 4, 736).mode);
        assert_eq!(serde_json::to_string(&e)?, sample);
        assert_eq!(
            serde_json::from_value::<TemporalMode>(serde_json::to_value(e)?)?,
            e
        );
        assert_eq!(frame_echo_frame_shadow(120, 119, 124, 4, 736)?, (991, 1034));
        for fps in [24u32, 60, 120] {
            let end = (MAX_TEMPORAL_TIME_MS / 1000) * u64::from(fps);
            assert_eq!(
                frame_echo_frame_shadow(fps, end - 2, end, 8, 1000)?.1,
                MAX_TEMPORAL_TIME_MS
            );
            for (s, e, d, m) in [
                (end - 1, end + 1, 1, 1),
                (u64::MAX - 2, u64::MAX, 1, 1),
                (0, 1, 1, 1),
                (8, 7, 1, 1),
                (0, 2, 0, 1),
                (0, 2, 9, 1),
                (0, 2, 1, 0),
                (0, 2, 1, 1001),
            ] {
                assert!(frame_echo_frame_shadow(fps, s, e, d, m).is_err());
            }
        }
        for invalid in [
            sample.replace("120", "30"),
            sample.replace("124", "120"),
            sample.replace("119", "119.0"),
            sample.replace("736", "0"),
            sample.replace("736", "1001"),
            sample.replace("736", "\"736\""),
            sample.replace("736", "null"),
            sample.replace("736", "NaN"),
            sample.replace("\"delay_frames\":4,", ""),
            sample.replace(
                "\"delay_frames\":4",
                "\"delay_frames\":4,\"delay_frames\":4",
            ),
            sample.replace("\"delay_frames\":4", "\"delay_frames\":9"),
            sample.replace("\"delay_frames\":4", "\"delay_frames\":-1"),
            sample.replace("\"fps\":120", "\"fps\":120,\"external\":0"),
            r#"{"FrameEcho":[120,119,124,4,736]}"#.into(),
            r#"{"FrameEcho":null}"#.into(),
        ] {
            assert!(
                serde_json::from_str::<TemporalMode>(&invalid).is_err(),
                "{invalid}"
            );
        }
        let delay_wire = r#"{"Delay":{"delay_ms":48}}"#;
        let delay = serde_json::from_str::<TemporalMode>(delay_wire)?;
        assert!(!delay.is_exact_frame_mode());
        assert_eq!(serde_json::to_string(&delay)?, delay_wire);
        Ok(())
    }
}

#[cfg(test)]
mod frame_echo_ramp_tests {
    use super::frame_echo_tests::item_with_mix;
    use super::*;

    #[test]
    fn endpoint_mix_matches_signed_rational_oracle_and_never_uses_ms() {
        let mut ties = 0;
        for len in 2u64..=120 {
            for (lo, hi) in [
                (0u16, 1000u16),
                (1000, 0),
                (999, 13),
                (11, 909),
                (0, 1),
                (1, 0),
            ] {
                for start in [0, 119, u64::MAX - len] {
                    let end = start + len;
                    let den = (len - 1) as i64;
                    for k in 0..len {
                        // Independent signed-step Euclidean rounding, not the
                        // implementation's nonnegative endpoint-weight sum.
                        let delta = (i64::from(hi) - i64::from(lo)) * k as i64;
                        let floor = delta.div_euclid(den);
                        let rem = delta.rem_euclid(den);
                        let expected = i64::from(lo) + floor + i64::from(rem * 2 >= den);
                        let got = frame_echo_mix_at(start, end, start + k, lo, Some(hi)).unwrap();
                        assert_eq!(i64::from(got), expected);
                        if rem * 2 == den {
                            ties += 1;
                        }
                    }
                    assert_eq!(frame_echo_mix_at(start, end, start, lo, Some(hi)), Some(lo));
                    assert_eq!(
                        frame_echo_mix_at(start, end, end - 1, lo, Some(hi)),
                        Some(hi)
                    );
                    assert_eq!(frame_echo_mix_at(start, end, end, lo, Some(hi)), None);
                }
            }
        }
        assert!(ties > 0);
        assert_eq!(frame_echo_mix_at(4, 7, 5, 0, Some(1)), Some(1));
        assert_eq!(frame_echo_mix_at(4, 7, 5, 1, Some(0)), Some(1));
        assert_eq!(frame_echo_mix_at(4, 7, 5, 736, None), Some(736));
        for (start, end, n, lo, hi) in [
            (0, 2, 0, 0, None),
            (0, 2, 0, 1001, None),
            (0, 2, 0, 1, Some(1)),
            (0, 2, 0, 0, Some(0)),
            (0, 2, 0, 1001, Some(1)),
            (0, 2, 0, 1, Some(1001)),
            (8, 7, 8, 1, None),
            (8, 8, 8, 1, None),
            (8, 9, 8, 1, None),
            (8, 129, 8, 0, Some(1000)),
            (8, 10, 7, 1, None),
            (8, 10, 10, 0, Some(1000)),
        ] {
            assert_eq!(frame_echo_mix_at(start, end, n, lo, hi), None);
        }
    }

    #[test]
    fn rebase_preserves_authored_phase_before_first_donor_and_both_endpoints() -> Result<()> {
        for fps in [24u32, 60, 120] {
            let input = u64::from(fps) / 4;
            let source = item_with_mix(fps, input + 1, input + 6, 3, 1000, Some(0));
            source.validate()?;
            let saved = serde_json::to_vec(&source)?;
            let local = source.trimmed_local(250, 750).unwrap();
            let TemporalMode::FrameEcho {
                fps: actual_fps,
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille,
            } = local.mode
            else {
                panic!("Echo changed mode during rebase")
            };
            assert_eq!(
                (
                    actual_fps,
                    start_frame,
                    end_frame,
                    delay_frames,
                    mix_permille,
                    mix_end_permille
                ),
                (fps, 1, 6, 3, 1000, Some(0))
            );
            assert_eq!(
                (local.start_ms, local.end_ms),
                frame_echo_frame_shadow_with_ramp(fps, 1, 6, 3, 1000, Some(0))?
            );
            assert_eq!(local.points, source.points);
            assert_eq!(
                (local.radius, local.feather, local.strength),
                (source.radius, source.feather, source.strength)
            );
            for (n, expected) in [(1, 1000u16), (2, 750), (3, 500), (4, 250), (5, 0)] {
                assert_eq!(
                    frame_echo_mix_at(1, 6, n, mix_permille, mix_end_permille),
                    Some(expected)
                );
                assert_eq!(
                    frame_echo_mix_at(input + 1, input + 6, input + n, 1000, Some(0)),
                    Some(expected)
                );
            }
            assert_eq!(frame_echo_donor(1, 6, 1, 0, 3), None);
            assert_eq!(frame_echo_donor(1, 6, 2, 0, 3), None);
            // The first valid donor must receive the already-progressed 500‰,
            // not re-start the animation at 1000‰.
            assert_eq!(frame_echo_donor(1, 6, 3, 0, 3), Some(0));
            assert_eq!(frame_echo_donor(1, 6, 5, 0, 3), Some(2));
            assert_eq!(
                frame_echo_mix_at(1, 6, 6, mix_permille, mix_end_permille),
                None
            );
            assert_eq!(
                source.active_range(250, 750),
                Some(source.start_ms..source.end_ms)
            );
            assert!(source.trimmed_local(251, 750).is_none());
            let half = u64::from(fps) / 2;
            let crossing = item_with_mix(fps, half - 1, half + 4, 1, 0, Some(1000));
            assert!(crossing.trimmed_local(250, 500).is_none());
            assert!(crossing.trimmed_local(500, 750).is_none());
            let no_donor = item_with_mix(fps, input + 1, input + 3, 8, 0, Some(1000));
            no_donor.validate()?;
            assert!(no_donor.trimmed_local(250, 750).is_none());
            let malformed_shadow = TemporalStroke {
                start_ms: source.start_ms + 1,
                ..source.clone()
            };
            assert!(malformed_shadow.validate().is_err());
            assert!(malformed_shadow.trimmed_local(250, 750).is_none());
            let dormant = TemporalStroke {
                strength: 0.0,
                ..source.clone()
            };
            dormant.validate()?;
            assert!(dormant.trimmed_local(250, 750).is_none());
            assert_eq!(serde_json::to_vec(&source)?, saved);
        }
        Ok(())
    }

    #[test]
    fn optional_named_endpoint_is_canonical_not_null_or_an_equal_key() -> Result<()> {
        let old = r#"{"FrameEcho":{"fps":120,"start_frame":119,"end_frame":124,"delay_frames":4,"mix_permille":736}}"#;
        let new = r#"{"FrameEcho":{"fps":120,"start_frame":119,"end_frame":124,"delay_frames":4,"mix_permille":736,"mix_end_permille":0}}"#;
        let up = r#"{"FrameEcho":{"fps":120,"start_frame":119,"end_frame":124,"delay_frames":4,"mix_permille":0,"mix_end_permille":1000}}"#;
        for (wire, start, end) in [(old, 736, None), (new, 736, Some(0)), (up, 0, Some(1000))] {
            let mode = serde_json::from_str::<TemporalMode>(wire)?;
            let checked = item_with_mix(120, 119, 124, 4, start, end);
            checked.validate()?;
            assert_eq!(mode, checked.mode);
            assert_eq!(serde_json::to_string(&mode)?, wire);
            assert_eq!(
                serde_json::from_value::<TemporalMode>(serde_json::to_value(mode)?)?,
                mode
            );
        }
        let shadow = frame_echo_frame_shadow(120, 119, 124, 4, 736)?;
        assert_eq!(shadow, (991, 1034));
        assert_eq!(
            frame_echo_frame_shadow_with_ramp(120, 119, 124, 4, 0, Some(1000))?,
            shadow
        );
        assert!(frame_echo_frame_shadow(120, 119, 124, 4, 0).is_err());
        for v in [
            "null", "-1", "1001", "65536", "1.0", "true", "\"0\"", "{}", "[]", "736",
        ] {
            let bad = new.replace(
                "\"mix_end_permille\":0",
                &format!("\"mix_end_permille\":{v}"),
            );
            assert!(serde_json::from_str::<TemporalMode>(&bad).is_err(), "{bad}");
        }
        for bad in [
            new.replace("736", "1001"),
            new.replace("736", "-1"),
            new.replace("736", "0"),
            new.replace("736", "736.0"),
            new.replace(
                "\"mix_end_permille\":0",
                "\"mix_end_permille\":0,\"mix_end_permille\":1",
            ),
            new.replace("\"mix_permille\":736,", ""),
            new.replace("\"mix_end_permille\":0", "\"mix_endpoint\":0"),
            old.replace("736", "0"),
            r#"{"FrameEcho":[120,119,124,4,0,1000]}"#.into(),
        ] {
            assert!(serde_json::from_str::<TemporalMode>(&bad).is_err(), "{bad}");
        }
        Ok(())
    }
}
