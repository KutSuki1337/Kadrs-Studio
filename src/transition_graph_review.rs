//! Detached physical stills for Transition Lab topology and beat-phase review.
//! The compositor alone produces the A/B pictures. Nothing here edits a
//! live timeline, changes a legacy operation, or persists proof state.

use crate::{
    compose::{
        canonical_program_frames, legacy_authoring_frame_span, motion_transition_overlap_frames,
    },
    foundation::{
        clock::FrameRate,
        graph::{
            GraphNodeKind, NodeId, TransitionPreset, GRAPH_VERSION, WEIGHT_COMBINE_GRAPH_VERSION,
        },
    },
    impact_catalog_draft::catalog_snapshot_digest,
    impact_preview::{render_graph_topology_stills, ImpactAbFrame},
    media::{checked_output_with_cancel, command, is_local, MediaTools},
    media_relink_source::{measure_relink_source_limited, RelinkWitness},
    model::Clip,
    precision_probe::authenticate_sdr_lut,
    timeline::{AudioClip, Timeline, TrackKind, TransitionKind},
    track_locks::authorize_edit,
    transition_graph_inspect::detached_blend_preset,
    transition_graph_wire::reachable_topology_differs,
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SOURCE_MS: u64 = 6_000;
const MAX_PROGRAM_MS: u64 = 12_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Scope {
    frames: u64,
    source_frames: [u64; 2],
    start: u64,
    overlap: u64,
    frame: u64,
}

/// A stopped Program frame at the same physical position for both sides.
/// The application must check this receipt against the live edit and exact
/// draft immediately before a single ordinary setter/history transaction.
pub struct GraphTopologyReview {
    pub frame: ImpactAbFrame,
    edit: String,
    seam: u64,
    duration_ms: u64,
    preset_bytes: Vec<u8>,
    sources: [RelinkWitness; 2],
}

impl GraphTopologyReview {
    /// Bounds-check before serialization; verify the exact live edit and
    /// exact draft, then only perform cheap live metadata checks. In
    /// particular, no rehashing or FFmpeg launch happens on the UI thread.
    pub fn revalidate_for(
        &self,
        before: &Timeline,
        seam: u64,
        duration_ms: u64,
        preset: &TransitionPreset,
    ) -> Result<()> {
        ensure!(
            seam == self.seam && duration_ms == self.duration_ms,
            "Стык или длительность изменились после сравнения проводов"
        );
        validate_graph_topology_review_scope(before, seam, duration_ms, preset)?;
        ensure!(
            snapshot_digest(before)? == self.edit,
            "Монтаж изменился после сравнения проводов; проверьте снова"
        );
        ensure!(
            preset_bytes(preset)? == self.preset_bytes,
            "Черновик проводов изменился после сравнения; проверьте снова"
        );
        revalidate_sources(&self.sources)
    }
}

/// Read-only stills from the actual Program and one intermediate Blend.
/// The inner wire receipt is intentionally private: inspecting a node never
/// grants authority to apply its temporary output or another draft.
pub struct GraphNodeInspection {
    node: NodeId,
    wire_receipt: GraphTopologyReview,
}

impl GraphNodeInspection {
    pub fn frame(&self) -> &ImpactAbFrame {
        &self.wire_receipt.frame
    }

    /// Recreate the virtual output from the current applied graph, then
    /// check the exact edit, temporary preset and both held originals.
    pub fn revalidate_for(
        &self,
        before: &Timeline,
        seam: u64,
        duration_ms: u64,
        node: NodeId,
    ) -> Result<()> {
        ensure!(
            node == self.node,
            "Выбранный узел изменился после проверки кадра"
        );
        let virtual_output = graph_node_inspection_preset(before, seam, node)?;
        self.wire_receipt
            .revalidate_for(before, seam, duration_ms, &virtual_output)
            .context("Кадр узла больше не соответствует текущему стыку")
    }

    /// Poll the two live file identities without hashing or decoding.
    /// Editor state is independently fenced by the requested selection,
    /// project/editor revision and job generation.
    pub fn revalidate_sources(&self) -> Result<()> {
        revalidate_sources(&self.wire_receipt.sources)
    }
}

/// Pure eligibility for inspecting a currently applied static graph.
/// Neither the graph's real output nor the live timeline is changed.
pub fn validate_graph_node_inspection_scope(
    before: &Timeline,
    seam: u64,
    duration_ms: u64,
    node: NodeId,
) -> Result<()> {
    let virtual_output = graph_node_inspection_preset(before, seam, node)?;
    validate_graph_topology_review_scope(before, seam, duration_ms, &virtual_output)
}

/// Inspect an applied intermediate Blend through the same bounded, real
/// compositor and exact seam frame used by topology review.
pub fn prepare_graph_node_inspection(
    tools: &MediaTools,
    before: &Timeline,
    seam: u64,
    duration_ms: u64,
    node: NodeId,
    cancel: &AtomicBool,
) -> Result<GraphNodeInspection> {
    check_cancel(cancel)?;
    let virtual_output = graph_node_inspection_preset(before, seam, node)?;
    let wire_receipt =
        prepare_graph_topology_review(tools, before, seam, duration_ms, &virtual_output, cancel)
            .context("Не удалось получить кадр выбранного узла")?;
    Ok(GraphNodeInspection { node, wire_receipt })
}

fn graph_node_inspection_preset(
    before: &Timeline,
    seam: u64,
    node: NodeId,
) -> Result<TransitionPreset> {
    // The pure helper bounds and validates this one preset before cloning.
    // The existing topology review separately validates the exact timeline,
    // original-media scope and installed-vs-virtual output difference.
    let saved = before
        .transition_graph(seam)
        .context("Для просмотра кадра нужен применённый граф стыка")?;
    detached_blend_preset(saved, node)
}

/// Pure narrow eligibility check for Transition Lab; media are not opened.
/// Existing inspector editing is purposely independent of this profile.
pub fn validate_graph_topology_authoring_scope(
    before: &Timeline,
    seam: u64,
    duration_ms: u64,
) -> Result<()> {
    check_scope(before, seam, duration_ms)?;
    validate_static(
        before
            .transition_graph(seam)
            .context("Нет сохранённого Graph")?,
    )
}

/// As well as the fixed seam scope, check the exact draft's authored
/// properties and one genuine reachable topology change without media I/O.
pub fn validate_graph_topology_review_scope(
    before: &Timeline,
    seam: u64,
    duration_ms: u64,
    preset: &TransitionPreset,
) -> Result<()> {
    check_scope(before, seam, duration_ms)?;
    validate_change(
        before
            .transition_graph(seam)
            .context("Нет сохранённого Graph")?,
        preset,
    )
}

pub fn prepare_graph_topology_review(
    tools: &MediaTools,
    before: &Timeline,
    seam: u64,
    duration_ms: u64,
    preset: &TransitionPreset,
    cancel: &AtomicBool,
) -> Result<GraphTopologyReview> {
    check_cancel(cancel)?;
    let scope = check_scope(before, seam, duration_ms)?;
    validate_change(
        before
            .transition_graph(seam)
            .context("Нет сохранённого Graph")?,
        preset,
    )?;
    let edit = snapshot_digest(before)?;
    before.validate()?;
    let preset_bytes = preset_bytes(preset)?;
    let mut after = before.clone();
    after.set_transition_graph(seam, duration_ms, preset.clone())?;
    after.validate()?;
    authorize_edit(before, &after)?;
    ensure!(
        check_scope(&after, seam, duration_ms)? == scope,
        "Перекрытие или физический такт Program изменились в черновике"
    );
    // Verify that the ordinary setter did not rewrite or repair an unrelated
    // value. This excludes hidden changes even when they compare equal as f32.
    let original = before
        .transition_graph(seam)
        .context("Нет сохранённого Graph")?;
    let mut restored = after.clone();
    restored.transition_graphs.insert(seam, original.clone());
    ensure!(
        &restored == before && snapshot_digest(&restored)? == edit,
        "При сравнении можно изменить только граф выбранного стыка"
    );
    drop(restored);

    let [a, b] = before.base.clips.as_slice() else {
        bail!("Нет двух исходников A/B для сравнения проводов");
    };
    let rate = FrameRate::new(before.base.fps, 1)?;
    let dimensions = (before.base.width, before.base.height);
    let sources = [
        prove_original(tools, a, rate, scope.source_frames[0], dimensions, cancel)
            .context("Не удалось подтвердить физический оригинал A")?,
        prove_original(tools, b, rate, scope.source_frames[1], dimensions, cancel)
            .context("Не удалось подтвердить физический оригинал B")?,
    ];
    let check = || revalidate_sources(&sources);
    check()?;
    require_distinct(&sources)?;
    check()?;
    let frame = render_graph_topology_stills(
        tools,
        before,
        &after,
        scope.frame,
        scope.frames,
        cancel,
        check,
    )
    .context("Не удалось сравнить сохранённые и черновые провода на реальном кадре Program")?;
    let bytes = 4 * (dimensions.0 * dimensions.1) as usize;
    ensure!(
        (frame.width, frame.height) == dimensions
            && frame.fps == before.base.fps
            && frame.frame == scope.frame
            && frame.before.len() == bytes
            && frame.after.len() == bytes,
        "Кадры сравнения расходятся с исходным растром или физическим тактом Program"
    );
    let review = GraphTopologyReview {
        frame,
        edit,
        seam,
        duration_ms,
        preset_bytes,
        sources,
    };
    review.revalidate_for(before, seam, duration_ms, preset)?;
    check_cancel(cancel)?;
    Ok(review)
}

/// Physical bounds shared with the marker planner. `start` and `overlap`
/// are absolute start and length on the ordinary, authored Program grid.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct BeatPhasePhysicalScope {
    pub(crate) frames: u64,
    pub(crate) start: u64,
    pub(crate) overlap: u64,
}

/// The renderer receipt is detached from the edit; the beat planner also
/// checks its exact snapshots and authored marker before a possible Apply.
pub(crate) struct BeatPhaseFrameProof {
    pub(crate) frame: ImpactAbFrame,
    sources: [RelinkWitness; 2],
    a1: Option<RelinkWitness>,
}

impl BeatPhaseFrameProof {
    /// Cheap held-file checks; no repeated hash, probe, or decode on Apply.
    pub(crate) fn revalidate_sources(&self) -> Result<()> {
        revalidate_beat_phase_sources(&self.sources, self.a1.as_ref())
    }
}

pub(crate) fn beat_phase_physical_scope(
    t: &Timeline,
    seam: u64,
    duration_ms: u64,
) -> Result<BeatPhasePhysicalScope> {
    let (scope, _) = beat_phase_scope(t, seam, duration_ms)?;
    Ok(BeatPhasePhysicalScope {
        frames: scope.frames,
        start: scope.start,
        overlap: scope.overlap,
    })
}

/// Compare the authorized before/candidate pairs via the same two stock
/// configured bakes as Wire Review, at the exact requested Program ordinal.
pub(crate) fn prove_beat_phase_frames(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    seam: u64,
    duration_ms: u64,
    frame: u64,
    cancel: &AtomicBool,
) -> Result<BeatPhaseFrameProof> {
    check_cancel(cancel)?;
    let (scope, a1) = beat_phase_scope(before, seam, duration_ms)?;
    let (after_scope, after_a1) = beat_phase_scope(after, seam, duration_ms)?;
    ensure!(
        scope == after_scope
            && (scope.start + 1..scope.start + scope.overlap).contains(&frame)
            && before.base == after.base
            && a1 == after_a1
            && a1.zip(after_a1).is_none_or(|(a, b)| {
                a.path.as_os_str() == b.path.as_os_str() && a.gain.to_bits() == b.gain.to_bits()
            })
            && before.audio_tracks == after.audio_tracks,
        "Сравнение ритма требует тот же физический кадр, клипы A/B и неизменный A1"
    );
    before.validate()?;
    after.validate()?;

    let [a, b] = before.base.clips.as_slice() else {
        bail!("Нет двух исходников A/B для ритмического стыка");
    };
    ensure!(
        before
            .base
            .clips
            .iter()
            .zip(&after.base.clips)
            .all(
                |(a, b)| a.media.path.as_os_str() == b.media.path.as_os_str()
                    && a.volume.to_bits() == b.volume.to_bits()
            ),
        "Исходники или звук A/B изменились в черновике"
    );
    let rate = FrameRate::new(before.base.fps, 1)?;
    let dimensions = (before.base.width, before.base.height);
    // Use a private stock A1 selection cache. A pre-existing path cache
    // is not evidence that the checked WAV is the one the bake will read.
    let isolated;
    let tools = if a1.is_some() {
        isolated = tools.isolated_audio_probe_cache();
        &isolated
    } else {
        tools
    };
    let a1 = a1
        .map(|clip| prove_beat_phase_a1(tools, clip, cancel))
        .transpose()?;
    let sources = [
        prove_original_with_selection(
            tools,
            a,
            rate,
            scope.source_frames[0],
            dimensions,
            cancel,
            true,
        )
        .context("Не удалось подтвердить физический оригинал A")?,
        prove_original_with_selection(
            tools,
            b,
            rate,
            scope.source_frames[1],
            dimensions,
            cancel,
            true,
        )
        .context("Не удалось подтвердить физический оригинал B")?,
    ];
    let check = || revalidate_beat_phase_sources(&sources, a1.as_ref());
    check()?;
    require_distinct(&sources)?;
    check()?;
    let still =
        render_graph_topology_stills(tools, before, after, frame, scope.frames, cancel, check)
            .context("Не удалось сравнить фазу Mix A/B на выбранном кадре Program")?;
    let bytes = 4 * (dimensions.0 * dimensions.1) as usize;
    ensure!(
        (still.width, still.height) == dimensions
            && still.fps == before.base.fps
            && still.frame == frame
            && still.before.len() == bytes
            && still.after.len() == bytes,
        "Ритмическое сравнение не совпало с растром и физическим кадром Program"
    );
    let proof = BeatPhaseFrameProof {
        frame: still,
        sources,
        a1,
    };
    proof.revalidate_sources()?;
    check_cancel(cancel)?;
    Ok(proof)
}

fn revalidate_beat_phase_sources(
    sources: &[RelinkWitness; 2],
    a1: Option<&RelinkWitness>,
) -> Result<()> {
    for (source, side) in sources.iter().zip(["A", "B"]) {
        source
            .revalidate()
            .with_context(|| format!("Оригинал {side} изменился после сравнения фазы"))?;
    }
    if let Some(a1) = a1 {
        a1.revalidate()
            .context("Оригинал A1 изменился после сравнения фазы")?;
    }
    Ok(())
}

fn beat_phase_scope(
    t: &Timeline,
    seam: u64,
    duration_ms: u64,
) -> Result<(Scope, Option<&AudioClip>)> {
    ensure!(
        t.angle_alignment.is_none() && t.motion_source_paced.is_empty(),
        "Сравнение фазы требует два обычных клипа V1 без привязок к исходникам"
    );
    let a1 = match t.audio.as_slice() {
        [] => None,
        [clip] => {
            let is_wav = clip
                .path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"));
            ensure!(
                clip.id != 0
                    && clip.track == 0
                    && t.is_track_enabled(TrackKind::Audio, 0)
                    && clip.path.is_absolute()
                    && is_local(&clip.path)
                    && is_wav
                    && clip.in_ms < clip.out_ms
                    && clip.out_ms <= clip.source_duration_ms
                    && (0.0..=2.0).contains(&clip.gain),
                "Сравнение фазы поддерживает один обычный локальный WAV на включённой дорожке A1"
            );
            Some(clip)
        }
        _ => bail!("Сравнение фазы поддерживает не больше одного независимого клипа A1"),
    };
    // `check_scope_with_audio` requires the total authored and physical
    // duration to be the two V1 clips minus the overlap. Since Timeline
    // includes audio tails in both, this excludes an A1 past Program OUT.
    let scope = check_scope_with_audio(t, seam, duration_ms, true)?;
    Ok((scope, a1))
}

fn prove_beat_phase_a1(
    tools: &MediaTools,
    clip: &AudioClip,
    cancel: &AtomicBool,
) -> Result<RelinkWitness> {
    check_cancel(cancel)?;
    let witness = measure_relink_source_limited(&clip.path, cancel, MAX_SOURCE_BYTES)
        .context("Нужен обычный локальный WAV A1 до 64 МиБ без ссылок")?;
    ensure!(
        witness.path().as_os_str() == clip.path.as_os_str(),
        "Укажите прямой канонический путь к оригиналу A1"
    );
    witness.revalidate()?;
    let mut ffprobe = command(tools.ffprobe());
    ffprobe
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "wav",
            "-max_alloc",
            "8388608",
            "-probesize",
            "65536",
            "-analyzeduration",
            "1000000",
            "-show_entries",
            concat!(
                "stream=index,codec_type,codec_name,sample_fmt,sample_rate,",
                "channels,channel_layout,bits_per_sample,time_base,start_pts,duration_ts:",
                "format=format_name,start_time"
            ),
            "-of",
            "json",
            "-i",
        ])
        .arg(witness.path());
    let header = checked_output_with_cancel(
        ffprobe,
        "FFprobe WAV A1 для сравнения фазы",
        16 * 1024,
        Duration::from_secs(8),
        Some(cancel),
    )?;
    let (stream, samples) = beat_phase_wav_header(&header, witness.fingerprint().bytes)?;
    ensure!(
        clip.out_ms
            .checked_mul(48)
            .is_some_and(|end| end <= samples),
        "Обрезка A1 выходит за пределы фактических семплов WAV"
    );
    witness.revalidate()?;
    // Prewarm the same private cache and compare actual selection+duration,
    // so the normal renderer neither chooses another stream nor re-probes.
    let (path, selected, duration_ms) = tools.audio_index_cancelable(witness.path(), cancel)?;
    ensure!(
        path.as_os_str() == witness.path().as_os_str()
            && stream == selected
            && duration_ms == clip.source_duration_ms,
        "Фактические поток или длительность A1 не совпали с обычной дорожкой Program"
    );
    witness.revalidate()?;
    check_cancel(cancel)?;
    Ok(witness)
}

fn beat_phase_wav_header(bytes: &[u8], file_len: u64) -> Result<(u32, u64)> {
    let data: serde_json::Value =
        serde_json::from_slice(bytes).context("Некорректный отчёт WAV A1")?;
    let one = data["streams"]
        .as_array()
        .filter(|streams| streams.len() == 1)
        .and_then(|streams| streams.first())
        .context("WAV A1 должен содержать один звуковой поток")?;
    let format = &data["format"];
    ensure!(
        format["format_name"].as_str() == Some("wav")
            && format
                .get("start_time")
                .is_none_or(|v| v.as_str() == Some("0.000000"))
            && one["index"].as_u64() == Some(0)
            && one["codec_type"].as_str() == Some("audio")
            && one["codec_name"].as_str() == Some("pcm_s16le")
            && one["sample_fmt"].as_str() == Some("s16")
            && one["sample_rate"].as_str() == Some("48000")
            && one["channels"].as_u64() == Some(2)
            && one
                .get("channel_layout")
                .is_none_or(|v| v.as_str() == Some("stereo"))
            && one["bits_per_sample"].as_u64() == Some(16)
            && one["time_base"].as_str() == Some("1/48000")
            && one.get("start_pts").is_none_or(|v| v.as_u64() == Some(0)),
        "Для A1 нужен WAV PCM16, стерео 48 кГц без сдвига исходного такта"
    );
    let samples = one["duration_ts"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= file_len / 4)
        .context("Ожидаемая длина PCM16 A1 не подтверждена оригиналом")?;
    Ok((0, samples))
}

fn check_scope(t: &Timeline, seam_id: u64, duration_ms: u64) -> Result<Scope> {
    check_scope_with_audio(t, seam_id, duration_ms, false)
}

fn check_scope_with_audio(
    t: &Timeline,
    seam_id: u64,
    duration_ms: u64,
    beat_phase: bool,
) -> Result<Scope> {
    let fps = t.base.fps;
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (80..=640).contains(&t.base.width)
            && (80..=360).contains(&t.base.height)
            && t.base.width % 2 == 0
            && t.base.height % 2 == 0,
        "Сравнение проводов требует чётный холст 80×80–640×360 при 24, 60 или 120 кадрах/с"
    );
    ensure!(
        t.track_locks.is_empty(),
        "Снимите блокировки дорожек перед сравнением проводов"
    );
    let [a, b] = t.base.clips.as_slice() else {
        bail!("Сравнение проводов требует ровно два целых обычных клипа V1");
    };
    let [seam] = t.transitions.as_slice() else {
        bail!("Сравнение проводов требует ровно один сохранённый стык Graph");
    };
    ensure!(
        seam_id == a.id
            && seam_id == seam.after_id
            && seam.kind == TransitionKind::Graph
            && seam.duration_ms == duration_ms
            && t.transition_graphs.len() == 1,
        "Оставьте тот же сохранённый стык Graph и ту же длительность перекрытия"
    );
    ensure!(
        t.native_v1.is_none()
            && t.hfr_pitch_audio.is_none()
            && t.v1_gaps.is_empty()
            && t.primary_retimes.is_empty()
            && t.speed_curves.is_empty()
            && t.transition_projections.is_empty()
            && t.motion_transitions.is_empty()
            && (beat_phase || t.audio.is_empty())
            && t.detached_audio.is_empty()
            && t.a1_gain_envelope.is_none()
            && t.a1_bell_eq.is_none()
            && t.a1_compressor.is_none(),
        "{}",
        if beat_phase {
            "Для сравнения фазы нужны обычные V1 1× без промежутков, Twin Drift и эффектов A1"
        } else {
            "Для сравнения проводов нужны обычные клипы V1 1× без промежутков, Twin Drift и без отдельных звуковых дорожек"
        }
    );
    ensure!(
        a.blur_frames == 0
            && b.blur_frames == 0
            && t.overlays.is_empty()
            && t.overlay_tracks.is_empty()
            && t.titles.is_empty()
            && t.title_styles.is_empty()
            && t.captions.is_empty()
            && t.scenes3d.is_empty()
            && t.scene_clips.is_empty()
            && t.visual_fx.is_empty()
            && t.transform_fx.is_empty()
            && t.color_grades.is_empty()
            && t.v1_sdr_lut.is_none()
            && t.motion_blurs.is_empty()
            && t.motion_bindings.is_empty()
            && t.motion_stabilize.is_none()
            && t.temporal_strokes.is_empty()
            && t.temporal_follows.is_empty()
            && t.temporal_impacts.is_empty()
            && t.pip_chroma.is_none()
            && t.track_matte.is_none()
            && t.impact_pulses.is_empty()
            && t.impact_chroma.is_empty()
            && t.impact_duck_offsets.is_empty()
            && t.impact_flash_offsets.is_empty()
            && t.impact_x_displacement.is_none()
            && t.source_relink_pin.is_none()
            && t.source_relink_group_pin.is_none(),
        "Для сравнения проводов уберите эффекты, дополнительные слои и защищённые ссылки на исходники из копии проекта"
    );
    ensure!(
        a.id != b.id && a.media.path.as_os_str() != b.media.path.as_os_str(),
        "Graph A/B требует два разных оригинала"
    );
    let source_frames = [clip_frames(a, fps)?, clip_frames(b, fps)?];
    let overlap = exact_frames(duration_ms, fps)?;
    ensure!(
        (4..=64).contains(&overlap) && source_frames.iter().all(|n| overlap < *n),
        "Сравнение проводов требует перекрытие 4–64 целых кадра внутри обоих клипов"
    );
    let start = source_frames[0] - overlap;
    let frames = start + source_frames[1];
    ensure!(
        t.duration_ms() <= MAX_PROGRAM_MS
            && exact_frames(t.duration_ms(), fps)? == frames
            && motion_transition_overlap_frames(t, seam_id) == Some((start, overlap))
            && legacy_authoring_frame_span(t, 0) == Some((0, source_frames[0]))
            && legacy_authoring_frame_span(t, 1) == Some((start, frames))
            && canonical_program_frames(t)? == frames,
        "Кадровые границы Program A/B не совпадают с целыми исходниками и перекрытием до 12 секунд"
    );
    // n/3 rounded to the closest actual ordinal, strictly inside the seam.
    let frame = start + ((overlap + 1) / 3).clamp(1, overlap - 2);
    Ok(Scope {
        frames,
        source_frames,
        start,
        overlap,
        frame,
    })
}

fn clip_frames(clip: &Clip, fps: u32) -> Result<u64> {
    ensure!(
        clip.in_ms == 0
            && clip.out_ms == clip.media.duration_ms
            && (1..=MAX_SOURCE_MS).contains(&clip.out_ms)
            && clip.media.path.is_absolute()
            && clip.media.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov")
            }),
        "Сравнение проводов поддерживает целый локальный исходник MP4/MOV до 6 секунд без обрезки"
    );
    let count = exact_frames(clip.out_ms, fps)?;
    ensure!(
        (1..=720).contains(&count),
        "За границами допустимого числа исходных кадров"
    );
    Ok(count)
}

fn exact_frames(ms: u64, fps: u32) -> Result<u64> {
    let ticks = u128::from(ms) * u128::from(fps);
    ensure!(
        ticks % 1000 == 0,
        "Граница не совпадает с целым физическим кадром выбранного FPS"
    );
    u64::try_from(ticks / 1000).context("Переполнение номера кадра Graph A/B")
}

fn validate_change(old: &TransitionPreset, draft: &TransitionPreset) -> Result<()> {
    validate_static(old)?;
    validate_static(draft)?;
    ensure!(
        old.name == draft.name && old.published == draft.published,
        "Сравнение проводов не меняет название пресета или опубликованные ручки"
    );
    for existing in &old.graph.nodes {
        if let Some(new) = draft.graph.nodes.iter().find(|new| new.id == existing.id) {
            ensure!(
                same_node_parameters(existing.kind, new.kind),
                "Узел №{} изменил вид или значение; сравнение должно менять только соединения",
                existing.id.0
            );
        }
    }
    let expected_version = if draft.graph.has_weight_combine() {
        WEIGHT_COMBINE_GRAPH_VERSION
    } else if old.graph.version == 1
        && !draft
            .graph
            .nodes
            .iter()
            .any(|n| matches!(n.kind, GraphNodeKind::Reveal { .. }))
    {
        1
    } else {
        GRAPH_VERSION
    };
    ensure!(
        draft.graph.version == expected_version,
        "Версия Graph должна меняться только вслед за его типами узлов"
    );
    ensure!(
        reachable_topology_differs(&old.graph, &draft.graph),
        "Нет изменений проводов на пути к выходу A/B"
    );
    Ok(())
}

fn validate_static(preset: &TransitionPreset) -> Result<()> {
    ensure!(
        preset.animation.is_none() && preset.outgoing_hold.is_none(),
        "Сравнение проводов доступно только для статического Graph без стоп-кадра A и анимации ручки"
    );
    preset.validate()
}

fn same_node_parameters(a: GraphNodeKind, b: GraphNodeKind) -> bool {
    use GraphNodeKind::*;
    match (a, b) {
        (SourceA, SourceA) | (SourceB, SourceB) | (Crossfade { .. }, Crossfade { .. }) => true,
        (Progress { ease: a }, Progress { ease: b }) => a == b,
        (Constant { value: a }, Constant { value: b }) => a.to_bits() == b.to_bits(),
        (
            Reveal {
                shape: sa,
                feather: a,
                ..
            },
            Reveal {
                shape: sb,
                feather: b,
                ..
            },
        ) => sa == sb && a.to_bits() == b.to_bits(),
        (WeightCombine { op: a, .. }, WeightCombine { op: b, .. }) => a == b,
        _ => false,
    }
}

fn snapshot_digest(t: &Timeline) -> Result<String> {
    catalog_snapshot_digest(t)
        .context("Не удалось закрепить точный снимок монтажа для сравнения проводов")
}

fn preset_bytes(preset: &TransitionPreset) -> Result<Vec<u8>> {
    // Caller has already done the preset's bounded shape and cost check.
    serde_json::to_vec(preset).context("Не удалось закрепить точный черновик проводов")
}

fn prove_original(
    tools: &MediaTools,
    clip: &Clip,
    fps: FrameRate,
    count: u64,
    dimensions: (u32, u32),
    cancel: &AtomicBool,
) -> Result<RelinkWitness> {
    check_cancel(cancel)?;
    prove_original_with_selection(tools, clip, fps, count, dimensions, cancel, false)
}

fn prove_original_with_selection(
    tools: &MediaTools,
    clip: &Clip,
    fps: FrameRate,
    count: u64,
    dimensions: (u32, u32),
    cancel: &AtomicBool,
    compare_selection: bool,
) -> Result<RelinkWitness> {
    let whole = measure_relink_source_limited(&clip.media.path, cancel, MAX_SOURCE_BYTES)
        .context("Нужен обычный локальный оригинал до 64 МиБ без ссылок")?;
    ensure!(
        whole.path().as_os_str() == clip.media.path.as_os_str(),
        "Путь к исходнику должен быть прямым каноническим локальным путём"
    );
    let cfr = authenticate_sdr_lut(tools, &clip.media, fps, cancel)
        .context("Нужен точный H.264 8-bit TV/BT.709 с нулевым исходным PTS и SAR 1:1")?;
    ensure!(
        cfr.path().as_os_str() == whole.path().as_os_str()
            && cfr
                .decoded_timing()
                .is_some_and(|(frames, _, _)| frames == count)
            && cfr.decoded_raster() == Some(dimensions)
            && cfr.streams().1.is_some() == clip.media.has_audio,
        "Реальные кадры, растр или встроенный звук исходника не совпали с Program"
    );
    // The returned proof has authenticated the exact requested Media, and
    // its canonical path equals that of our already held ordinary file.
    // Recheck that named file after the physical proof before discarding
    // its decoder receipt. All later checks use the safe held witness.
    whole.revalidate()?;
    if compare_selection {
        ensure!(
            tools.stream_indices_cancelable(whole.path(), cancel)? == cfr.streams(),
            "Реальные потоки исходника A/B не совпали с выбранными потоками Program"
        );
        whole.revalidate()?;
    }
    check_cancel(cancel)?;
    Ok(whole)
}

fn require_distinct(sources: &[RelinkWitness; 2]) -> Result<()> {
    // At this point both names are checked against held file descriptors.
    // On Unix inspect inode metadata without reopening an endpoint. This
    // also rejects aliases through another mount, not just two equal names.
    #[cfg(unix)]
    let same = {
        use std::{fs, os::unix::fs::MetadataExt};
        let [a, b] = sources
            .each_ref()
            .map(|witness| fs::symlink_metadata(witness.path()));
        let (a, b) = (a?, b?);
        ensure!(
            a.is_file() && b.is_file(),
            "Оригинал A/B изменился во время проверки"
        );
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    };
    #[cfg(not(unix))]
    let same = same_file::is_same_file(sources[0].path(), sources[1].path())?;
    ensure!(!same, "Graph A/B требует два разных физических оригинала");
    Ok(())
}

fn revalidate_sources(sources: &[RelinkWitness; 2]) -> Result<()> {
    for (source, side) in sources.iter().zip(["A", "B"]) {
        source
            .revalidate()
            .with_context(|| format!("Оригинал {side} изменился после сравнения проводов"))?;
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Сравнение проводов отменено"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        foundation::graph::{GraphNode, NodeId, PortRef, RevealShape},
        model::Media,
        track_locks::Lane,
        transition_graph_wire::{connect_wire, WireTarget},
    };

    fn original(fps: u32) -> Result<Timeline> {
        let mut t = Timeline::default();
        t.base.width = 160;
        t.base.height = 96;
        t.base.fps = fps;
        for id in [1, 2] {
            t.base.clips.push(Clip {
                id,
                media: Media {
                    path: std::env::temp_dir().join(format!("unopened-graph-review-{id}.mp4")),
                    duration_ms: 2_000,
                    has_audio: true,
                },
                in_ms: 0,
                out_ms: 2_000,
                blur_frames: 0,
                volume: 1.0,
            });
        }
        t.set_transition_graph(1, 500, TransitionPreset::keyframed_mix())?;
        Ok(t)
    }

    fn rewired(t: &Timeline) -> Result<TransitionPreset> {
        let mut p = t.transition_graph(1).unwrap().clone();
        p.graph.nodes.push(GraphNode {
            id: NodeId(5),
            kind: GraphNodeKind::Reveal {
                progress: PortRef::weight(NodeId(3)),
                shape: RevealShape::LeftToRight,
                feather: 0.0,
            },
        });
        p.sync_graph_envelope();
        assert!(connect_wire(
            &mut p,
            WireTarget::BlendWeight(NodeId(4)),
            PortRef::weight(NodeId(5))
        )?);
        Ok(p)
    }

    fn nested_program(t: &mut Timeline, keep_alias: bool) -> Result<()> {
        let mut preset = t
            .transition_graph(1)
            .context("fixture applied Graph")?
            .clone();
        if !keep_alias {
            preset.published.clear();
        }
        preset.graph.nodes.extend([
            GraphNode {
                id: NodeId(5),
                kind: GraphNodeKind::Constant { value: 0.25 },
            },
            GraphNode {
                id: NodeId(6),
                kind: GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(4)),
                    b: PortRef::rgba(NodeId(2)),
                    weight: PortRef::weight(NodeId(5)),
                },
            },
        ]);
        preset.graph.output = PortRef::rgba(NodeId(6));
        preset.sync_graph_envelope();
        t.set_transition_graph(1, 500, preset)
    }

    #[test]
    fn node_inspection_scope_keeps_program_and_uses_same_exact_ordinal_without_media() -> Result<()>
    {
        for (fps, frame) in [(24, 40), (60, 100), (120, 200)] {
            let mut t = original(fps)?;
            nested_program(&mut t, false)?;
            let digest = snapshot_digest(&t)?;
            validate_graph_node_inspection_scope(&t, 1, 500, NodeId(4))?;
            let applied = t.transition_graph(1).context("fixture applied Graph")?;
            let detached = graph_node_inspection_preset(&t, 1, NodeId(4))?;
            assert_eq!(applied.graph.output, PortRef::rgba(NodeId(6)));
            assert_eq!(detached.graph.output, PortRef::rgba(NodeId(4)));
            assert_eq!(check_scope(&t, 1, 500)?.frame, frame);
            let mut restore_output = detached;
            restore_output.graph.output = applied.graph.output;
            assert_eq!(preset_bytes(&restore_output)?, preset_bytes(applied)?);
            assert_eq!(snapshot_digest(&t)?, digest);
        }
        Ok(())
    }

    #[test]
    fn node_inspection_refuses_old_scope_and_wrong_outputs() -> Result<()> {
        let mut t = original(24)?;
        nested_program(&mut t, false)?;
        let digest = snapshot_digest(&t)?;
        for node in [NodeId(1), NodeId(3), NodeId(5), NodeId(6), NodeId(777)] {
            assert!(validate_graph_node_inspection_scope(&t, 1, 500, node).is_err());
        }
        assert!(validate_graph_node_inspection_scope(&t, 2, 500, NodeId(4)).is_err());
        assert!(validate_graph_node_inspection_scope(&t, 1, 501, NodeId(4)).is_err());
        let mut locked = t.clone();
        locked.set_edit_lock(Lane::V1, true)?;
        assert!(validate_graph_node_inspection_scope(&locked, 1, 500, NodeId(4)).is_err());
        let mut partial = t.clone();
        partial.base.clips[0].in_ms = 250;
        assert!(validate_graph_node_inspection_scope(&partial, 1, 500, NodeId(4)).is_err());
        let mut aliased = original(24)?;
        nested_program(&mut aliased, true)?;
        assert!(validate_graph_node_inspection_scope(&aliased, 1, 500, NodeId(4)).is_err());
        assert_eq!(snapshot_digest(&t)?, digest);
        Ok(())
    }

    #[test]
    fn exact_overlap_and_fixed_third_physical_frame_in_all_three_clocks() -> Result<()> {
        for (fps, total, start, overlap, frame) in [
            (24, 84, 36, 12, 40),
            (60, 210, 90, 30, 100),
            (120, 420, 180, 60, 200),
        ] {
            let t = original(fps)?;
            validate_graph_topology_authoring_scope(&t, 1, 500)?;
            let authored = t.transition_graph(1).unwrap().clone();
            validate_graph_topology_review_scope(&t, 1, 500, &rewired(&t)?)?;
            assert_eq!(t.transition_graph(1), Some(&authored));
            assert_eq!(
                check_scope(&t, 1, 500)?,
                Scope {
                    frames: total,
                    source_frames: [2 * u64::from(fps); 2],
                    start,
                    overlap,
                    frame
                }
            );
        }
        Ok(())
    }

    #[test]
    fn refuse_parameter_only_inert_or_smuggled_property_edits() -> Result<()> {
        let t = original(24)?;
        let mut p = t.transition_graph(1).unwrap().clone();
        p.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.25 };
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        p.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.5 };
        p.graph.nodes.push(GraphNode {
            id: NodeId(8),
            kind: GraphNodeKind::Constant { value: 0.25 },
        });
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        p = rewired(&t)?;
        p.published[0].label = "Edited Alias".into();
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        p = rewired(&t)?;
        p.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.25 };
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        assert!(!same_node_parameters(
            GraphNodeKind::Constant { value: -0.0 },
            GraphNodeKind::Constant { value: 0.0 }
        ));
        Ok(())
    }

    #[test]
    fn locked_wrong_seam_or_inexact_whole_and_overlap_clock_fail_without_source_io() -> Result<()> {
        let mut t = original(24)?;
        let p = rewired(&t)?;
        assert!(validate_graph_topology_review_scope(&t, 2, 500, &p).is_err());
        assert!(validate_graph_topology_review_scope(&t, 1, 501, &p).is_err());
        t.set_edit_lock(Lane::V1, true)?;
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        t.set_edit_lock(Lane::V1, false)?;
        t.base.clips[1].out_ms = 1_999;
        t.base.clips[1].media.duration_ms = 1_999;
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        t = original(24)?;
        t.transitions[0].duration_ms = 501;
        assert!(validate_graph_topology_review_scope(&t, 1, 501, &p).is_err());
        t = original(30)?;
        assert!(validate_graph_topology_review_scope(&t, 1, 500, &p).is_err());
        Ok(())
    }

    #[test]
    fn exact_edit_and_draft_seals_preserve_a_changed_zero_sign() -> Result<()> {
        let mut t = original(24)?;
        t.base.clips[0].volume = 0.0;
        let mut different = t.clone();
        different.base.clips[0].volume = -0.0;
        assert_eq!(t, different);
        assert_ne!(snapshot_digest(&t)?, snapshot_digest(&different)?);
        let draft = rewired(&t)?;
        let mut different = draft.clone();
        let GraphNodeKind::Reveal { feather, .. } = &mut different.graph.nodes[4].kind else {
            unreachable!()
        };
        *feather = -0.0;
        assert_eq!(draft, different);
        assert_ne!(preset_bytes(&draft)?, preset_bytes(&different)?);
        Ok(())
    }

    #[test]
    fn beat_phase_geometry_reuses_the_three_program_grids_but_not_wire_audio_policy() -> Result<()>
    {
        for (fps, frames, start, overlap) in
            [(24, 84, 36, 12), (60, 210, 90, 30), (120, 420, 180, 60)]
        {
            let mut t = original(fps)?;
            let scope = BeatPhasePhysicalScope {
                frames,
                start,
                overlap,
            };
            assert_eq!(beat_phase_physical_scope(&t, 1, 500)?, scope);
            let old_empty_scope = check_scope(&t, 1, 500)?;
            // Subframe millisecond A1 timing is legal on the audio-only
            // grid; no quantization or changes to its Program placement.
            t.audio.push(AudioClip {
                id: 8,
                path: std::env::temp_dir().join("unopened-beat-phase.wav"),
                source_duration_ms: 4_000,
                in_ms: 201,
                out_ms: 3_701,
                start_ms: 0,
                gain: 0.75,
                track: 0,
            });
            let digest = snapshot_digest(&t)?;
            assert_eq!(beat_phase_physical_scope(&t, 1, 500)?, scope);
            assert_eq!(beat_phase_scope(&t, 1, 500)?.0, old_empty_scope);
            assert!(validate_graph_topology_authoring_scope(&t, 1, 500).is_err());
            assert!(validate_graph_topology_review_scope(&t, 1, 500, &rewired(&t)?).is_err());
            assert!(beat_phase_physical_scope(&t, 1, 501).is_err());
            assert!(beat_phase_physical_scope(&t, 2, 500).is_err());
            assert_eq!(snapshot_digest(&t)?, digest);

            let mut tail = t.clone();
            tail.audio[0].start_ms = 1;
            assert!(beat_phase_physical_scope(&tail, 1, 500).is_err());
            let mut wrong_lane = t.clone();
            wrong_lane.audio[0].track = 1;
            assert!(beat_phase_physical_scope(&wrong_lane, 1, 500).is_err());
            let mut muted = t.clone();
            muted.set_track_enabled(TrackKind::Audio, 0, false)?;
            assert!(beat_phase_physical_scope(&muted, 1, 500).is_err());
            let mut locked = t.clone();
            locked.set_edit_lock(Lane::Audio(0), true)?;
            assert!(beat_phase_physical_scope(&locked, 1, 500).is_err());
            let mut forged = t.clone();
            forged.audio[0].path = "relative.wav".into();
            assert!(beat_phase_physical_scope(&forged, 1, 500).is_err());
            let mut two = t.clone();
            two.audio.push(t.audio[0].clone());
            assert!(beat_phase_physical_scope(&two, 1, 500).is_err());
        }
        Ok(())
    }

    #[test]
    fn beat_phase_wav_requires_one_real_profile_and_bounded_exact_pcm_extent() -> Result<()> {
        use serde_json::json;
        let ok = json!({
            "streams": [{
                "index": 0, "codec_type": "audio", "codec_name": "pcm_s16le", "sample_fmt": "s16",
                "sample_rate": "48000", "channels": 2, "bits_per_sample": 16,
                "time_base": "1/48000", "duration_ts": 144_077,
            }],
            "format": {"format_name": "wav"},
        });
        let len = 44 + 4 * 144_077;
        let parse =
            |value: &serde_json::Value| beat_phase_wav_header(&serde_json::to_vec(value)?, len);
        assert_eq!(parse(&ok)?, (0, 144_077));
        let mut explicit = ok.clone();
        explicit["format"]["start_time"] = json!("0.000000");
        explicit["streams"][0]["start_pts"] = json!(0);
        explicit["streams"][0]["channel_layout"] = json!("stereo");
        assert_eq!(parse(&explicit)?, (0, 144_077));
        for (field, invalid) in [
            ("index", json!(1)),
            ("codec_type", json!("video")),
            ("codec_name", json!("pcm_f32le")),
            ("sample_fmt", json!("flt")),
            ("sample_rate", json!("44100")),
            ("channels", json!(1)),
            ("channel_layout", json!("downmix")),
            ("bits_per_sample", json!(24)),
            ("time_base", json!("1/1000")),
            ("start_pts", json!(-1)),
            ("duration_ts", json!(0)),
            ("duration_ts", json!(144_089)),
        ] {
            let mut bad = explicit.clone();
            bad["streams"][0][field] = invalid;
            assert!(parse(&bad).is_err(), "accepted invalid {field}");
        }
        let mut duplicate = ok.clone();
        duplicate["streams"]
            .as_array_mut()
            .unwrap()
            .push(ok["streams"][0].clone());
        assert!(parse(&duplicate).is_err());
        let mut displaced = explicit.clone();
        displaced["format"]["start_time"] = json!("0.001000");
        assert!(parse(&displaced).is_err());
        assert!(beat_phase_wav_header(&serde_json::to_vec(&ok)?, 4 * 144_077 - 1).is_err());
        Ok(())
    }
}
