//! Opt-in half-open V1 coordinates on the actual native frame clock.
//!
//! The millisecond V1 sequence remains as a checked compatibility shadow;
//! its cumulative programme boundaries round absolutely, not per length.
//! Never use a shadow source trim to select a native source frame.

use crate::{foundation::clock::FrameRate, precision_clock::grid, timeline::Timeline};
use anyhow::{ensure, Context, Result};
use serde::de::{self, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, fmt};

pub const MAX_NATIVE_CLIPS: usize = 8;
/// Total decoded source frames before the end of all ordinal trim windows.
/// Each V1 input is decoded from frame zero, including any discarded prefix.
pub const MAX_NATIVE_PREFIX_FRAMES: u64 = 18_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeV1 {
    pub fps: u32,
    #[serde(deserialize_with = "bounded_clips")]
    pub clips: Vec<NativeClip>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeClip {
    pub id: u64,
    /// Programme frames before this clip and after the preceding end
    /// (relative to zero for the first clip).
    pub gap: u64,
    /// First included source frame, zero-based.
    pub source_in: u64,
    /// First excluded source frame.
    pub source_out: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSpan {
    pub id: u64,
    pub start: u64,
    pub end: u64,
    pub source_in: u64,
    pub source_out: u64,
}

pub const fn supports_native_rate(fps: u32) -> bool {
    matches!(fps, 24 | 30 | 60 | 120)
}

/// Nearest whole millisecond on the common UI axis, with absolute rounding.
/// Frame indices and source intervals remain authoritative.
pub fn project_ms(fps: u32, frame: u64) -> Result<u64> {
    ensure!(
        supports_native_rate(fps),
        "Unsupported native V1 rate: {fps} fps"
    );
    let divisor = u128::from(fps);
    let ms = (u128::from(frame) * 1_000 + divisor / 2) / divisor;
    u64::try_from(ms).context("Native V1 programme boundary exceeds u64 milliseconds")
}

impl NativeV1 {
    /// Opt in only when all existing V1 programme/trim boundaries are
    /// exact. This does not prove original media CFR; the caller must
    /// independently establish that before allowing native edits/render.
    pub fn from_legacy(timeline: &Timeline) -> Result<Self> {
        ensure!(
            timeline.native_v1.is_none(),
            "Native V1 is already active; cannot reconstruct source frames from its millisecond shadow"
        );
        let fps = timeline.base.fps;
        ensure!(
            supports_native_rate(fps),
            "Unsupported native V1 rate: {fps} fps"
        );
        check_count(timeline.base.clips.len())?;
        check_scope(timeline)?;
        timeline
            .validate()
            .context("Invalid legacy timeline for Native V1")?;
        let clock = grid(FrameRate::new(fps, 1)?)?;
        let mut clips = Vec::with_capacity(timeline.base.clips.len());
        let mut prev_end = 0;
        for (primary, span) in timeline.base.clips.iter().zip(timeline.video_spans()) {
            let id = primary.id;
            let exact = |ms, edge| {
                clock.ms_to_frames(ms).with_context(|| {
                    format!("Legacy V1 clip {id} {edge} does not name an exact native frame")
                })
            };
            let start = exact(span.start_ms, "programme start")?;
            let end = exact(span.end_ms, "programme end")?;
            let gap = exact(timeline.gap_before(id), "gap")?;
            let source_in = exact(primary.in_ms, "source in")?;
            let source_out = exact(primary.out_ms, "source out")?;
            ensure!(
                start.checked_sub(prev_end) == Some(gap)
                    && end.checked_sub(start) == source_out.checked_sub(source_in),
                "Legacy V1 clip {id} disagrees with its exact programme boundaries"
            );
            clips.push(NativeClip {
                id,
                gap,
                source_in,
                source_out,
            });
            prev_end = end;
        }
        let native = Self { fps, clips };
        native.validate_against(timeline)?;
        Ok(native)
    }

    /// The authoritative ordered programme spans, keeping blank gaps implicit.
    pub fn spans(&self) -> Result<Vec<NativeSpan>> {
        ensure!(
            supports_native_rate(self.fps),
            "Unsupported native V1 rate: {} fps",
            self.fps
        );
        check_count(self.clips.len())?;
        let mut spans: Vec<NativeSpan> = Vec::with_capacity(self.clips.len());
        let mut end = 0_u64;
        let mut prefix = 0_u64;
        for &NativeClip {
            id,
            gap,
            source_in,
            source_out,
        } in &self.clips
        {
            ensure!(id != 0, "Native V1 clip ID cannot be zero");
            ensure!(
                !spans.iter().any(|span| span.id == id),
                "Duplicate native V1 clip ID {id}"
            );
            let length = source_out
                .checked_sub(source_in)
                .filter(|&n| n != 0)
                .with_context(|| {
                    format!("Native V1 clip {id} has an empty or reversed source range")
                })?;
            prefix = prefix
                .checked_add(source_out)
                .context("Native V1 decode prefix exceeds the frame clock")?;
            ensure!(
                prefix <= MAX_NATIVE_PREFIX_FRAMES,
                "Native V1 can decode at most {MAX_NATIVE_PREFIX_FRAMES} prefix frames across the project"
            );
            let start = end
                .checked_add(gap)
                .context("Native V1 programme gap exceeds the frame clock")?;
            end = start
                .checked_add(length)
                .context("Native V1 programme end exceeds the frame clock")?;
            spans.push(NativeSpan {
                id,
                start,
                end,
                source_in,
                source_out,
            });
        }
        Ok(spans)
    }

    /// Apply only the compatibility shadow after every check succeeds.
    /// The caller sets/updates the optional Native V1 sidecar separately,
    /// then validates its whole candidate. This never repairs other data.
    pub fn apply_projection(&self, timeline: &mut Timeline) -> Result<()> {
        let shadow = self.projection(timeline)?;
        if timeline.track_locks.v1_edit {
            // This is a materialization helper, not a way around the owning
            // transaction's V1 lock. Identical projections remain harmless.
            ensure!(
                timeline
                    .base
                    .clips
                    .iter()
                    .zip(&shadow.trims)
                    .all(|(clip, &(input, output))| {
                        (clip.in_ms, clip.out_ms) == (input, output)
                            && timeline.gap_before(clip.id)
                                == shadow.gaps.get(&clip.id).copied().unwrap_or(0)
                    }),
                "Дорожка V1 заблокирована для правок"
            );
            return Ok(());
        }
        for (clip, (input, output)) in timeline.base.clips.iter_mut().zip(shadow.trims) {
            clip.in_ms = input;
            clip.out_ms = output;
        }
        timeline.v1_gaps = shadow.gaps;
        Ok(())
    }

    /// Verify the correspondence between native data and the saved shadow
    /// without re-entering Timeline::validate.
    pub fn validate_against(&self, timeline: &Timeline) -> Result<()> {
        let shadow = self.projection(timeline)?;
        for (clip, (input, output)) in timeline.base.clips.iter().zip(shadow.trims) {
            ensure!(
                (clip.in_ms, clip.out_ms) == (input, output),
                "Native V1 clip {} does not match its projected legacy trim",
                clip.id
            );
            ensure!(
                timeline.gap_before(clip.id) == shadow.gaps.get(&clip.id).copied().unwrap_or(0),
                "Native V1 clip {} does not match its projected legacy gap",
                clip.id
            );
        }
        // Explicit zero gaps for known IDs have the same legacy semantics
        // as omission. Never accept extra keys referring to unknown IDs.
        ensure!(
            timeline
                .v1_gaps
                .keys()
                .all(|id| self.clips.iter().any(|clip| clip.id == *id)),
            "A legacy V1 gap refers to a clip outside the native sequence"
        );
        Ok(())
    }

    fn projection(&self, timeline: &Timeline) -> Result<Shadow> {
        ensure!(
            self.fps == timeline.base.fps,
            "Native V1 and output FPS do not match"
        );
        ensure!(
            self.clips.len() == timeline.base.clips.len(),
            "Native V1 must represent every primary clip"
        );
        let spans = self.spans()?;
        check_scope(timeline)?;
        let mut trims = Vec::with_capacity(spans.len());
        let mut gaps = BTreeMap::new();
        let mut prev_end_ms = 0_u64;
        for (span, clip) in spans.into_iter().zip(&timeline.base.clips) {
            let id = span.id;
            ensure!(
                id == clip.id,
                "Native V1 clip IDs do not match primary playback order"
            );
            // Compare exact rationals, not a rounded shadow or the next
            // nominal frame. Actual decoded source length is a separate proof.
            let max_source_frames =
                u128::from(clip.media.duration_ms) * u128::from(self.fps) / 1_000;
            ensure!(
                u128::from(span.source_out) <= max_source_frames,
                "Native V1 clip {id} uses a source end beyond the available whole frames"
            );

            let start_ms = project_ms(self.fps, span.start)?;
            let end_ms = project_ms(self.fps, span.end)?;
            let gap = start_ms
                .checked_sub(prev_end_ms)
                .context("Projected Native V1 gap is negative")?;
            let length = end_ms
                .checked_sub(start_ms)
                .filter(|&n| n != 0)
                .context("Projected Native V1 interval is empty or reversed")?;
            let input = u64::try_from(u128::from(span.source_in) * 1_000 / u128::from(self.fps))
                .context("Native V1 source in exceeds u64 milliseconds")?;
            let output = input
                .checked_add(length)
                .context("Projected Native V1 source out exceeds u64 milliseconds")?;
            ensure!(
                output <= clip.media.duration_ms,
                "Native V1 clip {id} exceeds the source duration in the legacy projection"
            );
            if gap != 0 {
                gaps.insert(id, gap);
            }
            trims.push((input, output));
            prev_end_ms = end_ms;
        }
        Ok(Shadow { trims, gaps })
    }
}

struct Shadow {
    trims: Vec<(u64, u64)>,
    gaps: BTreeMap<u64, u64>,
}

fn check_count(count: usize) -> Result<()> {
    ensure!(
        (1..=MAX_NATIVE_CLIPS).contains(&count),
        "Native V1 needs 1–{MAX_NATIVE_CLIPS} clips"
    );
    Ok(())
}

fn check_scope(timeline: &Timeline) -> Result<()> {
    ensure!(
        timeline.transitions.is_empty()
            && timeline.transition_projections.is_empty()
            && timeline.transition_graphs.is_empty(),
        "Native V1 does not support transitions"
    );
    ensure!(
        timeline.detached_audio.is_empty(),
        "Restore detached source audio before using Native V1"
    );
    ensure!(
        timeline.speed_curves.is_empty()
            && timeline.primary_retimes.iter().all(|(&id, retime)| {
                retime.is_identity() && timeline.base.clips.iter().any(|clip| clip.id == id)
            }),
        "Native V1 needs forward 1× playback without speed curves"
    );
    ensure!(
        timeline.temporal_strokes.is_empty()
            && timeline.motion_blurs.is_empty()
            && timeline.base.clips.iter().all(|clip| clip.blur_frames == 0),
        "Native V1 does not support Temporal Brush, Motion Trail or Motion Blur"
    );
    Ok(())
}

fn bounded_clips<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<NativeClip>, D::Error> {
    struct BoundedClips;
    impl<'de> Visitor<'de> for BoundedClips {
        type Value = Vec<NativeClip>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "an array of at most {MAX_NATIVE_CLIPS} native V1 clips"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let size = seq.size_hint().unwrap_or(0);
            if size > MAX_NATIVE_CLIPS {
                return Err(de::Error::invalid_length(size, &self));
            }
            let mut clips = Vec::with_capacity(size);
            for _ in 0..MAX_NATIVE_CLIPS {
                match seq.next_element()? {
                    Some(clip) => clips.push(clip),
                    None => return Ok(clips),
                }
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::invalid_length(MAX_NATIVE_CLIPS + 1, &self));
            }
            Ok(clips)
        }
    }

    deserializer.deserialize_seq(BoundedClips)
}
