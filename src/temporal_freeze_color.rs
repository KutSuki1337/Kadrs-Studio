//! Opt-in qualification for the existing ordinary Freeze color transport.
//! No rendering, inferred signal, stream substitution, or persistent proof.

use crate::{
    foundation::clock::FrameRate,
    media::MediaTools,
    model::Media,
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    temporal_brush::{TemporalMode, MAX_TEMPORAL_POINTS, MAX_TEMPORAL_STROKES_PER_CLIP},
    temporal_brush_render::active_frames,
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) struct Request<'a> {
    pub authored_fps: u32,
    pub authored_raster: (u32, u32),
    pub original_draft_raster: Option<(u32, u32)>,
    /// Effective compositor Program intervals, in frame ordinals, in V1 order.
    pub spans: &'a [(u64, u64)],
    pub total_frames: u64,
    pub uses_project_proxies: bool,
}

/// Qualifies two different transports, without claiming a painted result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// A dry first V1 remains the established matrix-only #15 path.
    DryFirstMatrixOnly,
    /// The first V1 may stage a spool. Only the renderer can authorize this
    /// route after a successful effective Freeze of that same first V1.
    RequireEffectiveFirst,
}

#[derive(Debug)]
pub(crate) struct Qualified {
    pub witness: VerifiedCfrSource,
    pub route: Route,
}

/// First qualify the actual authored and effective Program domains, then
/// reuse the bounded exact selected-stream proof. Neither route proves a
/// nonzero rendered mask. Unqualified materials keep legacy processing.
/// Cancellation or an established witness going stale is not a request for
/// a legacy render retry.
pub(crate) fn certify(
    tools: &MediaTools,
    timeline: &Timeline,
    request: Request<'_>,
    cancel: &AtomicBool,
) -> Result<Option<Qualified>> {
    check_cancel(cancel)?;
    let Some(eligible) = boundaries(timeline, request) else {
        return Ok(None);
    };
    let rate = FrameRate::new(timeline.base.fps, 1)?;
    let measured = authenticate_sdr_lut(tools, eligible.media, rate, cancel);
    check_cancel(cancel)?;
    let Ok(source) = measured else {
        // Missing/unsupported original, profile or cadence was never proof.
        return Ok(None);
    };
    source
        .revalidate_media(eligible.media)
        .context("Исходник Temporal Brush изменился после подтверждения SDR BT.709")?;
    check_cancel(cancel)?;
    if source.integer_fps() != timeline.base.fps
        || source.decoded_raster() != Some(eligible.source_raster)
        || source
            .decoded_timing()
            .is_none_or(|(frames, _, _)| !eligible.matches_frames(frames))
    {
        return Ok(None);
    }
    Ok(Some(Qualified {
        witness: source,
        route: eligible.route,
    }))
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Render canceled");
    Ok(())
}

#[derive(Debug)]
struct Boundaries<'a> {
    media: &'a Media,
    source_raster: (u32, u32),
    greatest_trim_out: u64,
    whole_frames: Option<u64>,
    route: Route,
}

impl Boundaries<'_> {
    fn matches_frames(&self, native: u64) -> bool {
        self.greatest_trim_out <= native && self.whole_frames.is_none_or(|whole| whole == native)
    }
}

fn exact_frame(ms: u64, fps: u32) -> Option<u64> {
    let ticks = ms.checked_mul(u64::from(fps))?;
    (ticks % 1_000 == 0).then_some(ticks / 1_000)
}

fn boundaries<'a>(cut: &'a Timeline, request: Request<'_>) -> Option<Boundaries<'a>> {
    let clips = &cut.base.clips;
    let (width, height, fps) = (cut.base.width, cut.base.height, cut.base.fps);
    let raster = (width, height);
    if !(1..=8).contains(&clips.len())
        || clips.len() != request.spans.len()
        || request.uses_project_proxies
        || request.authored_fps != fps
        || !matches!(fps, 24 | 60 | 120)
        || request.authored_raster != raster
        || request
            .original_draft_raster
            .is_some_and(|authored| authored != raster)
        || !(2..=1920).contains(&width)
        || !(2..=1080).contains(&height)
        || width % 2 != 0
        || height % 2 != 0
        || cut.temporal_strokes.is_empty()
        || cut.native_v1.is_some()
        || cut.hfr_pitch_audio.is_some()
        || cut.motion_stabilize.is_some()
        || !cut.transitions.is_empty()
        || !cut.transition_projections.is_empty()
        || !cut.transition_graphs.is_empty()
        || !cut.motion_transitions.is_empty()
        || !cut.temporal_follows.is_empty()
        || !cut.temporal_impacts.is_empty()
        || !cut.transform_fx.is_empty()
        || !cut.visual_fx.is_empty()
        || !cut.motion_bindings.is_empty()
        || cut.v1_sdr_lut.is_some()
        || !cut.overlays.is_empty()
        || cut.track_matte.is_some()
        || cut.pip_chroma.is_some()
        || !cut.scene_clips.is_empty()
        || !cut.titles.is_empty()
        || (cut.captions_visible && !cut.captions.is_empty())
        || cut.impact_x_displacement.is_some()
        || !cut.detached_audio.is_empty()
    {
        // No scaled Draft claim. In particular a generic resized export
        // cannot infer its original from the effective render snapshot.
        return None;
    }
    let media = &clips[0].media;
    if !media.path.is_absolute()
        || !media
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov"))
    {
        return None;
    }
    let mut result = Boundaries {
        media,
        source_raster: raster,
        greatest_trim_out: 0,
        whole_frames: None,
        route: Route::DryFirstMatrixOnly,
    };
    let mut next = 0;
    let mut v1_ms = 0_u64;
    let mut has_real_freeze_interval = false;
    for (clip, &(start, end)) in clips.iter().zip(request.spans) {
        if clip.media != *media
            || clip.media.path.as_os_str() != media.path.as_os_str()
            || clip.in_ms >= clip.out_ms
            || clip.out_ms > media.duration_ms
            || start != next
            || cut.gap_before(clip.id) != 0
            || !cut.temporal_enabled(clip.id)
            || clip.blur_frames >= 2
            || cut.motion_blur(clip.id).is_some()
            || !cut.color_grade(clip.id).is_identity()
        {
            return None;
        }
        let len = end.checked_sub(start).filter(|&n| n != 0)?;
        next = end;
        v1_ms = v1_ms.checked_add(clip.duration_ms())?;
        if clip.in_ms == 0 && clip.out_ms == media.duration_ms {
            // A whole original can end on a fractional millisecond (its
            // imported duration is a ceil shadow). Use each actual Program
            // span, and later require equality with physical frame count.
            if result
                .whole_frames
                .replace(len)
                .is_some_and(|old| old != len)
            {
                return None;
            }
        } else {
            let source_in = exact_frame(clip.in_ms, fps)?;
            let source_out = exact_frame(clip.out_ms, fps)?;
            if source_out.checked_sub(source_in)? != len {
                return None;
            }
            result.greatest_trim_out = result.greatest_trim_out.max(source_out);
        }

        let strokes = cut.temporal_strokes_for(clip.id);
        if strokes.len() > MAX_TEMPORAL_STROKES_PER_CLIP {
            return None;
        }
        for stroke in strokes {
            if stroke.points.len() > MAX_TEMPORAL_POINTS || stroke.validate().is_err() {
                return None;
            }
            let Some(local) = stroke.trimmed_local(clip.in_ms, clip.out_ms) else {
                continue;
            };
            let (first, last_exclusive) = active_frames(&local, fps, len);
            if local.strength == 0.0 || first >= last_exclusive {
                continue;
            }
            let TemporalMode::Freeze { anchor_ms } = local.mode else {
                return None;
            };
            // A positive first-clip interval can stage a spool even if its
            // raster or donor is a no-op. It is not a dry first picture and
            // cannot be promoted by a later effect instead. Only the actual
            // staged first brush plan is authority for the full-tuple lane.
            if start == 0 {
                result.route = Route::RequireEffectiveFirst;
            }
            // The one recipient can itself be the clamped Freeze anchor.
            // Such a physical ordinal no-op is not evidence of this route.
            // The renderer separately requires a real active painted spool.
            let anchor =
                ((u128::from(anchor_ms) * u128::from(fps)) / 1_000).min(u128::from(len - 1)) as u64;
            has_real_freeze_interval |= last_exclusive - first > 1 || first != anchor;
        }
    }
    if !has_real_freeze_interval || next != request.total_frames || v1_ms != cut.duration_ms() {
        return None;
    }
    // Duck-only Impact and independent A1 sound are not pictures. A live
    // flash or chroma operation is not part of this homogeneous route.
    let sample_end = v1_ms.saturating_mul(48);
    if cut.impact_pulses.iter().any(|pulse| {
        pulse.peak_sample < sample_end
            && pulse.intensity > 0.0
            && (pulse.flash > 0.0 || cut.impact_chroma.contains_key(&pulse.id))
    }) {
        return None;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        impact::ImpactPulse,
        retime::Retime,
        temporal_brush::{BrushPoint, TemporalStroke},
        timeline::AudioClip,
    };

    fn fixture(fps: u32) -> (Timeline, Vec<(u64, u64)>) {
        let mut cut = Timeline::default();
        cut.base.width = 320;
        cut.base.height = 180;
        cut.base.fps = fps;
        let source = Media {
            path: std::env::temp_dir().join("freeze-color-model-only.MOV"),
            duration_ms: 2_000,
            has_audio: true,
        };
        let mut spans = Vec::new();
        let mut end = 0;
        for (in_ms, out_ms) in [(0, 500), (500, 1_000), (1_250, 2_000)] {
            cut.append_video(source.clone()).unwrap();
            let last = cut.base.clips.last_mut().unwrap();
            last.in_ms = in_ms;
            last.out_ms = out_ms;
            let from = end;
            end += u64::from(fps) * (out_ms - in_ms) / 1_000;
            spans.push((from, end));
        }
        let id = cut.base.clips[1].id;
        cut.set_temporal_strokes(
            id,
            vec![mark(21, 625, 875, TemporalMode::Freeze { anchor_ms: 500 })],
        )
        .unwrap();
        (cut, spans)
    }

    fn mark(id: u64, start_ms: u64, end_ms: u64, mode: TemporalMode) -> TemporalStroke {
        TemporalStroke {
            id,
            start_ms,
            end_ms,
            mode,
            points: vec![BrushPoint { x: 0.3, y: 0.7 }],
            radius: 0.14,
            feather: 0.2,
            strength: 0.9,
        }
    }

    fn request<'a>(cut: &Timeline, spans: &'a [(u64, u64)]) -> Request<'a> {
        Request {
            authored_fps: cut.base.fps,
            authored_raster: (cut.base.width, cut.base.height),
            original_draft_raster: None,
            spans,
            total_frames: spans.last().unwrap().1,
            uses_project_proxies: false,
        }
    }

    #[test]
    fn exactly_contiguous_nonzero_trims_at_all_three_rates_need_decoded_containment() {
        for fps in [24, 60, 120] {
            let (cut, spans) = fixture(fps);
            let checked = boundaries(&cut, request(&cut, &spans)).unwrap();
            assert_eq!(checked.route, Route::DryFirstMatrixOnly);
            assert_eq!(checked.greatest_trim_out, 2 * u64::from(fps));
            assert!(!checked.matches_frames(2 * u64::from(fps) - 1));
            assert!(checked.matches_frames(2 * u64::from(fps)));
            assert!(boundaries(
                &cut,
                Request {
                    original_draft_raster: Some((320, 180)),
                    ..request(&cut, &spans)
                }
            )
            .is_some());
        }
    }

    #[test]
    fn later_whole_source_with_fractional_ms_eof_needs_whole_proof_never_guessed_trim() {
        let (mut cut, _) = fixture(24);
        cut.base.clips.truncate(2);
        cut.temporal_strokes.clear();
        for clip in &mut cut.base.clips {
            clip.media.duration_ms = 1_542; // ceil(37 * 1000 / 24)
            clip.in_ms = 0;
            clip.out_ms = 1_542;
        }
        let id = cut.base.clips[1].id;
        cut.set_temporal_strokes(
            id,
            vec![mark(21, 250, 625, TemporalMode::Freeze { anchor_ms: 0 })],
        )
        .unwrap();
        let spans = [(0, 37), (37, 74)];
        let checked = boundaries(&cut, request(&cut, &spans)).unwrap();
        assert_eq!(checked.whole_frames, Some(37));
        assert!(checked.matches_frames(37));
        assert!(!checked.matches_frames(36));
        assert!(!checked.matches_frames(38));
        cut.base.clips[1].in_ms = 250;
        let trimmed = [(0, 37), (37, 68)];
        assert!(boundaries(&cut, request(&cut, &trimmed)).is_none());
    }

    #[test]
    fn possible_first_freeze_requires_effect_on_first_even_with_later_active_freeze() {
        for fps in [24, 60, 120] {
            let (cut, spans) = fixture(fps);
            let first = cut.base.clips[0].id;
            let freeze = TemporalMode::Freeze { anchor_ms: 0 };
            for brush in [
                mark(22, 125, 375, freeze),
                mark(22, 0, 1, freeze), // self donor can stage but never authorizes
                TemporalStroke {
                    radius: 0.002,
                    strength: 0.001,
                    ..mark(22, 125, 375, freeze)
                }, // all-zero quantized alpha is decided by the actual plan
            ] {
                let mut first_spooled = cut.clone();
                first_spooled.temporal_strokes.insert(first, vec![brush]);
                assert_eq!(
                    boundaries(&first_spooled, request(&first_spooled, &spans))
                        .unwrap()
                        .route,
                    Route::RequireEffectiveFirst
                );
            }
            let mut first_delay = cut.clone();
            first_delay.temporal_strokes.insert(
                first,
                vec![mark(22, 125, 375, TemporalMode::Delay { delay_ms: 50 })],
            );
            assert!(boundaries(&first_delay, request(&first_delay, &spans)).is_none());
            for brush in [
                TemporalStroke {
                    strength: 0.0,
                    ..mark(22, 125, 375, freeze)
                },
                mark(22, 750, 875, freeze), // outside that placement's visible trim
                mark(22, 1, 2, freeze),     // no recipient on the canonical physical interval
            ] {
                let mut first_dry = cut.clone();
                first_dry.temporal_strokes.insert(first, vec![brush]);
                assert_eq!(
                    boundaries(&first_dry, request(&first_dry, &spans))
                        .unwrap()
                        .route,
                    Route::DryFirstMatrixOnly
                );
            }
        }
    }

    #[test]
    fn first_only_with_exact_nonzero_source_in_uses_the_same_qualified_lane() {
        for fps in [24, 60, 120] {
            let (mut cut, _) = fixture(fps);
            cut.base.clips.truncate(1);
            let id = cut.base.clips[0].id;
            cut.temporal_strokes.clear();
            for source_in in [0, 500] {
                cut.base.clips[0].in_ms = source_in;
                cut.base.clips[0].out_ms = source_in + 500;
                let spans = [(0, u64::from(fps) / 2)];
                let freeze = TemporalMode::Freeze {
                    anchor_ms: source_in,
                };
                cut.temporal_strokes
                    .insert(id, vec![mark(22, source_in + 125, source_in + 375, freeze)]);
                let checked = boundaries(&cut, request(&cut, &spans)).unwrap();
                assert_eq!(checked.route, Route::RequireEffectiveFirst);
                assert!(checked.matches_frames(2 * u64::from(fps)));
                cut.temporal_strokes
                    .insert(id, vec![mark(22, source_in, source_in + 1, freeze)]);
                // No possible different ordinal anywhere, so no need even
                // to open proof; the unchanged first-spool legacy route wins.
                assert!(boundaries(&cut, request(&cut, &spans)).is_none());
            }
        }
    }

    #[test]
    fn mismatched_placements_stream_shape_and_geometry_never_reach_probe() {
        let (cut, spans) = fixture(24);
        assert!(boundaries(
            &cut,
            Request {
                authored_fps: 60,
                ..request(&cut, &spans)
            }
        )
        .is_none());
        assert!(boundaries(
            &cut,
            Request {
                authored_raster: (640, 360),
                ..request(&cut, &spans)
            }
        )
        .is_none());
        assert!(boundaries(
            &cut,
            Request {
                original_draft_raster: Some((640, 360)),
                ..request(&cut, &spans)
            }
        )
        .is_none());
        assert!(boundaries(
            &cut,
            Request {
                total_frames: spans[2].1 + 1,
                ..request(&cut, &spans)
            }
        )
        .is_none());
        assert!(boundaries(
            &cut,
            Request {
                uses_project_proxies: true,
                ..request(&cut, &spans)
            }
        )
        .is_none());
        let mut shifted = spans.clone();
        shifted[0].0 = 1;
        assert!(boundaries(&cut, request(&cut, &shifted)).is_none());
        let mut other = cut.clone();
        other.base.clips[2]
            .media
            .path
            .set_file_name("another-real-file.mov");
        assert!(boundaries(&other, request(&other, &spans)).is_none());
        let mut changed_track = cut.clone();
        changed_track.base.clips[0].media.has_audio = false;
        assert!(boundaries(&changed_track, request(&changed_track, &spans)).is_none());
        let mut odd = cut.clone();
        odd.base.height += 1;
        assert!(boundaries(&odd, request(&odd, &spans)).is_none());
        let mut short = cut.clone();
        short.base.clips[1].in_ms += 1;
        assert!(boundaries(&short, request(&short, &spans)).is_none());
        let retimed = cut.base.clips[2].id;
        let mut playback = cut.clone();
        playback
            .primary_retimes
            .insert(retimed, Retime::Forward { speed: 0.5 });
        assert!(boundaries(&playback, request(&playback, &spans)).is_none());
        let mut gap = cut;
        gap.v1_gaps.insert(retimed, 1);
        assert!(boundaries(&gap, request(&gap, &spans)).is_none());
    }

    #[test]
    fn only_a_real_freeze_interval_qualifies_and_other_active_modes_block() {
        let (cut, spans) = fixture(24);
        let id = cut.base.clips[1].id;
        let freeze = TemporalMode::Freeze { anchor_ms: 500 };
        for stroke in [
            TemporalStroke {
                strength: 0.0,
                ..mark(21, 625, 875, freeze)
            },
            mark(21, 1_200, 1_500, freeze),
            mark(21, 501, 502, freeze), // neither endpoint reaches a new recipient ordinal
            mark(21, 500, 501, freeze), // sole recipient is its own donor
            mark(21, 625, 875, TemporalMode::Delay { delay_ms: 50 }),
        ] {
            let mut declined = cut.clone();
            declined.temporal_strokes.insert(id, vec![stroke]);
            assert!(boundaries(&declined, request(&declined, &spans)).is_none());
        }
        let mut mixed = cut.clone();
        mixed.temporal_strokes.get_mut(&id).unwrap().push(mark(
            22,
            700,
            800,
            TemporalMode::Delay { delay_ms: 24 },
        ));
        assert!(boundaries(&mixed, request(&mixed, &spans)).is_none());
        let mut dormant = cut;
        dormant.temporal_strokes.get_mut(&id).unwrap().push(mark(
            22,
            1_300,
            1_500,
            TemporalMode::Delay { delay_ms: 24 },
        ));
        assert!(boundaries(&dormant, request(&dormant, &spans)).is_some());
    }

    #[test]
    fn audio_without_visual_change_is_kept_but_tail_flash_and_cancellation_are_not_promoted() {
        let (mut cut, spans) = fixture(120);
        cut.audio.push(AudioClip {
            id: 45,
            path: std::env::temp_dir().join("unrelated-independent-a1.wav"),
            source_duration_ms: 2_000,
            in_ms: 0,
            out_ms: 1_500,
            start_ms: 250,
            gain: 0.5,
            track: 0,
        });
        cut.impact_pulses.push(ImpactPulse {
            id: 1,
            peak_sample: 24_000,
            attack_samples: 480,
            hold_samples: 480,
            decay_samples: 480,
            intensity: 1.0,
            flash: 0.0,
            duck: 0.2,
        });
        assert!(boundaries(&cut, request(&cut, &spans)).is_some());
        cut.audio[0].out_ms += 1; // Even a tail shorter than one Program frame is not this route.
        assert!(boundaries(&cut, request(&cut, &spans)).is_none());
        cut.audio[0].out_ms -= 1;
        cut.impact_pulses[0].flash = 0.2;
        assert!(boundaries(&cut, request(&cut, &spans)).is_none());
        cut.impact_pulses[0].peak_sample = 250_000;
        assert!(boundaries(&cut, request(&cut, &spans)).is_some());
        assert!(check_cancel(&AtomicBool::new(true)).is_err());
    }
}
