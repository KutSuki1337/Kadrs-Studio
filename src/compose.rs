use crate::a1_bell_render;
use crate::a1_compressor_render;
use crate::a1_effect_chain_render;
use crate::a1_gain_envelope::A1GainEnvelope;
use crate::a1_gain_render;
use crate::caption_model::{TitleDecoration, TitleFont};
use crate::export_settings::ExportSettings;
use crate::foundation::clock::FrameRate;
use crate::hfr_aac_source::prove_hfr_pitch_aac_source;
use crate::hfr_pitch_audio::{HfrPitchAudioClock, HfrPitchAudioInput};
use crate::hfr_pitch_audio_render::{pitch_filter as hfr_pitch_filter, pitch_filter_aac};
use crate::hfr_pitch_audio_source::{prove_hfr_pitch_audio_source, HfrPitchAudioSourceProof};
use crate::high_rate_source::{verify_high_rate_source, HighRateSource};
use crate::impact_render::{
    apply_impact_audio_shifted, apply_impact_chroma, apply_impact_video_shifted,
};
use crate::media::{
    canvas_filter, command, local_file, sdr_lut_canvas_filter, trail_filter, MediaTools,
    TrackMatteInput, TrackMatteSource, AUDIO_INPUT_FORMATS, INPUT_FORMATS,
};
use crate::media_relink_source::measure_relink_source;
use crate::motion_blur::MotionBlur;
use crate::motion_dna_transfer::{self, SimilarityGeometry};
use crate::motion_stabilize_source::{verify_stabilize_source, StabilizeSourceWitness};
use crate::motion_transition::{review_pair, SourceStamp};
use crate::precision_probe::{authenticate_sdr_lut, VerifiedCfrSource};
use crate::projection_settings::TransitionProjection;
use crate::projective_render::{self, ProjectiveJob};
use crate::proxy_cache::ProxyEntry;
use crate::retime::Retime;
use crate::speed_curve::CurvePlan;
use crate::temporal_brush::{
    double_speed_distinct_donors, double_speed_donor, reverse_trim_frames, TemporalMode,
    TemporalStroke,
};
use crate::temporal_brush_render::{self, BrushEffects, FollowSchedules};
use crate::temporal_freeze_color::{self, Route as FreezeColorRoute};
use crate::timeline::{Overlay, Timeline, TrackKind, TrackMatte, TrackMatteMode, TransitionKind};
use crate::transform::TransformFx;
use crate::transition_hold;
use crate::{impact_x_render, impact_x_source};
use anyhow::{bail, ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[path = "blur_render.rs"]
mod blur_render;
#[path = "caption_render.rs"]
mod caption_render;
#[path = "linked_audio_render.rs"]
mod linked_audio_render;
#[path = "motion_stabilize_render.rs"]
mod motion_stabilize_render;
#[path = "native_v1_render.rs"]
mod native_v1_render;
#[path = "pip_chroma_render.rs"]
mod pip_chroma_render;
#[path = "reverse24.rs"]
mod reverse24;
pub use pip_chroma_render::PipChromaSourceWitness;
#[path = "scene3d_composite.rs"]
mod scene3d_composite;
#[path = "scene3d_stream.rs"]
mod scene3d_stream;
#[path = "sdr_lut_render.rs"]
mod sdr_lut_render;
#[path = "transition_hold_render.rs"]
mod transition_hold_render;
#[path = "transition_lab_render.rs"]
mod transition_lab_render;

const RATE: u64 = 48_000;
pub(crate) const SOURCE_PREROLL_MS: u64 = 2_000;
const MAX_INPUTS: usize = 40;
const MAX_MATTE_DIMENSION: u32 = 3_840;
const MAX_MATTE_PIXELS: u64 = 8_294_400;
const MAX_DURATION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const GRAPH_FILE: &str = "compose.graph";
const MAX_SIMILARITY_RASTER: u64 = 16_777_216;
const MAX_SIMILARITY_JOB_PIXELS: u128 = 1_000_000_000;
const FONT_FILE: &str = "ubuntu-light.ttf";
const MONO_FONT_FILE: &str = "hack-regular.ttf";

#[derive(Clone, Copy)]
struct BaseSpan {
    start: u64,
    end: u64,
    incoming: u64,
    transition: Option<TransitionKind>,
}

fn frame(ms: u64, fps: u32) -> u64 {
    ((u128::from(ms) * u128::from(fps) + 500) / 1_000) as u64
}

fn samples(frame: u64, fps: u32) -> u64 {
    let fps = u64::from(fps);
    (frame * RATE + fps / 2) / fps
}

fn fps_time(frame: u64, fps: u32) -> String {
    let fps = u64::from(fps);
    let us = (frame * 1_000_000 + fps / 2) / fps;
    format!("{}.{:06}", us / 1_000_000, us % 1_000_000)
}

fn ms_time(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

fn movie_timescale(fps: u32) -> u32 {
    let (mut a, mut b) = (RATE as u32, fps);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    RATE as u32 / a * fps
}

fn ff_transition(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::Dissolve => "fade",
        TransitionKind::DipToBlack => "fadeblack",
        TransitionKind::WipeLeft => "wipeleft",
        TransitionKind::SlideLeft => "slideleft",
        TransitionKind::PerspectiveFlip
        | TransitionKind::PerspectiveSwing
        | TransitionKind::PerspectivePush => unreachable!("3D transitions use the native prepass"),
        TransitionKind::Graph => unreachable!("Transition Lab uses compiled graph expressions"),
    }
}

const PROJECTIVE_PIXEL_FRAMES: u128 = 240_000_000;
const PROJECTIVE_MAX_FRAME_PIXELS: u128 = 8_294_400;
const PROJECTIVE_SPOOL_LIMIT: u64 = 1_000_000_000;
const PRIVATE_MKV: &str = "matroska,webm";
const PRIVATE_PROXY_MP4: &str = "mov";
// Convert full-range sources, do not merely relabel their sample values.
const PROJECTIVE_RANGE: &str = "scale=in_range=auto:out_range=tv,format=yuv444p,setrange=limited";

fn projective_budget(timeline: &Timeline, spans: &[BaseSpan]) -> Result<u64> {
    let frames: u64 = spans
        .iter()
        .filter(|span| span.transition.is_some_and(|kind| kind.is_projective()))
        .map(|span| span.incoming)
        .sum();
    let area = u128::from(timeline.base.width) * u128::from(timeline.base.height);
    ensure!(
        frames == 0 || area <= PROJECTIVE_MAX_FRAME_PIXELS,
        "3D transitions exceed the 8,294,400-pixel frame limit; lower project resolution or use a 2D transition"
    );
    ensure!(
        u128::from(frames) * area <= PROJECTIVE_PIXEL_FRAMES,
        "3D transitions exceed the 240 million pixel-frame render budget; shorten the 3D overlaps, lower resolution/FPS, or use 2D transitions on some cuts"
    );
    Ok(frames)
}

struct GraphSeams {
    expressions: Vec<Option<String>>,
    active_after: Vec<u64>,
    originals: BTreeSet<u64>,
}

impl GraphSeams {
    fn check_motion_sources(&self, timeline: &Timeline, cancel: &AtomicBool) -> Result<()> {
        for &after_id in &self.active_after {
            check_cancel(cancel)?;
            let motion = timeline
                .motion_transition(after_id)
                .context("Active motion transition vanished from the render snapshot")?;
            let pair = review_pair(timeline, after_id)?;
            ensure!(
                motion.sources_match(&pair),
                "Motion transition sources changed during render after clip {after_id}; no output was published"
            );
        }
        Ok(())
    }
}

/// Exact shared programme overlap, independent of motion metadata or
/// file stamps. Safe to use from motion eligibility and Review.
pub(crate) fn motion_transition_overlap_frames(
    timeline: &Timeline,
    after_id: u64,
) -> Option<(u64, u64)> {
    let left = timeline
        .base
        .clips
        .iter()
        .position(|clip| clip.id == after_id)?;
    let spans = base_spans(timeline);
    let right = spans.get(left + 1)?;
    (right.transition == Some(TransitionKind::Graph) && right.incoming > 0)
        .then_some((right.start, right.incoming))
}

/// Test the same mathematical zero-displacement gate as the actual
/// compositor at the review raster. This alone is not source or render proof.
pub(crate) fn motion_transition_has_drift_at_raster(
    motion: &crate::motion_transition::MotionTransition,
    frames: u64,
    width: u32,
    height: u32,
) -> bool {
    transition_lab_render::Drift::new(motion, frames, width, height).is_some()
}

/// The original-preset catalog replaces one existing overlap at its
/// exact planned ordinal. Dissolve is a valid pre-graph baseline; older
/// Graph-only callers continue to use motion_transition_overlap_frames.
pub(crate) fn catalog_transition_overlap_frames(
    timeline: &Timeline,
    after_id: u64,
) -> Option<(u64, u64)> {
    let left = timeline
        .base
        .clips
        .iter()
        .position(|clip| clip.id == after_id)?;
    let spans = base_spans(timeline);
    let right = spans.get(left + 1)?;
    (matches!(
        right.transition,
        Some(TransitionKind::Graph | TransitionKind::Dissolve)
    ) && right.incoming > 0)
        .then_some((right.start, right.incoming))
}

/// Compile every live seam and reject the combined sample/operation cost
/// before opening the private render workspace or launching a decoder.
fn graph_transitions(
    timeline: &Timeline,
    spans: &[BaseSpan],
    cancel: &AtomicBool,
) -> Result<GraphSeams> {
    use transition_lab_render::{
        Drift, MAX_DRIFT_FRAME_PIXELS, MAX_DRIFT_PIXEL_FRAMES, MAX_FRAME_PIXELS, MAX_PIXEL_FRAMES,
        MAX_WEIGHTED_PIXEL_FRAMES,
    };
    let (w, h) = (timeline.base.width, timeline.base.height);
    let area = u128::from(w) * u128::from(h);
    let mut pixel_frames = 0_u128;
    let mut drift_frames = 0_u128;
    let mut weighted = 0_u128;
    let mut plan = GraphSeams {
        expressions: Vec::with_capacity(spans.len()),
        active_after: Vec::new(),
        originals: BTreeSet::new(),
    };
    for (i, span) in spans.iter().enumerate() {
        check_cancel(cancel)?;
        if span.transition != Some(TransitionKind::Graph) {
            plan.expressions.push(None);
            continue;
        }
        let left = i
            .checked_sub(1)
            .context("Graph transition has no left clip")?;
        let after_id = timeline.base.clips[left].id;
        let preset = timeline
            .transition_graph(after_id)
            .context("Graph transition has no preset")?;
        let pixels = area * u128::from(span.incoming);
        pixel_frames += pixels;
        ensure!(
            area <= MAX_FRAME_PIXELS,
            "Graph transitions exceed the 8,294,400-pixel frame limit; lower project resolution or use a built-in transition"
        );
        ensure!(
            pixel_frames <= MAX_PIXEL_FRAMES,
            "Graph transitions exceed the 240 million pixel-frame render budget; shorten graph overlaps or lower output resolution/FPS"
        );

        // A stale binding is retained as authored metadata, but the
        // unmodified manual Graph is the sole safe render at this seam.
        let drift = timeline.motion_transition(after_id).and_then(|motion| {
            if !motion.matches_timeline(timeline, after_id) {
                return None;
            }
            let drift = Drift::new(motion, span.incoming, w, h)?;
            let pair = review_pair(timeline, after_id).ok()?;
            motion.sources_match(&pair).then_some(drift)
        });
        let compiled = if let Some(drift) = drift {
            drift_frames += pixels;
            ensure!(
                area <= MAX_DRIFT_FRAME_PIXELS && drift_frames <= MAX_DRIFT_PIXEL_FRAMES,
                "Motion transitions exceed 3,686,400 pixels per frame or 64 million overlap pixel-frames; lower output resolution/FPS, shorten overlaps or clear the motion enhancement"
            );
            plan.active_after.push(after_id);
            plan.originals.insert(after_id);
            plan.originals.insert(timeline.base.clips[i].id);
            transition_lab_render::compile_with_drift(preset, span.incoming, Some(drift))
        } else {
            transition_lab_render::compile(preset, span.incoming)
        }.with_context(|| format!("Cannot compile Transition Lab after clip {after_id}"))?;
        weighted += pixels * u128::from(compiled.complexity);
        ensure!(
            weighted <= MAX_WEIGHTED_PIXEL_FRAMES,
            "Graph transitions exceed the expanded expression work budget; simplify some graphs, shorten their overlaps, or lower output resolution/FPS"
        );
        plan.expressions.push(Some(compiled.expression));
    }
    Ok(plan)
}

fn base_spans(timeline: &Timeline) -> Vec<BaseSpan> {
    let fps = timeline.base.fps;
    let spans = timeline.video_spans();
    let transitions: HashMap<_, _> = timeline
        .transitions
        .iter()
        .map(|t| (t.after_id, t.kind))
        .collect();
    let mut result: Vec<BaseSpan> = Vec::with_capacity(spans.len());
    for (i, span) in spans.iter().enumerate() {
        let start_ms = frame(span.start_ms, fps);
        let end_ms = frame(span.end_ms, fps);
        let previous_transition = i
            .checked_sub(1)
            .and_then(|i| transitions.get(&timeline.base.clips[i].id).copied());
        let gap = timeline.gap_before(timeline.base.clips[i].id);
        let (start, incoming) = match result.last() {
            Some(left) if gap > 0 => {
                let quantized_gap = start_ms.saturating_sub(frame(spans[i - 1].end_ms, fps));
                (left.end + quantized_gap.max(1), 0)
            }
            Some(left) if previous_transition.is_some() => {
                let requested = (frame(spans[i - 1].end_ms, fps) - start_ms).max(1);
                let available = (left.end - left.start).saturating_sub(left.incoming + 1);
                debug_assert!(
                    available >= 1,
                    "validated transition must have edge reserve"
                );
                let overlap = requested.min(available.max(1));
                (left.end - overlap, overlap)
            }
            Some(left) => (left.end, 0),
            None if gap > 0 => (start_ms.max(1), 0),
            None => (0, 0),
        };
        // At least one frame remains on the right of an incoming transition.
        // Source clips shorter than one output frame still appear once.
        let outgoing = spans
            .get(i + 1)
            .map_or(0, |next| end_ms.saturating_sub(frame(next.start_ms, fps)));
        result.push(BaseSpan {
            start,
            end: end_ms.max(start + incoming + outgoing + 1),
            incoming,
            transition: previous_transition,
        });
    }
    result
}

// Observation markers must agree with the exact current compositor span,
// not just the millisecond authoring shadow. Earlier short clips, gaps and
// overlaps can change the integer boundaries. This does not open a decoder.
pub(crate) fn legacy_authoring_frame_span(timeline: &Timeline, index: usize) -> Option<(u64, u64)> {
    if timeline.native_v1.is_some() {
        return None;
    }
    let spans = base_spans(timeline);
    let span = spans.get(index)?;
    Some((span.start, span.end))
}

fn input(process: &mut Command, path: &Path, seek: u64, index: &mut usize, formats: &str) -> usize {
    let i = *index;
    *index += 1;
    process
        .args([
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            formats,
            "-threads",
            "1",
            "-max_pixels",
            "67108864",
            "-ss",
            &ms_time(seek),
            "-i",
        ])
        .arg(path);
    i
}

fn video_clock(fps: u32) -> String {
    format!("settb=expr=1/{fps},setpts=N,fps=fps={fps}:start_time=0:eof_action=pass")
}

fn source_video(
    input: usize,
    stream: u32,
    preroll: u64,
    length: u64,
    fps: u32,
    native_output: bool,
) -> String {
    // Include a little pre-roll to obtain the source frame active at the in
    // point, even when no source timestamp falls inside a tiny edit. The
    // fps filter drops frames before the clip clock starts. tmix is added
    // only after that step, and has no access to the pre-roll history.
    if native_output && fps == 120 {
        // Matroska often rounds exact 1/120 timestamps to milliseconds:
        // 0, 8, 17, 25... . Up-rounding would map 17 ms to CFR index 3
        // and duplicate/drop a real frame. Nearest sampling preserves native
        // ordinals at this high FPS. AVTB keeps the clip-in shift precise.
        format!(
            "[{input}:{stream}]settb=AVTB,tpad=stop_mode=clone:stop=-1,trim=end={},setpts=PTS-{}/TB,fps=fps={fps}:start_time=0:round=near:eof_action=pass",
            ms_time(preroll + length),
            ms_time(preroll),
        )
    } else {
        format!(
            "[{input}:{stream}]tpad=stop_mode=clone:stop=-1,trim=end={},setpts=PTS-{}/TB,fps=fps={fps}:start_time=0:round=up:eof_action=pass",
            ms_time(preroll + length),
            ms_time(preroll),
        )
    }
}

/// Recognize only the first untransitioned V1 clip under the original
/// 60 fps authoring clock as well as an effective 60 fps output. This
/// is structural eligibility, not a media claim; every ordinal still
/// needs the proof from the original MP4/MOV. Unbound embedded sound
/// still needs explicit mute: ordinary audible retimes remain legacy.
/// A separately authored pitch-down binding requires its own physical
/// audio witness and never silently falls back.
fn high_rate_candidate(
    timeline: &Timeline,
    first: Option<&BaseSpan>,
    authored_fps: u32,
) -> Option<(u32, u64)> {
    if authored_fps != 60
        || timeline.base.fps != 60
        || timeline.native_v1.is_some()
        || !timeline.transitions.is_empty()
        || timeline.track_matte.is_some()
    {
        return None;
    }
    let clip = timeline.base.clips.first()?;
    let span = first?;
    let selected_pitch = timeline
        .hfr_pitch_audio
        .is_some_and(|binding| binding.clip_id == clip.id);
    let Retime::Forward { speed } = timeline.primary_retime(clip.id) else {
        return None;
    };
    let source_rate = if speed == 60.0_f32 / 144.0 {
        144
    } else if speed == 0.25 {
        240
    } else {
        return None;
    };
    let source_ms = clip.media.duration_ms;
    if clip.in_ms != 0
        || source_ms == 0
        || source_ms % 1_000 != 0
        || clip.out_ms != source_ms
        || (clip.media.has_audio && clip.volume != 0.0 && !selected_pitch)
        || clip.blur_frames >= 2
        || timeline.speed_curve(clip.id).is_some()
        || timeline.motion_blur(clip.id).is_some()
        || !timeline.temporal_strokes_for(clip.id).is_empty()
        || timeline.linked_audio_for_video(clip.id).is_some()
    {
        return None;
    }
    let authored_start = timeline.gap_before(clip.id);
    let authored_end =
        authored_start.checked_add(timeline.primary_retime(clip.id).duration_ms(source_ms))?;
    let frame_at = |ms: u64| {
        let scale = ms.checked_mul(60)?;
        (scale % 1_000 == 0).then_some(scale / 1_000)
    };
    let pictures = (source_ms / 1_000).checked_mul(u64::from(source_rate))?;
    if pictures > 14_400
        || span.incoming != 0
        || span.transition.is_some()
        || frame_at(authored_start)? != span.start
        || frame_at(authored_end)? != span.end
        || span.end.checked_sub(span.start)? != pictures
    {
        return None;
    }
    Some((source_rate, pictures))
}

fn certify_high_rate_original(
    tools: &MediaTools,
    timeline: &Timeline,
    first: Option<&BaseSpan>,
    authored_fps: u32,
    cancel: &AtomicBool,
) -> Result<Option<HighRateSource>> {
    let selected_pitch = timeline.hfr_pitch_audio.is_some();
    let Some((rate, pictures)) = high_rate_candidate(timeline, first, authored_fps) else {
        ensure!(
            !selected_pitch,
            "Покадровый HFR со звуком не совпадает с подтверждаемой кадровой сеткой"
        );
        return Ok(None);
    };
    let clip = &timeline.base.clips[0];
    check_cancel(cancel)?;
    let proof = verify_high_rate_source(tools, &clip.media, cancel);
    if selected_pitch {
        let source =
            proof.context("Не удалось перепроверить HFR-видео для замедления со звуком")?;
        ensure!(
            source.fps() == rate && source.frames() == pictures && source.audio_stream().is_some(),
            "Физические кадры или дорожка звука HFR изменились"
        );
        return Ok(Some(source));
    }
    // Unsupported formats, failed proofs and non-candidate clocks still
    // use exactly the ordinary Forward render, with no cadence guarantee.
    // Cancellation is not an excuse to start a fallback render.
    check_cancel(cancel)?;
    Ok(proof.ok().filter(|source| {
        source.fps() == rate
            && source.frames() == pictures
            && (source.audio_stream().is_none() || clip.volume == 0.0)
    }))
}

/// Use the same explicit presented MOV dialect proved for AAC, without an
/// input seek (even zero) that could prime a different decoder window. Do not
/// change flags on the established PCM, mute or ordinary native paths.
fn input_high_rate_aac(process: &mut Command, path: &Path, next_input: &mut usize) -> usize {
    let index = *next_input;
    *next_input += 1;
    process
        .args([
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-enable_drefs",
            "0",
            "-use_absolute_path",
            "0",
            "-threads",
            "1",
            "-max_pixels",
            "8294400",
            "-ignore_editlist",
            "0",
            "-advanced_editlist",
            "1",
            "-err_detect",
            "explode",
            "-i",
        ])
        .arg(path);
    index
}

/// This branch consumes the same zero-origin presented original chosen for
/// the ordinal picture path. It never reaches the ordinary clip atempo.
fn append_high_rate_pitch_audio(
    graph: &mut Vec<String>,
    mixes: &mut Vec<String>,
    input: usize,
    source: &HfrPitchAudioSourceProof,
    clock: HfrPitchAudioClock,
    gain: f32,
) -> Result<()> {
    ensure!(
        gain.is_finite() && gain > 0.0 && source.samples() == clock.source_samples(),
        "Неподходящий диапазон или громкость звука HFR"
    );
    let i = mixes.len();
    let filter = match source.input() {
        HfrPitchAudioInput::Pcm16 => {
            ensure!(
                source.aac_padding().is_none(),
                "Неожиданный AAC хвост в PCM"
            );
            hfr_pitch_filter(clock)
        }
        HfrPitchAudioInput::AacLc => {
            ensure!(
                source.aac_padding().is_some_and(|n| n < 1024),
                "Нет доказанной границы декодированного AAC-LC"
            );
            pitch_filter_aac(clock)
        }
    };
    let start = clock.program_start_sample();
    if start == 0 {
        graph.push(format!(
            "[{input}:{}]{filter},volume={gain}[mix{i}]",
            source.stream(),
        ));
    } else {
        graph.push(format!(
            "[{input}:{}]{filter},volume={gain}[hfrpitch{i}]",
            source.stream(),
        ));
        let delay = silence(start);
        graph.push(format!("{delay}[hfrsilence{i}]"));
        graph.push(format!(
            "[hfrsilence{i}][hfrpitch{i}]concat=n=2:v=0:a=1,asettb=expr=1/{RATE},asetpts=N[mix{i}]"
        ));
    }
    mixes.push(format!("[mix{i}]"));
    Ok(())
}

fn high_rate_picture(stream: u32, pictures: u64) -> String {
    // Drop no decoded original. These PTS are the zero-based output
    // ordinals at 60 fps before any normal Program CFR filter sees them.
    format!("[0:{stream}]trim=start_frame=0:end_frame={pictures},settb=expr=1/60,setpts=N")
}

const MAX_REVERSE_MS: u64 = 30_000;
const MAX_REVERSE_PIXEL_FRAMES: u128 = 240_000_000;

fn reverse_clock(len_ms: u64, speed: f32, fps: u32) -> (u32, u64) {
    // At higher speeds, keep enough underlying CFR samples to avoid a
    // needlessly low-rate reversed stream. At slower speeds do not throw
    // away source frames before the actual playback clock is applied.
    let rate = ((f64::from(fps) * f64::from(speed)).ceil() as u32).max(fps);
    (rate, (len_ms * u64::from(rate)).div_ceil(1_000).max(1))
}

fn reverse_budget(timeline: &Timeline, spans: &[BaseSpan]) -> Result<()> {
    let area = u128::from(timeline.base.width) * u128::from(timeline.base.height);
    let mut decode_frames = 0_u128;
    let mut output_frames = 0_u128;
    for (clip, span) in timeline.base.clips.iter().zip(spans) {
        let Retime::Reverse { speed } = timeline.primary_retime(clip.id) else {
            continue;
        };
        let duration = Retime::Reverse { speed }.duration_ms(clip.duration_ms());
        ensure!(
            clip.duration_ms() <= MAX_REVERSE_MS && duration <= MAX_REVERSE_MS,
            "Reverse requires both source and output to be at most 30 seconds; trim clip {} or adjust its speed",
            clip.id
        );
        let (_, source_frames) = reverse_clock(clip.duration_ms(), speed, timeline.base.fps);
        decode_frames += u128::from(source_frames);
        output_frames += u128::from(span.end - span.start);
        // FFmpeg reverse buffers the normalized 4:2:0 frames. Sum buffer
        // estimates across items because one graph can schedule several.
        // Independently bound the retimed output work (e.g. slow reverse).
        ensure!(
            area * decode_frames <= MAX_REVERSE_PIXEL_FRAMES
                && area * output_frames <= MAX_REVERSE_PIXEL_FRAMES,
            "Reverse render exceeds 240 million normalized pixel-frames (input or output); trim reversed clips, use fewer, or lower resolution/FPS"
        );
    }
    Ok(())
}

fn forward_video(
    input: usize,
    stream: u32,
    preroll: u64,
    length: u64,
    fps: u32,
    speed: f32,
) -> String {
    if speed == 1.0 {
        return source_video(input, stream, preroll, length, fps, true);
    }
    format!(
        "[{input}:{stream}]tpad=stop_mode=clone:stop=-1,trim=end={},settb=AVTB,setpts=(PTS-{}/TB)/{speed},\
         fps=fps={fps}:start_time=0:round=up:eof_action=pass",
        ms_time(preroll + length),
        ms_time(preroll),
    )
}

const MAX_CURVE_VIDEO_EXPRESSION: usize = 512 * 1024;
const MAX_CURVE_VIDEO_TOTAL: usize = 4 * 1024 * 1024;
const MAX_CURVE_AUDIO_WINDOWS: u64 = 384;
const CURVE_AUDIO_WINDOW: u64 = RATE * 800 / 1_000;
const CURVE_AUDIO_PRE: u64 = RATE * 100 / 1_000;
const CURVE_AUDIO_POST: u64 = RATE * 200 / 1_000;
const CURVE_AUDIO_FADE: u64 = RATE * 15 / 1_000;
const CURVE_AUDIO_MIN_SPLIT: u64 = RATE * 80 / 1_000;
const CURVE_AUDIO_MAP_TOLERANCE_MS: f64 = 10.0;

#[derive(Default)]
struct CurveBudget {
    video_bytes: usize,
    audio_windows: u64,
}

fn curved_video(
    input: usize,
    stream: u32,
    preroll: u64,
    length: u64,
    fps: u32,
    curve: &CurvePlan,
    budget: &mut CurveBudget,
) -> Result<String> {
    if let Some(speed) = curve.constant_speed() {
        return Ok(forward_video(
            input,
            stream,
            preroll,
            length,
            fps,
            speed as f32,
        ));
    }
    let source_ms = format!("(PTS*TB*1000-{preroll})");
    let pts = curve.video_pts_expr(&source_ms);
    budget.video_bytes += pts.len();
    ensure!(
        pts.len() <= MAX_CURVE_VIDEO_EXPRESSION && budget.video_bytes <= MAX_CURVE_VIDEO_TOTAL,
        "Speed curves exceed the render expression budget; reduce the number of curved clips or keys"
    );
    // CurvePlan converts source-local milliseconds into output seconds and
    // extrapolates negative pre-roll at the initial rate. CFR conversion
    // then sees the warped clock, not a resampled source approximation.
    Ok(format!(
        "[{input}:{stream}]tpad=stop_mode=clone:stop=-1,trim=end={},settb=AVTB,setpts='({pts})/TB',\
         fps=fps={fps}:start_time=0:round=up:eof_action=pass",
        ms_time(preroll + length),
    ))
}

fn freeze_video(input: usize, stream: u32, source_ms: u64, fps: u32) -> String {
    // Decode from the beginning with a streaming filter. That retains the
    // preceding active frame even with a long variable-FPS timestamp gap.
    // Do not trim at the freeze timestamp: fps may need the first later frame
    // to choose correctly, or to cover a source whose video starts late.
    format!(
        "[{input}:{stream}]tpad=stop_mode=clone:stop=-1,settb=AVTB,setpts=PTS-{}/TB,\
         fps=fps={fps}:start_time=0:round=up:eof_action=pass,trim=end_frame=1",
        ms_time(source_ms)
    )
}

#[derive(Clone, Copy)]
enum AudioRetime<'a> {
    Identity,
    Tempo(f32),
    Reverse(f32),
    Curve(&'a CurvePlan),
}

fn atempo(mut speed: f32) -> String {
    // Every stage is inside 0.5x..=2x. In particular, do not use FFmpeg's
    // >2x mode which can skip samples instead of blending them.
    let mut filters = String::new();
    while speed < 0.5 {
        filters.push_str(",atempo=0.5");
        speed *= 2.0;
    }
    while speed > 2.0 {
        filters.push_str(",atempo=2");
        speed /= 2.0;
    }
    if speed != 1.0 {
        filters.push_str(&format!(",atempo={speed}"));
    }
    filters
}

fn silence(count: u64) -> String {
    format!("anullsrc=r={RATE}:cl=stereo,atrim=end_sample={count}")
}

/// Split on the *output* clock. A constant pitch-preserving tempo in a
/// branch uses the integral-equivalent rate of its endpoints. Subdivide
/// faster-changing parts if their model clock deviates substantially from
/// linearly mapping that branch's source interval.
fn curve_audio_ranges(plan: &CurvePlan, target: u64) -> Vec<(u64, u64)> {
    let count = target.div_ceil(CURVE_AUDIO_WINDOW);
    let per_ms = (RATE / 1_000) as f64;
    let mut ranges = Vec::new();
    let mut work = Vec::new();
    for index in (0..count).rev() {
        work.push((target * index / count, target * (index + 1) / count));
    }
    while let Some((start, end)) = work.pop() {
        let start_ms = start as f64 / per_ms;
        let end_ms = end as f64 / per_ms;
        let a = plan.source_at(start_ms);
        let b = plan.source_at(end_ms);
        let curved = [0.25, 0.5, 0.75].into_iter().any(|u| {
            (plan.output_at(a + (b - a) * u) - (start_ms + (end_ms - start_ms) * u)).abs()
                > CURVE_AUDIO_MAP_TOLERANCE_MS
        });
        if curved && end - start >= 2 * CURVE_AUDIO_MIN_SPLIT {
            let at = (start + end) / 2;
            work.push((at, end));
            work.push((start, at));
        } else {
            ranges.push((start, end));
        }
    }
    ranges
}

/// Re-anchor audio in bounded, overlapping windows. Repeated runtime
/// asendcmd updates to atempo drift as its correlation origin shifts,
/// especially before isolated onsets. A fixed harmonic tempo per short
/// window keeps the phase search bounded without changing pitch or muting
/// sound. Source context avoids hard edges, and each prepared window is
/// trimmed to its model-clock length before a short overlap crossfade.
fn append_curve_audio(
    plan: &CurvePlan,
    index: usize,
    length_ms: u64,
    output_samples: u64,
    graph: &mut Vec<String>,
    budget: &mut CurveBudget,
) -> Result<()> {
    let source_samples = length_ms * (RATE / 1_000);
    let per_ms = (RATE / 1_000) as f64;
    let model_samples = (plan.output_duration_ms_exact() * per_ms).round() as u64;
    let target = output_samples.min(model_samples).max(1);
    let ranges = curve_audio_ranges(plan, target);
    let windows = ranges.len() as u64;
    budget.audio_windows += windows;
    ensure!(
        budget.audio_windows <= MAX_CURVE_AUDIO_WINDOWS,
        "Variable-speed audio exceeds the 384-window render budget; split the project or use fewer curved clips"
    );
    let origin = silence(source_samples);
    graph.push(format!("{origin}[origin{index}]"));
    graph.push(format!(
        "[origin{index}][source{index}]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,\
         asettb=expr=1/{RATE},asetpts=N[curvepcm{index}]"
    ));
    if windows > 1 {
        let inputs = (0..windows)
            .map(|w| format!("[curvein{index}_{w}]"))
            .collect::<String>();
        graph.push(format!("[curvepcm{index}]asplit={windows}{inputs}"));
    }

    let mut previous = String::new();
    for (window, (start, end)) in ranges.into_iter().enumerate() {
        let fade_out = if (window as u64) + 1 < windows {
            CURVE_AUDIO_FADE
        } else {
            0
        };
        let left_out = start.saturating_sub(CURVE_AUDIO_PRE);
        let right_out = (end + fade_out + CURVE_AUDIO_POST).min(model_samples);
        let left = ((plan.source_at(left_out as f64 / per_ms) * per_ms).floor() as u64)
            .min(source_samples.saturating_sub(1));
        let right = ((plan.source_at(right_out as f64 / per_ms) * per_ms).ceil() as u64)
            .clamp(left + 1, source_samples);
        let core_start = plan.source_at(start as f64 / per_ms) * per_ms;
        let core_end = plan.source_at(end as f64 / per_ms) * per_ms;
        let tempo = ((core_end - core_start) / (end - start) as f64).clamp(0.5, 2.0);
        let trim = ((core_start - left as f64) / tempo).round().max(0.0) as u64;
        let take = end - start + fade_out;
        let stop = trim + take;
        let input = if windows == 1 {
            format!("curvepcm{index}")
        } else {
            format!("curvein{index}_{window}")
        };
        let label = format!("curveout{index}_{window}");
        graph.push(format!(
            "[{input}]atrim=start_sample={left}:end_sample={right},asettb=expr=1/{RATE},asetpts=N,atempo={tempo:.12},\
             apad=whole_len={stop},atrim=start_sample={trim}:end_sample={stop},asettb=expr=1/{RATE},asetpts=N[{label}]"
        ));
        if window == 0 {
            previous = label;
        } else {
            let joined = format!("curvejoin{index}_{window}");
            graph.push(format!(
                "[{previous}][{label}]acrossfade=ns={CURVE_AUDIO_FADE}:overlap=1:c1=tri:c2=tri[{joined}]"
            ));
            previous = joined;
        }
    }
    graph.push(format!(
        "[{previous}]asettb=expr=1/{RATE},asetpts=N[retimed{index}]"
    ));
    Ok(())
}

/// A video-only proxy never changes where an extracted lane gets its
/// source. A second input is only needed if the original's seek differs.
struct LinkedInput<'a> {
    stream: u32,
    lane: &'a crate::timeline::AudioClip,
    window: linked_audio_render::Window,
    preroll: u64,
    seek: u64,
}

fn detached_extra_inputs(timeline: &Timeline) -> usize {
    timeline
        .audio
        .iter()
        .filter(|lane| lane.gain > 0.0 && timeline.is_track_enabled(TrackKind::Audio, lane.track))
        .filter_map(|lane| {
            let video_id = timeline.detached_audio.get(&lane.id)?.video_id;
            let clip = timeline
                .base
                .clips
                .iter()
                .find(|clip| clip.id == video_id)?;
            Some(
                lane.in_ms.saturating_sub(SOURCE_PREROLL_MS)
                    != clip.in_ms.saturating_sub(SOURCE_PREROLL_MS),
            )
        })
        .filter(|separate_seek| *separate_seek)
        .count()
}

struct SoundPlan<'a> {
    index: usize,
    input: usize,
    stream: u32,
    preroll: u64,
    length_ms: u64,
    start_sample: u64,
    length_samples: u64,
    source_skip: u64,
    fade_in: u64,
    fade_out: u64,
    gain: f32,
    retime: AudioRetime<'a>,
    envelope: Option<&'a A1GainEnvelope>,
}

impl SoundPlan<'_> {
    fn append(
        self,
        graph: &mut Vec<String>,
        mixes: &mut Vec<String>,
        budget: &mut CurveBudget,
    ) -> Result<()> {
        let Self {
            index,
            input,
            stream,
            preroll,
            length_ms,
            start_sample,
            length_samples,
            source_skip,
            fade_in,
            fade_out,
            gain,
            retime,
            envelope,
        } = self;
        let fill = silence(length_samples);
        graph.push(format!("{fill}[fill{index}]"));
        let skip = if source_skip == 0 {
            String::new()
        } else {
            // A linked lane can round left of sample zero by a fractional
            // video frame. Consume those source samples on the 48 kHz clock.
            format!(",atrim=start_sample={source_skip},asettb=expr=1/{RATE},asetpts=N")
        };
        graph.push(format!(
            "[{input}:{stream}]atrim=start={}:end={},asetpts=PTS-{}/TB,\
             aresample={RATE}:async=1:first_pts=0,aformat=sample_fmts=fltp:sample_rates={RATE}:channel_layouts=stereo,\
             volume={gain}{skip}[source{index}]",
            ms_time(preroll), ms_time(preroll + length_ms), ms_time(preroll),
        ));
        let (source, speed, reverse) = match retime {
            AudioRetime::Identity => (format!("source{index}"), 1.0, false),
            AudioRetime::Tempo(speed) => (format!("retimed{index}"), speed, false),
            AudioRetime::Reverse(speed) => (format!("retimed{index}"), speed, true),
            AudioRetime::Curve(_) => (format!("retimed{index}"), 1.0, false),
        };
        if let AudioRetime::Curve(curve) = retime {
            append_curve_audio(curve, index, length_ms, length_samples, graph, budget)?;
        } else if !matches!(retime, AudioRetime::Identity) {
            // Complete the source range with silence *before* reversing.
            // A missing beginning/end of the recorded sound then maps to
            // the correct opposite edge instead of shifting all sound.
            let origin = silence(length_ms * (RATE / 1_000));
            graph.push(format!("{origin}[origin{index}]"));
            let direction = if reverse { ",areverse" } else { "" };
            let tempo = atempo(speed);
            graph.push(format!(
                "[origin{index}][source{index}]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,\
                 asettb=expr=1/{RATE},asetpts=N{direction}{tempo},asettb=expr=1/{RATE},asetpts=N[{source}]"
            ));
        }
        let mut normalized = format!(
            "[fill{index}][{source}]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,asettb=expr=1/{RATE},asetpts=N"
        );
        if let Some(envelope) = envelope {
            ensure!(
                envelope.visible_samples == length_samples,
                "Огибающая A1 не совпадает с точным диапазоном звука Program"
            );
            a1_gain_render::append_normalized(&mut normalized, envelope)?;
        }
        if fade_in != 0 {
            normalized.push_str(&format!(",afade=t=in:ss=0:ns={fade_in}:curve=tri"));
        }
        if fade_out != 0 {
            normalized.push_str(&format!(
                ",afade=t=out:ss={}:ns={fade_out}:curve=tri",
                length_samples - fade_out,
            ));
        }
        if start_sample != 0 {
            // Concatenating a generated silence stream avoids storing
            // minutes of empty buffers just to delay an audio clip.
            graph.push(format!("{normalized}[sound{index}]"));
            let delay = silence(start_sample);
            graph.push(format!("{delay}[delay{index}]"));
            graph.push(format!(
                "[delay{index}][sound{index}]concat=n=2:v=0:a=1,asettb=expr=1/{RATE},asetpts=N[mix{index}]"
            ));
        } else {
            graph.push(format!("{normalized}[mix{index}]"));
        }
        mixes.push(format!("[mix{index}]"));
        Ok(())
    }
}

fn overlay_geometry(
    width: u32,
    height: u32,
    x: f32,
    y: f32,
    fraction: f32,
) -> (u32, u32, u32, u32) {
    let x = (((x * width as f32).round() as u32) & !1).min(width - 2);
    let y = (((y * height as f32).round() as u32) & !1).min(height - 2);
    let w = (((fraction * width as f32).round() as u32) & !1).clamp(2, width - x);
    (x, y, w, height - y)
}

/// Bound the extra fitted-raster alpha pass only for the combined effect.
/// The unchanged PiP scaler fits into this box without exceeding it.
pub(crate) fn validate_pip_chroma_rectangle_fit(
    overlay: &Overlay,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<()> {
    ensure!(width >= 2 && height >= 2, "Неверный размер кадра PiP");
    let (_, _, w, h) = overlay_geometry(width, height, overlay.x, overlay.y, overlay.width);
    pip_chroma_render::check_rectangle_work(overlay, fps, w, h)
}

// Full-range gray samples are scalar coefficients, not a display
// color stream. Clear their color tags only AFTER interpreting source Y.
const MATTE_SCALAR_TAGS: &str =
    "setparams=range=unspecified:color_primaries=unknown:color_trc=unknown:colorspace=unknown";

/// Both inputs have the same finite zero-origin CFR span. The donor
/// label is emitted at its ordinary overlay slot; the target is fitted
/// RGBA with its original intrinsic alpha and applied opacity. Keep all
/// scratch local to the graph, at the actual target extent.
fn append_track_matte(
    graph: &mut Vec<String>,
    target: &str,
    i: usize,
    start: u64,
    matte: &TrackMatte,
) {
    graph.push(format!("{target}[matte_target{i}]"));
    // In scale2ref, iw/ih are the reference (second input) dimensions.
    // Negotiate gray directly out of the scaler, using the decoded
    // input range and a full-range 8-bit result. No input alpha is used
    // on the donor branch; its authored framing applies only after Reset.
    graph.push(format!(
        "[matte_donor{i}][matte_target{i}]scale2ref=w=iw:h=ih:flags=bilinear:in_range=auto:out_range=full[matte_scaled{i}][matte_ref{i}]"
    ));
    graph.push(format!(
        "[matte_scaled{i}]format=gray,setsar=1,{MATTE_SCALAR_TAGS}[matte_gray{i}]"
    ));
    // Preserve the established RGBA -> YUVA alpha quantization BEFORE
    // multiplication; converting afterwards can skip an output alpha
    // code and change fractional masks by a byte.
    graph.push(format!(
        "[matte_ref{i}]format=yuva420p,split[matte_color{i}][matte_extract{i}];[matte_extract{i}]alphaextract,{MATTE_SCALAR_TAGS}[matte_oldalpha{i}]"
    ));
    let strength = u32::from(matte.strength_per_mille);
    let unchanged = (1_000 - strength) * 255;
    let luma = match matte.mode {
        TrackMatteMode::Luma => "B",
        TrackMatteMode::LumaInverted => "(255-B)",
    };
    // A and B are bytes. Exact integer-valued numerator followed by
    // half-up rounding, rather than rounding the opacity multiplier
    // separately (which loses one level near some threshold values).
    // Same-size gray zscale bridge isolates scalar negotiation from
    // display color. Unlike swscale here, it does not push an unknown
    // matrix into tagged (BT.709 or SMPTE170m) program video. Input
    // matrix/range and dimensions remain the scalar branch's own, so it
    // performs no pixel conversion; retain full-code alpha 0..=255.
    graph.push(format!(
        "[matte_oldalpha{i}][matte_gray{i}]blend=all_expr='floor((A*({unchanged}+{strength}*{luma})+127500)/255000)':shortest=1:eof_action=endall:repeatlast=0,zscale=w=iw:h=ih:matrixin=input:matrix=input:rangein=input:range=input,format=gray[matte_alpha{i}]"
    ));
    graph.push(format!(
        "[matte_color{i}][matte_alpha{i}]alphamerge=shortest=1:eof_action=endall:repeatlast=0,format=yuva420p,setpts=PTS+{start}[layer{i}]"
    ));
}

/// A fixed pad around the scaled source lets the replacement frames stay
/// the same size through animated scaling and rotation. The axis bound is
/// conservative because the source DAR is resolved by FFmpeg. For unknown
/// source dimensions (w,h) up to the fit box, the required margin
/// (s*hypot(w,h)-w)/2 is convex in w and largest at an endpoint.
struct Affine {
    pad_x: u32,
    pad_y: u32,
    filter: String,
}

fn affine_filter(
    fx: &TransformFx,
    fit_w: u32,
    fit_h: u32,
    canvas_w: u32,
    canvas_h: u32,
    fps: u32,
) -> Result<Option<Affine>> {
    let Some(first) = fx.keys.first() else {
        return Ok(None);
    };
    let scales = fx.keys.iter().any(|key| key.scale != 1.0);
    let rotates = fx.keys.iter().any(|key| key.rotation_deg != 0.0);
    if !scales && !rotates {
        return Ok(None);
    }
    let factor = fx
        .keys
        .iter()
        .map(|key| f64::from(key.scale))
        .fold(0.1, f64::max);
    let margin = |along: u32, across: u32, canvas: u32| {
        let w = f64::from(along);
        let h = f64::from(across);
        let amount = if rotates {
            (factor * w.hypot(h) - w).max(factor * 2.0_f64.hypot(h) - 2.0) / 2.0
        } else {
            (factor - 1.0) * w / 2.0
        };
        // At least two transparent pixels prevents perspective's edge
        // samples from smearing a source border when the layer shrinks.
        // Padding beyond the canvas extent cannot contribute visible pixels.
        (((amount.max(0.0).ceil() as u32 + 3) & !1).max(2)).min(canvas + 2)
    };
    let pad_x = margin(fit_w, fit_h, canvas_w);
    let pad_y = margin(fit_h, fit_w, canvas_h);
    let area = u64::from(fit_w + 2 * pad_x) * u64::from(fit_h + 2 * pad_y);
    // perspective allocates coordinate maps as well as color and alpha
    // planes. Bound this before launching FFmpeg, not after allocation.
    ensure!(
        area <= 16_777_216,
        "Rotated/scaled overlay is too large for the render budget; reduce its width or the output resolution"
    );

    let still = fx
        .keys
        .iter()
        .all(|key| key.scale == first.scale && key.rotation_deg == first.rotation_deg);
    let mode = if still { "init" } else { "frame" };
    // perspective's on is one-based. The first clock sample is therefore
    // zero; this is the same normalized local cadence as geq's T.
    let time = format!("(on-1)/{fps}");
    let scale = fx.component_expr(0, &time);
    let angle = fx.component_expr(1, &time);
    Ok(Some(padded_perspective(pad_x, pad_y, mode, &scale, &angle)))
}

fn padded_perspective(pad_x: u32, pad_y: u32, mode: &str, scale: &str, angle: &str) -> Affine {
    let r = format!("(({angle})*PI/180)");
    let mut perspective = format!("perspective=sense=destination:eval={mode}:interpolation=linear");
    for (i, (dx, dy)) in [
        ("-W/2", "-H/2"),
        ("W/2", "-H/2"),
        ("-W/2", "H/2"),
        ("W/2", "H/2"),
    ]
    .into_iter()
    .enumerate()
    {
        let x = format!("W/2+({scale})*(cos({r})*({dx})-sin({r})*({dy}))");
        let y = format!("H/2+({scale})*(sin({r})*({dx})+cos({r})*({dy}))");
        perspective.push_str(&format!(":x{i}='{x}':y{i}='{y}'"));
    }
    let filter = format!(
        "pad=w=iw+{}:h=ih+{}:x={pad_x}:y={pad_y}:color=black@0,{perspective}",
        2 * pad_x,
        2 * pad_y,
    );
    Affine {
        pad_x,
        pad_y,
        filter,
    }
}

/// Conservative geometry bound before opening media or a workspace. We
/// deliberately do not cap a pad per axis at the programme size: with
/// independent offscreen XY the corner this would cut off can later translate
/// back into view. If the full transparent envelope does not fit, fail
/// instead of silently shaving off actual pixels. No V1 limits are changed.
fn similarity_affine_filter(
    motion: &SimilarityGeometry<'_>,
    authored: Option<&TransformFx>,
    fit_w: u32,
    fit_h: u32,
    fps: u32,
    frames: u64,
    source_ticks: Option<&str>,
) -> Result<(Affine, u64)> {
    let authored = authored.filter(|fx| !fx.keys.is_empty());
    let authored_scale = authored.map_or(1.0, |fx| {
        fx.keys
            .iter()
            .map(|key| f64::from(key.scale))
            .fold(0.1, f64::max)
    });
    let factor = motion.max_scale * authored_scale;
    let rotates = motion.rotates()
        || authored.is_some_and(|fx| fx.keys.iter().any(|key| key.rotation_deg != 0.0));
    let margin = |along: u32, across: u32| {
        let w = f64::from(along);
        let h = f64::from(across);
        let needed = if rotates {
            (factor * w.hypot(h) - w).max(factor * 2.0_f64.hypot(h) - 2.0) / 2.0
        } else {
            (factor - 1.0) * w / 2.0
        };
        ((needed.max(0.0).ceil() as u32 + 3) & !1).max(2)
    };
    let pad_x = margin(fit_w, fit_h);
    let pad_y = margin(fit_h, fit_w);
    let pixels = u64::from(fit_w + 2 * pad_x) * u64::from(fit_h + 2 * pad_y);
    ensure!(
        pixels <= MAX_SIMILARITY_RASTER,
        "Motion DNA zoom/roll exceeds 16,777,216 working pixels per frame; reduce the overlay width, motion strength, or output resolution"
    );

    // Both similarities have the same pivot, so one resampling combines
    // authored scale × DNA zoom and authored angle + DNA clockwise roll
    // in physical square pixels. Alpha and crop are evaluated upstream.
    // perspective's on is one-based; end includes the last visible frame.
    let local = format!("(on-1)/{fps}");
    let (zoom, roll) = if let Some(ticks) = source_ticks {
        motion.expressions_at_source_ticks(ticks)
    } else {
        let progress = format!("clip((on-1)/{},0,1)", frames - 1);
        motion.expressions(&progress)
    };
    let mut scale = zoom;
    let mut angle = roll;
    if let Some(fx) = authored {
        if fx.keys.iter().any(|key| key.scale != 1.0) {
            scale = format!("({})*({scale})", fx.component_expr(0, &local));
        }
        if fx.keys.iter().any(|key| key.rotation_deg != 0.0) {
            angle = format!("({})+({angle})", fx.component_expr(1, &local));
        }
    }
    Ok((
        padded_perspective(pad_x, pad_y, "frame", &scale, &angle),
        pixels,
    ))
}

fn vector_settings(timeline: &Timeline, clip_id: u64, length: u64) -> Option<&MotionBlur> {
    if length <= 1 || matches!(timeline.primary_retime(clip_id), Retime::Freeze { .. }) {
        return None;
    }
    timeline
        .motion_blur(clip_id)
        .filter(|settings| settings.is_active())
}

fn vector_frame_budget(timeline: &Timeline, spans: &[BaseSpan]) -> Result<u64> {
    let count = timeline
        .base
        .clips
        .iter()
        .zip(spans)
        .map(|(clip, span)| {
            let length = span.end - span.start;
            if vector_settings(timeline, clip.id, length).is_some() {
                length
            } else {
                0
            }
        })
        .sum();
    blur_render::check_budget(
        timeline.base.width,
        timeline.base.height,
        timeline.base.fps,
        count,
    )?;
    Ok(count)
}

struct VectorSource<'a> {
    path: &'a Path,
    seek: u64,
    picture: &'a str,
    clip_index: usize,
    settings: &'a MotionBlur,
    frames: u64,
    spool_limit: u64,
}

fn prepare_vector_source(
    tools: &MediaTools,
    project: &crate::model::Project,
    workspace: &Path,
    input_source: VectorSource<'_>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<(String, u64)> {
    let VectorSource {
        path,
        seek,
        picture,
        clip_index,
        settings,
        frames,
        spool_limit,
    } = input_source;
    let fps = project.fps;
    let timebase = video_clock(fps);
    let name = format!("vector-{clip_index:03}.mkv");
    let script = format!("vector-{clip_index:03}.graph");
    let spool = workspace.join(&name);
    let rgba = format!(
        "{picture},tpad=stop_mode=clone:stop=-1,trim=end_frame={frames},{timebase},format=rgb24[prepared]"
    );
    fs::write(workspace.join(&script), rgba)
        .context("Cannot write Vector Motion Blur decoder graph")?;
    let make_decoder = |script_option: &str| {
        let mut decoder = command(tools.ffmpeg());
        decoder.current_dir(workspace).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-nostats",
            "-filter_complex_threads",
            "2",
        ]);
        input(&mut decoder, path, seek, &mut 0, INPUT_FORMATS);
        decoder.args([
            script_option,
            &script,
            "-map",
            "[prepared]",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-frames:v",
            &frames.to_string(),
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        decoder
    };
    let make_encoder = || {
        let mut encoder = command(tools.ffmpeg());
        // bgr0 stores the exact RGB values via byte reordering, without a
        // lossy YUV subsampling round trip in the intermediate.
        encoder.current_dir(workspace).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-nostats",
            "-y",
            "-progress",
            "pipe:1",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{}x{}", project.width, project.height),
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "ffv1",
            "-level",
            "3",
            "-threads:v",
            "2",
            "-pix_fmt",
            "bgr0",
            "-fs",
            &spool_limit.to_string(),
            "-f",
            "matroska",
            &name,
        ]);
        encoder
    };
    let mut execute = |option| {
        blur_render::render(
            &mut make_decoder(option),
            &mut make_encoder(),
            blur_render::Job {
                width: project.width,
                height: project.height,
                frames,
                settings,
                spool: &spool,
                spool_limit,
            },
            cancel,
            &mut progress,
        )
    };
    let size = match execute("-/filter_complex") {
        Err(error) if old_graph_option_required(&error) => execute("-filter_complex_script")?,
        result => result?,
    };
    Ok((name, size))
}

/// One normalized physical clip, not a composed history. The FFmpeg chain
/// starts at input zero so it can also run independently for a 3D seam.
/// A previously baked Vector Motion Blur clip points at its existing FFV1.
struct ClipVideo {
    path: PathBuf,
    seek: u64,
    formats: &'static str,
    filter: String,
    frames: u64,
}

impl ClipVideo {
    fn filter_for(&self, input: usize) -> Result<String> {
        let rest = self
            .filter
            .strip_prefix("[0:")
            .context("Missing local normalized clip input")?;
        Ok(format!("[{input}:{rest}"))
    }
}

/// Programme frame ordinal of the strongest visible sample for a bound
/// Temporal Brush stroke. Uses the same prepass window and rational clock
/// as the compositor; transitions or later layers may mask this picture.
pub fn temporal_impact_review_frame(
    timeline: &Timeline,
    clip_id: u64,
    stroke_id: u64,
) -> Option<u64> {
    let impact = timeline.resolved_temporal_impact(clip_id, stroke_id)?;
    let fps = timeline.base.fps;
    timeline.validate().ok()?;
    let (index, clip) = timeline
        .base
        .clips
        .iter()
        .enumerate()
        .find(|(_, c)| c.id == clip_id)?;
    let stroke = timeline
        .active_temporal_strokes(clip)
        .into_iter()
        .find(|s| s.id == stroke_id)?;
    let span = *base_spans(timeline).get(index)?;
    let frames = span.end.checked_sub(span.start)?;
    if frames > temporal_brush_render::MAX_CLIP_FRAMES
        || frames > temporal_brush_render::MAX_CLIP_SECONDS * u64::from(fps)
    {
        return None;
    }
    let (first, end) = temporal_brush_render::active_frames(&stroke, fps, frames);
    impact.strongest_frame(
        span.start.checked_add(first)?,
        span.start.checked_add(end)?,
        fps,
    )
}

/// Count the real normalized clip work before creating spools or masks.
fn temporal_budget(timeline: &Timeline, spans: &[BaseSpan]) -> Result<u64> {
    let width = timeline.base.width;
    let height = timeline.base.height;
    let fps = timeline.base.fps;
    let area = u128::from(width) * u128::from(height);
    let mut full_frames = 0u64;
    let mut masked_frames = 0u128;
    for (clip, span) in timeline.base.clips.iter().zip(spans) {
        let length = span.end - span.start;
        let mask_frames: u128 = timeline
            .active_temporal_strokes(clip)
            .iter()
            .map(|stroke| {
                let (from, to) = temporal_brush_render::active_frames(stroke, fps, length);
                u128::from(to.saturating_sub(from))
            })
            .sum();
        if mask_frames != 0 {
            full_frames = full_frames.saturating_add(length);
            masked_frames += mask_frames;
        }
    }
    if full_frames > 0 {
        ensure!(
            area <= temporal_brush_render::MAX_FRAME_PIXELS as u128
                && area * u128::from(full_frames)
                    <= temporal_brush_render::MAX_FULL_PIXEL_FRAMES as u128
                && area * masked_frames <= temporal_brush_render::MAX_MASK_PIXEL_FRAMES as u128
                && full_frames <= temporal_brush_render::MAX_CLIP_FRAMES
                && full_frames <= temporal_brush_render::MAX_CLIP_SECONDS * u64::from(fps),
            "Temporal Brush exceeds its CPU budget; shorten affected V1 clips/windows, lower export resolution/FPS, or disable some strokes"
        );
    }
    Ok(full_frames)
}

struct TemporalFollowPlan<'a> {
    schedules: BTreeMap<u64, FollowSchedules>,
    witnesses: BTreeMap<u64, (&'a crate::model::Clip, &'a SourceStamp)>,
}

impl<'a> TemporalFollowPlan<'a> {
    fn from_timeline(
        timeline: &'a Timeline,
        spans: &[BaseSpan],
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let mut result = Self {
            schedules: BTreeMap::new(),
            witnesses: BTreeMap::new(),
        };
        if timeline.temporal_follows.is_empty() {
            return Ok(result);
        }
        let (w, h, fps) = (timeline.base.width, timeline.base.height, timeline.base.fps);
        for (clip, span) in timeline.base.clips.iter().zip(spans) {
            check_cancel(cancel)?;
            let frames = span.end - span.start;
            let mut current = None;
            for stroke in timeline.active_temporal_strokes(clip) {
                let Some(follow) = timeline
                    .temporal_follow(clip.id, stroke.id)
                    .filter(|state| {
                        state.strength > 0.0 && state.matches_timeline(timeline, clip.id, stroke.id)
                    })
                else {
                    continue;
                };
                let Some(schedule) = temporal_brush_render::follow_schedule(
                    w, h, fps, frames, &stroke, follow, cancel,
                )?
                else {
                    continue;
                };
                // Read at most once per original clip, before the first
                // output progress callback or any brush/spool decoder.
                let stamp = current.get_or_insert_with(|| SourceStamp::read(&clip.media.path).ok());
                if stamp.as_ref() == Some(&follow.source) {
                    result
                        .schedules
                        .entry(clip.id)
                        .or_default()
                        .insert(stroke.id, schedule);
                    result.witnesses.insert(clip.id, (clip, &follow.source));
                }
            }
        }
        Ok(result)
    }

    fn check_clip(&self, clip_id: u64, cancel: &AtomicBool) -> Result<()> {
        if let Some(&(clip, expected)) = self.witnesses.get(&clip_id) {
            check_cancel(cancel)?;
            ensure!(
                SourceStamp::read(&clip.media.path).is_ok_and(|current| &current == expected),
                "Temporal Brush Follow source changed during render for clip {clip_id}; no output was published"
            );
        }
        Ok(())
    }

    fn check_sources(&self, cancel: &AtomicBool) -> Result<()> {
        for &id in self.witnesses.keys() {
            self.check_clip(id, cancel)?;
        }
        Ok(())
    }
}

/// Only admit a uniform legacy V1 color graph. FFmpeg may otherwise
/// renegotiate unrelated clips through the tagged Echo intermediate (for
/// example a preceding unknown-matrix H.264 image becomes BT.709).
fn validate_frame_echo_color_scope(timeline: &Timeline) -> Result<()> {
    ensure!(
        (1..=8).contains(&timeline.base.clips.len())
            && timeline.transitions.is_empty()
            && base_spans(timeline).first().is_some_and(|span| span.start == 0),
        "Активное эхо кадров: один–восемь обычных клипов V1, без переходов и начального чёрного промежутка"
    );
    // Interior gap color is the existing neutral limited black; the first
    // real V1 picture remains the color and range anchor.
    ensure!(
        timeline.scene_clips.is_empty()
            && timeline.track_matte.is_none()
            && !timeline.composite_overlays().iter().any(|overlay| {
                overlay.opacity > 0.0
                    || timeline.visual_fx.get(&overlay.id).is_some_and(|fx| !fx.keys.is_empty())
            }),
        "Активное эхо кадров пока не совмещается с другими видимыми видеослоями, сценами 3D или яркостной маской"
    );
    ensure!(
        timeline.v1_sdr_lut.as_ref().is_none_or(|lut| !lut.is_active())
            && timeline.base.clips.iter().all(|clip| {
                timeline.temporal_enabled(clip.id)
                    && clip.blur_frames < 2
                    && timeline.motion_blur(clip.id).is_none()
                    && timeline.color_grade(clip.id).is_identity()
                    && timeline.active_temporal_strokes(clip).iter().all(|stroke| stroke.mode.is_frame_echo())
            }),
        "Активное эхо кадров требует обычную V1 1× без цветокоррекции, размытия, LUT и других активных мазков"
    );
    Ok(())
}

fn frame_echo_color_originals(
    tools: &MediaTools,
    timeline: &Timeline,
    target: &crate::model::Clip,
    original: &VerifiedCfrSource,
    fps: u32,
    cancel: &AtomicBool,
) -> Result<Vec<VerifiedCfrSource>> {
    let rate = FrameRate::new(fps, 1)?;
    let mut additional: BTreeMap<&Path, VerifiedCfrSource> = BTreeMap::new();
    for clip in &timeline.base.clips {
        check_cancel(cancel)?;
        let path = clip.media.path.as_path();
        if path == target.media.path.as_path() {
            original.revalidate_media(&clip.media)?;
        } else if let Some(proof) = additional.get(path) {
            proof.revalidate_media(&clip.media)?;
        } else {
            let proof = authenticate_sdr_lut(tools, &clip.media, rate, cancel).with_context(|| {
                format!(
                    "Активное эхо кадров: у всех клипов V1 должен быть одинаковый подтверждённый SDR BT.709 TV и точный CFR {fps}; несовместимый исходник: {}",
                    path.display()
                )
            })?;
            proof.revalidate_media(&clip.media)?;
            additional.insert(path, proof);
        }
    }
    Ok(additional.into_values().collect())
}

/// A temporary witness of the selected original; not a serialized proof,
/// file lock or permission to apply a stale project revision.
#[derive(Debug)]
pub struct TemporalReverseWitness {
    original: VerifiedCfrSource,
    clip_id: u64,
    source_in: u64,
    source_out: u64,
    expected_local_mode: TemporalMode,
    anchors: Vec<u64>,
    echo_color_originals: Vec<VerifiedCfrSource>,
}

impl TemporalReverseWitness {
    pub fn revalidate(&self) -> Result<()> {
        self.original
            .revalidate()
            .context(match self.expected_local_mode {
                TemporalMode::DoubleSpeedFrames { .. } => {
                    "Исходник локальной кисти 2× изменился после проверки"
                }
                TemporalMode::HalfSpeedFrames { .. } => {
                    "Исходник локальной полускорости кисти изменился после проверки"
                }
                TemporalMode::FrameEcho { .. } => "Исходник эха кадров изменился после проверки",
                _ => "Исходник реверса кисти изменился после проверки",
            })?;
        for source in &self.echo_color_originals {
            source
                .revalidate()
                .context("Исходник V1 для общего цвета эха кадров изменился после проверки")?;
        }
        Ok(())
    }

    fn inspect(
        tools: &MediaTools,
        timeline: &Timeline,
        clip: &crate::model::Clip,
        stroke: &TemporalStroke,
        span: BaseSpan,
        cancel: &AtomicBool,
        verify_kernel: bool,
    ) -> Result<Self> {
        check_cancel(cancel)?;
        let (fps, start_frame, end_frame, mode_name) = match stroke.mode {
            TemporalMode::ReverseFrames {
                fps,
                start_frame,
                end_frame,
            } => {
                timeline.validate_temporal_reverse_target(clip.id, stroke)?;
                (fps, start_frame, end_frame, "Реверс кисти")
            }
            TemporalMode::HalfSpeedFrames {
                fps,
                start_frame,
                end_frame,
            } => {
                timeline.validate_temporal_half_speed_target(clip.id, stroke)?;
                (fps, start_frame, end_frame, "Локальная полускорость кисти")
            }
            TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame,
                end_frame,
            } => {
                timeline.validate_temporal_double_speed_target(clip.id, stroke)?;
                (fps, start_frame, end_frame, "Локальная кисть 2×")
            }
            TemporalMode::FrameEcho {
                fps,
                start_frame,
                end_frame,
                ..
            } => {
                timeline.validate_temporal_frame_echo_target(clip.id, stroke)?;
                (fps, start_frame, end_frame, "Эхо кадров")
            }
            _ => bail!("Не найден точный кадровый интервал кисти"),
        };
        let active_echo = stroke.mode.is_frame_echo() && stroke.strength > 0.0;
        if active_echo {
            validate_frame_echo_color_scope(timeline)?;
        }
        let (source_in, source_out) = reverse_trim_frames(clip.in_ms, clip.out_ms, fps)
            .with_context(|| format!("{mode_name}: точная проверка обрезки"))?;
        let source_count = source_out - source_in;
        ensure!(
            span.end.checked_sub(span.start) == Some(source_count) && span.incoming == 0,
            "{mode_name}: фактический интервал Program не равен точной обрезке исходника"
        );
        ensure!(
            source_in <= start_frame && start_frame < end_frame && end_frame <= source_out,
            "{mode_name}: донор вне доказанного интервала обрезки"
        );
        let (width, height) = (timeline.base.width, timeline.base.height);
        let first = start_frame - source_in;
        let end = end_frame - source_in;
        let anchors: Vec<_> = match stroke.mode {
            TemporalMode::DoubleSpeedFrames { .. } => {
                let count = double_speed_distinct_donors(first, end)
                    .context("Локальная кисть 2×: некорректный диапазон доноров")?;
                temporal_brush_render::check_double_speed_donor_budget(width, height, count)?;
                // Enumerate only the strictly advancing part of the schedule;
                // the terminal frame is held but appears only once in the bank.
                let distinct = (0..count)
                    .map(|i| double_speed_donor(first, end, first + i))
                    .collect::<Option<Vec<_>>>()
                    .context("Локальная кисть 2×: нет физического донора диапазона")?;
                ensure!(
                    distinct.first() == Some(&first)
                        && distinct.last() == Some(&(end - 1))
                        && distinct.windows(2).all(|pair| pair[0] < pair[1]),
                    "Локальная кисть 2×: интервал доноров не завершился на правой границе"
                );
                distinct
            }
            TemporalMode::HalfSpeedFrames { .. } => {
                let count = (end - first).div_ceil(2);
                temporal_brush_render::check_half_speed_donor_budget(width, height, count)?;
                (first..first + count).collect()
            }
            TemporalMode::FrameEcho { delay_frames, .. } => {
                temporal_brush_render::check_frame_echo_budget(
                    width,
                    height,
                    source_count,
                    delay_frames,
                )?;
                // No standalone pictures are captured: history is fed by
                // the one exact decoded current stream, unpainted.
                Vec::new()
            }
            _ => {
                temporal_brush_render::check_reverse_donor_budget(width, height, end - first)?;
                (first..end).collect()
            }
        };
        // Review also checks the actual paint path and working memory.
        // 0% is valid in the authored project. Validate its placement
        // with an isolated positive-strength clone, never editing the source.
        let mut review;
        let proof_stroke = if verify_kernel {
            review = stroke.clone();
            review.strength = 1.0;
            &review
        } else {
            stroke
        };
        let local = proof_stroke
            .trimmed_local(clip.in_ms, clip.out_ms)
            .with_context(|| format!("{mode_name} не соответствует обрезке V1"))?;
        let expected_local_mode = local.mode;
        if verify_kernel {
            let plan = temporal_brush_render::plan_with_effects(
                width,
                height,
                fps,
                source_count,
                &[local],
                BrushEffects {
                    program_start: span.start,
                    ..BrushEffects::default()
                },
                cancel,
            )?
            .with_context(|| format!("{mode_name}: нет видимого кадрового окна"))?;
            ensure!(
                plan.anchor_frames() == anchors.as_slice(),
                "Кадровый план кисти не совпадает с точным окном доноров"
            );
        }
        let original = authenticate_sdr_lut(tools, &clip.media, FrameRate::new(fps, 1)?, cancel)
            .with_context(|| {
                format!("{mode_name}: не подтверждён физический CFR и SDR-сигнал исходника")
            })?;
        let (available, _, _) = original.decoded_timing().with_context(|| {
            format!("{mode_name}: у источника нет доказанного кадрового диапазона")
        })?;
        ensure!(
            source_out <= available
                && original.streams() == tools.stream_indices(&clip.media.path)?,
            "{mode_name}: проверенный поток или его длина не совпадают с оригиналом Program"
        );
        original.revalidate_media(&clip.media)?;
        let echo_color_originals = if active_echo {
            frame_echo_color_originals(tools, timeline, clip, &original, fps, cancel)?
        } else {
            Vec::new()
        };
        check_cancel(cancel)?;
        let witness = Self {
            original,
            clip_id: clip.id,
            source_in,
            source_out,
            expected_local_mode,
            anchors,
            echo_color_originals,
        };
        witness.revalidate()?;
        Ok(witness)
    }

    fn matches_stroke(&self, mode: TemporalMode) -> bool {
        self.expected_local_mode == mode
    }

    fn decoder(
        &self,
        tools: &MediaTools,
        workspace: &Path,
        width: u32,
        height: u32,
        anchors: &[u64],
    ) -> Result<Command> {
        ensure!(
            !anchors.is_empty() && anchors == self.anchors.as_slice(),
            "Список доноров кисти не совпал с проверенным кадровым окном"
        );
        let predicate = if matches!(
            self.expected_local_mode,
            TemporalMode::DoubleSpeedFrames { .. }
        ) {
            // The independent donor pass yields only these physical ordinals.
            // No decoder-side FPS reduction/interpolation or seek heuristics.
            anchors
                .iter()
                .map(|frame| format!("eq(n,{frame})"))
                .collect::<Vec<_>>()
                .join("+")
        } else {
            // Preserve the legacy contiguous selector byte for byte.
            format!("between(n,{},{})", anchors[0], anchors[anchors.len() - 1])
        };
        self.ordinal_decoder(
            tools,
            workspace,
            width,
            height,
            &format!(",select='{predicate}'"),
            anchors.len() as u64,
        )
    }

    fn echo_decoder(
        &self,
        tools: &MediaTools,
        workspace: &Path,
        width: u32,
        height: u32,
    ) -> Result<Command> {
        ensure!(
            self.expected_local_mode.is_frame_echo() && self.anchors.is_empty(),
            "Для эха кадров требуется один физический поток без отдельного донора"
        );
        self.ordinal_decoder(
            tools,
            workspace,
            width,
            height,
            "",
            self.source_out - self.source_in,
        )
    }

    fn ordinal_decoder(
        &self,
        tools: &MediaTools,
        workspace: &Path,
        width: u32,
        height: u32,
        select: &str,
        frames: u64,
    ) -> Result<Command> {
        let graph = format!(
            "[0:{video}]trim=start_frame={source_in}:end_frame={source_out}{select},{canvas},format=yuv444p[brushraw]",
            video = self.original.streams().0,
            source_in = self.source_in,
            source_out = self.source_out,
            canvas = canvas_filter(width, height),
        );
        // Read physically decoded presentation ordinals from zero. No
        // resampling, temporal normalization, holding, proxy or missing
        // frame fallback is admitted in this witnessed picture stream.
        let mut decoder = command(tools.ffmpeg());
        decoder
            .current_dir(workspace)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-nostats",
                "-xerror",
                "-filter_complex_threads",
                "1",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov",
                "-enable_drefs",
                "0",
                "-use_absolute_path",
                "0",
                "-ignore_editlist",
                "0",
                "-advanced_editlist",
                "1",
                "-max_alloc",
                "67108864",
                "-max_pixels",
                "2088960",
                "-max_streams",
                "32",
                "-threads",
                "1",
                "-err_detect",
                "explode",
                "-noautorotate",
                "-i",
            ])
            .arg(self.original.path())
            .args([
                "-filter_complex",
                &graph,
                "-map",
                "[brushraw]",
                "-an",
                "-sn",
                "-dn",
                "-fps_mode",
                "passthrough",
                "-frames:v",
                &frames.to_string(),
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p",
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
        Ok(decoder)
    }
}

fn temporal_reverse_stroke(timeline: &Timeline, clip_id: u64) -> Option<&TemporalStroke> {
    timeline
        .temporal_strokes_for(clip_id)
        .iter()
        .find(|stroke| matches!(stroke.mode, TemporalMode::ReverseFrames { .. }))
}

fn contains_temporal_reverse(timeline: &Timeline) -> bool {
    timeline
        .temporal_strokes
        .values()
        .flatten()
        .any(|stroke| matches!(stroke.mode, TemporalMode::ReverseFrames { .. }))
}

fn temporal_half_speed_stroke(timeline: &Timeline, clip_id: u64) -> Option<&TemporalStroke> {
    timeline
        .temporal_strokes_for(clip_id)
        .iter()
        .find(|stroke| matches!(stroke.mode, TemporalMode::HalfSpeedFrames { .. }))
}

fn contains_temporal_half_speed(timeline: &Timeline) -> bool {
    timeline
        .temporal_strokes
        .values()
        .flatten()
        .any(|stroke| matches!(stroke.mode, TemporalMode::HalfSpeedFrames { .. }))
}

fn temporal_double_speed_stroke(timeline: &Timeline, clip_id: u64) -> Option<&TemporalStroke> {
    timeline
        .temporal_strokes_for(clip_id)
        .iter()
        .find(|stroke| matches!(stroke.mode, TemporalMode::DoubleSpeedFrames { .. }))
}

fn contains_temporal_double_speed(timeline: &Timeline) -> bool {
    timeline
        .temporal_strokes
        .values()
        .flatten()
        .any(|stroke| matches!(stroke.mode, TemporalMode::DoubleSpeedFrames { .. }))
}

/// Confirm the detached authored exact reverse slice on the actual selected
/// media and Program count before creating/editing a stroke.
pub fn verify_temporal_reverse_clip(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<TemporalReverseWitness> {
    check_cancel(cancel)?;
    timeline.validate()?;
    let (index, clip) = timeline
        .base
        .clips
        .iter()
        .enumerate()
        .find(|(_, clip)| clip.id == clip_id)
        .context("Не найден выбранный клип V1 для реверса кисти")?;
    let stroke = temporal_reverse_stroke(timeline, clip_id)
        .context("У выбранного клипа нет черновика реверса кисти")?;
    let spans = base_spans(timeline);
    let span = *spans
        .get(index)
        .context("Нет интервала Program реверса кисти")?;
    temporal_budget(timeline, &spans)?;
    TemporalReverseWitness::inspect(tools, timeline, clip, stroke, span, cancel, true)
}

/// Preflight an authored half-speed brush through the same verified decoder
/// and real bounded paint-plan contract used by preview and full export.
pub fn verify_temporal_half_speed_clip(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<TemporalReverseWitness> {
    check_cancel(cancel)?;
    timeline.validate()?;
    let (index, clip) = timeline
        .base
        .clips
        .iter()
        .enumerate()
        .find(|(_, clip)| clip.id == clip_id)
        .context("Не найден выбранный клип V1 для локальной полускорости")?;
    let stroke = temporal_half_speed_stroke(timeline, clip_id)
        .context("У выбранного клипа нет черновика локальной полускорости")?;
    let spans = base_spans(timeline);
    let span = *spans
        .get(index)
        .context("Нет точного интервала Program локальной полускорости")?;
    temporal_budget(timeline, &spans)?;
    TemporalReverseWitness::inspect(tools, timeline, clip, stroke, span, cancel, true)
}

/// Verify the selected original and exact physical 2× donor bank before
/// applying this already modeled stroke to the user's edit history.
pub fn verify_temporal_double_speed_clip(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<TemporalReverseWitness> {
    check_cancel(cancel)?;
    timeline.validate()?;
    let (index, clip) = timeline
        .base
        .clips
        .iter()
        .enumerate()
        .find(|(_, clip)| clip.id == clip_id)
        .context("Не найден клип V1 для локальной кисти 2×")?;
    let stroke = temporal_double_speed_stroke(timeline, clip_id)
        .context("У выбранного клипа нет черновика локальной кисти 2×")?;
    let spans = base_spans(timeline);
    let span = *spans
        .get(index)
        .context("Нет точного интервала Program кисти 2×")?;
    temporal_budget(timeline, &spans)?;
    TemporalReverseWitness::inspect(tools, timeline, clip, stroke, span, cancel, true)
}

/// Review the exact real original and causal paint window off the UI
/// thread. Apply must still compare the candidate and revalidate the file.
pub fn verify_temporal_frame_echo_clip(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<TemporalReverseWitness> {
    check_cancel(cancel)?;
    timeline.validate()?;
    let (index, clip) = timeline
        .base
        .clips
        .iter()
        .enumerate()
        .find(|(_, clip)| clip.id == clip_id)
        .context("Не найден выбранный клип V1 для эха кадров")?;
    let (_, stroke) = timeline
        .temporal_frame_echo_binding()
        .filter(|(id, _)| *id == clip_id)
        .context("У выбранного клипа нет черновика эха кадров")?;
    let spans = base_spans(timeline);
    let span = *spans
        .get(index)
        .context("Нет точного интервала Program для эха кадров")?;
    temporal_budget(timeline, &spans)?;
    TemporalReverseWitness::inspect(tools, timeline, clip, stroke, span, cancel, true)
}

struct TemporalSource<'a> {
    clip_index: usize,
    clip_id: u64,
    normalized: &'a ClipVideo,
    strokes: &'a [TemporalStroke],
    effects: BrushEffects,
    reverse: Option<&'a TemporalReverseWitness>,
    inspect_freeze_color: Option<FreezeColorRoute>,
    spool_limit: u64,
}

struct TemporalSpool {
    name: String,
    bytes: u64,
    proved_freeze_color_paint: bool,
}

fn prepare_temporal_source(
    tools: &MediaTools,
    project: &crate::model::Project,
    workspace: &Path,
    source: TemporalSource<'_>,
    cancel: &AtomicBool,
    progress: impl FnMut(u64),
) -> Result<Option<TemporalSpool>> {
    let TemporalSource {
        clip_index,
        clip_id,
        normalized,
        strokes,
        effects,
        reverse,
        inspect_freeze_color,
        spool_limit,
    } = source;
    if let Some(reverse) = reverse {
        reverse.revalidate()?;
        ensure!(
            reverse.clip_id == clip_id
                && normalized.frames == reverse.source_out - reverse.source_in
                && normalized.path.canonicalize()? == reverse.original.path()
                && strokes.len() == 1
                && reverse.matches_stroke(strokes[0].mode),
            "Нормализованный кадр и донор относятся к разным исходникам или кадровым границам кисти"
        );
    }
    if strokes.is_empty() {
        return Ok(None);
    }
    let Some(plan) = temporal_brush_render::plan_with_effects(
        project.width,
        project.height,
        project.fps,
        normalized.frames,
        strokes,
        effects,
        cancel,
    )?
    else {
        ensure!(
            reverse.is_none(),
            "Не удалось построить активный кадровый план кисти"
        );
        return Ok(None);
    };
    ensure!(
        spool_limit != 0,
        "Temporal Brush intermediates exceed the remaining disk budget"
    );
    let name = format!("temporal-{clip_index:03}.mkv");
    let spool = workspace.join(&name);
    let make_decoder = |anchors: Option<&[u64]>| -> Result<std::process::Command> {
        let (select, count) = anchors.map_or_else(
            || (String::new(), normalized.frames),
            |frames| {
                let predicate = frames
                    .iter()
                    .map(|frame| format!("eq(n,{frame})"))
                    .collect::<Vec<_>>()
                    .join("+");
                (format!(",select='{predicate}'"), frames.len() as u64)
            },
        );
        let graph = format!(
            "{},format=yuv444p{select}[brushraw]",
            normalized.filter_for(0)?
        );
        let mut decoder = command(tools.ffmpeg());
        decoder.current_dir(workspace).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-nostats",
            "-filter_complex_threads",
            "1",
        ]);
        input(
            &mut decoder,
            &normalized.path,
            normalized.seek,
            &mut 0,
            normalized.formats,
        );
        decoder.args([
            "-filter_complex",
            &graph,
            "-map",
            "[brushraw]",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-frames:v",
            &count.to_string(),
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        Ok(decoder)
    };
    let echo = reverse.filter(|proof| proof.expected_local_mode.is_frame_echo());
    if echo.is_some() {
        ensure!(
            plan.anchor_frames().is_empty(),
            "Эхо кадров не использует отдельный поток доноров"
        );
    }
    let anchors =
        if let Some(reverse) = reverse.filter(|proof| !proof.expected_local_mode.is_frame_echo()) {
            let mut decoder = reverse.decoder(
                tools,
                workspace,
                project.width,
                project.height,
                plan.anchor_frames(),
            )?;
            let captured = temporal_brush_render::capture_anchors(&mut decoder, &plan, cancel)?;
            reverse.revalidate()?;
            captured
        } else if plan.anchor_frames().is_empty() {
            Vec::new()
        } else {
            temporal_brush_render::capture_anchors(
                &mut make_decoder(Some(plan.anchor_frames()))?,
                &plan,
                cancel,
            )?
        };
    let mut encoder = command(tools.ffmpeg());
    encoder.current_dir(workspace).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-nostats",
        "-y",
        "-progress",
        "pipe:1",
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv444p",
        "-video_size",
        &format!("{}x{}", project.width, project.height),
        "-framerate",
        &project.fps.to_string(),
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-an",
        "-sn",
        "-dn",
        "-fps_mode",
        "passthrough",
        "-frames:v",
        &normalized.frames.to_string(),
        "-c:v",
        "ffv1",
        "-pix_fmt",
        "yuv444p",
        "-threads:v",
        "1",
    ]);
    if reverse.is_some() {
        // The raw pipe cannot carry AVFrame metadata. Label these
        // already-proven 709/TV samples before encoder negotiation, not
        // with output color flags (which can silently convert their bytes).
        // Keep this local to exact-frame brush spools; Freeze/Delay are unchanged.
        encoder.args([
            "-vf",
            "setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
        ]);
    }
    encoder
        .args(["-fs", &spool_limit.to_string(), "-f", "matroska"])
        .arg(&spool);
    let mut decoder = if let Some(echo) = echo {
        // The current raster and every past donor come from this one
        // exact decoder; retain the normal original/seek for SoundPlan.
        echo.echo_decoder(tools, workspace, project.width, project.height)?
    } else {
        make_decoder(None)?
    };
    let bytes = temporal_brush_render::render(
        &mut decoder,
        &mut encoder,
        &plan,
        anchors,
        temporal_brush_render::BrushJob {
            clip_id,
            spool: &spool,
            spool_limit,
        },
        cancel,
        progress,
    )?;
    if let Some(reverse) = reverse {
        reverse.revalidate()?;
    }
    Ok(Some(TemporalSpool {
        name,
        bytes,
        proved_freeze_color_paint: match inspect_freeze_color {
            Some(FreezeColorRoute::RequireEffectiveFirstFollow) => {
                plan.has_effective_ordinary_freeze_follow()
            }
            Some(
                FreezeColorRoute::DryFirstMatrixOnly | FreezeColorRoute::RequireEffectiveFirst,
            ) => plan.has_effective_ordinary_freeze(),
            None => false,
        },
    }))
}

struct ProjectiveSource<'a> {
    left: &'a ClipVideo,
    right: &'a ClipVideo,
    clip_index: usize,
    kind: TransitionKind,
    settings: TransitionProjection,
    frames: u64,
    spool_limit: u64,
}

fn prepare_projective_source(
    tools: &MediaTools,
    project: &crate::model::Project,
    workspace: &Path,
    source: ProjectiveSource<'_>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<(String, u64)> {
    let ProjectiveSource {
        left,
        right,
        clip_index,
        kind,
        settings,
        frames,
        spool_limit,
    } = source;
    ensure!(
        frames > 0 && frames <= left.frames && frames < right.frames,
        "3D transition overlap is outside its source pictures"
    );
    ensure!(
        spool_limit > 0,
        "3D transition intermediates exceed the 1 GB render limit; shorten some overlaps"
    );

    let fps = project.fps;
    let timebase = video_clock(fps);
    let name = format!("seam-{clip_index:03}.mkv");
    let spool = workspace.join(&name);
    let script_a = format!("seam-{clip_index:03}-a.graph");
    let script_b = format!("seam-{clip_index:03}-b.graph");
    let write_script = |clip: &ClipVideo, name: &str, start: u64| -> Result<()> {
        let end = start + frames;
        let filter = format!(
            "{},{PROJECTIVE_RANGE},trim=start_frame={start}:end_frame={end},{timebase}[seamraw]",
            clip.filter
        );
        fs::write(workspace.join(name), filter)
            .context("Cannot write the 3D transition decoder graph")?;
        Ok(())
    };
    write_script(left, &script_a, left.frames - frames)?;
    write_script(right, &script_b, 0)?;

    let make_decoder = |clip: &ClipVideo, script: &str, option: &str| {
        let mut decoder = command(tools.ffmpeg());
        decoder.current_dir(workspace).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-nostats",
            "-filter_complex_threads",
            "2",
        ]);
        let mut index = 0;
        input(
            &mut decoder,
            &clip.path,
            clip.seek,
            &mut index,
            clip.formats,
        );
        decoder.args([
            option,
            script,
            "-map",
            "[seamraw]",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-frames:v",
            &frames.to_string(),
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        decoder
    };
    let make_encoder = || {
        let mut encoder = command(tools.ffmpeg());
        encoder.current_dir(workspace).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-nostats",
            "-y",
            "-progress",
            "pipe:1",
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv444p",
            "-video_size",
            &format!("{}x{}", project.width, project.height),
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "ffv1",
            "-level",
            "3",
            "-threads:v",
            "2",
            "-pix_fmt",
            "yuv444p",
            "-color_range",
            "tv",
            "-fs",
            &spool_limit.to_string(),
            "-f",
            "matroska",
            &name,
        ]);
        encoder
    };
    let mut execute = |option| {
        projective_render::render(
            &mut make_decoder(left, &script_a, option),
            &mut make_decoder(right, &script_b, option),
            &mut make_encoder(),
            ProjectiveJob {
                width: project.width,
                height: project.height,
                frames,
                kind,
                settings: &settings,
                spool: &spool,
                spool_limit,
            },
            cancel,
            &mut progress,
        )
    };
    let size = match execute("-/filter_complex") {
        Err(error) if old_graph_option_required(&error) => execute("-filter_complex_script")?,
        result => result?,
    };
    Ok((name, size))
}

/// Render the whole timeline to a seekable MP4. The caller may use an
/// appropriately scaled clone of the same timeline for a preview draft.
pub fn render(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    on_progress: impl FnMut(f32),
) -> Result<()> {
    render_cancelable(tools, timeline, out, &AtomicBool::new(false), on_progress)
}

/// Like render, but relinquishes the child process and cleans its workspace
/// if cancellation is observed before the completed output is published.
pub fn render_cancelable(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f32),
) -> Result<()> {
    let settings = ExportSettings::from_timeline(timeline);
    render_timeline(
        tools,
        timeline,
        out,
        &settings,
        cancel,
        on_progress,
        None,
        timeline.base.fps,
        RenderRaster::Authored((timeline.base.width, timeline.base.height)),
    )
    .map(drop)
}

/// Render the stock Draft working snapshot from original sources only.
/// The application supplies the authored raster captured before selecting the
/// effective Draft size. Existing generic, Full, proxy and export paths do
/// not provide this context.
#[doc(hidden)]
pub fn render_original_draft_cancelable(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    authored_raster: (u32, u32),
    cancel: &AtomicBool,
    on_progress: impl FnMut(f32),
) -> Result<()> {
    let settings = ExportSettings::from_timeline(timeline);
    render_timeline(
        tools,
        timeline,
        out,
        &settings,
        cancel,
        on_progress,
        None,
        timeline.base.fps,
        RenderRaster::OriginalDraft(authored_raster),
    )
    .map(drop)
}

/// Native Draft and Full use the same authored raster, exact original and
/// compositor as ordinary export. Return the actual retained proof so a
/// ready in-app bake can be retired when its original changes on disk.
pub fn render_stabilized_preview_cancelable(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f32),
) -> Result<StabilizeSourceWitness> {
    ensure!(
        timeline.motion_stabilize.is_some(),
        "Нет установленной стабилизации фона V1"
    );
    let settings = ExportSettings::from_timeline(timeline);
    render_timeline(
        tools,
        timeline,
        out,
        &settings,
        cancel,
        on_progress,
        None,
        timeline.base.fps,
        RenderRaster::Authored((timeline.base.width, timeline.base.height)),
    )?
    .context("Нет проверенного оригинала стабилизации фона V1")
}

/// Resolve the same authored pulse on the specific even output raster.
pub(crate) fn impact_x_plan(
    timeline: &Timeline,
    total_frames: u64,
) -> Result<Option<impact_x_render::Plan>> {
    let Some((binding, pulse)) = timeline.impact_x_pulse() else {
        return Ok(None);
    };
    impact_x_render::Plan::new(
        binding,
        pulse,
        timeline.base.width,
        timeline.base.height,
        timeline.base.fps,
        total_frames,
    )
}

/// Render the timeline using an export-only resolution, frame rate and
/// encoder configuration. The editable timeline is never mutated.
pub fn render_with_settings(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    settings: &ExportSettings,
    on_progress: impl FnMut(f32),
) -> Result<()> {
    render_with_settings_cancelable(
        tools,
        timeline,
        out,
        settings,
        &AtomicBool::new(false),
        on_progress,
    )
}

pub fn render_with_settings_cancelable(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    settings: &ExportSettings,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f32),
) -> Result<()> {
    render_configured(tools, timeline, out, settings, cancel, on_progress, None)
}

/// A paired A/B comparison must not silently become the ordinary graph
/// between source checks. Verify that this exact seam compiled with drift.
pub(crate) fn render_twin_review_cancelable(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    settings: &ExportSettings,
    after_id: u64,
    cancel: &AtomicBool,
) -> Result<()> {
    render_configured(
        tools,
        timeline,
        out,
        settings,
        cancel,
        |_| {},
        Some(after_id),
    )
}

fn render_configured(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    settings: &ExportSettings,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f32),
    required_twin: Option<u64>,
) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(
        timeline.native_v1.is_none() || settings.fps == timeline.base.fps,
        "Native-frame export must use the project FPS ({}); changing this FPS would change the authored frame clock",
        timeline.base.fps
    );
    ensure!(
        !contains_temporal_reverse(timeline) || settings.fps == timeline.base.fps,
        "Реверс кисти требует исходную частоту проекта: {} кадр/с",
        timeline.base.fps
    );
    ensure!(
        !contains_temporal_half_speed(timeline) || settings.fps == timeline.base.fps,
        "Локальная полускорость кисти требует исходную частоту проекта: {} кадр/с",
        timeline.base.fps
    );
    ensure!(
        !contains_temporal_double_speed(timeline) || settings.fps == timeline.base.fps,
        "Локальная кисть 2× требует исходную частоту проекта: {} кадр/с",
        timeline.base.fps
    );
    ensure!(
        !transition_hold::has_hold(timeline) || settings.fps == timeline.base.fps,
        "Стоп-кадр A требует исходную частоту проекта: {} кадр/с",
        timeline.base.fps
    );
    ensure!(
        timeline.motion_stabilize.is_none()
            || (settings.width, settings.height, settings.fps)
                == (timeline.base.width, timeline.base.height, timeline.base.fps),
        "Стабилизация фона XY требует исходные размер и FPS проекта"
    );
    settings.validate()?;
    // Validate the effective snapshot in render_timeline before creating any
    // workspace. FPS-dependent transition/FX limits follow export geometry.
    if timeline.source_relink_pin.is_some() || timeline.source_relink_group_pin.is_some() {
        // Pin/locate eligibility is about the authored project. The following
        // transient export snapshot may keep a different output FPS.
        timeline.validate()?;
    }
    let mut snapshot = timeline.clone();
    if timeline.impact_x_displacement.is_some() {
        timeline.validate()?;
        if impact_x_plan(timeline, canonical_program_frames(timeline)?)?.is_some() {
            ensure!(
                (settings.width, settings.height, settings.fps)
                    == (timeline.base.width, timeline.base.height, timeline.base.fps),
                "Активное смещение X Impact требует исходные размер и FPS проекта"
            );
        } else {
            // A dormant authored channel contributes no graph or output
            // restriction. Do not remove it from the editable project.
            snapshot.impact_x_displacement = None;
        }
    }
    if let Some((clip_id, echo)) = timeline.temporal_frame_echo_binding() {
        timeline.validate()?;
        if echo.strength > 0.0 && timeline.temporal_enabled(clip_id) {
            ensure!(
                settings.fps == timeline.base.fps,
                "Активное эхо кадров требует исходную частоту проекта: {} кадр/с",
                timeline.base.fps
            );
        } else {
            // The authored inactive mode keeps its own exact clock. It
            // should not restrict an unrelated transient export clock.
            snapshot.temporal_strokes.remove(&clip_id);
        }
    }
    if let Some(bell) = &timeline.a1_bell_eq {
        // Verify the saved binding on the authored clock. A disabled, zero
        // gain or muted filter must leave all legacy render options intact.
        timeline.validate()?;
        let playing = bell.is_active()
            && timeline.audio.iter().any(|audio| {
                audio.id == bell.clip_id
                    && audio.gain > 0.0
                    && !timeline.detached_audio.contains_key(&audio.id)
                    && timeline.is_track_enabled(TrackKind::Audio, audio.track)
            });
        if playing {
            ensure!(
                settings.fps == timeline.base.fps,
                "Активный эквалайзер A1 требует исходную частоту проекта: {} кадр/с",
                timeline.base.fps
            );
        } else {
            snapshot.a1_bell_eq = None;
        }
    }
    if let Some(compressor) = &timeline.a1_compressor {
        // Authored validation is mandatory, even for explicit bypass. Omit
        // it from the transient output snapshot if no DSP actually runs.
        timeline.validate()?;
        let playing = compressor.is_active()
            && timeline.audio.iter().any(|audio| {
                audio.id == compressor.clip_id
                    && audio.gain > 0.0
                    && !timeline.detached_audio.contains_key(&audio.id)
                    && timeline.is_track_enabled(TrackKind::Audio, audio.track)
            });
        if playing {
            ensure!(
                settings.fps == timeline.base.fps,
                "Активный компрессор A1 требует исходную частоту проекта: {} кадр/с",
                timeline.base.fps
            );
        } else {
            snapshot.a1_compressor = None;
        }
    }
    if timeline
        .a1_gain_envelope
        .as_ref()
        .is_some_and(|shape| shape.is_unity())
    {
        // The authored unity binding still validates. It contributes no
        // filter or frame-rate restriction to this throwaway export copy.
        timeline.validate()?;
        snapshot.a1_gain_envelope = None;
    }
    if let Some(lut) = &timeline.v1_sdr_lut {
        // Validate the authored binding even for a no-op. The inactive
        // application is absent only from this short-lived output clone,
        // where a different export FPS must retain the legacy behavior.
        timeline.validate()?;
        if lut.is_active() {
            ensure!(
                settings.fps == timeline.base.fps,
                "Активная SDR LUT требует исходную частоту проекта: {} кадр/с",
                timeline.base.fps
            );
        } else {
            snapshot.v1_sdr_lut = None;
        }
    }
    if let Some(key) = timeline.pip_chroma {
        timeline.validate()?;
        if timeline.is_track_enabled(TrackKind::Video, timeline.overlay_track(key.clip_id)) {
            ensure!(
                settings.fps == timeline.base.fps,
                "Активный цветовой ключ SDR требует исходную частоту проекта: {} кадр/с",
                timeline.base.fps
            );
        } else {
            // Retain the authored key (and any associated mask) in the
            // project. A hidden lane uses no color-key proof or render path.
            snapshot.pip_chroma = None;
        }
    }
    // Follow uses source time, so changing between admitted clocks
    // re-evaluates exact recipient and donor coverage. An unsupported
    // authored project clock cannot be resurrected by an export override.
    if !matches!(timeline.base.fps, 24 | 30 | 60 | 120)
        || !matches!(settings.fps, 24 | 30 | 60 | 120)
    {
        snapshot.temporal_follows.clear();
    }
    // Evaluate motion eligibility against the actual authored clock,
    // never a custom export FPS that could revive a stale measurement
    // after a project FPS edit.
    snapshot.motion_transitions.retain(|after_id, motion| {
        settings.fps == timeline.base.fps && motion.matches_timeline(timeline, *after_id)
    });
    snapshot.base.width = settings.width;
    snapshot.base.height = settings.height;
    snapshot.base.fps = settings.fps;
    let authored_raster = (timeline.base.width, timeline.base.height);
    let route = match required_twin {
        Some(after_id) => RenderRaster::AuthoredWithTwinProof(authored_raster, after_id),
        None => RenderRaster::Authored(authored_raster),
    };
    render_timeline(
        tools,
        &snapshot,
        out,
        settings,
        cancel,
        on_progress,
        None,
        timeline.base.fps,
        route,
    )
    .map(drop)
}

/// Refuse unverified video signal combinations before attaching a matte.
/// Applications should call this off the UI thread on the candidate
/// timeline. Rendering checks again against the actual original inputs.
pub fn verify_track_matte_sources(
    tools: &MediaTools,
    timeline: &Timeline,
    cancel: &AtomicBool,
) -> Result<()> {
    TrackMatteSources::inspect(tools, timeline, cancel)?.revalidate(cancel)
}

/// Verify the selected original for an authored SDR PiP key off the UI thread.
pub fn verify_pip_chroma_source(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<()> {
    prove_pip_chroma_source(tools, timeline, clip_id, cancel).map(|_| ())
}

/// Verify the exact current prospective key off the UI thread. The
/// held result supports a cheap check before accepting an edit.
pub fn prove_pip_chroma_source(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<PipChromaSourceWitness> {
    check_cancel(cancel)?;
    timeline.validate()?;
    let key = timeline
        .pip_chroma
        .filter(|key| key.clip_id == clip_id)
        .context("Нет выбранной настройки цветового ключа SDR")?;
    let target = timeline.validate_pip_chroma_target(clip_id)?;
    ensure!(
        timeline.is_track_enabled(TrackKind::Video, timeline.overlay_track(clip_id)),
        "Для проверки цветового ключа SDR включите дорожку выбранного слоя"
    );
    inspect_pip_chroma_layer(tools, timeline, target, &key, cancel)
}

fn inspect_pip_chroma_layer(
    tools: &MediaTools,
    timeline: &Timeline,
    target: &Overlay,
    key: &crate::pip_chroma::PipChromaKey,
    cancel: &AtomicBool,
) -> Result<PipChromaSourceWitness> {
    check_cancel(cancel)?;
    let rectangle = timeline.pip_chroma_rectangle();
    let fps = timeline.base.fps;
    if rectangle.is_some() {
        validate_pip_chroma_rectangle_fit(target, timeline.base.width, timeline.base.height, fps)?;
    }
    PipChromaSourceWitness::inspect(tools, target, key, rectangle, fps, cancel)
}

/// Verify the selected original and the real Program frame span before
/// attaching a LUT. CPU/file checks belong off the UI thread. Rendering
/// repeats them and revalidates the source before publishing anything.
pub fn verify_sdr_lut_clip(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel)?;
    timeline.validate()?;
    timeline.validate_sdr_lut_target(clip_id)?;
    ensure!(
        timeline
            .v1_sdr_lut
            .as_ref()
            .is_none_or(|application| application.clip_id == clip_id),
        "SDR LUT: проверяемый клип не совпадает с выбранным V1"
    );
    let native = native_v1_render::Plan::new(timeline)?;
    let spans = rendered_base_spans(timeline, native.as_ref());
    plan_sdr_lut_clip(tools, timeline, clip_id, &spans, cancel)?.revalidate(cancel)
}

fn plan_sdr_lut_clip(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    spans: &[BaseSpan],
    cancel: &AtomicBool,
) -> Result<sdr_lut_render::Plan> {
    let (index, clip) = timeline
        .base
        .clips
        .iter()
        .enumerate()
        .find(|(_, clip)| clip.id == clip_id)
        .context("SDR LUT: клип V1 не найден")?;
    let span = spans
        .get(index)
        .context("SDR LUT: интервал Program не найден")?;
    let native = timeline.sdr_lut_native_span(clip_id)?;
    ensure!(
        timeline.native_v1.is_some() == native.is_some()
            && native.is_none_or(|window| {
                window.id == clip.id && (window.start, window.end) == (span.start, span.end)
            }),
        "SDR LUT: точный интервал Native V1 не совпадает с интервалом Program"
    );
    sdr_lut_render::Plan::inspect(
        tools,
        clip,
        timeline.base.fps,
        span.end - span.start,
        native,
        cancel,
    )
    .with_context(|| format!("Проверка SDR LUT для клипа V1 {}", index + 1))
}

#[derive(Default)]
struct TrackMatteSources {
    // All authored paths map to a bounded list of proofs keyed at
    // inspection by real local path. V1 is registered first, since it
    // requires the strictest signal even when referenced in V2+ too.
    paths: BTreeMap<PathBuf, usize>,
    canonical: Vec<PathBuf>,
    proofs: Vec<TrackMatteSource>,
}

impl TrackMatteSources {
    fn inspect(tools: &MediaTools, timeline: &Timeline, cancel: &AtomicBool) -> Result<Self> {
        let Some(matte) = timeline.track_matte.as_ref() else {
            return Ok(Self::default());
        };
        check_cancel(cancel)?;
        timeline.validate_track_matte(matte)?;
        tools.require_track_matte_filters(cancel)?;
        let overlays = timeline.composite_overlays();
        ensure!(
            timeline.base.clips.len().saturating_add(overlays.len()) <= MAX_INPUTS,
            "Яркостная маска: не больше {MAX_INPUTS} источников видео за один рендер"
        );
        let mut result = Self::default();
        let mut canonical_paths = BTreeMap::new();
        let mut register = |path: &Path, role| -> Result<()> {
            check_cancel(cancel)?;
            if result.paths.contains_key(path) {
                return Ok(());
            }
            let (canonical, _) = local_file(path)?;
            let index = if let Some(&known) = canonical_paths.get(&canonical) {
                known
            } else {
                let proof = tools
                    .track_matte_source(path, role, cancel)
                    .with_context(|| {
                        format!(
                            "Нельзя проверить цвет источника яркостной маски: {}",
                            path.display()
                        )
                    })?;
                let index = result.proofs.len();
                result.proofs.push(proof);
                result.canonical.push(canonical.clone());
                canonical_paths.insert(canonical, index);
                index
            };
            result.paths.insert(path.to_path_buf(), index);
            Ok(())
        };
        for clip in &timeline.base.clips {
            register(&clip.media.path, TrackMatteInput::Primary)?;
        }
        for overlay in overlays {
            let animated = timeline
                .visual_fx
                .get(&overlay.id)
                .is_some_and(|fx| !fx.keys.is_empty());
            if overlay.opacity > 0.0 || animated {
                register(&overlay.media.path, TrackMatteInput::Overlay)?;
            }
        }
        Ok(result)
    }

    fn streams(&self, tools: &MediaTools, path: &Path) -> Result<(u32, Option<u32>)> {
        if self.proofs.is_empty() {
            return tools.stream_indices(path);
        }
        let proof = self
            .paths
            .get(path)
            .and_then(|i| self.proofs.get(*i))
            .context("Источник яркостной маски не был проверен")?;
        Ok(proof.streams())
    }

    fn revalidate(&self, cancel: &AtomicBool) -> Result<()> {
        for (path, &index) in &self.paths {
            check_cancel(cancel)?;
            ensure!(
                self.canonical.get(index) == Some(&local_file(path)?.0),
                "Путь к источнику яркостной маски изменился: {}",
                path.display()
            );
        }
        for proof in &self.proofs {
            check_cancel(cancel)?;
            proof.revalidate()?;
        }
        Ok(())
    }
}

/// Compose the supplied draft canvas with eligible cached V1 *pictures*.
/// Audio and unsupported video follow the original paths, and no export
/// API accepts this cache. Returned IDs correspond to the final published
/// draft, not candidates or a discarded render attempt. Progress can restart
/// once at zero if a checked proxy changes and the draft retries originals.
pub fn render_draft_proxies(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    entries: &BTreeMap<PathBuf, ProxyEntry>,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(f32),
) -> Result<Vec<u64>> {
    let settings = ExportSettings::from_timeline(timeline);
    let needs_original_x = timeline.impact_x_pulse().is_some()
        && impact_x_plan(timeline, canonical_program_frames(timeline)?)?.is_some();
    if timeline.native_v1.is_some()
        || timeline.track_matte.is_some()
        || needs_original_x
        || timeline.motion_stabilize.is_some()
    {
        // A physical source proof refers to original inputs, not an
        // independently encoded draft source proxy.
        render_timeline(
            tools,
            timeline,
            out,
            &settings,
            cancel,
            on_progress,
            None,
            timeline.base.fps,
            RenderRaster::ProxyContext,
        )?;
        return Ok(Vec::new());
    }
    let mut proxies = DraftProxyInputs {
        entries,
        used: Vec::new(),
    };
    match render_timeline(
        tools,
        timeline,
        out,
        &settings,
        cancel,
        &mut on_progress,
        Some(&mut proxies),
        timeline.base.fps,
        RenderRaster::ProxyContext,
    ) {
        Ok(_) => Ok(proxies.used.into_iter().map(|used| used.id).collect()),
        Err(error)
            if !proxies.used.is_empty()
                && !cancel.load(Ordering::Relaxed)
                && (error.is::<StaleDraftProxy>() || proxies.check_current().is_err()) =>
        {
            // The first attempt's private workspace has already unwound.
            // Report the restarted attempt from zero, with no false 100%.
            render_timeline(
                tools,
                timeline,
                out,
                &settings,
                cancel,
                on_progress,
                None,
                timeline.base.fps,
                RenderRaster::ProxyContext,
            )
            .context("Cannot render the draft from originals after its proxy changed")?;
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

struct DraftProxyInputs<'a> {
    entries: &'a BTreeMap<PathBuf, ProxyEntry>,
    used: Vec<UsedDraftProxy>,
}

struct UsedDraftProxy {
    id: u64,
    original: PathBuf,
    entry: ProxyEntry,
}

#[derive(Debug)]
struct StaleDraftProxy;

impl std::fmt::Display for StaleDraftProxy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("A draft proxy changed while composing")
    }
}

impl std::error::Error for StaleDraftProxy {}

impl DraftProxyInputs<'_> {
    fn pick(&mut self, clip: &crate::model::Clip, stream: u32) -> Option<ProxyEntry> {
        let path = &clip.media.path;
        let entry = self.entries.get(path).or_else(|| {
            let path = fs::canonicalize(path).ok()?;
            self.entries.get(&path)
        })?;
        if entry.spec().video_stream != stream as usize || !entry.valid_for(path) {
            return None;
        }
        self.used.push(UsedDraftProxy {
            id: clip.id,
            original: path.clone(),
            entry: entry.clone(),
        });
        Some(entry.clone())
    }

    fn check_current(&self) -> Result<()> {
        if self
            .used
            .iter()
            .any(|used| !used.entry.valid_for(&used.original))
        {
            return Err(StaleDraftProxy.into());
        }
        Ok(())
    }
}

fn rendered_base_spans(
    timeline: &Timeline,
    native: Option<&native_v1_render::Plan>,
) -> Vec<BaseSpan> {
    if let Some(plan) = native {
        plan.windows
            .iter()
            .map(|span| BaseSpan {
                start: span.start,
                end: span.end,
                incoming: 0,
                transition: None,
            })
            .collect()
    } else {
        base_spans(timeline)
    }
}

/// Exact number of composed Program frames for authoring a read-only
/// candidate, from the very same plan as rendering. No files are opened.
pub(crate) fn canonical_program_frames(timeline: &Timeline) -> Result<u64> {
    let native = native_v1_render::Plan::new(timeline)?;
    let spans = rendered_base_spans(timeline, native.as_ref());
    Ok(program_frame_count(
        timeline,
        spans.last().map_or(0, |span| span.end),
    ))
}

fn program_frame_count(timeline: &Timeline, base_end: u64) -> u64 {
    let fps = timeline.base.fps;
    let furthest_overlay = timeline
        .overlays
        .iter()
        .map(|overlay| frame(overlay.end_ms(), fps).max(frame(overlay.start_ms, fps) + 1))
        .max()
        .unwrap_or(0);
    let furthest_title = timeline
        .titles
        .iter()
        .map(|title| frame(title.end_ms, fps).max(frame(title.start_ms, fps) + 1))
        .max()
        .unwrap_or(0);
    // A hidden caption lane still contributes the identical frame count and audio bed.
    let furthest_caption = timeline
        .captions
        .iter()
        .map(|cue| caption_render::bounds(cue, fps).1)
        .max()
        .unwrap_or(0);
    frame(timeline.duration_ms(), fps)
        .max(base_end)
        .max(furthest_overlay)
        .max(furthest_title)
        .max(furthest_caption)
        .max(1)
}

enum RenderRaster {
    Authored((u32, u32)),
    AuthoredWithTwinProof((u32, u32), u64),
    OriginalDraft((u32, u32)),
    // Both proxy attempts receive a working canvas, not the authored raster.
    ProxyContext,
}

impl RenderRaster {
    fn authored(&self) -> Option<(u32, u32)> {
        match *self {
            Self::Authored(raster)
            | Self::AuthoredWithTwinProof(raster, _)
            | Self::OriginalDraft(raster) => Some(raster),
            Self::ProxyContext => None,
        }
    }

    fn original_draft(&self) -> Option<(u32, u32)> {
        match *self {
            Self::OriginalDraft(raster) => Some(raster),
            _ => None,
        }
    }
}

fn render_timeline(
    tools: &MediaTools,
    timeline: &Timeline,
    out: &Path,
    settings: &ExportSettings,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(f32),
    mut proxies: Option<&mut DraftProxyInputs<'_>>,
    authored_fps: u32,
    raster: RenderRaster,
) -> Result<Option<StabilizeSourceWitness>> {
    check_cancel(cancel)?;
    let original_draft_raster = raster.original_draft();
    if (timeline.source_relink_pin.is_some() || timeline.source_relink_group_pin.is_some())
        && timeline.base.fps != authored_fps
    {
        timeline.validate_for_render()?;
    } else {
        timeline.validate()?;
    }
    // One full-file proof for each individual or shared source, never one
    // per split member. Hold the verified file until actual publication.
    let pinned = timeline
        .source_relink_pin
        .as_ref()
        .map(|pin| (std::slice::from_ref(&pin.clip_id), &pin.fingerprint))
        .or_else(|| {
            timeline
                .source_relink_group_pin
                .as_ref()
                .map(|pin| (pin.clip_ids.as_slice(), &pin.fingerprint))
        });
    let pinned_original = pinned
        .map(|(ids, fingerprint)| -> Result<_> {
            let first = ids.first().context("Нет проверенных ссылок на исходник")?;
            let clip = timeline
                .base
                .clips
                .iter()
                .find(|clip| clip.id == *first)
                .context("Не найден клип с отпечатком исходника")?;
            if ids.len() > 1 {
                let mut found = 0usize;
                for member in &timeline.base.clips {
                    if ids.contains(&member.id) {
                        ensure!(
                            member.media.path.as_os_str() == clip.media.path.as_os_str(),
                            "Проверенные части больше не указывают на один исходник"
                        );
                        found += 1;
                    }
                }
                ensure!(
                    found == ids.len(),
                    "В монтаже изменился список проверенных ссылок"
                );
            }
            let proof = measure_relink_source(&clip.media.path, cancel)
                .context("Не удалось перепроверить оригинал с отпечатком")?;
            ensure!(
                proof.fingerprint() == fingerprint,
                "Файл клипа больше не совпадает с сохранённым отпечатком; копия не используется"
            );
            Ok((ids, proof))
        })
        .transpose()?;
    ensure!(
        timeline.duration_ms() != 0,
        "Add at least one clip, title, or caption before rendering"
    );
    ensure!(
        timeline.duration_ms() <= MAX_DURATION_MS,
        "Render duration exceeds seven days"
    );
    let overlays = timeline.composite_overlays();
    let (canvas_w, canvas_h, frames_per_second) =
        (timeline.base.width, timeline.base.height, timeline.base.fps);
    let hold_plan = transition_hold::plan(timeline)?;
    ensure!(
        hold_plan.is_none() || frames_per_second == authored_fps,
        "Стоп-кадр A требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    let active_lut = timeline.v1_sdr_lut.as_ref().filter(|lut| lut.is_active());
    let active_key = timeline.pip_chroma.filter(|key| {
        timeline.is_track_enabled(TrackKind::Video, timeline.overlay_track(key.clip_id))
    });
    ensure!(
        active_key.is_none() || frames_per_second == authored_fps,
        "Активный цветовой ключ SDR требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    ensure!(
        !contains_temporal_reverse(timeline) || frames_per_second == authored_fps,
        "Реверс кисти требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    ensure!(
        !contains_temporal_half_speed(timeline) || frames_per_second == authored_fps,
        "Локальная полускорость кисти требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    ensure!(
        !contains_temporal_double_speed(timeline) || frames_per_second == authored_fps,
        "Локальная кисть 2× требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    ensure!(
        !timeline
            .temporal_frame_echo_binding()
            .is_some_and(|(clip_id, echo)| {
                echo.strength > 0.0 && timeline.temporal_enabled(clip_id)
            })
            || frames_per_second == authored_fps,
        "Активное эхо кадров требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    ensure!(
        active_lut.is_none() || frames_per_second == authored_fps,
        "Активная SDR LUT требует исходную частоту проекта: {authored_fps} кадр/с"
    );
    let track_matte = timeline.track_matte.as_ref();
    let matte_target_index = if let Some(matte) = track_matte {
        timeline.validate_track_matte(matte)?;
        ensure!(
            canvas_w <= MAX_MATTE_DIMENSION
                && canvas_h <= MAX_MATTE_DIMENSION
                && u64::from(canvas_w) * u64::from(canvas_h) <= MAX_MATTE_PIXELS,
            "Track Matte output exceeds 3840 pixels per axis or 8,294,400 pixels per frame"
        );
        let target_index = overlays
            .iter()
            .position(|overlay| overlay.id == matte.target_id)
            .context("Track Matte target is missing from the compositor")?;
        ensure!(
            overlays
                .iter()
                .skip(target_index + 1)
                .any(|overlay| overlay.id == matte.donor_id),
            "Track Matte donor is missing above its target"
        );
        Some(target_index)
    } else {
        None
    };
    let matte_sources = TrackMatteSources::inspect(tools, timeline, cancel)?;
    let scenes = scene3d_composite::Plan::from_timeline(timeline)?;
    let mut motion_affines = HashMap::new();
    let mut similarity_work = 0_u128;
    for overlay in &overlays {
        let animated = timeline
            .visual_fx
            .get(&overlay.id)
            .is_some_and(|fx| !fx.keys.is_empty());
        if overlay.opacity <= 0.0 && !animated {
            continue;
        }
        let start = frame(overlay.start_ms, frames_per_second);
        let end = frame(overlay.end_ms(), frames_per_second).max(start + 1);
        let length = end - start;
        let Some(binding) = timeline.motion_binding(overlay.id) else {
            continue;
        };
        let Some(motion) = SimilarityGeometry::new(binding, length) else {
            continue;
        };
        // The perspective filter counts its target-local frames from one.
        // Match XY's Program-local ordinal, not the overlay media trim.
        let source_ticks = timeline
            .motion_source_paced(overlay.id)
            .then(|| {
                motion_dna_transfer::source_elapsed_ticks_expr(binding, "(on-1)", frames_per_second)
            })
            .transpose()?;
        let (x, y) = if animated {
            (0.0, 0.0)
        } else {
            (overlay.x, overlay.y)
        };
        let (_, _, fit_w, fit_h) = overlay_geometry(canvas_w, canvas_h, x, y, overlay.width);
        let (geometry, pixels) = similarity_affine_filter(
            &motion,
            timeline.transform_fx.get(&overlay.id),
            fit_w,
            fit_h,
            frames_per_second,
            length,
            source_ticks.as_deref(),
        )
        .with_context(|| format!("Cannot transfer similarity to overlay {}", overlay.id))?;
        similarity_work += u128::from(pixels) * u128::from(length);
        ensure!(
            similarity_work <= MAX_SIMILARITY_JOB_PIXELS,
            "Motion DNA zoom/roll exceeds one billion working pixel-frames; shorten the layers, reduce motion strength/FPS, or lower the output resolution"
        );
        motion_affines.insert(overlay.id, geometry);
    }
    let audio_inputs: Vec<_> = timeline
        .audio
        .iter()
        .filter(|clip| {
            !timeline.detached_audio.contains_key(&clip.id)
                && clip.gain > 0.0
                && timeline.is_track_enabled(TrackKind::Audio, clip.track)
        })
        .collect();
    let inputs = timeline.base.clips.len()
        + overlays.len()
        + audio_inputs.len()
        + detached_extra_inputs(timeline)
        + scenes.input_count()
        + usize::from(active_lut.is_some())
        + usize::from(hold_plan.is_some());
    ensure!(inputs <= MAX_INPUTS, "This renderer supports up to {MAX_INPUTS} source inputs per render, including separate extracted audio seeks; split the timeline into shorter projects");
    ensure!(
        timeline.titles.len() <= 100,
        "This renderer supports up to 100 titles per render"
    );
    ensure!(
        timeline.transitions.iter().all(|t| t.duration_ms <= 60_000),
        "Transitions cannot exceed 60 seconds"
    );

    let native = native_v1_render::Plan::new(timeline)?;
    let spans = rendered_base_spans(timeline, native.as_ref());
    let graph_seams = graph_transitions(timeline, &spans, cancel)?;
    if let RenderRaster::AuthoredWithTwinProof(_, after_id) = raster {
        ensure!(
            graph_seams.active_after.contains(&after_id),
            "Twin Drift на проверяемом стыке больше не активен. Сверьте исходники и повторите A/B."
        );
    }
    let projective_frames = projective_budget(timeline, &spans)?;
    reverse_budget(timeline, &spans)?;
    let vector_frames = vector_frame_budget(timeline, &spans)?;
    let temporal_frames = temporal_budget(timeline, &spans)?;
    let mut temporal_follow = TemporalFollowPlan::from_timeline(timeline, &spans, cancel)?;
    let out = std::path::absolute(out).context("Invalid output path")?;
    ensure!(out.file_name().is_some(), "Output must name a file");
    match fs::symlink_metadata(&out) {
        Ok(_) => bail!("Output already exists: {}", out.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("Cannot inspect output {}", out.display()))
        }
    }
    let reverse_plan = timeline
        .base
        .clips
        .iter()
        .zip(&spans)
        .find_map(|(clip, span)| {
            let stroke = temporal_reverse_stroke(timeline, clip.id)
                .or_else(|| temporal_half_speed_stroke(timeline, clip.id))
                .or_else(|| temporal_double_speed_stroke(timeline, clip.id))
                .or_else(|| {
                    timeline
                        .temporal_frame_echo_binding()
                        .filter(|(id, _)| *id == clip.id)
                        .map(|(_, stroke)| stroke)
                })?;
            (stroke.strength > 0.0 && timeline.temporal_enabled(clip.id))
                .then_some((clip, stroke, *span))
        })
        .map(|(clip, stroke, span)| {
            TemporalReverseWitness::inspect(tools, timeline, clip, stroke, span, cancel, false)
        })
        .transpose()?;
    let width = timeline.base.width;
    let height = timeline.base.height;
    let fps = timeline.base.fps;
    let base_end = spans.last().map_or(0, |span| span.end);
    let total_frames = program_frame_count(timeline, base_end);
    let freeze_color = if let Some(authored_raster) = raster
        .authored()
        .filter(|_| temporal_frames > 0 && (1..=8).contains(&spans.len()))
    {
        let placements: Vec<_> = spans.iter().map(|span| (span.start, span.end)).collect();
        temporal_freeze_color::certify(
            tools,
            timeline,
            temporal_freeze_color::Request {
                authored_fps,
                authored_raster,
                original_draft_raster,
                spans: &placements,
                total_frames,
                uses_project_proxies: proxies.is_some(),
                // A stored binding is not evidence that the authoring
                // source stamp or nonzero schedule actually resolved.
                follow_schedule_ready: timeline.base.clips.first().is_some_and(|clip| {
                    temporal_follow
                        .schedules
                        .get(&clip.id)
                        .is_some_and(|schedules| schedules.len() == 1)
                }),
            },
            cancel,
        )?
    } else {
        None
    };
    let stabilization = timeline
        .motion_stabilize
        .as_ref()
        .map(|binding| -> Result<_> {
            let [span] = spans.as_slice() else {
                bail!("Стабилизация фона XY требует единственный физический интервал V1");
            };
            ensure!(
                span.start == 0
                    && span.end == total_frames
                    && span.incoming == 0
                    && span.transition.is_none()
                    && fps == authored_fps
                    && (width, height, fps) == (binding.width, binding.height, binding.fps)
                    && (settings.width, settings.height, settings.fps) == (width, height, fps)
                    && original_draft_raster.is_none_or(|raster| raster == (width, height))
                    && proxies.is_none(),
                "Стабилизация фона XY требует исходные кадры V1 без прокси и смены размера или FPS"
            );
            let plan = motion_stabilize_render::RenderPlan::new(
                width,
                height,
                total_frames,
                &binding.plan()?,
            )?;
            let witness = verify_stabilize_source(tools, timeline, binding, cancel)
                .context("Не удалось подтвердить физический оригинал стабилизации фона XY")?;
            Ok((plan, witness))
        })
        .transpose()?;
    let stabilized = stabilization.is_some();
    let impact_x = impact_x_plan(timeline, total_frames)?;
    let impact_x_witness = impact_x
        .as_ref()
        .map(|_| -> Result<_> {
            let [span] = spans.as_slice() else {
                bail!("Смещение X Impact требует единственный физический интервал V1");
            };
            ensure!(
                span.start == 0
                    && span.end == total_frames
                    && total_frames == crate::impact_x_displacement::validate_scope(timeline)?
                    && fps == authored_fps
                    && proxies.is_none(),
                "Смещение X Impact требует исходные кадры V1 без прокси и смены FPS"
            );
            impact_x_source::prove(tools, timeline, total_frames, cancel)
        })
        .transpose()?;
    let hold_witness = hold_plan
        .as_ref()
        .map(|plan| -> Result<_> {
            let [left_span, right_span] = spans.as_slice() else {
                bail!("Нет двух фактических интервалов Program для стоп-кадра A");
            };
            ensure!(
                timeline.base.clips[0].id == plan.left_id
                    && timeline.base.clips[1].id == plan.right_id
                    && right_span.transition == Some(TransitionKind::Graph)
                    && right_span.start == plan.start
                    && right_span.incoming == plan.frames
                    && plan.start.checked_add(plan.frames) == Some(left_span.end)
                    && left_span.end <= total_frames,
                "Фактические интервалы композитора изменили стык стоп-кадра A"
            );
            transition_hold::prove_sources(tools, timeline, plan, cancel)
        })
        .transpose()?;
    let total_samples = if native.is_some() {
        native_v1_render::exact_samples(total_frames, fps)?
    } else {
        samples(total_frames, fps)
    };
    // Follow the actual legacy mixer admission, including mute/zero
    // clip gain. Clearing or unity does not check even the WAV profile,
    // since in bypass the original ordinary graph handles the source.
    let a1_gain = timeline
        .a1_gain_envelope
        .as_ref()
        .filter(|envelope| !envelope.is_unity())
        .and_then(|envelope| {
            audio_inputs
                .iter()
                .copied()
                .find(|audio| audio.id == envelope.clip_id)
                .map(|audio| (envelope, audio))
        })
        .map(|(envelope, audio)| {
            let end_sample = audio
                .end_ms()
                .checked_mul(RATE / 1000)
                .context("Переполнение границы A1 в Program")?;
            let clip_length = audio
                .duration_ms()
                .checked_mul(RATE / 1000)
                .context("Переполнение длины A1")?;
            ensure!(
                audio.track == 0
                    && clip_length == envelope.visible_samples
                    && end_sample <= total_samples,
                "Огибающая A1 требует полного сэмплового интервала клипа внутри Program"
            );
            let source_end = audio
                .out_ms
                .checked_mul(RATE / 1000)
                .context("Переполнение границы исходника A1")?;
            let witness = a1_gain_render::prove_a1_gain_source(tools, &audio.path, cancel)?;
            ensure!(
                source_end <= witness.samples(),
                "Конец обрезки A1 выходит за пределы физических сэмплов WAV"
            );
            Ok((envelope, witness))
        })
        .transpose()?;
    let caption_plan = if timeline.captions_visible {
        caption_render::plan(&timeline.captions, width, height, fps, cancel)?
    } else {
        None
    };

    let conformed_first =
        certify_high_rate_original(tools, timeline, spans.first(), authored_fps, cancel)?;
    let pitched_first = timeline
        .hfr_pitch_audio_clock()?
        .map(|clock| -> Result<_> {
            let clip = timeline
                .base
                .clips
                .first()
                .context("Отсутствует первый HFR клип V1")?;
            let span = spans
                .first()
                .context("Отсутствует размещение первого клипа HFR")?;
            let original = conformed_first
                .as_ref()
                .context("Нет доказательства исходных кадров HFR")?;
            ensure!(
                span.start == clock.program_start_frame()
                    && span.end == clock.program_end_frame()
                    && original.frames() == clock.decoded_frames()
                    && clock.program_end_sample() <= total_samples,
                "Диапазон звука и физические кадры HFR расходятся"
            );
            let input = timeline
                .hfr_pitch_audio
                .context("Нет сохранённого профиля звука HFR")?
                .input;
            let audio = match input {
                HfrPitchAudioInput::Pcm16 => {
                    prove_hfr_pitch_audio_source(tools, &clip.media, original, cancel)?
                }
                HfrPitchAudioInput::AacLc => {
                    prove_hfr_pitch_aac_source(tools, &clip.media, original, cancel)?
                }
            };
            audio.revalidate_for(&clip.media, original)?;
            ensure!(
                audio.input() == input
                    && original.audio_stream() == Some(audio.stream())
                    && audio.samples() == clock.source_samples(),
                "Физический поток HFR отличается от выбранного звукового диапазона"
            );
            Ok((clock, audio))
        })
        .transpose()?;
    let lut_plan = active_lut
        .map(|lut| {
            plan_sdr_lut_clip(tools, timeline, lut.clip_id, &spans, cancel).map(|plan| (lut, plan))
        })
        .transpose()?;
    let chroma_plan = active_key
        .map(|key| {
            let target = timeline.validate_pip_chroma_target(key.clip_id)?;
            ensure!(
                overlays.iter().any(|overlay| overlay.id == key.clip_id),
                "Слой цветового ключа SDR отсутствует в композиторе"
            );
            inspect_pip_chroma_layer(tools, timeline, target, &key, cancel)
        })
        .transpose()?;
    let native_sources = if let Some(plan) = &native {
        let lut_witness = lut_plan
            .as_ref()
            .map(|(_, lut)| (lut.id, lut.source_proof()));
        plan.prove_originals(tools, timeline, lut_witness, cancel)?
    } else {
        Vec::new()
    };
    let prepared_frames = vector_frames
        + projective_frames
        + temporal_frames
        + scenes.raster_count() as u64
        + lut_plan.as_ref().map_or(0, |(_, plan)| plan.frames)
        + u64::from(hold_plan.is_some());
    let directory = out
        .parent()
        .context("Output must have a parent directory")?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".kadrs-compose-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let workspace = builder
        .tempdir_in(directory)
        .with_context(|| format!("Cannot create render workspace in {}", directory.display()))?;
    let pending = tempfile::Builder::new()
        .suffix(".mp4")
        .tempfile_in(workspace.path())?
        .into_temp_path();
    let pending_path: &Path = pending.as_ref();

    // The authored same-A1 chain has a fixed order before clip gain.
    // When one stage is bypassed, do not send the other through this
    // writer: the original single-effect paths preserve exact output.
    let a1_chain = timeline
        .a1_bell_compressor_chain()
        .filter(|(bell, compressor)| bell.is_active() && compressor.is_active())
        .and_then(|(bell, compressor)| {
            audio_inputs
                .iter()
                .copied()
                .find(|audio| audio.id == bell.clip_id)
                .map(|audio| (bell, compressor, audio))
        })
        .map(|(bell, compressor, audio)| {
            check_cancel(cancel)?;
            let samples = |ms: u64| {
                ms.checked_mul(RATE / 1_000)
                    .context("Переполнение физической границы цепи A1")
            };
            let source_in = samples(audio.in_ms)?;
            let source_out = samples(audio.out_ms)?;
            let program_out = samples(audio.end_ms())?;
            ensure!(
                audio.track == 0
                    && fps == authored_fps
                    && source_out.checked_sub(source_in) == Some(bell.visible_samples)
                    && bell.visible_samples == compressor.visible_samples
                    && program_out <= total_samples
                    && a1_gain.as_ref().is_none_or(|(gain, _)| gain.clip_id != audio.id),
                "Цепь Bell EQ → компрессор требует точного A1 в исходной кадровой сетке без огибающей на том же клипе"
            );
            let prepared = a1_effect_chain_render::prepare_a1_effect_chain_audio(
                tools,
                &audio.path,
                source_in,
                source_out,
                bell,
                compressor,
                &workspace.path().join("a1-bell-then-compressor.wav"),
                cancel,
            )?;
            ensure!(
                prepared.samples() == bell.visible_samples,
                "Изменилось число стереопар цепи Bell EQ → компрессор A1"
            );
            Ok::<_, anyhow::Error>((audio.id, prepared))
        })
        .transpose()?;
    let a1_bell = timeline
        .a1_bell_eq
        .as_ref()
        .filter(|bell| {
            bell.is_active() && a1_chain.as_ref().is_none_or(|(id, _)| *id != bell.clip_id)
        })
        .and_then(|bell| {
            audio_inputs
                .iter()
                .copied()
                .find(|audio| audio.id == bell.clip_id)
                .map(|audio| (bell, audio))
        })
        .map(|(bell, audio)| {
            check_cancel(cancel)?;
            let sample = |ms: u64| {
                ms.checked_mul(RATE / 1_000)
                    .context("Переполнение точной границы эквалайзера A1")
            };
            let input_begin = sample(audio.in_ms)?;
            let input_end = sample(audio.out_ms)?;
            let program_end = sample(audio.end_ms())?;
            ensure!(
                audio.track == 0
                    && input_end.checked_sub(input_begin) == Some(bell.visible_samples)
                    && program_end <= total_samples
                    && a1_gain
                        .as_ref()
                        .is_none_or(|(gain, _)| gain.clip_id != bell.clip_id),
                "Эквалайзер A1 требует точного полного интервала без огибающей на том же клипе"
            );
            let prepared = a1_bell_render::prepare_a1_bell_audio(
                tools,
                &audio.path,
                input_begin,
                input_end,
                bell,
                &workspace.path().join("a1-bell.wav"),
                cancel,
            )?;
            ensure!(
                prepared.samples() == bell.visible_samples,
                "Изменилось число сэмплов эквалайзера A1"
            );
            Ok::<_, anyhow::Error>((bell.clip_id, prepared))
        })
        .transpose()?;

    let a1_compressor = timeline
        .a1_compressor
        .as_ref()
        .filter(|compressor| compressor.is_active() && a1_chain.as_ref().is_none_or(|(id, _)| *id != compressor.clip_id))
        .and_then(|compressor| {
            audio_inputs
                .iter()
                .copied()
                .find(|audio| audio.id == compressor.clip_id)
                .map(|audio| (compressor, audio))
        })
        .map(|(compressor, audio)| {
            check_cancel(cancel)?;
            ensure!(
                fps == authored_fps && audio.track == 0,
                "Активный компрессор требует A1 и исходную кадровую сетку проекта"
            );
            let to_sample = |ms: u64| {
                ms.checked_mul(RATE / 1_000)
                    .context("Переполнение границы компрессора A1")
            };
            let source_in = to_sample(audio.in_ms)?;
            let source_out = to_sample(audio.out_ms)?;
            let program_out = to_sample(audio.end_ms())?;
            ensure!(
                source_out.checked_sub(source_in) == Some(compressor.visible_samples)
                    && program_out <= total_samples
                    && a1_gain.as_ref().is_none_or(|(shape, _)| shape.clip_id != audio.id)
                    && a1_bell.as_ref().is_none_or(|(id, _)| *id != audio.id),
                "Компрессор A1 требует полного точного интервала без EQ или огибающей на том же клипе"
            );
            let prepared = a1_compressor_render::prepare_a1_compressor_audio(
                tools, &audio.path, source_in, source_out, compressor,
                &workspace.path().join("a1-compressor.wav"), cancel,
            )?;
            ensure!(prepared.samples() == compressor.visible_samples, "Неверное число сэмплов компрессора A1");
            Ok::<_, anyhow::Error>((compressor.clip_id, prepared))
        })
        .transpose()?;

    let mut process = command(tools.ffmpeg());
    process.current_dir(workspace.path()).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-nostats",
        "-y",
        "-progress",
        "pipe:1",
        "-filter_complex_threads",
        "2",
    ]);

    let timebase = video_clock(fps);
    let mut graph = Vec::new();
    let mut mixes = Vec::new();
    let mut curve_budget = CurveBudget::default();
    let mut next_input = 0;
    let mut background = String::new();
    let canvas = canvas_filter(width, height);
    let prep_share = if prepared_frames == 0 { 0.0 } else { 0.72_f32 };
    let mut prepared = 0_u64;
    let mut spool_bytes = 0_u64;
    let mut projective_spool_bytes = 0_u64;
    let mut temporal_spool_bytes = 0_u64;
    let mut previous_video: Option<ClipVideo> = None;
    let mut proved_vector709 = None;
    let mut proved_reverse24 = None;
    let mut freeze_color_activated = false;
    let mut sent = 0.0_f32;
    on_progress(0.0);
    let mut report = |value: f32| {
        let value = value.clamp(0.0, 0.995);
        if value > sent {
            sent = value;
            on_progress(value);
        }
    };

    scenes.stage(timeline, workspace.path(), cancel, || {
        prepared += 1;
        report(prep_share * (prepared as f64 / prepared_frames as f64) as f32);
    })?;
    for (i, (clip, span)) in timeline.base.clips.iter().zip(&spans).enumerate() {
        check_cancel(cancel)?;
        let native_window = native.as_ref().map(|plan| plan.windows[i]);
        let lut = lut_plan.as_ref().filter(|(_, plan)| plan.id == clip.id);
        let reverse = reverse_plan.as_ref().filter(|plan| plan.clip_id == clip.id);
        let conformed = if i == 0 {
            conformed_first.as_ref()
        } else {
            None
        };
        let (video, audio) = if native_window.is_some() {
            let native_streams = native_sources[i].streams();
            if track_matte.is_some() {
                ensure!(
                    native_streams == matte_sources.streams(tools, &clip.media.path)?,
                    "Потоки точного V1 и плана яркостной маски не совпадают"
                );
            }
            native_streams
        } else if let Some(source) = conformed {
            (source.video_stream(), source.audio_stream())
        } else {
            matte_sources
                .streams(tools, &clip.media.path)
                .with_context(|| {
                    format!(
                        "Cannot probe clip {} ({})",
                        i + 1,
                        clip.media.path.display()
                    )
                })?
        };
        if let Some((_, plan)) = lut {
            ensure!(
                conformed.is_none() && (video, audio) == plan.streams(),
                "SDR LUT: проверенные потоки отличаются от исходных потоков Program"
            );
        }
        if let Some(reverse) = reverse {
            reverse.revalidate()?;
            ensure!(
                native_window.is_none()
                    && conformed.is_none()
                    && lut.is_none()
                    && (video, audio) == reverse.original.streams(),
                "Потоки Program и исходника кадровой кисти не совпадают"
            );
        }
        let retime = timeline.primary_retime(clip.id);
        let curve = timeline
            .speed_curve(clip.id)
            .map(|curve| curve.plan(clip.duration_ms()))
            .transpose()
            .with_context(|| format!("Cannot plan speed curve for clip {}", clip.id))?;
        let preroll = if native_window.is_some() {
            0
        } else {
            clip.in_ms.min(SOURCE_PREROLL_MS)
        };
        let seek = if native_window.is_some() || matches!(retime, Retime::Freeze { .. }) {
            0
        } else {
            clip.in_ms - preroll
        };
        let length = span.end - span.start;
        let vector = vector_settings(timeline, clip.id, length);
        let temporal = timeline.active_temporal_strokes(clip);
        let detached = timeline
            .linked_audio_for_video(clip.id)
            .map(|id| -> Result<_> {
                let link = timeline
                    .detached_audio
                    .get(&id)
                    .context("Missing extracted audio link")?;
                let lane = timeline
                    .audio
                    .iter()
                    .find(|lane| lane.id == id)
                    .context("Missing extracted audio lane")?;
                Ok((link, lane))
            })
            .transpose()?;
        let linked_sound = match detached {
            Some((link, lane))
                if lane.gain > 0.0 && timeline.is_track_enabled(TrackKind::Audio, lane.track) =>
            {
                ensure!(
                    audio == Some(link.stream_index),
                    "Extracted audio stream {} for clip {} is no longer the selected source stream; reattach or relink the original",
                    link.stream_index, clip.id
                );
                let from = samples(span.start, fps);
                let to = samples(span.end, fps);
                linked_audio_render::linked_window(
                    from,
                    to,
                    clip.duration_ms(),
                    lane,
                    link,
                    total_samples,
                )?
                .map(|window| {
                    let preroll = lane.in_ms.min(SOURCE_PREROLL_MS);
                    LinkedInput {
                        stream: link.stream_index,
                        lane,
                        window,
                        preroll,
                        seek: lane.in_ms - preroll,
                    }
                })
            }
            // A muted/zero-gain extracted lane intentionally has no audio
            // input, even if its old stream no longer exists. It never falls
            // through to the embedded audio branch.
            _ => None,
        };
        let original_streams = (video, audio);
        if let Some(qualified) = freeze_color.as_ref().filter(|qualified| {
            // Keep the established exact-stream error on the older routes.
            // A mismatch merely disqualifies the new metadata-only candidate.
            qualified.route != FreezeColorRoute::RequireEffectiveFirstFollow
                || qualified.witness.streams() == original_streams
        }) {
            ensure!(
                qualified.witness.streams() == original_streams,
                "Потоки Program и проверенного исходника Temporal Freeze не совпадают"
            );
            qualified.witness.revalidate_media(&clip.media)?;
        }
        if let Some((_, witness)) = &stabilization {
            ensure!(
                i == 0 && seek == 0 && witness.streams() == original_streams,
                "Композитор выбрал другой исходник, позицию или поток стабилизации фона XY"
            );
            witness.revalidate_media(&clip.media)?;
        }
        if let Some(witness) = &impact_x_witness {
            ensure!(
                i == 0 && witness.streams() == original_streams,
                "Композитор выбрал другой исходник или поток для смещения X Impact"
            );
            witness.revalidate_media(&clip.media)?;
        }
        let audio = audio.filter(|_| {
            detached.is_none()
                && clip.media.has_audio
                && clip.volume > 0.0
                && !matches!(retime, Retime::Freeze { .. })
        });
        let touches_projective = span.transition.is_some_and(|kind| kind.is_projective())
            || spans
                .get(i + 1)
                .is_some_and(|next| next.transition.is_some_and(|kind| kind.is_projective()));
        let proxy = proxies.as_deref_mut().and_then(|proxies| {
            // A draft containing a proved high-rate conform uses only
            // original V1 inputs, including any ordinary following clips.
            (conformed_first.is_none()
                // An active Echo also proved the other V1 color sources:
                // no proxy may substitute any of those originals.
                && reverse_plan.as_ref().is_none_or(|proof| !proof.expected_local_mode.is_frame_echo())
                // The held plate and the simultaneous A/B blend both
                // refer to the same proved physical originals.
                && !hold_plan.as_ref().is_some_and(|p| [p.left_id, p.right_id].contains(&clip.id))
                && !pinned_original
                    .as_ref()
                    .is_some_and(|(ids, _)| ids.contains(&clip.id))
                && lut.is_none()
                && reverse.is_none()
                && matches!(retime, Retime::Forward { speed } if speed == 1.0)
                && curve.is_none()
                && vector.is_none()
                && temporal.is_empty()
                && clip.blur_frames < 2
                && !touches_projective
                && !graph_seams.originals.contains(&clip.id))
            .then(|| proxies.pick(clip, video))
            .flatten()
        });
        let exact_reverse24 = reverse24::certify(
            tools,
            timeline,
            clip,
            reverse24::Request {
                authored_fps,
                program_start: span.start,
                picture_frames: span.end - span.start,
                total_frames,
                original_seek_ms: seek,
                original_streams,
                proxy_selected: proxy.is_some(),
            },
            cancel,
        )?;
        // The original input remains live for SoundPlan, with the exact
        // original audio stream and seek. Video-only substitutions need
        // no otherwise-unused second decoder/input.
        let original_input = (proxy.is_none()
            || audio.is_some()
            || linked_sound
                .as_ref()
                .is_some_and(|sound| sound.seek == seek))
        .then(|| {
            if let Some(source) = conformed {
                if pitched_first
                    .as_ref()
                    .is_some_and(|(_, proof)| proof.input() == HfrPitchAudioInput::AacLc)
                {
                    input_high_rate_aac(&mut process, source.path(), &mut next_input)
                } else {
                    native_v1_render::input(&mut process, source.path(), &mut next_input)
                }
            } else if native_window.is_some() {
                // Native audio and the LUT prepass then open the same
                // canonical file of the same witnessed source version.
                let path = if lut.is_some() {
                    native_sources[i].path()
                } else {
                    &clip.media.path
                };
                native_v1_render::input(&mut process, path, &mut next_input)
            } else {
                input(
                    &mut process,
                    &clip.media.path,
                    seek,
                    &mut next_input,
                    INPUT_FORMATS,
                )
            }
        });
        let (source_input, source_path, source_formats, video) = if let Some(proxy) = proxy {
            let path = proxy.path().to_path_buf();
            let index = input(
                &mut process,
                &path,
                seek,
                &mut next_input,
                PRIVATE_PROXY_MP4,
            );
            (index, path, PRIVATE_PROXY_MP4, 0)
        } else if let Some(source) = conformed {
            (
                original_input.context("Missing high-rate original V1 input")?,
                source.path().to_path_buf(),
                "mov",
                video,
            )
        } else {
            (
                original_input.context("Missing original V1 input")?,
                clip.media.path.clone(),
                INPUT_FORMATS,
                video,
            )
        };
        let grade = timeline
            .color_grades
            .get(&clip.id)
            .and_then(|grade| grade.filter())
            .map_or_else(String::new, |filter| format!(",{filter}"));
        let mut using_exact_reverse24 = false;
        let picture = if stabilized {
            // The one proved original is already square-pixel, zero-origin
            // CFR with the authored raster. Avoid time relabeling, legacy
            // millisecond trim/fps/clone, and the 4:4:4 transition path.
            format!("[0:{video}]format=yuv420p,setsar=1")
        } else if let Some(window) = native_window {
            format!("{}{grade},{canvas}", window.video_filter(video))
        } else if let Some(source) = conformed {
            format!(
                "{}{grade},{canvas}",
                high_rate_picture(video, source.frames())
            )
        } else if let Some(curve) = curve.as_ref() {
            let source = curved_video(
                0,
                video,
                preroll,
                clip.duration_ms(),
                fps,
                curve,
                &mut curve_budget,
            )?;
            format!("{source}{grade},{canvas}")
        } else if let Some(exact) = exact_reverse24 {
            let picture = exact.video_filter(&canvas);
            using_exact_reverse24 = true;
            proved_reverse24 = Some(exact);
            picture
        } else {
            match retime {
                Retime::Forward { speed } => {
                    let source = forward_video(0, video, preroll, clip.duration_ms(), fps, speed);
                    format!("{source}{grade},{canvas}")
                }
                Retime::Reverse { speed } => {
                    let (buffer_fps, frames) = reverse_clock(clip.duration_ms(), speed, fps);
                    let source =
                        source_video(0, video, preroll, clip.duration_ms(), buffer_fps, false);
                    // The exact decoded sample bound is imposed after normalizing
                    // to the output canvas, before reverse allocates its buffer.
                    format!(
                    "{source}{grade},{canvas},tpad=stop_mode=clone:stop=-1,trim=end_frame={frames},reverse,\
                     settb=AVTB,setpts=PTS/{speed},fps=fps={fps}:start_time=0:round=up:eof_action=pass"
                )
                }
                Retime::Freeze { source_ms, .. } => {
                    let source = freeze_video(0, video, source_ms, fps);
                    format!("{source}{grade},{canvas}")
                }
            }
        };
        let (picture, video_input, path, video_seek, formats) =
            if let Some((application, plan)) = lut {
                plan.stage(
                    tools,
                    &application.cube,
                    application.strength,
                    workspace.path(),
                    cancel,
                    |done| {
                        let fraction = (prepared + done) as f64 / prepared_frames as f64;
                        report(prep_share * fraction as f32);
                    },
                )
                .context("Не удалось обработать растр SDR LUT")?;
                prepared += plan.frames;
                report(prep_share * (prepared as f64 / prepared_frames as f64) as f32);
                // Only video is replaced. SoundPlan still uses the original
                // stream index/seek/FPS and never sees this video-only spool.
                let path = PathBuf::from(sdr_lut_render::SPOOL_NAME);
                let baked = input(&mut process, &path, 0, &mut next_input, PRIVATE_MKV);
                (
                    format!("[0:v:0]{}", sdr_lut_canvas_filter(width, height)),
                    baked,
                    path,
                    0,
                    PRIVATE_MKV,
                )
            } else if let Some(settings) = vector {
                // The old motion analysis always receives precisely the same
                // fitted RGB. Only the return from a proved RGB spool can use
                // the explicit output matrix and limited-range tagging.
                let color = if fps == authored_fps {
                    crate::vector_color_route::certify(
                        tools,
                        timeline,
                        clip,
                        total_frames,
                        span.start,
                        length,
                        proxies.is_some(),
                        original_draft_raster,
                        cancel,
                    )?
                } else {
                    None
                };
                if let Some(witness) = &color {
                    ensure!(
                        witness.streams() == original_streams
                            && witness.streams().0 == video
                            && source_path == clip.media.path,
                        "Vector Motion Blur SDR: the renderer selected a different video source"
                    );
                    witness.revalidate_media(&clip.media)?;
                }
                let (name, bytes) = prepare_vector_source(
                    tools,
                    &timeline.base,
                    workspace.path(),
                    VectorSource {
                        path: &clip.media.path,
                        seek,
                        picture: &picture,
                        clip_index: i,
                        settings,
                        frames: length,
                        spool_limit: blur_render::MAX_SPOOL_BYTES.saturating_sub(spool_bytes),
                    },
                    cancel,
                    |done| {
                        let fraction = (prepared + done) as f64 / prepared_frames as f64;
                        report(prep_share * fraction as f32);
                    },
                )
                .with_context(|| {
                    format!(
                        "Cannot render Vector Motion Blur on V1 clip {} ({})",
                        i + 1,
                        clip.media.path.display()
                    )
                })?;
                let baked_picture = if let Some(witness) = color {
                    check_cancel(cancel)?;
                    witness.revalidate_media(&clip.media)?;
                    proved_vector709 = Some(witness);
                    crate::vector_color709::BT709_BAKED_PICTURE
                } else {
                    crate::vector_color709::LEGACY_BAKED_PICTURE
                };
                spool_bytes += bytes;
                prepared += length;
                report(prep_share * (prepared as f64 / prepared_frames as f64) as f32);
                // The lossless RGB intermediate replaces only the video branch.
                // Original source/index remains live for SoundPlan below.
                let baked = input(
                    &mut process,
                    Path::new(&name),
                    0,
                    &mut next_input,
                    PRIVATE_MKV,
                );
                (
                    String::from(baked_picture),
                    baked,
                    PathBuf::from(name),
                    0,
                    PRIVATE_MKV,
                )
            } else {
                (picture, source_input, source_path, seek, source_formats)
            };
        let trail = trail_filter(clip.blur_frames);
        let mut current_video = ClipVideo {
            path,
            seek: video_seek,
            formats,
            frames: length,
            filter: if stabilized {
                picture
            } else if native_window.is_some()
                || conformed.is_some()
                || lut.is_some()
                || using_exact_reverse24
            {
                // A proved decoded picture is never filled by a clone.
                // Each ordinal filter is already precisely half-open.
                format!("{picture},format=yuv444p,{timebase}")
            } else {
                format!(
                    "{picture}{trail},tpad=stop_mode=clone:stop=-1,trim=end_frame={length},format=yuv444p,{timebase}"
                )
            },
        };
        let mut normalized_input = video_input;
        let follow = temporal_follow
            .schedules
            .remove(&clip.id)
            .unwrap_or_default();
        temporal_follow.check_clip(clip.id, cancel)?;
        let clip_freeze_color = freeze_color.as_ref().filter(|qualified| {
            // The new route may authorize only the authenticated selected
            // original, not a proxy, normalized replacement or another track.
            qualified.route != FreezeColorRoute::RequireEffectiveFirstFollow
                || (i == 0
                    && reverse.is_none()
                    && current_video.path.as_os_str() == clip.media.path.as_os_str()
                    && video == original_streams.0
                    && original_streams == qualified.witness.streams()
                    && follow.len() == 1)
        });
        if let Some(qualified) = clip_freeze_color {
            check_cancel(cancel)?;
            ensure!(
                reverse.is_none()
                    && current_video.path.as_os_str() == clip.media.path.as_os_str()
                    && video == original_streams.0
                    && temporal.iter().all(|stroke| {
                        let (first, end) = temporal_brush_render::active_frames(stroke, fps, length);
                        stroke.strength == 0.0
                            || first >= end
                            || matches!(stroke.mode, TemporalMode::Freeze { .. })
                    }),
                "Подготовка кадров Temporal Freeze больше не использует проверенный обычный исходник"
            );
            qualified.witness.revalidate_media(&clip.media)?;
        }
        let inspect_freeze_color = clip_freeze_color
            .filter(|qualified| {
                !freeze_color_activated
                    && match qualified.route {
                        FreezeColorRoute::DryFirstMatrixOnly => i > 0,
                        FreezeColorRoute::RequireEffectiveFirst
                        | FreezeColorRoute::RequireEffectiveFirstFollow => i == 0,
                    }
            })
            .map(|qualified| qualified.route);
        if let Some(TemporalSpool {
            name,
            bytes,
            proved_freeze_color_paint,
        }) = prepare_temporal_source(
            tools,
            &timeline.base,
            workspace.path(),
            TemporalSource {
                clip_index: i,
                clip_id: clip.id,
                normalized: &current_video,
                strokes: &temporal,
                reverse,
                inspect_freeze_color,
                effects: BrushEffects {
                    program_start: span.start,
                    follows: follow,
                    impacts: temporal
                        .iter()
                        .filter_map(|stroke| {
                            timeline
                                .resolved_temporal_impact(clip.id, stroke.id)
                                .map(|impact| (stroke.id, impact))
                        })
                        .collect(),
                },
                spool_limit: temporal_brush_render::MAX_SPOOL_BYTES
                    .saturating_sub(temporal_spool_bytes),
            },
            cancel,
            |done| {
                let fraction = (prepared + done) as f64 / prepared_frames as f64;
                report(prep_share * fraction as f32);
            },
        )
        .with_context(|| {
            format!(
                "Cannot render Temporal Brush on V1 clip {} ({})",
                i + 1,
                clip.media.path.display()
            )
        })? {
            temporal_follow.check_clip(clip.id, cancel)?;
            if let Some(qualified) = clip_freeze_color {
                check_cancel(cancel)?;
                qualified.witness.revalidate_media(&clip.media)?;
                // Only the corresponding eligible and actually painted spool
                // can authorize this metadata route after successful staging.
                freeze_color_activated |= proved_freeze_color_paint;
            }
            temporal_spool_bytes += bytes;
            prepared += length;
            report(prep_share * (prepared as f64 / prepared_frames as f64) as f32);
            normalized_input = input(
                &mut process,
                Path::new(&name),
                0,
                &mut next_input,
                PRIVATE_MKV,
            );
            current_video = ClipVideo {
                path: PathBuf::from(name),
                seek: 0,
                formats: PRIVATE_MKV,
                filter: format!("[0:v:0]format=yuv444p,trim=end_frame={length},{timebase}"),
                frames: length,
            };
        }
        let filter = current_video.filter_for(normalized_input)?;
        graph.push(format!("{filter}[clip{i}]"));

        if let Some((clock, witness)) = pitched_first.as_ref().filter(|_| i == 0) {
            ensure!(
                conformed.is_some()
                    && native_window.is_none()
                    && linked_sound.is_none()
                    && audio == Some(witness.stream()),
                "Поток HFR изменился после проверки; обычное замедление звука не применяется"
            );
            append_high_rate_pitch_audio(
                &mut graph,
                &mut mixes,
                original_input.context("Нет исходного вложенного звука HFR")?,
                witness,
                *clock,
                clip.volume,
            )?;
        } else if let Some(window) = native_window {
            if let Some(stream) = audio {
                window.append_audio(
                    &mut graph,
                    &mut mixes,
                    original_input.context("Missing original native audio input")?,
                    stream,
                    fps,
                    clip.volume,
                )?;
            }
        } else if let Some(LinkedInput {
            stream,
            lane,
            window,
            preroll: audio_preroll,
            seek: audio_seek,
        }) = linked_sound
        {
            // Keep the old mixer ordinal. An edited trim may need another
            // seek into the same original; a proxy is never an audio input.
            let index = if audio_seek == seek {
                original_input.context("Missing original extracted audio input")?
            } else {
                input(
                    &mut process,
                    &clip.media.path,
                    audio_seek,
                    &mut next_input,
                    INPUT_FORMATS,
                )
            };
            SoundPlan {
                index: mixes.len(),
                input: index,
                stream,
                preroll: audio_preroll,
                length_ms: lane.duration_ms(),
                start_sample: window.start,
                length_samples: window.length,
                source_skip: window.skip,
                fade_in: 0,
                fade_out: 0,
                gain: lane.gain,
                retime: AudioRetime::Identity,
                envelope: None,
            }
            .append(&mut graph, &mut mixes, &mut curve_budget)?;
        } else if let Some(stream) = audio {
            let from = samples(span.start, fps);
            let to = samples(span.end, fps);
            let next_overlap = spans.get(i + 1).map_or(0, |next| next.incoming);
            SoundPlan {
                index: mixes.len(),
                input: original_input.context("Missing original audio input")?,
                stream,
                preroll,
                length_ms: clip.duration_ms(),
                start_sample: from,
                length_samples: to - from,
                source_skip: 0,
                fade_in: samples(span.start + span.incoming, fps) - from,
                fade_out: to - samples(span.end - next_overlap, fps),
                gain: clip.volume,
                envelope: None,
                retime: if let Some(curve) = curve.as_ref() {
                    match curve.constant_speed() {
                        Some(1.0) => AudioRetime::Identity,
                        Some(speed) => AudioRetime::Tempo(speed as f32),
                        None => AudioRetime::Curve(curve),
                    }
                } else {
                    match retime {
                        Retime::Forward { speed } if speed != 1.0 => AudioRetime::Tempo(speed),
                        Retime::Reverse { speed } => AudioRetime::Reverse(speed),
                        _ => AudioRetime::Identity,
                    }
                },
            }
            .append(&mut graph, &mut mixes, &mut curve_budget)?;
        }

        let previous_end = i.checked_sub(1).map_or(0, |prev| spans[prev].end);
        let gap_frames = span.start.saturating_sub(previous_end);
        if gap_frames != 0 {
            // Gap is a generated black segment, not a held source frame.
            // Independent audio/overlays continue to use absolute timeline time.
            graph.push(format!(
                "color=c=black:s={width}x{height}:r={fps},trim=end_frame={gap_frames},format=yuv444p,{timebase}[gap{i}]"
            ));
            if background.is_empty() {
                background = format!("gap{i}");
            } else {
                graph.push(format!(
                    "[{background}][gap{i}]concat=n=2:v=1:a=0,{timebase}[gapjoin{i}]"
                ));
                background = format!("gapjoin{i}");
            }
        }
        if background.is_empty() {
            background = format!("clip{i}");
            previous_video = Some(current_video);
            continue;
        }
        let output = format!("base{i}");
        if let Some(kind) = span.transition.filter(|kind| kind.is_projective()) {
            let left_index = i.checked_sub(1).context("3D transition has no left clip")?;
            let after_id = timeline.base.clips[left_index].id;
            let left = previous_video
                .as_ref()
                .context("3D transition has no normalized left source")?;
            let frames = span.incoming;
            let (name, bytes) = prepare_projective_source(
                tools,
                &timeline.base,
                workspace.path(),
                ProjectiveSource {
                    left,
                    right: &current_video,
                    clip_index: i,
                    kind,
                    settings: timeline.transition_projection(after_id),
                    frames,
                    spool_limit: PROJECTIVE_SPOOL_LIMIT.saturating_sub(projective_spool_bytes),
                },
                cancel,
                |done| {
                    let fraction = (prepared + done) as f64 / prepared_frames as f64;
                    report(prep_share * fraction as f32);
                },
            )
            .with_context(|| format!("Cannot render 3D transition after clip {after_id}"))?;
            projective_spool_bytes += bytes;
            prepared += frames;
            report(prep_share * (prepared as f64 / prepared_frames as f64) as f32);

            let seam = input(
                &mut process,
                Path::new(&name),
                0,
                &mut next_input,
                PRIVATE_MKV,
            );
            // Keep the frame-exact timeline. Before N paired samples comes
            // the prior composed prefix; after them B resumes at sample N.
            // These are picture-only edits. SoundPlan uses the original
            // waveform and the same absolute overlap as the 2D transitions.
            let prefix = span.start;
            graph.push(format!(
                "[{background}]trim=end_frame={prefix},{PROJECTIVE_RANGE},{timebase}[projprefix{i}]"
            ));
            graph.push(format!(
                "[{seam}:v:0]setsar=1,format=yuv444p,setrange=limited,{timebase}[projseam{i}]"
            ));
            graph.push(format!(
                "[clip{i}]trim=start_frame={frames},{PROJECTIVE_RANGE},{timebase}[projtai{i}]"
            ));
            graph.push(format!(
                "[projprefix{i}][projseam{i}][projtai{i}]concat=n=3:v=1:a=0,{timebase}[{output}]"
            ));
        } else {
            let join = if let Some(kind) = span.transition {
                let duration = fps_time(span.incoming, fps);
                let offset = fps_time(span.start, fps);
                if let Some(expression) = graph_seams.expressions[i].as_deref() {
                    // Same exact overlap as the built-in 2D filter, with
                    // i/N authored progress and the original paired V1
                    // samples. SoundPlan still uses the shared sample clock.
                    format!(
                        "xfade=transition=custom:expr='{expression}':duration={duration}:offset={offset}"
                    )
                } else {
                    format!(
                        "xfade=transition={}:duration={duration}:offset={offset}",
                        ff_transition(kind)
                    )
                }
            } else {
                "concat=n=2:v=1:a=0".to_owned()
            };
            graph.push(format!(
                "[{background}][clip{i}]{join},{timebase}[{output}]"
            ));
        }
        background = output;
        previous_video = Some(current_video);
    }

    if let Some((plan, _)) = &stabilization {
        background = plan.append(&mut graph, &background).to_owned();
    } else if background.is_empty() {
        graph.push(format!(
            "color=c=black:s={width}x{height}:r={fps},trim=end_frame={total_frames},{timebase}[canvas]"
        ));
        background = "canvas".to_owned();
    } else {
        let tail = total_frames - base_end;
        graph.push(format!(
            "[{background}]format=yuv420p,tpad=stop_mode=add:stop={tail}:color=black,\
             trim=end_frame={total_frames},{timebase}[canvas]"
        ));
        background = "canvas".to_owned();
    }
    if let Some((plan, witness)) = hold_plan.as_ref().zip(hold_witness.as_ref()) {
        let held = transition_hold_render::prepare(
            tools,
            workspace.path(),
            plan,
            witness,
            width,
            height,
            fps,
            cancel,
        )?;
        prepared += 1;
        report(prep_share * (prepared as f64 / prepared_frames as f64) as f32);
        background = held
            .append(&mut process, &mut graph, &background, &mut next_input)
            .to_owned();
    }

    for (i, overlay) in overlays.into_iter().enumerate() {
        check_cancel(cancel)?;
        if let Some(plan) = chroma_plan.as_ref().filter(|plan| plan.id == overlay.id) {
            plan.revalidate()?;
            ensure!(
                plan.start == frame(overlay.start_ms, fps)
                    && plan.end == frame(overlay.end_ms(), fps)
                    && plan.end <= total_frames,
                "Исходный и программный интервалы цветового ключа SDR расходятся"
            );
            let (x, y, w, h) = overlay_geometry(width, height, overlay.x, overlay.y, overlay.width);
            let index = plan.add_input(&mut process, &mut next_input);
            plan.append_layer(&mut graph, index, i, w, h, overlay.opacity);
            let (start, end) = (plan.start, plan.end);
            let output = format!("over{i}");
            graph.push(format!(
                "[{background}][layer{i}]overlay=x='{x}':y='{y}':eval=frame:format=yuv420:alpha=straight:eof_action=pass:repeatlast=0:enable='gte(t*{fps},{start}-0.25)*lt(t*{fps},{end}-0.25)'[{output}]"
            ));
            background = output;
            continue;
        }
        let matte = track_matte.filter(|matte| matte.target_id == overlay.id);
        let is_matte_donor = track_matte.is_some_and(|matte| matte.donor_id == overlay.id);
        let fx = timeline.visual_fx.get(&overlay.id);
        let transform = timeline.transform_fx.get(&overlay.id);
        let animated = fx.is_some_and(|fx| !fx.keys.is_empty());
        if overlay.opacity <= 0.0 && !animated && matte.is_none() {
            continue;
        }
        let (video, _) = matte_sources
            .streams(tools, &overlay.media.path)
            .with_context(|| {
                format!(
                    "Cannot probe overlay {} ({})",
                    i + 1,
                    overlay.media.path.display()
                )
            })?;
        let preroll = overlay.in_ms.min(2_000);
        let index = input(
            &mut process,
            &overlay.media.path,
            overlay.in_ms - preroll,
            &mut next_input,
            INPUT_FORMATS,
        );
        let source = source_video(index, video, preroll, overlay.duration_ms(), fps, true);
        let source = timeline
            .color_grades
            .get(&overlay.id)
            .and_then(|grade| grade.filter())
            .map_or_else(
                || source.clone(),
                |filter| format!("{source},format=yuva444p,{filter}"),
            );
        let start = frame(overlay.start_ms, fps);
        let end = frame(overlay.end_ms(), fps).max(start + 1);
        let length = end - start;
        let normalize = format!("tpad=stop_mode=clone:stop=-1,trim=end_frame={length},{timebase}");
        // Preserve the ordinary overlay slots as disabled color-negotiation
        // peers while the matte is linked, without adding a media input or
        // decoding either clip twice. The peers never draw onto the canvas.
        let source = if matte.is_some() {
            graph.push(format!(
                "{source},split[matte_target_active{i}][matte_target_carrier{i}]"
            ));
            format!("[matte_target_active{i}]")
        } else if is_matte_donor {
            let target = matte_target_index.context("Track Matte target is missing")?;
            graph.push(format!(
                "{source},split[matte_donor_active{target}][matte_donor_carrier{i}]"
            ));
            graph.push(format!(
                "[matte_donor_active{target}]{normalize}[matte_donor{target}]"
            ));
            format!("[matte_donor_carrier{i}]")
        } else {
            source
        };
        let (x, y, w, h) = if let Some(fx) = fx.filter(|_| animated) {
            // Animated position does not change item size. Scale to fit the
            // canvas once, and let the canvas clip naturally at the edges.
            let (_, _, w, h) = overlay_geometry(width, height, 0.0, 0.0, overlay.width);
            // overlay's t measures the main timeline, whereas keyframes
            // measure seconds from the first output frame of this layer.
            let local = format!("(round(t*{fps})-{start})/{fps}");
            let x = fx.component_expr(0, &local, overlay.x);
            let y = fx.component_expr(1, &local, overlay.y);
            // Match the static path: round to the nearest pixel, then align
            // to the yuv420 chroma grid before handing it to overlay.
            (
                format!("2*floor(round(({x})*main_w)/2)"),
                format!("2*floor(round(({y})*main_h)/2)"),
                w,
                h,
            )
        } else {
            // Preserve exact placement and sizing for all existing static layers.
            let (x, y, w, h) = overlay_geometry(width, height, overlay.x, overlay.y, overlay.width);
            (x.to_string(), y.to_string(), w, h)
        };
        let (x, y) = if let Some(binding) = timeline
            .motion_binding(overlay.id)
            .filter(|binding| motion_dna_transfer::has_translation(binding))
        {
            // Motion DNA is additive translation on the already placed layer.
            // Its normalized canvas offsets never change the static fit box,
            // authored position/opacity keys, mask, or affine envelope size.
            // A one-frame span samples the first profile point by definition.
            let progress = if length == 1 {
                "0".to_owned()
            } else {
                format!("clip((round(t*{fps})-{start})/{},0,1)", length - 1)
            };
            let source_ticks = (length > 1 && timeline.motion_source_paced(overlay.id))
                .then(|| {
                    let ordinal = format!("(round(t*{fps})-{start})");
                    motion_dna_transfer::source_elapsed_ticks_expr(binding, &ordinal, fps)
                })
                .transpose()?;
            let translate = |axis, anchor: &str, extent: &str| {
                let delta = if let Some(ticks) = &source_ticks {
                    motion_dna_transfer::component_expr_at_source_ticks(binding, axis, ticks)
                } else {
                    motion_dna_transfer::component_expr(binding, axis, &progress)
                };
                // Unlike the authored static geometry, the translated anchor
                // can be negative: let the canvas clip naturally, retaining
                // the same nearest-pixel then even-chroma alignment as above.
                format!("2*floor(round(({anchor})+({delta})*{extent})/2)")
            };
            (translate(0, &x, "main_w"), translate(1, &y, "main_h"))
        } else {
            (x, y)
        };
        let affine = match motion_affines.remove(&overlay.id) {
            Some(affine) => Some(affine),
            None => transform
                .map(|fx| affine_filter(fx, w, h, width, height, fps))
                .transpose()
                .with_context(|| format!("Cannot transform overlay {}", overlay.id))?
                .flatten(),
        };
        let crop_alpha = transform
            .map(TransformFx::crop_alpha_multiplier)
            .filter(|alpha| alpha != "1");
        let fit = format!(
            "scale=w='max(2,trunc(min({w},{h}*dar)/2)*2)':h='max(2,trunc(min({h},{w}/dar)/2)*2)',\
             setsar=1"
        );
        let scaled = if matte.is_some() || is_matte_donor {
            // These source strings are filter link labels, not chains.
            format!("{source}{fit}")
        } else {
            format!("{source},{fit}")
        };
        let alpha_fx = fx.filter(|fx| animated || fx.mask.is_some());
        let layer = if alpha_fx.is_some() || crop_alpha.is_some() {
            // Clip-local alpha/insets are evaluated before geometric movement.
            // Normalize/pad time first so animation continues on held frames.
            let mut alpha = alpha_fx.map_or_else(
                || format!("alpha(X,Y)*{}", overlay.opacity),
                |fx| fx.alpha_expr(overlay.opacity),
            );
            if let Some(crop) = &crop_alpha {
                alpha = format!("({alpha})*({crop})");
            }
            format!(
                "{scaled},format=yuva444p,{normalize},\
                 geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='{alpha}'"
            )
        } else {
            let opacity = overlay.opacity;
            if matte.is_some() {
                format!("{scaled},format=rgba,colorchannelmixer=aa={opacity},{normalize}")
            } else {
                let format = if affine.is_some() {
                    "yuva444p"
                } else {
                    "yuva420p"
                };
                format!(
                    "{scaled},format=rgba,colorchannelmixer=aa={opacity},format={format},{normalize}"
                )
            }
        };
        let (x, y) = if let Some(matte) = matte {
            ensure!(
                affine.is_none() && alpha_fx.is_none() && crop_alpha.is_none(),
                "Track Matte target requires the static overlay alpha and fit path"
            );
            append_track_matte(&mut graph, &layer, i, start, matte);
            let opacity = overlay.opacity;
            let retained = format!("matte_target_negotiation{i}");
            graph.push(format!(
                "[matte_target_carrier{i}]{fit},format=rgba,colorchannelmixer=aa={opacity},format=yuva420p,{normalize},setpts=PTS+{start}[matte_target_disabled{i}]"
            ));
            graph.push(format!(
                "[{background}][matte_target_disabled{i}]overlay=x='{x}':y='{y}':eval=frame:format=yuv420:alpha=straight:eof_action=pass:repeatlast=0:enable='0'[{retained}]"
            ));
            background = retained;
            (x, y)
        } else if let Some(Affine {
            pad_x,
            pad_y,
            filter,
        }) = affine
        {
            graph.push(format!("{layer},{filter},setpts=PTS+{start}[layer{i}]"));
            // Compensate for known transparent pad so the anchor is the
            // original overlay center, not the top left of the envelope.
            (format!("({x})-{pad_x}"), format!("({y})-{pad_y}"))
        } else {
            graph.push(format!("{layer},setpts=PTS+{start}[layer{i}]"));
            (x, y)
        };
        let output = format!("over{i}");
        let enable = if is_matte_donor {
            "0".to_owned()
        } else {
            format!("gte(t*{fps},{start}-0.25)*lt(t*{fps},{end}-0.25)")
        };
        graph.push(format!(
            "[{background}][layer{i}]overlay=x='{x}':y='{y}':eval=frame:format=yuv420:alpha=straight:eof_action=pass:repeatlast=0:\
             enable='{enable}'[{output}]"
        ));
        background = output;
    }

    for (i, audio) in audio_inputs.into_iter().enumerate() {
        check_cancel(cancel)?;
        let envelope = a1_gain
            .as_ref()
            .filter(|(shape, _)| shape.clip_id == audio.id);
        let (path, stream, seek, formats) = if let Some((_, prepared)) =
            a1_chain.as_ref().filter(|(id, _)| *id == audio.id)
        {
            // One already processed stream; downstream still uses the old
            // offset and exact clip gain/mix, not any DSP delay or new clock.
            prepared.revalidate()?;
            (prepared.path(), 0, 0, "wav")
        } else if let Some((_, prepared)) = a1_bell.as_ref().filter(|(id, _)| *id == audio.id) {
            // Rust wrote exactly [source IN, source OUT) at 48 kHz. Reset
            // the media seek, not Program placement. The original mixer
            // below still owns clip gain, padding and global clocks.
            prepared.revalidate()?;
            (prepared.path(), 0, 0, "wav")
        } else if let Some((_, prepared)) = a1_compressor.as_ref().filter(|(id, _)| *id == audio.id)
        {
            // Fix the staged source seek at zero; A1 Program start,
            // sample count, clip volume and regular AAC remain untouched.
            prepared.revalidate()?;
            (prepared.path(), 0, 0, "wav")
        } else {
            let stream = tools.audio_index(&audio.path).with_context(|| {
                format!("Cannot probe audio {} ({})", i + 1, audio.path.display())
            })?;
            if let Some((_, witness)) = envelope {
                witness.revalidate()?;
                ensure!(
                    witness.stream() == stream,
                    "Проверенный поток огибающей A1 не совпал со звуковой дорожкой Program"
                );
                (witness.path(), stream, audio.in_ms, "wav")
            } else {
                (
                    audio.path.as_path(),
                    stream,
                    audio.in_ms,
                    AUDIO_INPUT_FORMATS,
                )
            }
        };
        let index = input(&mut process, path, seek, &mut next_input, formats);
        let start = audio.start_ms * (RATE / 1_000);
        let length =
            (audio.duration_ms() * (RATE / 1_000)).min(total_samples.saturating_sub(start));
        if length == 0 {
            continue;
        }
        SoundPlan {
            index: mixes.len(),
            input: index,
            stream,
            preroll: 0,
            length_ms: audio.duration_ms(),
            start_sample: start,
            length_samples: length,
            source_skip: 0,
            fade_in: 0,
            fade_out: 0,
            gain: audio.gain,
            retime: AudioRetime::Identity,
            envelope: envelope.map(|(shape, _)| *shape),
        }
        .append(&mut graph, &mut mixes, &mut curve_budget)?;
    }

    if caption_plan.is_some()
        || timeline
            .titles
            .iter()
            .any(|title| timeline.title_style(title.id).font == TitleFont::Sans)
    {
        fs::write(
            workspace.path().join(FONT_FILE),
            epaint_default_fonts::UBUNTU_LIGHT,
        )
        .context("Cannot write bundled Ubuntu Light font for FFmpeg")?;
    }
    if timeline
        .titles
        .iter()
        .any(|title| timeline.title_style(title.id).font == TitleFont::Mono)
    {
        fs::write(
            workspace.path().join(MONO_FONT_FILE),
            epaint_default_fonts::HACK_REGULAR,
        )
        .context("Cannot write bundled Hack Regular font for FFmpeg")?;
    }
    scenes.append(&mut process, &mut next_input, &mut graph, &mut background);
    let scene_motion = scenes.motion_source(timeline);
    if let Some(source) = scene_motion {
        source.append(&mut process, &mut next_input, &mut graph, &mut background);
    }
    let impact = timeline.active_impact_pulses();
    if let Some(label) = apply_impact_video_shifted(
        &mut graph,
        &background,
        &impact,
        &timeline.impact_flash_offsets,
        fps,
        total_frames,
    ) {
        background = label;
    }
    let chroma = timeline.active_impact_chroma();
    if let Some(label) = apply_impact_chroma(&mut graph, &background, &chroma, fps, total_frames) {
        background = label;
    }
    if let Some(plan) = &impact_x {
        background = plan.append(&mut graph, &background);
    }
    for (i, title) in timeline.titles.iter().enumerate() {
        check_cancel(cancel)?;
        // User text is only data in a UTF-8 file. It cannot alter the graph,
        // be treated as a drawtext expansion, or trigger file access.
        let name = format!("title-{i:04}.txt");
        fs::write(workspace.path().join(&name), &title.text)
            .context("Cannot write temporary UTF-8 title")?;
        let start = frame(title.start_ms, fps);
        let end = frame(title.end_ms, fps).max(start + 1);
        let fontsize = (title.size * height as f32).round().max(1.0) as u32;
        let x = (title.x * width as f32).round() as u32;
        let y = (title.y * height as f32).round() as u32;
        let [r, g, b] = title.color;
        let style = timeline.title_style(title.id);
        let font = match style.font {
            TitleFont::Sans => FONT_FILE,
            TitleFont::Mono => MONO_FONT_FILE,
        };
        let [dr, dg, db] = style.decoration_color;
        let (x, y, decoration) = match style.decoration {
            TitleDecoration::None => (
                format!("min({x},max(w-tw,0))"),
                format!("min({y},max(h-th,0))"),
                // Preserve the exact old title rendering for migrated projects.
                "borderw=1:bordercolor=black@0.65".to_owned(),
            ),
            TitleDecoration::Box | TitleDecoration::Outline => {
                let (padding, decoration) = if style.decoration == TitleDecoration::Box {
                    let padding = (fontsize / 5).clamp(2, 20);
                    (
                        padding,
                        format!("box=1:boxborderw={padding}:boxcolor=0x{dr:02x}{dg:02x}{db:02x}"),
                    )
                } else {
                    let padding = (fontsize / 10).clamp(1, 12);
                    (
                        padding,
                        format!("borderw={padding}:bordercolor=0x{dr:02x}{dg:02x}{db:02x}"),
                    )
                };
                (
                    format!("clip({x},{padding},max(w-tw-{padding},{padding}))"),
                    format!("clip({y},{padding},max(h-th-{padding},{padding}))"),
                    decoration,
                )
            }
        };
        let output = format!("title{i}");
        graph.push(format!(
            "[{background}]drawtext=fontfile={font}:textfile={name}:expansion=none:fontsize={fontsize}:\
             fontcolor=0x{r:02x}{g:02x}{b:02x}:x='{x}':y='{y}':\
             {decoration}:enable='gte(t*{fps},{start}-0.25)*lt(t*{fps},{end}-0.25)'[{output}]"
        ));
        background = output;
    }
    if let Some(plan) = caption_plan {
        plan.append(workspace.path(), fps, &mut background, &mut graph, cancel)?;
    }

    let proved_freeze_color = freeze_color.filter(|_| freeze_color_activated);
    if stabilized {
        graph.push(format!("[{background}]format=yuv420p[video]"));
    } else if let Some(qualified) = &proved_freeze_color {
        // Metadata only: the final pixel sampling and clock are already set.
        let labels = match qualified.route {
            FreezeColorRoute::DryFirstMatrixOnly => "setparams=colorspace=bt709",
            FreezeColorRoute::RequireEffectiveFirst | FreezeColorRoute::RequireEffectiveFirstFollow => {
                "setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709,setsar=1"
            }
        };
        graph.push(format!(
            "[{background}]format=yuv420p,{timebase},{labels}[video]"
        ));
    } else {
        graph.push(format!("[{background}]format=yuv420p,{timebase}[video]"));
    }
    let bed = silence(total_samples);
    if mixes.is_empty() {
        graph.push(format!("{bed}[audio]"));
    } else {
        graph.push(format!("{bed}[bed]"));
        // Maintain the exact old label/graph for projects without a gated duck.
        let mut impact_graph = Vec::new();
        let impact_audio = apply_impact_audio_shifted(
            &mut impact_graph,
            "impact_input",
            &impact,
            &timeline.impact_duck_offsets,
            total_samples,
        );
        let mixed_label = if impact_audio.is_some() {
            "impact_input"
        } else {
            "audio"
        };
        graph.push(format!(
            "[bed]{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0,\
             alimiter=limit=0.98:level=0:latency=1,asettb=expr=1/{RATE},asetpts=N[{mixed_label}]",
            mixes.concat(),
            mixes.len() + 1,
        ));
        if let Some(label) = impact_audio {
            graph.extend(impact_graph);
            graph.push(format!("[{label}]anull[audio]"));
        }
    }

    fs::write(workspace.path().join(GRAPH_FILE), graph.join(";\n"))
        .context("Cannot write FFmpeg composition graph")?;
    let audio_rate_value = format!("{}k", settings.audio_kbps);
    let output_process = |graph_option: &str| {
        let mut render = command(tools.ffmpeg());
        render
            .current_dir(workspace.path())
            .args(process.get_args());
        render.args([
            graph_option,
            GRAPH_FILE,
            "-map",
            "[video]",
            "-map",
            "[audio]",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-c:v",
            "libx264",
            "-preset",
            "fast",
        ]);
        settings.video_rate.apply(&mut render);
        render
            .args([
                "-pix_fmt",
                "yuv420p",
                "-threads:v",
                "4",
                "-fps_mode",
                "cfr",
                "-video_track_timescale",
                &fps.to_string(),
                "-movie_timescale",
                &movie_timescale(fps).to_string(),
                "-c:a",
                "aac",
                "-b:a",
                &audio_rate_value,
                "-movflags",
                "+faststart",
                "-abort_on",
                "empty_output_stream",
                "-f",
                "mp4",
            ])
            .arg(pending_path);
        render
    };
    let mut render = output_process("-/filter_complex");
    // Filters and text are in private sidecar files rather than the command
    // line, but very many long source paths could still hit CreateProcessW.
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units = render
            .get_args()
            .map(|arg| arg.encode_wide().count() * 2 + 3)
            .sum::<usize>();
        ensure!(
            units < 30_000,
            "Windows command line limit: reduce the number or length of the source paths"
        );
    }

    let total_us = total_frames as f64 * 1_000_000.0 / fps as f64;
    let mut progress = |us| {
        let fraction = (us as f64 / total_us).clamp(0.0, 1.0) as f32;
        report(prep_share + (1.0 - prep_share) * fraction);
    };
    if let Some(proxies) = proxies.as_deref() {
        proxies.check_current()?;
    }
    let mut launch = |render: &mut Command| {
        if let Some((_, witness)) = &stabilization {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        if let Some(witness) = &proved_reverse24 {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        if let Some(witness) = &proved_vector709 {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        if let Some(qualified) = &proved_freeze_color {
            check_cancel(cancel)?;
            qualified.witness.revalidate()?;
        }
        if let Some((_, witness)) = &pinned_original {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        if let Some(witness) = &hold_witness {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        if let Some(witness) = &impact_x_witness {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        matte_sources.revalidate(cancel)?;
        graph_seams.check_motion_sources(timeline, cancel)?;
        temporal_follow.check_sources(cancel)?;
        if let Some(reverse) = &reverse_plan {
            reverse.revalidate()?;
        }
        for source in &native_sources {
            check_cancel(cancel)?;
            source.revalidate()?;
        }
        if let Some(source) = &conformed_first {
            check_cancel(cancel)?;
            source.revalidate()?;
            if let Some((_, audio)) = &pitched_first {
                audio.revalidate_for(&timeline.base.clips[0].media, source)?;
            }
        }
        if let Some((_, plan)) = &lut_plan {
            plan.revalidate(cancel)?;
        }
        if let Some(plan) = &chroma_plan {
            check_cancel(cancel)?;
            plan.revalidate()?;
        }
        if let Some((_, witness)) = &a1_gain {
            check_cancel(cancel)?;
            witness.revalidate()?;
        }
        if let Some((_, prepared)) = &a1_bell {
            check_cancel(cancel)?;
            prepared.revalidate()?;
        }
        if let Some((_, prepared)) = &a1_compressor {
            check_cancel(cancel)?;
            prepared.revalidate()?;
        }
        if let Some((_, prepared)) = &a1_chain {
            check_cancel(cancel)?;
            prepared.revalidate()?;
        }
        if let Some(source) = scene_motion {
            scene3d_stream::run(render, source, cancel, &mut progress)
        } else {
            run_process(render, cancel, &mut progress)
        }
    };
    match launch(&mut render) {
        Err(error) if old_graph_option_required(&error) => {
            // Older FFmpeg did not support loading arbitrary option values
            // from files; new FFmpeg releases removed the old script option.
            // Retry only for the precise CLI parser failure, not a bad render.
            launch(&mut output_process("-filter_complex_script"))?;
        }
        result => result?,
    }
    check_cancel(cancel)?;
    fs::OpenOptions::new()
        .write(true)
        .open(pending_path)?
        .sync_all()
        .context("Cannot flush composed MP4")?;
    check_cancel(cancel)?;
    if let Some((_, witness)) = &pinned_original {
        witness.revalidate()?;
    }
    if let Some(witness) = &hold_witness {
        witness.revalidate()?;
    }
    if let Some(witness) = &impact_x_witness {
        witness.revalidate()?;
    }
    if let Some(proxies) = proxies.as_deref() {
        proxies.check_current()?;
    }
    for source in &native_sources {
        check_cancel(cancel)?;
        source.revalidate()?;
    }
    if let Some(source) = &conformed_first {
        check_cancel(cancel)?;
        source.revalidate()?;
        if let Some((_, audio)) = &pitched_first {
            audio.revalidate_for(&timeline.base.clips[0].media, source)?;
        }
    }
    graph_seams.check_motion_sources(timeline, cancel)?;
    temporal_follow.check_sources(cancel)?;
    matte_sources.revalidate(cancel)?;
    if let Some(reverse) = &reverse_plan {
        reverse.revalidate()?;
    }
    if let Some((_, plan)) = &lut_plan {
        plan.revalidate(cancel)?;
    }
    if let Some(plan) = &chroma_plan {
        check_cancel(cancel)?;
        plan.revalidate()?;
    }
    if let Some((_, witness)) = &a1_gain {
        check_cancel(cancel)?;
        witness.revalidate()?;
    }
    if let Some((_, prepared)) = &a1_bell {
        check_cancel(cancel)?;
        prepared.revalidate()?;
    }
    if let Some((_, prepared)) = &a1_compressor {
        check_cancel(cancel)?;
        prepared.revalidate()?;
    }
    if let Some((_, prepared)) = &a1_chain {
        check_cancel(cancel)?;
        prepared.revalidate()?;
    }
    check_cancel(cancel)?;
    if let Some(witness) = &proved_vector709 {
        witness.revalidate()?;
        check_cancel(cancel)?;
    }
    if let Some(witness) = &proved_reverse24 {
        witness.revalidate()?;
        check_cancel(cancel)?;
    }
    if let Some((_, witness)) = &stabilization {
        witness.revalidate()?;
        check_cancel(cancel)?;
    }
    if let Some(qualified) = &proved_freeze_color {
        qualified.witness.revalidate()?;
        check_cancel(cancel)?;
    }
    pending
        .persist_noclobber(&out)
        .with_context(|| format!("Cannot publish MP4 without replacing {}", out.display()))?;
    on_progress(1.0);
    Ok(stabilization.map(|(_, witness)| witness))
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Render canceled");
    Ok(())
}

fn old_graph_option_required(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}");
    message.contains("Unrecognized option '/filter_complex'")
        || message.contains("Option /filter_complex not found")
}

fn run_process(
    process: &mut Command,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    check_cancel(cancel)?;
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Cannot start FFmpeg composition")?;
    let mut stderr = child
        .stderr
        .take()
        .context("FFmpeg stderr pipe unavailable")?;
    let stdout = child
        .stdout
        .take()
        .context("FFmpeg progress pipe unavailable")?;
    let logs = match thread::Builder::new()
        .name("kadrs-compose-log".into())
        .spawn(move || {
            let mut tail = VecDeque::new();
            let mut buf = [0; 4096];
            loop {
                let bytes = stderr.read(&mut buf)?;
                if bytes == 0 {
                    break;
                }
                drop(tail.drain(..(tail.len() + bytes).saturating_sub(24 * 1024)));
                tail.extend(&buf[..bytes]);
            }
            Ok::<Vec<u8>, std::io::Error>(tail.into_iter().collect())
        }) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("Cannot create FFmpeg log reader");
        }
    };
    let (progress_tx, progress_rx) = mpsc::channel();
    let progress_reader = match thread::Builder::new()
        .name("kadrs-compose-progress".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if let Some(us) = line?
                    .strip_prefix("out_time_us=")
                    .and_then(|s| s.parse().ok())
                {
                    if progress_tx.send(us).is_err() {
                        break;
                    }
                }
            }
            Ok::<(), std::io::Error>(())
        }) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = logs.join();
            return Err(error).context("Cannot create FFmpeg progress reader");
        }
    };

    let deadline = Duration::from_millis(40);
    let status = loop {
        if let Err(error) = check_cancel(cancel) {
            let _ = child.kill();
            let _ = child.wait();
            break Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(anyhow::Error::from(error).context("Cannot wait for FFmpeg"));
            }
        }
        match progress_rx.recv_timeout(deadline) {
            Ok(us) => progress(us),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(deadline),
        }
    };

    let read = progress_reader.join();
    let logs = logs.join();
    let status = status?;
    check_cancel(cancel)?;
    read.map_err(|_| anyhow::anyhow!("FFmpeg progress reader failed"))?
        .context("Cannot read FFmpeg progress")?;
    for us in progress_rx.try_iter() {
        check_cancel(cancel)?;
        progress(us);
    }
    let logs = logs.map_err(|_| anyhow::anyhow!("FFmpeg log reader failed"))??;
    if !status.success() {
        let log = String::from_utf8_lossy(&logs);
        bail!("FFmpeg composition exited with {status}: {}", log.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_count_uses_cumulative_frame_clock() {
        assert_eq!(samples(58, 29), 96_000);
        assert_eq!(fps_time(29, 29), "1.000000");
        assert_eq!(movie_timescale(29), 1_392_000);
        assert_eq!(frame(250, 20), 5);
    }

    #[test]
    fn source_paced_affine_retains_authored_transform_clock_and_conservative_pad() {
        use crate::motion_dna::{
            MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
            MotionSourceClock, SimilaritySample,
        };
        use crate::transform::TransformKey;

        let binding = MotionBinding {
            profile: MotionProfile {
                samples: [0, 53, 363]
                    .into_iter()
                    .map(|at_ms| MotionSample {
                        at_ms,
                        x: 0.0,
                        y: 0.0,
                        confidence: 1.0,
                        quality: if at_ms == 0 {
                            MotionQuality::Anchor
                        } else {
                            MotionQuality::Measured
                        },
                    })
                    .collect(),
                similarity: Some(MotionSimilarity {
                    samples: [(0.0, 0.0), (0.25, 16.0), (0.5, 25.0)]
                        .into_iter()
                        .map(|(log2_zoom, roll_deg)| SimilaritySample {
                            log2_zoom,
                            roll_deg,
                        })
                        .collect(),
                    translation_enabled: false,
                    zoom_enabled: true,
                    roll_enabled: true,
                    source_clock: Some(MotionSourceClock {
                        time_base_num: 1,
                        time_base_den: 1_000,
                        first_pts: 95,
                        ticks: vec![0, 53, 363],
                    }),
                }),
            },
            strength: 1.0,
        };
        let authored = TransformFx {
            keys: vec![
                TransformKey {
                    scale: 0.9,
                    rotation_deg: -10.0,
                    ..TransformKey::default()
                },
                TransformKey {
                    at_ms: 170,
                    scale: 1.12,
                    rotation_deg: 6.0,
                    ..TransformKey::default()
                },
            ],
        };
        assert!(SimilarityGeometry::new(&binding, 1).is_none());
        let motion = SimilarityGeometry::new(&binding, 12).unwrap();
        let ticks = motion_dna_transfer::source_elapsed_ticks_expr(&binding, "(on-1)", 60).unwrap();
        let (legacy, old_work) =
            similarity_affine_filter(&motion, Some(&authored), 96, 64, 60, 12, None).unwrap();
        let (source, new_work) =
            similarity_affine_filter(&motion, Some(&authored), 96, 64, 60, 12, Some(&ticks))
                .unwrap();
        assert_eq!(
            (source.pad_x, source.pad_y, new_work),
            (legacy.pad_x, legacy.pad_y, old_work)
        );
        let fit_clock = "clip((on-1)/11,0,1)";
        assert!(legacy.filter.contains(fit_clock));
        assert!(!source.filter.contains(fit_clock));
        assert!(source.filter.contains(ticks.as_str()));
        for axis in 0..2 {
            let unchanged = authored.component_expr(axis, "(on-1)/60");
            assert!(legacy.filter.contains(unchanged.as_str()));
            assert!(source.filter.contains(unchanged.as_str()));
        }
    }

    #[test]
    fn temporal_impact_review_uses_actual_spans_instead_of_rounding_authored_milliseconds() {
        use crate::impact::ImpactPulse;
        use crate::model::Media;
        use crate::temporal_brush::{BrushPoint, TemporalMode};
        use crate::temporal_impact::TemporalImpactBinding;

        for fps in [24, 29, 30, 60, 120] {
            let mut cut = Timeline::default();
            cut.base.fps = fps;
            let root = tempfile::tempdir().unwrap();
            for name in ["short.mp4", "painted.mp4"] {
                cut.append_video(Media {
                    path: root.path().join(name),
                    duration_ms: 1_500,
                    has_audio: false,
                })
                .unwrap();
            }
            let clip = cut.base.clips[1].id;
            cut.trim_video(0, 0, 1).unwrap();
            cut.trim_video(1, 125, 1_125).unwrap();
            cut.set_gap_before(clip, 1).unwrap();
            cut.set_temporal_strokes(
                clip,
                vec![TemporalStroke {
                    id: 77,
                    start_ms: 125,
                    end_ms: 525,
                    mode: TemporalMode::Freeze { anchor_ms: 125 },
                    points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                    radius: 0.15,
                    feather: 0.3,
                    strength: 1.0,
                }],
            )
            .unwrap();
            let mut marker = ImpactPulse {
                id: 19,
                peak_sample: 3 * RATE / u64::from(fps),
                attack_samples: 1,
                hold_samples: 0,
                decay_samples: 1,
                intensity: 1.0,
                flash: 0.0,
                duck: 0.0,
            };
            cut.set_impact_pulses(vec![marker]).unwrap();
            cut.set_temporal_impact(
                clip,
                77,
                Some(TemporalImpactBinding {
                    pulse_id: 19,
                    amount_permille: 1000,
                }),
            )
            .unwrap();
            // The one-ms first clip and the one-ms gap each reserve one
            // actual frame; simply rounding 2ms would give frame 0.
            assert_eq!(cut.video_spans()[1].start_ms, 2);
            assert_eq!(base_spans(&cut)[1].start, 2);
            assert_eq!(temporal_impact_review_frame(&cut, clip, 77), Some(3));
            marker.peak_sample = RATE / u64::from(fps);
            cut.set_impact_pulses(vec![marker]).unwrap();
            assert_eq!(temporal_impact_review_frame(&cut, clip, 77), None);
        }
    }

    #[test]
    fn cancellation_cleans_partial_output() {
        let Ok(tools) = MediaTools::discover() else {
            // Build-only environments may not have FFmpeg installed.
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("canceled.mp4");
        let mut timeline = Timeline::default();
        timeline.base.width = 352;
        timeline.base.height = 198;
        timeline.base.fps = 30;
        timeline.titles.push(crate::timeline::Title {
            id: 1,
            text: "Не публиковать".to_owned(),
            start_ms: 0,
            end_ms: 60_000,
            x: 0.1,
            y: 0.1,
            size: 0.15,
            color: [255; 3],
        });

        let cancel = AtomicBool::new(false);
        let mut saw_progress = false;
        let err = render_cancelable(&tools, &timeline, &out, &cancel, |progress| {
            assert_ne!(progress, 1.0, "Cancellation must not report completion");
            if progress > 0.0 {
                saw_progress = true;
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();

        assert!(saw_progress, "{err:#}");
        assert_eq!(err.to_string(), "Render canceled");
        assert!(!out.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn high_rate_preflight_needs_whole_original_aligned_first_span_at_both_60fps_clocks(
    ) -> Result<()> {
        for (rate, speed) in [(144_u32, 60.0_f32 / 144.0), (240, 0.25)] {
            let mut cut = Timeline::default();
            cut.base.fps = 60;
            let source = crate::model::Media {
                path: std::env::temp_dir().join("nominal high-rate original.mp4"),
                duration_ms: 2_000,
                has_audio: true,
            };
            let first = cut.append_video(source.clone())?;
            let later = cut.append_video(source)?;
            cut.set_primary_retime(first, Retime::Forward { speed })?;
            let pictures = 2 * u64::from(rate);
            let accepted = |cut: &Timeline, authored_fps| {
                high_rate_candidate(cut, base_spans(cut).first(), authored_fps)
            };
            assert_eq!(
                accepted(&cut, 60),
                None,
                "audible source uses ordinary retime"
            );
            cut.base.clips[0].volume = 0.0;
            assert_eq!(accepted(&cut, 60), Some((rate, pictures)));
            cut.base.clips[0].volume = 1.0;
            cut.base.clips[0].media.has_audio = false;
            assert_eq!(accepted(&cut, 60), Some((rate, pictures)));
            cut.base.clips[0].media.has_audio = true;
            cut.base.clips[0].volume = f32::MIN_POSITIVE;
            assert_eq!(accepted(&cut, 60), None, "quiet is not explicitly muted");
            cut.base.clips[0].volume = 0.0;
            assert_eq!(accepted(&cut, 120), None);
            cut.base.fps = 120;
            assert_eq!(accepted(&cut, 60), None);
            cut.base.fps = 60;

            cut.set_gap_before(first, 50)?;
            assert_eq!(base_spans(&cut)[0].start, 3);
            assert_eq!(accepted(&cut, 60), Some((rate, pictures)));
            cut.set_gap_before(first, 51)?;
            assert_eq!(accepted(&cut, 60), None, "nearest frame is not exact");
            cut.set_gap_before(first, 0)?;

            cut.base.clips[0].in_ms = 1;
            assert_eq!(accepted(&cut, 60), None);
            cut.base.clips[0].in_ms = 0;
            cut.base.clips[0].out_ms = 1_999;
            assert_eq!(accepted(&cut, 60), None);
            cut.base.clips[0].media.duration_ms = 1_999;
            assert_eq!(accepted(&cut, 60), None, "whole file, not whole seconds");
            cut.base.clips[0].media.duration_ms = 2_000;
            cut.base.clips[0].out_ms = 2_000;
            cut.base.clips[0].blur_frames = 2;
            assert_eq!(accepted(&cut, 60), None);
            cut.base.clips[0].blur_frames = 0;
            let close = f32::from_bits(speed.to_bits() + 1);
            cut.set_primary_retime(first, Retime::Forward { speed: close })?;
            assert_eq!(accepted(&cut, 60), None, "no approximate retime match");
            cut.set_primary_retime(first, Retime::default())?;
            cut.set_primary_retime(later, Retime::Forward { speed })?;
            assert_eq!(accepted(&cut, 60), None, "only the first V1 segment");
        }
        Ok(())
    }

    #[test]
    fn pitch_preserving_tempo_is_factored_below_filter_limits() {
        assert_eq!(atempo(0.25), ",atempo=0.5,atempo=0.5");
        assert_eq!(atempo(4.0), ",atempo=2,atempo=2");
        assert_eq!(atempo(1.0), "");
        assert_eq!(atempo(1.5), ",atempo=1.5");
    }

    #[test]
    fn reverse_cfr_bound_includes_source_and_retimed_samples() {
        assert_eq!(reverse_clock(999, 4.0, 29), (116, 116));
        assert_eq!(reverse_clock(999, 0.25, 29), (29, 29));
    }

    #[test]
    fn rejects_source_and_output_reverse_budget_before_decode() {
        let mut timeline = Timeline::default();
        timeline.base.width = 1920;
        timeline.base.height = 1080;
        timeline.base.fps = 30;
        let id = timeline
            .append_video(crate::model::Media {
                path: std::env::current_dir().unwrap().join("not-opened.mp4"),
                duration_ms: 4_000,
                has_audio: false,
            })
            .unwrap();
        timeline
            .primary_retimes
            .insert(id, Retime::Reverse { speed: 4.0 });
        let error = reverse_budget(&timeline, &base_spans(&timeline)).unwrap_err();
        assert!(error
            .to_string()
            .contains("240 million normalized pixel-frames"));

        // The small source decode fits, but the slowed result overflows it.
        timeline.base.clips[0].out_ms = 1_100;
        timeline
            .primary_retimes
            .insert(id, Retime::Reverse { speed: 0.25 });
        let error = reverse_budget(&timeline, &base_spans(&timeline)).unwrap_err();
        assert!(error
            .to_string()
            .contains("240 million normalized pixel-frames"));

        timeline.base.width = 160;
        timeline.base.height = 90;
        reverse_budget(&timeline, &base_spans(&timeline)).unwrap();
    }

    #[test]
    fn budget_counts_only_projective_overlap_frames() {
        let timeline = Timeline::default();
        let initial = BaseSpan {
            start: 0,
            end: 100,
            incoming: 0,
            transition: None,
        };
        let legacy = BaseSpan {
            start: 0,
            end: 120,
            incoming: 118,
            transition: Some(TransitionKind::Dissolve),
        };
        let below = BaseSpan {
            start: 1,
            end: 117,
            incoming: 115,
            transition: Some(TransitionKind::PerspectiveFlip),
        };
        let above = BaseSpan {
            incoming: 116,
            ..below
        };
        projective_budget(&timeline, &[initial, legacy, below]).unwrap();
        let error = projective_budget(&timeline, &[initial, legacy, above]).unwrap_err();
        assert!(error.to_string().contains("240 million pixel-frame"));
    }

    #[test]
    fn graph_resource_budget_precedes_source_and_output_side_effects() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for export tests");
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("keep.mp4");
        fs::write(&output, b"preserve exactly").unwrap();
        let mut timeline = Timeline::default();
        timeline.base.width = 3_840;
        timeline.base.height = 2_160;
        timeline.base.fps = 120;
        let media = crate::model::Media {
            path: dir.path().join("source not opened.mp4"),
            duration_ms: 3_000,
            has_audio: false,
        };
        let left = timeline.append_video(media.clone()).unwrap();
        timeline.append_video(media).unwrap();
        let preset = crate::foundation::graph::TransitionPreset::iris();
        timeline.set_transition_graph(left, 500, preset).unwrap();

        // The rejected export doesn't probe media, create a workspace, or
        // change a preexisting destination. This also covers output overrides.
        for existing in [true, false] {
            let target = if existing {
                output.clone()
            } else {
                dir.path().join("not published.mp4")
            };
            let settings = ExportSettings::from_timeline(&timeline);
            let error = render_with_settings(&tools, &timeline, &target, &settings, |_| {
                panic!("Must reject before reporting render progress")
            })
            .unwrap_err();
            assert!(
                error.to_string().contains("240 million pixel-frame"),
                "{error:#}"
            );
            assert_eq!(fs::read(&output).unwrap(), b"preserve exactly");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalidated_selected_proxy_discards_attempt_and_retries_original_once() {
        use crate::proxy_cache::{ProxyCache, ProxySize};

        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for export tests");
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("Original for proxy invalidation.mp4");
        let make = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=960x540:r=24:d=0.75,setsar=1,format=yuv420p",
                "-an",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-preset",
                "ultrafast",
                "-video_track_timescale",
                "24000",
            ])
            .arg(&original)
            .output()
            .unwrap();
        assert!(
            make.status.success(),
            "{}",
            String::from_utf8_lossy(&make.stderr)
        );

        let mut timeline = Timeline::default();
        timeline.base.width = 320;
        timeline.base.height = 180;
        timeline.base.fps = 24;
        let media = tools.probe(&original).unwrap();
        let source = media.path.clone();
        timeline.append_video(media).unwrap();

        let cancel = AtomicBool::new(false);
        let cache = ProxyCache::new().unwrap();
        let entry = cache
            .generate(&tools, &source, ProxySize::P360, &cancel, |_| {})
            .unwrap();
        let proxy_path = entry.path().to_path_buf();
        let entries = BTreeMap::from([(source.clone(), entry)]);
        let reference = dir.path().join("reference original draft.mp4");
        render_cancelable(&tools, &timeline, &reference, &cancel, |_| {}).unwrap();
        let attempt = dir.path().join("retry original draft.mp4");
        let mut cleared = false;
        let mut starts = 0;
        let mut ends = 0;
        let selected =
            render_draft_proxies(&tools, &timeline, &attempt, &entries, &cancel, |progress| {
                if progress == 0.0 {
                    starts += 1;
                } else if progress == 1.0 {
                    ends += 1;
                } else if !cleared {
                    assert!(!attempt.exists(), "first attempt must remain private");
                    fs::remove_file(&proxy_path).unwrap();
                    cleared = true;
                }
            })
            .unwrap();
        assert!(cleared);
        assert!(
            selected.is_empty(),
            "the discarded path cannot be reported used"
        );
        assert_eq!((starts, ends), (2, 1));
        assert_eq!(fs::read(&attempt).unwrap(), fs::read(&reference).unwrap());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn separate_linked_audio_seeks_count_toward_preflight_input_budget() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for export tests");
        let dir = tempfile::tempdir().unwrap();
        let unavailable = crate::model::Media {
            path: dir.path().join("deliberately not opened.mp4"),
            duration_ms: 5_000,
            has_audio: true,
        };
        let mut timeline = Timeline::default();
        for _ in 0..MAX_INPUTS {
            timeline.append_video(unavailable.clone()).unwrap();
        }
        let picture = &mut timeline.base.clips[0];
        picture.in_ms = 2_300;
        picture.out_ms = 3_300;
        let picture_id = picture.id;
        let audio_id = timeline.detach_source_audio(picture_id, 1, 1).unwrap();
        assert_eq!(detached_extra_inputs(&timeline), 0);
        timeline
            .update_detached_audio(audio_id, 2_400, 3_300, 0, 1.0)
            .unwrap();
        assert_eq!(detached_extra_inputs(&timeline), 1);

        let out = dir.path().join("not rendered.mp4");
        let err = render(&tools, &timeline, &out, |_| {
            panic!("reject before render progress")
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("separate extracted audio seeks"),
            "{err:#}"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        timeline
            .update_detached_audio(audio_id, 2_400, 3_300, 0, 0.0)
            .unwrap();
        assert_eq!(
            detached_extra_inputs(&timeline),
            0,
            "mute needs no extra input"
        );
    }

    #[test]
    fn actual_detachment_preserves_bytes_and_never_resurrects_a_muted_bad_stream() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for export tests");
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("Original for source audio detach.mp4");
        let make = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=128x72:r=29:d=0.5",
                "-f",
                "lavfi",
                "-i",
                "sine=f=613:r=48000:d=0.5",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
            ])
            .arg(&original)
            .output()
            .unwrap();
        assert!(
            make.status.success(),
            "{}",
            String::from_utf8_lossy(&make.stderr)
        );

        let mut timeline = Timeline::default();
        timeline.base.width = 128;
        timeline.base.height = 72;
        timeline.base.fps = 29;
        let media = tools.probe(&original).unwrap();
        let expected = tools.stream_indices(&media.path).unwrap().1.unwrap();
        let video = timeline.append_video(media).unwrap();

        let attached = dir.path().join("embedded.mp4");
        render(&tools, &timeline, &attached, |_| {}).unwrap();
        let lane = timeline.detach_source_audio(video, expected, 1).unwrap();
        let detached = dir.path().join("detached.mp4");
        render(&tools, &timeline, &detached, |_| {}).unwrap();
        assert_eq!(fs::read(&attached).unwrap(), fs::read(&detached).unwrap());
        timeline.restore_source_audio(lane).unwrap();

        let lane_id = timeline
            .detach_source_audio(video, expected + 1, 1)
            .unwrap();
        let lane = timeline
            .audio
            .iter()
            .find(|lane| lane.id == lane_id)
            .unwrap()
            .clone();
        let rejected = dir.path().join("must not publish.mp4");
        let error = render(&tools, &timeline, &rejected, |_| {}).unwrap_err();
        assert!(
            format!("{error:#}").contains("is no longer the selected source stream"),
            "{error:#}"
        );
        assert!(!rejected.exists());

        // A muted extracted lane is still detached even if its old stream
        // does not resolve; embedded audio must not become audible again.
        timeline
            .update_detached_audio(lane_id, lane.in_ms, lane.out_ms, lane.start_ms, 0.0)
            .unwrap();
        let silent = dir.path().join("muted.mp4");
        render(&tools, &timeline, &silent, |_| {}).unwrap();
        let decode = |path: &Path| {
            let process = command(tools.ffmpeg())
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(path)
                .args([
                    "-map",
                    "0:a:0",
                    "-c:a",
                    "pcm_s16le",
                    "-f",
                    "s16le",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(
                process.status.success(),
                "{}",
                String::from_utf8_lossy(&process.stderr)
            );
            assert!(!process.stdout.is_empty());
            process.stdout
        };
        assert!(decode(&attached).iter().any(|byte| *byte != 0));
        assert!(decode(&silent).iter().all(|byte| *byte == 0));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn track_matte_real_ffmpeg_stretches_gray_and_multiplies_existing_target_alpha() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Track Matte");
        const W: usize = 56;
        const H: usize = 40;
        const COLOR_BYTES: usize = W * H * 3 / 2;
        const FRAME_BYTES: usize = COLOR_BYTES + W * H;
        const TARGET: &str =
            "nullsrc=s=56x40:r=24:d=0.2,format=rgba,geq=r=199:g=67:b=25:a='48+85*gte(X,18)+65*gte(X,38)'";
        const DONOR: &str =
            "nullsrc=s=32x18:r=24:d=0.2,format=yuva444p,geq=lum='if(mod(N,2),235-110*gte(Y,6)-109*gte(Y,12),16+110*gte(Y,6)+109*gte(Y,12))':cb=83:cr=207:a=0,setparams=range=limited,setsar=3/2";
        // Same opacity/packed RGBA path as the ordinary static overlay.
        const TARGET_PREP: &str =
            "[0:v]format=rgba,colorchannelmixer=aa=0.75,format=yuva420p,setsar=1,settb=expr=1/24,setpts=N";
        let decode = |graph: &str, with_donor: bool| {
            let mut ffmpeg = command(tools.ffmpeg());
            ffmpeg.args([
                "-nostdin",
                "-v",
                "error",
                "-filter_complex_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                TARGET,
            ]);
            if with_donor {
                ffmpeg.args(["-f", "lavfi", "-i", DONOR]);
            }
            let run = ffmpeg
                .args([
                    "-filter_complex",
                    graph,
                    "-map",
                    "[layer0]",
                    "-c:v",
                    "rawvideo",
                    "-threads",
                    "1",
                    "-pix_fmt",
                    "yuva420p",
                    "-fps_mode",
                    "passthrough",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{}\n{graph}",
                String::from_utf8_lossy(&run.stderr)
            );
            assert_eq!(run.stdout.len(), 5 * FRAME_BYTES);
            run.stdout
        };
        let matte_target = TARGET_PREP.replace(",format=yuva420p", "");
        let baseline = decode(&format!("{TARGET_PREP},setpts=PTS+13[layer0]"), false);
        for (mode, strength, inverted) in [
            (TrackMatteMode::Luma, 1000, false),
            (TrackMatteMode::Luma, 333, false),
            (TrackMatteMode::LumaInverted, 500, true),
        ] {
            let mut graph = vec!["[1:v]settb=expr=1/24,setpts=N[matte_donor0]".to_owned()];
            append_track_matte(
                &mut graph,
                &matte_target,
                0,
                13,
                &TrackMatte {
                    target_id: 1,
                    donor_id: 2,
                    mode,
                    strength_per_mille: strength,
                },
            );
            let graded = decode(&graph.join(";"), true);
            for (i, (before, after)) in baseline
                .chunks_exact(FRAME_BYTES)
                .zip(graded.chunks_exact(FRAME_BYTES))
                .enumerate()
            {
                assert!(
                    after[..COLOR_BYTES] == before[..COLOR_BYTES],
                    "target color plane changed in frame {i}"
                );
                for (band, y) in [5, 20, 34].into_iter().enumerate() {
                    let luma = if i % 2 == 0 {
                        [16.0, 126.0, 235.0][band]
                    } else {
                        [235.0, 125.0, 16.0][band]
                    };
                    // Independent limited-Y to full gray at flat centers.
                    let gray = ((luma - 16.0) * (255.0_f64 / 219.0)).round() / 255.0;
                    let want_mask = if inverted { 1.0 - gray } else { gray };
                    for x in [6, 27, 49] {
                        let j = COLOR_BYTES + y * W + x;
                        let k = f64::from(strength) / 1000.0;
                        let expected =
                            (f64::from(before[j]) * ((1.0 - k) + k * want_mask)).round() as u8;
                        assert_eq!(
                            after[j], expected,
                            "frame {i} ({x},{y}), {strength}, inverted={inverted}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overlay_clamp_keeps_pixel_geometry_inside_canvas() {
        assert_eq!(
            overlay_geometry(320, 180, 0.50, 0.50, 0.25),
            (160, 90, 80, 90)
        );
        assert_eq!(overlay_geometry(320, 180, 1.0, 1.0, 1.0), (318, 178, 2, 2));
    }

    #[test]
    fn export_settings_preserve_120_native_ids_and_exact_mp4_pts_after_millisecond_container() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for export tests");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("native source.mkv");
        let destination = dir.path().join("custom-120.mp4");
        let make = command(tools.ffmpeg())
            .args([
                "-nostdin", "-hide_banner", "-v", "error", "-filter_threads", "1",
                "-f", "lavfi", "-i", "nullsrc=s=128x72:r=120:d=1,geq=lum='if(mod(floor(N/pow(2,floor(X/16))),2),200,40)':cb=128:cr=128",
                "-f", "lavfi", "-i", "sine=frequency=600:sample_rate=48000:d=1",
                "-c:v", "ffv1", "-threads:v", "1", "-pix_fmt", "yuv420p", "-c:a", "pcm_s16le",
            ])
            .arg(&source).output().unwrap();
        assert!(
            make.status.success(),
            "fixture: {}",
            String::from_utf8_lossy(&make.stderr)
        );

        let mut timeline = Timeline::default();
        timeline.base.width = 160;
        timeline.base.height = 90;
        timeline.base.fps = 30;
        timeline
            .append_video(tools.probe(&source).unwrap())
            .unwrap();
        let original = timeline.clone();
        let settings = crate::export_settings::ExportSettings {
            width: 128,
            height: 72,
            fps: 120,
            video_rate: crate::export_settings::VideoRate::TargetKbps(1000),
            audio_kbps: 384,
        };
        let mut progress = Vec::new();
        render_with_settings(&tools, &timeline, &destination, &settings, |value| {
            progress.push(value)
        })
        .unwrap();
        assert_eq!(timeline, original);
        assert_eq!(progress.first(), Some(&0.0));
        assert_eq!(progress.last(), Some(&1.0));
        assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));

        let near = tools
            .ffmpeg()
            .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
        let ffprobe = if near.is_file() {
            near
        } else {
            PathBuf::from("ffprobe")
        };
        let probe_output = command(&ffprobe)
            .args([
                "-v", "error", "-show_frames", "-show_streams", "-show_entries",
                "stream=codec_name,codec_type,width,height,time_base,avg_frame_rate,sample_rate,channels:frame=media_type,best_effort_timestamp",
                "-of", "json",
            ])
            .arg(&destination).output().unwrap();
        assert!(
            probe_output.status.success(),
            "ffprobe: {}",
            String::from_utf8_lossy(&probe_output.stderr)
        );
        let probe: serde_json::Value = serde_json::from_slice(&probe_output.stdout).unwrap();
        let streams = probe["streams"].as_array().unwrap();
        let video = streams
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        let audio = streams
            .iter()
            .find(|stream| stream["codec_type"] == "audio")
            .unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["width"], 128);
        assert_eq!(video["height"], 72);
        assert_eq!(video["avg_frame_rate"], "120/1");
        assert_eq!(video["time_base"], "1/120");
        assert_eq!(audio["codec_name"], "aac");
        assert_eq!(audio["sample_rate"], "48000");
        assert_eq!(audio["channels"], 2);
        let pts = probe["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|frame| frame["media_type"] == "video")
            .map(|frame| frame["best_effort_timestamp"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(pts, (0..120).collect::<Vec<_>>());

        let decoded = command(tools.ffmpeg())
            .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
            .arg(&destination)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-fps_mode",
                "passthrough",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "decode: {}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let frame_bytes = 128 * 72 * 3 / 2;
        assert_eq!(decoded.stdout.len(), frame_bytes * 120);
        let ids = decoded
            .stdout
            .chunks_exact(frame_bytes)
            .map(|frame| {
                (0..7)
                    .map(|bit| usize::from(frame[36 * 128 + bit * 16 + 8] >= 120) << bit)
                    .sum::<usize>()
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, (0..120).collect::<Vec<_>>());

        let canceled = dir.path().join("canceled-custom.mp4");
        let token = AtomicBool::new(true);
        assert!(render_with_settings_cancelable(
            &tools,
            &timeline,
            &canceled,
            &settings,
            &token,
            |_| panic!("canceled before progress"),
        )
        .is_err());
        assert!(!canceled.exists());
    }
}
