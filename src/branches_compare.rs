//! Comparison and selective adoption of a deliberately small set of branch edits.
//!
//! A base is explicit, never inferred. In legacy mode only Incoming rows are
//! selectable. For confirmed siblings, compatible look/volume conflicts need
//! an explicit Keep or Take. An
//! incoming value equal to the current value needs no row; if either differs
//! from the other, equality with the base decides Incoming or Current, and
//! otherwise the row is a Conflict. Without a base, compatible groups are
//! Unbased and view-only. A missing, different, or moved target is never guessed
//! from names, paths, or order. Unsupported structure and effect changes remain
//! visible and are never copied. This is not a general timeline merge.
//!
//! A plan retains the three original timeline snapshots. Application checks its
//! whole current snapshot, stages typed changes on a clone and validates the
//! result with the original duration and spans. This module never writes files.

use crate::{
    foundation::graph::{
        GraphEase, GraphNodeKind, OutputPort, PortRef, RevealShape, TransitionPreset,
        ANIMATED_CONSTANT_PRESET_VERSION, WEIGHT_COMBINE_PRESET_VERSION,
    },
    grade::ColorGrade,
    model::Clip,
    motion_blur::MotionBlur,
    motion_transition::MotionTransition,
    projection_settings::TransitionProjection,
    timeline::{AudioClip, Overlay, Timeline, TrackKind, Transition, TransitionKind, VideoSpan},
    track_locks::{authorize_edit, Lane},
};
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

pub const MAX_MERGE_ROWS: usize = 256;
const MAX_EXACT_TIMELINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MergeKey {
    ClipLook(u64),
    ClipVolume(u64),
    AudioGain(u64),
    Transition(u64),
    TimelineStructure,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeStatus {
    Incoming,
    Current,
    Conflict,
    Unbased,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeChoice {
    KeepCurrent,
    TakeIncoming,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRow {
    pub key: MergeKey,
    pub status: MergeStatus,
    pub label: String,
    pub current: String,
    pub incoming: String,
    pub base: Option<String>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MergePlan {
    base: Option<Timeline>,
    current: Timeline,
    incoming: Timeline,
    rows: Vec<MergeRow>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    grade: Option<ColorGrade>,
    blur: Option<MotionBlur>,
    trail: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Seam<'a> {
    kind: TransitionKind,
    duration_ms: u64,
    projection: Option<TransitionProjection>,
    graph: Option<&'a TransitionPreset>,
    motion: Option<&'a MotionTransition>,
}

impl Seam<'_> {
    fn combines_weights(self) -> bool {
        self.graph
            .is_some_and(|preset| preset.version == WEIGHT_COMBINE_PRESET_VERSION)
    }

    fn has_outgoing_hold(self) -> bool {
        self.graph
            .is_some_and(|preset| preset.outgoing_hold.is_some())
    }

    fn has_mix_curve(self) -> bool {
        self.graph
            .is_some_and(|preset| preset.version == ANIMATED_CONSTANT_PRESET_VERSION)
    }

    fn describe(self) -> String {
        if let Some(graph) = self.graph {
            return format!(
                "Transition Lab: {} ({} узлов), {} мс{}{}{}",
                graph.name,
                graph.graph.nodes.len(),
                self.duration_ms,
                if graph.published.is_empty() {
                    String::new()
                } else {
                    format!(", ручек: {}", graph.published.len())
                },
                graph.animation.as_ref().map_or_else(String::new, |curve| {
                    format!(", ключей: {}", curve.keys.len())
                }),
                self.motion.map_or_else(String::new, |motion| format!(
                    ", движение {:.0}%, фаза X{:+.1}%, Y{:+.1}%",
                    motion.strength * 100.0,
                    motion.phase_x * 100.0,
                    motion.phase_y * 100.0
                ))
            );
        }
        let name = match self.kind {
            TransitionKind::Dissolve => "Растворение",
            TransitionKind::DipToBlack => "Через чёрный",
            TransitionKind::WipeLeft => "Шторка влево",
            TransitionKind::SlideLeft => "Сдвиг влево",
            TransitionKind::PerspectiveFlip => "3D Flip",
            TransitionKind::PerspectiveSwing => "3D Swing",
            TransitionKind::PerspectivePush => "3D Push",
            TransitionKind::Graph => "Transition Lab",
        };
        if self.kind.is_projective() {
            let p = self.projection.unwrap_or_default();
            format!(
                "{name}, {} мс, {:?} / {:?} / {}%",
                self.duration_ms, p.direction, p.ease, p.strength
            )
        } else {
            format!("{name}, {} мс", self.duration_ms)
        }
    }
}

// Keep table summaries stable; typed changes deserve a bounded review hint
// even when two presets have the same name, duration and node count.
fn graph_review_note(current: &TransitionPreset, incoming: &TransitionPreset) -> Option<String> {
    if current == incoming {
        return None;
    }
    let mut parts = Vec::new();
    if current.name != incoming.name {
        parts.push("имя пресета изменено".to_owned());
    }
    if (current.version, current.graph.version) != (incoming.version, incoming.graph.version) {
        parts.push("версия формата изменилась".to_owned());
    }
    if current.published != incoming.published {
        parts.push("опубликованные ручки изменены".to_owned());
    }
    if current.animation != incoming.animation {
        parts.push("кривая ручки изменена".to_owned());
    }
    if current.graph.output != incoming.graph.output {
        parts.push(format!(
            "выход {} → {}",
            graph_port(current.graph.output),
            graph_port(incoming.graph.output),
        ));
    }
    let old: BTreeMap<_, _> = current.graph.nodes.iter().map(|n| (n.id, n.kind)).collect();
    let new: BTreeMap<_, _> = incoming
        .graph
        .nodes
        .iter()
        .map(|n| (n.id, n.kind))
        .collect();
    let changed: BTreeSet<_> = old
        .keys()
        .chain(new.keys())
        .copied()
        .filter(|id| old.get(id) != new.get(id))
        .collect();
    if !changed.is_empty() {
        const SHOWN_IDS: usize = 6;
        let ids = changed
            .iter()
            .take(SHOWN_IDS)
            .map(|id| format!("#{}", id.0))
            .collect::<Vec<_>>()
            .join(", ");
        let extra = changed.len().saturating_sub(SHOWN_IDS);
        parts.push(if extra == 0 {
            format!("узлы {ids}")
        } else {
            format!("узлы {ids} и ещё {extra}")
        });
    } else if !current.graph.nodes.iter().map(|n| n.id).eq(incoming
        .graph
        .nodes
        .iter()
        .map(|n| n.id))
    {
        parts.push("порядок узлов изменён".to_owned());
    }
    let mut detailed = Vec::new();
    let mut links = Vec::new();
    for id in changed {
        match (old.get(&id), new.get(&id)) {
            (
                Some(GraphNodeKind::Reveal {
                    shape: a,
                    feather: af,
                    progress: ap,
                }),
                Some(GraphNodeKind::Reveal {
                    shape: b,
                    feather: bf,
                    progress: bp,
                }),
            ) => {
                if a != b {
                    detailed.push(format!(
                        "раскрытие #{}: {} → {}",
                        id.0,
                        graph_shape(*a),
                        graph_shape(*b)
                    ));
                }
                if af != bf {
                    detailed.push(format!(
                        "мягкость #{}: {} → {}",
                        id.0,
                        graph_number(*af),
                        graph_number(*bf)
                    ));
                }
                if ap != bp {
                    links.push(format!(
                        "прогресс #{}: {} → {}",
                        id.0,
                        graph_port(*ap),
                        graph_port(*bp)
                    ));
                }
            }
            (
                Some(GraphNodeKind::Progress { ease: a }),
                Some(GraphNodeKind::Progress { ease: b }),
            ) => {
                detailed.push(format!(
                    "плавность #{}: {} → {}",
                    id.0,
                    graph_ease(*a),
                    graph_ease(*b)
                ));
            }
            (
                Some(GraphNodeKind::Crossfade {
                    a: aa,
                    b: ab,
                    weight: aw,
                }),
                Some(GraphNodeKind::Crossfade {
                    a: ba,
                    b: bb,
                    weight: bw,
                }),
            ) => {
                for (port, old, new) in [("A", aa, ba), ("B", ab, bb), ("вес", aw, bw)] {
                    if old != new {
                        links.push(format!(
                            "узел #{} / {port}: {} → {}",
                            id.0,
                            graph_port(*old),
                            graph_port(*new)
                        ));
                    }
                }
            }
            _ => {} // The changed-ID summary also covers added/replaced nodes.
        }
    }
    const SHOWN_DETAILS: usize = 4;
    let extra = (detailed.len() + links.len()).saturating_sub(SHOWN_DETAILS);
    // Prioritize direction/feather/easing and then explicit typed input ports.
    parts.extend(detailed.into_iter().chain(links).take(SHOWN_DETAILS));
    if extra > 0 {
        parts.push(format!("ещё {extra} параметр(а)"));
    }
    Some(format!("Граф: {}.", parts.join("; ")))
}

fn graph_shape(shape: RevealShape) -> &'static str {
    match shape {
        RevealShape::LeftToRight => "слева направо",
        RevealShape::RightToLeft => "справа налево",
        RevealShape::TopToBottom => "сверху вниз",
        RevealShape::BottomToTop => "снизу вверх",
        RevealShape::Diagonal => "по диагонали",
        RevealShape::Radial => "радиально",
    }
}

fn graph_ease(ease: GraphEase) -> &'static str {
    match ease {
        GraphEase::Linear => "линейная",
        GraphEase::Smooth => "плавная",
    }
}

fn graph_number(value: f32) -> String {
    if value != 0.0 && value.abs() < 0.001 {
        format!("{value:e}")
    } else {
        value.to_string()
    }
}

fn graph_port(port: PortRef) -> String {
    let kind = match port.port {
        OutputPort::Rgba => "RGBA",
        OutputPort::Weight => "вес",
    };
    format!("#{}/{kind}", port.node.0)
}

impl Look {
    fn describe(self) -> String {
        let c = self.grade.unwrap_or_default();
        let saved_neutral = if self.grade.is_some_and(|grade| grade.is_identity()) {
            " (сохранён нейтральный)"
        } else {
            ""
        };
        let vector = self.blur.map_or_else(
            || "выкл.".to_owned(),
            |blur| {
                format!(
                    "{}% / {}° / {:?}",
                    blur.amount, blur.shutter_degrees, blur.quality
                )
            },
        );
        format!(
            "Цвет {}/{}/{}/{}{saved_neutral} · Motion Blur {vector} · Trail {} кадр.",
            c.brightness, c.contrast, c.saturation, c.gamma, self.trail
        )
    }
}

struct View<'a> {
    t: &'a Timeline,
    clips: BTreeMap<u64, (usize, &'a Clip)>,
    audio: BTreeMap<u64, &'a AudioClip>,
    overlays: BTreeMap<u64, &'a Overlay>,
    transitions: BTreeMap<u64, &'a Transition>,
    spans: Vec<VideoSpan>,
}

impl<'a> View<'a> {
    fn new(t: &'a Timeline) -> Self {
        Self {
            t,
            clips: t
                .base
                .clips
                .iter()
                .enumerate()
                .map(|(i, c)| (c.id, (i, c)))
                .collect(),
            audio: t.audio.iter().map(|c| (c.id, c)).collect(),
            overlays: t.overlays.iter().map(|c| (c.id, c)).collect(),
            transitions: t.transitions.iter().map(|s| (s.after_id, s)).collect(),
            spans: t.video_spans(),
        }
    }

    fn look(&self, id: u64) -> Option<Look> {
        let (_, clip) = self.clips.get(&id)?;
        Some(Look {
            grade: self.t.color_grades.get(&id).copied(),
            blur: self.t.motion_blurs.get(&id).copied(),
            trail: clip.blur_frames,
        })
    }

    fn seam(&self, id: u64) -> Option<Seam<'a>> {
        let seam = self.transitions.get(&id)?;
        Some(Seam {
            kind: seam.kind,
            duration_ms: seam.duration_ms,
            projection: self.t.transition_projections.get(&id).copied(),
            graph: self.t.transition_graphs.get(&id),
            motion: self.t.motion_transition(id),
        })
    }

    fn matching_clip(&self, other: &Self, id: u64) -> bool {
        let (Some(&(a, clip)), Some(&(b, other_clip))) =
            (self.clips.get(&id), other.clips.get(&id))
        else {
            return false;
        };
        canvas(self.t) == canvas(other.t)
            && self.t.native_v1 == other.t.native_v1
            && a == b
            && same_clip(clip, other_clip)
            && self.spans.get(a) == other.spans.get(b)
            && self.t.primary_retime(id) == other.t.primary_retime(id)
            && self.t.speed_curve(id) == other.t.speed_curve(id)
    }

    fn matching_audio(&self, other: &Self, id: u64) -> bool {
        let (Some(a), Some(b)) = (self.audio.get(&id), other.audio.get(&id)) else {
            return false;
        };
        let left_link = self.t.detached_audio.get(&id);
        let right_link = other.t.detached_audio.get(&id);
        self.t.base.fps == other.t.base.fps
            && same_audio(a, b)
            && left_link == right_link
            && left_link.is_none_or(|link| {
                self.matching_clip(other, link.video_id)
                    && self.t.is_track_enabled(TrackKind::Audio, a.track)
                        == other.t.is_track_enabled(TrackKind::Audio, b.track)
            })
    }

    fn matching_seam(&self, other: &Self, id: u64) -> bool {
        let (Some(a), Some(b)) = (self.seam(id), other.seam(id)) else {
            return false;
        };
        if a.duration_ms != b.duration_ms || !self.matching_clip(other, id) {
            return false;
        }
        let Some(next) = self
            .clips
            .get(&id)
            .and_then(|(i, _)| self.t.base.clips.get(i + 1))
        else {
            return false;
        };
        // Same absolute index of both neighbors follows from matching_clip.
        self.matching_clip(other, next.id)
    }
}

impl MergePlan {
    pub fn compare(
        base: Option<&Timeline>,
        current: &Timeline,
        incoming: &Timeline,
    ) -> Result<Self> {
        current.validate().context("Invalid current timeline")?;
        incoming.validate().context("Invalid incoming timeline")?;
        if let Some(base) = base {
            base.validate()
                .context("Invalid comparison base timeline")?;
        }
        let c = View::new(current);
        let i = View::new(incoming);
        let b = base.map(View::new);
        let mut rows = Vec::new();
        let v1_locked = current.track_locks.is_edit_locked(Lane::V1);

        for (&id, &(_, clip)) in &c.clips {
            let Some(&(_, other)) = i.clips.get(&id) else {
                continue;
            };
            let compatible =
                c.matching_clip(&i, id) && b.as_ref().is_none_or(|b| c.matching_clip(b, id));
            compare_row(
                &mut rows,
                MergeKey::ClipLook(id),
                format!("Внешний вид V1 #{id}"),
                c.look(id).expect("indexed clip"),
                i.look(id).expect("indexed clip"),
                b.as_ref().and_then(|b| b.look(id)),
                base.is_some(),
                compatible && !v1_locked,
                Look::describe,
                if v1_locked {
                    "Текущая дорожка V1 заблокирована для правок."
                } else {
                    "Исходник, обрезка, позиция или часы клипа отличаются."
                },
            )?;
            let legacy_volume = [&c, &i]
                .into_iter()
                .chain(b.iter())
                .all(|view| view.t.linked_audio_for_video(id).is_none());
            compare_row(
                &mut rows,
                MergeKey::ClipVolume(id),
                format!("Громкость V1 #{id}"),
                clip.volume,
                other.volume,
                b.as_ref()
                    .and_then(|b| b.clips.get(&id))
                    .map(|(_, clip)| clip.volume),
                base.is_some(),
                compatible && legacy_volume && !v1_locked,
                gain,
                if v1_locked {
                    "Текущая дорожка V1 заблокирована для правок."
                } else {
                    "Исходник, время или назначение встроенного звука V1 отличаются."
                },
            )?;
        }
        for (&id, clip) in &c.audio {
            let Some(other) = i.audio.get(&id) else {
                continue;
            };
            let lane_locked = current.track_locks.is_edit_locked(Lane::Audio(clip.track));
            let compatible =
                c.matching_audio(&i, id) && b.as_ref().is_none_or(|b| c.matching_audio(b, id));
            compare_row(
                &mut rows,
                MergeKey::AudioGain(id),
                format!("Усиление аудио #{id}"),
                clip.gain,
                other.gain,
                b.as_ref().and_then(|b| b.audio.get(&id)).map(|a| a.gain),
                base.is_some(),
                compatible && !lane_locked,
                gain,
                if lane_locked {
                    "Текущая аудиодорожка заблокирована для правок."
                } else {
                    "Исходник, связь с V1, обрезка, дорожка или часы аудио отличаются."
                },
            )?;
        }
        for &id in c.transitions.keys() {
            let (Some(left), Some(right)) = (c.seam(id), i.seam(id)) else {
                continue;
            };
            let compatible =
                c.matching_seam(&i, id) && b.as_ref().is_none_or(|b| c.matching_seam(b, id));
            let base_seam = b.as_ref().and_then(|b| b.seam(id));
            let combined_masks = left.combines_weights()
                || right.combines_weights()
                || base_seam.is_some_and(Seam::combines_weights);
            let hold = left.has_outgoing_hold()
                || right.has_outgoing_hold()
                || base_seam.is_some_and(Seam::has_outgoing_hold);
            let mix_curve = left.has_mix_curve()
                || right.has_mix_curve()
                || base_seam.is_some_and(Seam::has_mix_curve);
            let index = rows.len();
            compare_row(
                &mut rows,
                MergeKey::Transition(id),
                format!("Переход после V1 #{id}"),
                left,
                right,
                base_seam,
                base.is_some(),
                compatible && !v1_locked && !combined_masks && !mix_curve && !hold,
                Seam::describe,
                if v1_locked {
                    "Текущая дорожка V1 заблокирована для правок."
                } else if hold {
                    "Маска стоп-кадра A хранится в ветке, но не переносится этим слиянием."
                } else if mix_curve {
                    "Кривая смеси A/B сохраняется в ветке, но не переносится выборочным слиянием."
                } else if combined_masks {
                    "Комбинирование масок Transition Lab сохраняется в ветке, но не переносится выборочным слиянием."
                } else {
                    "Меняется длительность перекрытия, исходник, границы или сосед стыка."
                },
            )?;
            if let (Some(row), Some(before), Some(after)) =
                (rows.get_mut(index), left.graph, right.graph)
            {
                if let Some(detail) = graph_review_note(before, after) {
                    // A graph detail replaces the generic indistinguishable-summary
                    // hint, but never hides the reason a row is read-only.
                    if matches!(row.status, MergeStatus::Incoming | MergeStatus::Current) {
                        row.note = Some(detail);
                    } else {
                        let note = row.note.get_or_insert_with(String::new);
                        if !note.is_empty() {
                            note.push(' ');
                        }
                        note.push_str(&detail);
                    }
                }
            }
            if let Some(row) = rows.get_mut(index).filter(|_| left.motion != right.motion) {
                let detail = match (left.motion, right.motion) {
                    (_, None) => "Настройки согласования движения удалены.",
                    (None, _) => "Добавлено согласование движения по двум исходным таймкодам.",
                    (Some(a), Some(b)) if a.a != b.a || a.b != b.b => {
                        "Изменены измерения A/B или исходные таймкоды."
                    }
                    _ => "Изменена сила или ручная XY-фаза, монтаж и звук прежние.",
                };
                let note = row.note.get_or_insert_with(String::new);
                if !note.is_empty() {
                    note.push(' ');
                }
                note.push_str(detail);
            }
        }

        let structure = structural_changes(current, incoming);
        if !structure.is_empty() {
            add_row(
                &mut rows,
                MergeRow {
                    key: MergeKey::TimelineStructure,
                    status: MergeStatus::Unsupported,
                    label: "Структура таймлайна".to_owned(),
                    current: structure_summary(current),
                    incoming: structure_summary(incoming),
                    base: base.map(structure_summary),
                    note: Some(format!(
                        "Отличаются: {}. Структура не объединяется.",
                        structure.join(", ")
                    )),
                },
            )?;
        }
        let opaque = other_changes(&c, &i);
        if !opaque.is_empty() {
            add_row(
                &mut rows,
                MergeRow {
                    key: MergeKey::Other,
                    status: MergeStatus::Unsupported,
                    label: "Другие эффекты и метаданные".to_owned(),
                    current: other_summary(current),
                    incoming: other_summary(incoming),
                    base: base.map(other_summary),
                    note: Some(format!(
                        "Отличаются: {}. Эти данные не переносятся.",
                        opaque.join(", ")
                    )),
                },
            )?;
        }
        rows.sort_unstable_by_key(|row| row.key);
        Ok(Self {
            base: base.cloned(),
            current: current.clone(),
            incoming: incoming.clone(),
            rows,
        })
    }

    pub fn rows(&self) -> &[MergeRow] {
        &self.rows
    }

    /// Validate a prospective child using an explicitly oriented comparison:
    /// compare(Some(parent), parent, child). A child may be identical.
    /// Do not treat the displayed rows as proof that an unlisted field was
    /// unchanged; reconstruct the entire child using just the typed whitelist.
    pub fn check_supported_branch_child(&self) -> Result<()> {
        let parent = self
            .base
            .as_ref()
            .context("A branch child needs its explicitly selected parent")?;
        ensure!(
            exact_timeline(parent, &self.current)?,
            "A branch child must be compared with its parent as both base and current"
        );
        let mut keys = BTreeSet::new();
        for row in &self.rows {
            ensure!(
                can_merge_sibling_key(row.key) && row.status == MergeStatus::Incoming,
                "Branch child contains an unsupported change {:?} ({:?}); only V1 look and embedded clip volume are supported",
                row.key,
                row.status
            );
            keys.insert(row.key);
        }
        let matches = if keys.is_empty() {
            exact_timeline(parent, &self.incoming)?
        } else {
            let rebuilt = self.stage_incoming_values(parent, keys)?;
            exact_timeline(&rebuilt, &self.incoming)?
        };
        ensure!(
            matches,
            "Branch child differs outside the reviewed V1 look and embedded clip volume groups"
        );
        Ok(())
    }

    /// Resolve already-confirmed sibling choices without writing storage.
    /// The store verifies ancestry/receipts; this pure API independently
    /// validates both child scopes and every explicit typed decision.
    pub fn apply_sibling_choices(
        &self,
        current: &Timeline,
        choices: &[(MergeKey, MergeChoice)],
    ) -> Result<Timeline> {
        let parent = self
            .base
            .as_ref()
            .context("Confirmed siblings require a shared explicit parent")?;
        ensure!(
            exact_timeline(current, &self.current)?,
            "Current timeline changed since comparison; compare again"
        );
        ensure!(
            choices.len() <= MAX_MERGE_ROWS,
            "Too many selected branch choices"
        );
        let mut decisions = BTreeSet::new();
        let mut take = BTreeSet::new();
        for &(key, choice) in choices {
            ensure!(decisions.insert(key), "Duplicate branch choice {key:?}");
            let row = self.row(key)?;
            ensure!(
                can_merge_sibling_key(key),
                "Branch choice {key:?} is outside the confirmed sibling groups"
            );
            match (row.status, choice) {
                (MergeStatus::Conflict, MergeChoice::KeepCurrent) => {}
                (MergeStatus::Conflict | MergeStatus::Incoming, MergeChoice::TakeIncoming) => {
                    take.insert(key);
                }
                _ => anyhow::bail!(
                    "Branch choice {key:?} cannot use {choice:?} for {:?}",
                    row.status
                ),
            }
        }
        for row in &self.rows {
            if row.status == MergeStatus::Conflict && can_merge_sibling_key(row.key) {
                ensure!(
                    decisions.contains(&row.key),
                    "Choose Keep or Take for conflicting branch group {:?}",
                    row.key
                );
            }
        }

        // Identical current/incoming edits outside the whitelist may
        // disappear entirely in a current↔incoming comparison. Check each
        // independently against the full explicitly supplied parent, too.
        Self::compare(Some(parent), parent, &self.current)?
            .check_supported_branch_child()
            .context("Current sibling is not a supported child of the comparison parent")?;
        Self::compare(Some(parent), parent, &self.incoming)?
            .check_supported_branch_child()
            .context("Incoming sibling is not a supported child of the comparison parent")?;

        ensure!(
            !take.is_empty(),
            "Sibling choices make no changes to the current timeline"
        );
        let output = self.stage_incoming_values(current, take)?;
        ensure!(
            !same_timeline_bytes(current, &output)?,
            "Sibling choices make no durable changes to the current timeline"
        );
        Ok(output)
    }

    fn row(&self, key: MergeKey) -> Result<&MergeRow> {
        self.rows
            .binary_search_by_key(&key, |row| row.key)
            .ok()
            .map(|i| &self.rows[i])
            .with_context(|| format!("Unknown branch change {key:?}"))
    }

    pub fn apply(&self, current: &Timeline, selection: &[MergeKey]) -> Result<Timeline> {
        ensure!(
            self.base.is_some(),
            "Choose an explicit base before applying branch changes"
        );
        ensure!(
            current == &self.current,
            "Current timeline changed since comparison; compare again"
        );
        ensure!(!selection.is_empty(), "Select at least one incoming change");
        ensure!(
            selection.len() <= MAX_MERGE_ROWS,
            "Too many selected branch changes"
        );
        let keys: BTreeSet<_> = selection.iter().copied().collect();
        ensure!(
            keys.len() == selection.len(),
            "Duplicate selected branch change"
        );
        for key in &keys {
            let row = self.row(*key)?;
            ensure!(
                row.status == MergeStatus::Incoming,
                "Branch change {key:?} is not selectable ({:?})",
                row.status
            );
        }
        self.stage_incoming_values(current, keys)
    }

    fn stage_incoming_values(
        &self,
        current: &Timeline,
        keys: BTreeSet<MergeKey>,
    ) -> Result<Timeline> {
        let incoming = View::new(&self.incoming);
        let mut output = current.clone();
        for key in keys {
            match key {
                MergeKey::ClipLook(id) => {
                    let settings = incoming
                        .look(id)
                        .context("Incoming V1 look no longer exists")?;
                    let target = output
                        .base
                        .clips
                        .iter_mut()
                        .find(|c| c.id == id)
                        .context("Current V1 look target no longer exists")?;
                    target.blur_frames = settings.trail;
                    update(&mut output.color_grades, id, settings.grade);
                    update(&mut output.motion_blurs, id, settings.blur);
                }
                MergeKey::ClipVolume(id) => {
                    let (_, source) = incoming
                        .clips
                        .get(&id)
                        .context("Incoming V1 volume no longer exists")?;
                    let target = output
                        .base
                        .clips
                        .iter_mut()
                        .find(|c| c.id == id)
                        .context("Current V1 volume target no longer exists")?;
                    target.volume = source.volume;
                }
                MergeKey::AudioGain(id) => {
                    let source = incoming
                        .audio
                        .get(&id)
                        .context("Incoming audio gain no longer exists")?;
                    let target = output
                        .audio
                        .iter_mut()
                        .find(|c| c.id == id)
                        .context("Current audio gain target no longer exists")?;
                    target.gain = source.gain;
                }
                MergeKey::Transition(id) => {
                    let settings = incoming
                        .seam(id)
                        .context("Incoming transition no longer exists")?;
                    let target = output
                        .transitions
                        .iter_mut()
                        .find(|c| c.after_id == id)
                        .context("Current transition target no longer exists")?;
                    ensure!(
                        settings.duration_ms == target.duration_ms,
                        "Transition duration changed"
                    );
                    // Stage all chosen settings before validating: a valid pair
                    // may exchange Graph slots at the project cap.
                    target.kind = settings.kind;
                    update(&mut output.transition_projections, id, settings.projection);
                    update(&mut output.transition_graphs, id, settings.graph.cloned());
                    update(&mut output.motion_transitions, id, settings.motion.cloned());
                }
                MergeKey::TimelineStructure | MergeKey::Other => {
                    unreachable!("checked Incoming rows")
                }
            }
        }
        output
            .validate()
            .context("Selected branch changes would make the timeline invalid")?;
        ensure!(
            structural_changes(current, &output).is_empty()
                && other_changes(&View::new(current), &View::new(&output)).is_empty()
                && output.video_spans() == current.video_spans()
                && output.duration_ms() == current.duration_ms(),
            "Branch changes would change unsupported timeline state, clock or geometry"
        );
        authorize_edit(current, &output)?;
        Ok(output)
    }
}

fn can_merge_sibling_key(key: MergeKey) -> bool {
    matches!(key, MergeKey::ClipLook(_) | MergeKey::ClipVolume(_))
}

fn checked_wire_length(written: usize, next: usize) -> io::Result<usize> {
    written
        .checked_add(next)
        .filter(|&total| total <= MAX_EXACT_TIMELINE_BYTES)
        .ok_or_else(|| io::Error::other("Exact branch timeline exceeds 16 MiB"))
}

#[derive(Default)]
struct ExactTimelineBuffer(Vec<u8>);

impl Write for ExactTimelineBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = checked_wire_length(self.0.len(), bytes.len())?;
        if end > self.0.capacity() {
            // Reserve geometrically, but never request a Vec capacity over
            // the typed timeline cap, even for a very large single write.
            let target = end.next_power_of_two().max(4 * 1024);
            self.0
                .try_reserve_exact(target - self.0.len())
                .map_err(io::Error::other)?;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ExactTimelineComparison<'a> {
    remaining: &'a [u8],
    matched: bool,
    written: usize,
}

impl Write for ExactTimelineComparison<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Keep enforcing the same byte cap even after a mismatch; this
        // otherwise just streams exact bytes against the first timeline.
        self.written = checked_wire_length(self.written, bytes.len())?;
        if let Some(prefix) = self.remaining.get(..bytes.len()) {
            self.matched &= prefix == bytes;
            self.remaining = &self.remaining[bytes.len()..];
        } else {
            self.matched = false;
            self.remaining = &[];
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn same_timeline_bytes(a: &Timeline, b: &Timeline) -> Result<bool> {
    let mut first = ExactTimelineBuffer::default();
    serde_json::to_writer(&mut first, a).context("Cannot verify exact branch timeline state")?;
    let mut comparison = ExactTimelineComparison {
        remaining: &first.0,
        matched: true,
        written: 0,
    };
    serde_json::to_writer(&mut comparison, b)
        .context("Cannot verify exact branch timeline state")?;
    Ok(comparison.matched && comparison.remaining.is_empty())
}

fn exact_timeline(a: &Timeline, b: &Timeline) -> Result<bool> {
    // PartialEq also catches typed state omitted by persistence, while
    // canonical wire equality notices e.g. +0.0 vs -0.0 in untouched data.
    // BranchStore bounds these snapshots before passing them to the plan.
    Ok(a == b && same_timeline_bytes(a, b)?)
}

fn update<T>(map: &mut BTreeMap<u64, T>, id: u64, value: Option<T>) {
    if let Some(value) = value {
        map.insert(id, value);
    } else {
        map.remove(&id);
    }
}

fn add_row(rows: &mut Vec<MergeRow>, row: MergeRow) -> Result<()> {
    ensure!(
        rows.len() < MAX_MERGE_ROWS,
        "Comparison exceeds {MAX_MERGE_ROWS} differences; compare smaller edits"
    );
    rows.push(row);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compare_row<T: PartialEq>(
    rows: &mut Vec<MergeRow>,
    key: MergeKey,
    label: String,
    current: T,
    incoming: T,
    base: Option<T>,
    has_base: bool,
    compatible: bool,
    describe: impl Fn(T) -> String,
    incompatible_note: &'static str,
) -> Result<()> {
    if current == incoming {
        return Ok(());
    }
    let status = if !compatible {
        MergeStatus::Unsupported
    } else if let Some(base) = &base {
        if &current == base {
            MergeStatus::Incoming
        } else if &incoming == base {
            MergeStatus::Current
        } else {
            MergeStatus::Conflict
        }
    } else if has_base {
        // Even a geometrically matching pair cannot adopt a group that did
        // not exist on a compatible target in the explicitly chosen base.
        MergeStatus::Unsupported
    } else {
        MergeStatus::Unbased
    };
    let current = describe(current);
    let incoming = describe(incoming);
    let note = match status {
        MergeStatus::Unsupported => Some(incompatible_note.to_owned()),
        MergeStatus::Conflict => {
            Some("Обе версии изменили эту группу относительно базы.".to_owned())
        }
        MergeStatus::Unbased => {
            Some("Без явной базы изменения можно только просмотреть.".to_owned())
        }
        _ if current == incoming => {
            Some("Типизированные параметры различаются при одинаковом кратком описании.".to_owned())
        }
        _ => None,
    };
    add_row(
        rows,
        MergeRow {
            key,
            status,
            label,
            current,
            incoming,
            base: base.map(describe),
            note,
        },
    )
}

fn canvas(t: &Timeline) -> (u32, u32, u32) {
    (t.base.width, t.base.height, t.base.fps)
}

fn same_clip(a: &Clip, b: &Clip) -> bool {
    a.id == b.id && a.media == b.media && (a.in_ms, a.out_ms) == (b.in_ms, b.out_ms)
}

fn same_audio(a: &AudioClip, b: &AudioClip) -> bool {
    a.id == b.id
        && a.path == b.path
        && a.source_duration_ms == b.source_duration_ms
        && (a.in_ms, a.out_ms, a.start_ms, a.track) == (b.in_ms, b.out_ms, b.start_ms, b.track)
}

fn same_overlay(a: &Overlay, b: &Overlay) -> bool {
    a.id == b.id
        && a.media == b.media
        && (a.in_ms, a.out_ms, a.start_ms) == (b.in_ms, b.out_ms, b.start_ms)
}

fn pairwise<T>(a: &[T], b: &[T], same: impl Fn(&T, &T) -> bool) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
}

fn structural_changes(a: &Timeline, b: &Timeline) -> Vec<&'static str> {
    let mut list = Vec::new();
    if a.native_v1 != b.native_v1 {
        list.push("точные кадровые интервалы/формат V1");
    }
    if a.track_locks != b.track_locks {
        list.push("сохранённые блокировки дорожек");
    }
    if canvas(a) != canvas(b) {
        list.push("холст или FPS");
    }
    let pinned_path_changed = a
        .source_relink_pin
        .iter()
        .chain(&b.source_relink_pin)
        .map(|pin| pin.clip_id)
        .chain(
            a.source_relink_group_pin
                .iter()
                .chain(&b.source_relink_group_pin)
                .flat_map(|pin| pin.clip_ids.iter().copied()),
        )
        .any(|clip_id| {
            let locator = |timeline: &Timeline| {
                timeline
                    .base
                    .clips
                    .iter()
                    .find(|clip| clip.id == clip_id)
                    .map(|clip| clip.media.path.as_os_str().to_owned())
            };
            locator(a) != locator(b)
        });
    if pinned_path_changed || !pairwise(&a.base.clips, &b.base.clips, same_clip) {
        list.push("порядок, исходники или обрезка V1");
    }
    if !pairwise(&a.audio, &b.audio, same_audio) {
        list.push("исходники и расположение аудио");
    }
    if a.scene_clips != b.scene_clips {
        list.push("расположение и обрезка живых 3D-клипов");
    }
    if !pairwise(&a.overlays, &b.overlays, same_overlay) {
        list.push("исходники и расположение наложений");
    }
    if a.video_tracks != b.video_tracks
        || a.audio_tracks != b.audio_tracks
        || a.overlay_tracks != b.overlay_tracks
    {
        list.push("дорожки или их назначение");
    }
    if a.v1_gaps != b.v1_gaps
        || a.primary_retimes != b.primary_retimes
        || a.speed_curves != b.speed_curves
    {
        list.push("зазоры или скорость V1");
    }
    if !a
        .transitions
        .iter()
        .map(|t| (t.after_id, t.duration_ms))
        .eq(b.transitions.iter().map(|t| (t.after_id, t.duration_ms)))
    {
        list.push("добавление, удаление, порядок или длина переходов");
    }
    list
}

fn other_changes(a: &View<'_>, b: &View<'_>) -> Vec<&'static str> {
    let mut list = Vec::new();
    // Exhaustive destructuring makes every new Timeline field a deliberate
    // decision: supported group, structural change, or opaque metadata.
    let Timeline {
        base: _,
        native_v1: _,
        track_locks: _,
        transitions: _,
        transition_projections: _,
        transition_graphs: _,
        motion_transitions: _,
        audio: _,
        a1_bell_eq,
        a1_compressor,
        a1_gain_envelope,
        source_relink_group_pin,
        source_relink_pin,
        hfr_pitch_audio,
        detached_audio,
        overlays,
        titles,
        title_styles,
        captions,
        captions_visible,
        overlay_tracks: _,
        video_tracks: _,
        audio_tracks: _,
        visual_fx,
        track_matte,
        pip_chroma,
        v1_gaps: _,
        transform_fx,
        primary_retimes: _,
        speed_curves: _,
        color_grades,
        motion_blurs: _,
        motion_bindings,
        motion_source_paced,
        angle_alignment,
        impact_pulses,
        impact_chroma,
        impact_duck_offsets,
        impact_flash_offsets,
        impact_x_displacement,
        motion_stabilize,
        beat_markers,
        event_markers,
        v1_sdr_lut,
        temporal_strokes,
        temporal_follows,
        temporal_impacts,
        scenes3d,
        scene_clips: _,
    } = a.t;
    let other_overlay_grade =
        b.t.color_grades
            .iter()
            .filter(|(id, _)| !b.clips.contains_key(*id));
    if !color_grades
        .iter()
        .filter(|(id, _)| !a.clips.contains_key(*id))
        .eq(other_overlay_grade)
        || overlays.iter().any(|o| {
            b.overlays.get(&o.id).is_some_and(|ob| {
                (o.x, o.y, o.width, o.opacity) != (ob.x, ob.y, ob.width, ob.opacity)
            })
        })
    {
        list.push("цвет или положение наложений");
    }
    if source_relink_group_pin != &b.t.source_relink_group_pin {
        list.push("отпечаток группы исходника V1");
    }
    if source_relink_pin != &b.t.source_relink_pin {
        list.push("отпечаток исходника V1");
    }
    if hfr_pitch_audio != &b.t.hfr_pitch_audio {
        list.push("замедленный исходный звук HFR");
    }
    let bell_changed = a1_bell_eq != &b.t.a1_bell_eq;
    let compressor_changed = a1_compressor != &b.t.a1_compressor;
    if (bell_changed || compressor_changed)
        && (a.t.a1_bell_compressor_chain().is_some() || b.t.a1_bell_compressor_chain().is_some())
    {
        list.push("цепочка Bell EQ → компрессор A1");
    } else {
        if bell_changed {
            list.push("Bell EQ на A1");
        }
        if compressor_changed {
            list.push("компрессор A1");
        }
    }
    if a1_gain_envelope != &b.t.a1_gain_envelope {
        list.push("огибающая громкости A1");
    }
    if detached_audio != &b.t.detached_audio {
        list.push("отделённый исходный звук / J–L");
    }
    if titles != &b.t.titles || title_styles != &b.t.title_styles {
        list.push("титры");
    }
    if captions != &b.t.captions || captions_visible != &b.t.captions_visible {
        list.push("субтитры");
    }
    if visual_fx != &b.t.visual_fx || transform_fx != &b.t.transform_fx {
        list.push("маски и анимация слоёв");
    }
    if motion_bindings != &b.t.motion_bindings || motion_source_paced != &b.t.motion_source_paced {
        list.push("Motion DNA");
    }
    if angle_alignment != &b.t.angle_alignment {
        // Preserve the digest/anchors in snapshots; don't silently offer
        // a selective merge that bypasses their file witnesses.
        list.push("сохранённая синхропара A/B");
    }
    if track_matte != &b.t.track_matte {
        list.push("яркостная маска с соседней дорожки");
    }
    if pip_chroma != &b.t.pip_chroma {
        list.push("цветовой ключ SDR слоя V2+");
    }
    if impact_pulses != &b.t.impact_pulses {
        list.push("Impact");
    }
    if impact_chroma != &b.t.impact_chroma {
        list.push("Impact: сдвиг цветности");
    }
    if impact_duck_offsets != &b.t.impact_duck_offsets {
        list.push("Impact: сдвиг Duck");
    }
    if impact_flash_offsets != &b.t.impact_flash_offsets {
        list.push("Impact: смещение вспышки");
    }
    if impact_x_displacement != &b.t.impact_x_displacement {
        list.push("Impact: горизонтальное смещение X");
    }
    if motion_stabilize != &b.t.motion_stabilize {
        list.push("стабилизация фона XY на V1");
    }
    if beat_markers != &b.t.beat_markers {
        list.push("Rhythm");
    }
    if event_markers != &b.t.event_markers {
        list.push("метки наблюдений источника");
    }
    if v1_sdr_lut != &b.t.v1_sdr_lut {
        list.push("SDR LUT клипа V1");
    }
    if scenes3d != &b.t.scenes3d {
        list.push("ресурсы живых 3D-сцен");
    }
    if temporal_follows != &b.t.temporal_follows {
        list.push("привязка к движению Temporal Brush");
    }
    if temporal_impacts != &b.t.temporal_impacts {
        list.push("огибающая Impact для Temporal Brush");
    }
    if temporal_strokes != &b.t.temporal_strokes {
        let half_changed = a.t.temporal_half_speed_binding() != b.t.temporal_half_speed_binding();
        let double_changed =
            a.t.temporal_double_speed_binding() != b.t.temporal_double_speed_binding();
        if half_changed {
            list.push("Temporal Brush ½");
        }
        if double_changed {
            list.push("Temporal Brush 2×");
        }
        let echo_changed = a.t.temporal_frame_echo_binding() != b.t.temporal_frame_echo_binding();
        if echo_changed {
            list.push("Temporal Brush Frame Echo");
        }
        if !half_changed && !double_changed && !echo_changed {
            list.push("Temporal Brush");
        }
    }
    list
}

fn gain(value: f32) -> String {
    format!("{value}×")
}

fn structure_summary(t: &Timeline) -> String {
    format!(
        "{}×{} / {} FPS · V1: {} · слои: {} · аудио: {} · стыки: {} · {} мс",
        t.base.width,
        t.base.height,
        t.base.fps,
        t.base.clips.len(),
        t.overlays.len(),
        t.audio.len(),
        t.transitions.len(),
        t.duration_ms()
    )
}

fn other_summary(t: &Timeline) -> String {
    let mut impact = if t.impact_chroma.is_empty() {
        t.impact_pulses.len().to_string()
    } else {
        format!(
            "{} (сдвиг цветности: {})",
            t.impact_pulses.len(),
            t.impact_chroma.len()
        )
    };
    if !t.impact_duck_offsets.is_empty() {
        use std::fmt::Write as _;
        let _ = write!(impact, " (сдвиг Duck: {})", t.impact_duck_offsets.len());
    }
    if !t.impact_flash_offsets.is_empty() {
        use std::fmt::Write as _;
        let _ = write!(
            impact,
            " (смещение вспышки: {})",
            t.impact_flash_offsets.len()
        );
    }
    let matte = t.track_matte.as_ref().map_or_else(String::new, |binding| {
        format!(
            " · яркостная маска #{} → #{}",
            binding.donor_id, binding.target_id
        )
    });
    let observations = if t.event_markers.is_empty() {
        String::new()
    } else {
        format!(" · метки наблюдений: {}", t.event_markers.len())
    };
    let lut = t.v1_sdr_lut.as_ref().map_or_else(String::new, |binding| {
        format!(
            " · SDR LUT V1 #{}: {}³, {}%",
            binding.clip_id,
            binding.cube.size(),
            binding.strength,
        )
    });
    let envelope = t
        .a1_gain_envelope
        .as_ref()
        .map_or_else(String::new, |curve| {
            format!(
                " · огибающая A1 #{}: {} ключей",
                curve.clip_id,
                curve.keys.len()
            )
        });
    let relink = t
        .source_relink_pin
        .as_ref()
        .map_or_else(String::new, |pin| {
            format!(" · отпечаток исходника V1 #{}", pin.clip_id)
        });
    let group_relink = t
        .source_relink_group_pin
        .as_ref()
        .map_or_else(String::new, |pin| {
            format!(" · отпечаток группы V1: {} клипов", pin.clip_ids.len())
        });
    let bell = t.a1_bell_eq.as_ref().map_or_else(String::new, |settings| {
        format!(
            " · Bell EQ A1 #{}: {} Гц",
            settings.clip_id, settings.center_hz
        )
    });
    let compressor = t
        .a1_compressor
        .as_ref()
        .map_or_else(String::new, |settings| {
            format!(" · компрессор A1 #{}", settings.clip_id)
        });
    let chain = t
        .a1_bell_compressor_chain()
        .map_or_else(String::new, |(bell, _)| {
            format!(" · цепочка Bell EQ → компрессор A1 #{}", bell.clip_id)
        });
    format!(
        "Титры: {} · субтитры: {} · Impact: {} · Rhythm: {} · Temporal Brush: {} · отделённый звук: {}{}{}{}{}{}{}{}{}{}",
        t.titles.len(),
        t.captions.len(),
        impact,
        t.beat_markers.len(),
        t.temporal_strokes.values().map(Vec::len).sum::<usize>(),
        t.detached_audio.len(),
        matte,
        observations,
        lut,
        envelope,
        relink,
        group_relink,
        bell,
        compressor,
        chain
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{foundation::graph::TransitionPreset, model::Media, rhythm::BeatMarker};
    use std::path::Path;

    fn fixtures(path: &Path, n: usize) -> Timeline {
        let mut t = Timeline::default();
        for j in 0..n {
            t.append_video(Media {
                path: path.join(format!("синтетика #{j}.mkv")),
                duration_ms: 2_500,
                has_audio: true,
            })
            .unwrap();
        }
        let audio_id = t.fresh_id().unwrap();
        t.audio.push(AudioClip {
            id: audio_id,
            path: path.join("стерео.wav"),
            source_duration_ms: 2_000,
            in_ms: 125,
            out_ms: 1_500,
            start_ms: 270,
            gain: 1.0,
            track: t.audio_tracks[0].id,
        });
        t.validate().unwrap();
        t
    }

    fn status(plan: &MergePlan, key: MergeKey) -> Option<MergeStatus> {
        plan.rows()
            .iter()
            .find(|row| row.key == key)
            .map(|row| row.status)
    }

    #[test]
    fn constant_mix_curve_in_any_revision_is_visible_but_never_selectively_merged() -> Result<()> {
        use crate::foundation::graph::{NodeId, PublishedCurveKey, PublishedField};
        let tmp = tempfile::tempdir()?;
        let mut base = fixtures(tmp.path(), 2);
        base.base.fps = 60;
        let id = base.base.clips[0].id;
        let mixed = MergeKey::Transition(id);
        let gain = MergeKey::AudioGain(base.audio[0].id);
        let static_mix = TransitionPreset::keyframed_mix();
        base.set_transition_graph(id, 500, static_mix.clone())?;
        let mut curve = static_mix.clone();
        curve.set_published_animation(
            NodeId(3),
            PublishedField::ConstantValue,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.0,
                },
                PublishedCurveKey {
                    at_permille: 333,
                    value: 0.72,
                },
                PublishedCurveKey {
                    at_permille: 667,
                    value: 0.30,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 1.0,
                },
            ]),
        )?;
        let mut incoming = base.clone();
        incoming.set_transition_graph(id, 500, curve.clone())?;
        incoming.audio[0].gain = 0.75;
        let staged = MergePlan::compare(Some(&base), &base, &incoming)?;
        assert_eq!(status(&staged, mixed), Some(MergeStatus::Unsupported));
        assert_eq!(status(&staged, gain), Some(MergeStatus::Incoming));
        assert!(staged.apply(&base, &[mixed]).is_err());
        let only_audio = staged.apply(&base, &[gain])?;
        assert_eq!(only_audio.audio[0].gain, 0.75);
        assert_eq!(only_audio.transition_graph(id), Some(&static_mix));
        let order_reversed = MergePlan::compare(Some(&base), &incoming, &base)?;
        assert_eq!(
            status(&order_reversed, mixed),
            Some(MergeStatus::Unsupported)
        );
        assert!(order_reversed.apply(&incoming, &[mixed]).is_err());
        let mut incoming_static = base.clone();
        let mut new_static = static_mix.clone();
        new_static.set_published_value(NodeId(3), PublishedField::ConstantValue, 0.66)?;
        incoming_static.set_transition_graph(id, 500, new_static)?;
        let inherited_mix = MergePlan::compare(Some(&incoming), &base, &incoming_static)?;
        assert_eq!(
            status(&inherited_mix, mixed),
            Some(MergeStatus::Unsupported)
        );
        assert!(inherited_mix.apply(&base, &[mixed]).is_err());
        assert_eq!(incoming.transition_graph(id), Some(&curve));
        Ok(())
    }

    #[test]
    fn track_matte_is_visible_but_never_selectively_merged() -> Result<()> {
        use crate::timeline::{TrackMatte, TrackMatteMode};
        let tmp = tempfile::tempdir()?;
        let mut saved = fixtures(tmp.path(), 2);
        let target_lane = saved.video_tracks[0].id;
        let donor_lane = if saved.video_tracks.len() < 2 {
            saved.add_track(TrackKind::Video, "Matte".to_owned())?
        } else {
            saved.video_tracks[1].id
        };
        let mut pair = Vec::new();
        for (i, lane) in [target_lane, donor_lane].into_iter().enumerate() {
            let id = saved.fresh_id()?;
            saved.overlays.push(Overlay {
                id,
                media: Media {
                    path: tmp.path().join(format!("Layer {i}.mkv")),
                    duration_ms: 2_500,
                    has_audio: false,
                },
                in_ms: 100 + i as u64 * 100,
                out_ms: 1_100 + i as u64 * 100,
                start_ms: 200,
                x: 0.1,
                y: 0.1,
                width: 0.5,
                opacity: 1.0,
            });
            saved.set_overlay_track(id, lane)?;
            pair.push(id);
        }
        let mut incoming = saved.clone();
        let base_id = incoming.base.clips[0].id;
        incoming.base.clips[0].volume = 0.75;
        incoming.set_track_matte(Some(TrackMatte {
            target_id: pair[0],
            donor_id: pair[1],
            mode: TrackMatteMode::LumaInverted,
            strength_per_mille: 875,
        }))?;
        let plan = MergePlan::compare(Some(&saved), &saved, &incoming)?;
        assert_eq!(
            status(&plan, MergeKey::Other),
            Some(MergeStatus::Unsupported)
        );
        let opaque = plan
            .rows()
            .iter()
            .find(|row| row.key == MergeKey::Other)
            .unwrap();
        assert!(opaque.incoming.contains("яркостная маска"));
        assert!(plan.check_supported_branch_child().is_err());
        assert!(plan.apply(&saved, &[MergeKey::Other]).is_err());
        let result = plan.apply(&saved, &[MergeKey::ClipVolume(base_id)])?;
        assert_eq!(result.base.clips[0].volume, 0.75);
        assert!(result.track_matte.is_none());
        assert_eq!(result.overlays, saved.overlays);
        let keep_current = MergePlan::compare(Some(&saved), &incoming, &saved)?;
        assert_eq!(
            status(&keep_current, MergeKey::Other),
            Some(MergeStatus::Unsupported)
        );
        assert!(keep_current.apply(&incoming, &[MergeKey::Other]).is_err());
        Ok(())
    }

    #[test]
    fn a1_envelope_is_visible_but_never_selectively_merged() -> Result<()> {
        use crate::a1_gain_envelope::{A1GainEnvelope, A1GainKey};
        let tmp = tempfile::tempdir()?;
        let mut base = fixtures(tmp.path(), 2);
        // The general merge fixture defaults to 30 FPS, outside A1 V1.
        base.base.fps = 60;
        let picture = base.base.clips[0].id;
        let audio = base.audio[0].id;
        let visible_samples = base.a1_gain_target_samples(audio)?;
        let mut incoming = base.clone();
        incoming.set_a1_gain_envelope(A1GainEnvelope {
            clip_id: audio,
            visible_samples,
            keys: vec![
                A1GainKey {
                    sample: 0,
                    gain_permille: 1000,
                },
                A1GainKey {
                    sample: visible_samples - 1,
                    gain_permille: 500,
                },
            ],
        })?;
        incoming.base.clips[0].volume = 0.5;
        let plan = MergePlan::compare(Some(&base), &base, &incoming)?;
        assert_eq!(
            status(&plan, MergeKey::Other),
            Some(MergeStatus::Unsupported)
        );
        assert!(plan
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.incoming.contains("огибающая A1")));
        assert!(plan.check_supported_branch_child().is_err());
        assert!(plan.apply(&base, &[MergeKey::Other]).is_err());
        let mixed = plan.apply(&base, &[MergeKey::ClipVolume(picture)])?;
        assert!(mixed.a1_gain_envelope.is_none());
        assert_eq!(mixed.base.clips[0].volume, 0.5);
        Ok(())
    }

    #[test]
    fn exact_status_table_selects_one_group_and_rejects_mixed_invalid_choices() {
        let dir = tempfile::tempdir().unwrap();
        let base = fixtures(dir.path(), 3);
        let id = base.base.clips[0].id;
        let id2 = base.base.clips[1].id;
        let audio_id = base.audio[0].id;
        let mut current = base.clone();
        let mut incoming = base.clone();
        current.base.clips[0].volume = 0.6;
        current.base.clips[1].volume = 0.7;
        incoming.base.clips[1].volume = 0.25;
        incoming.audio[0].gain = 0.35;
        incoming.base.clips[0].blur_frames = 4;
        incoming
            .set_color_grade(
                id,
                ColorGrade {
                    brightness: 0.15,
                    ..ColorGrade::default()
                },
            )
            .unwrap();
        incoming
            .set_motion_blur(
                id,
                Some(MotionBlur {
                    amount: 25,
                    ..MotionBlur::default()
                }),
            )
            .unwrap();
        // Both independently changed to the same value: nothing to merge.
        current.base.clips[2].volume = 0.5;
        incoming.base.clips[2].volume = 0.5;
        let plan = MergePlan::compare(Some(&base), &current, &incoming).unwrap();
        assert_eq!(plan.rows().len(), 4);
        assert_eq!(
            status(&plan, MergeKey::ClipVolume(id)),
            Some(MergeStatus::Current)
        );
        assert_eq!(
            status(&plan, MergeKey::ClipVolume(id2)),
            Some(MergeStatus::Conflict)
        );
        assert_eq!(
            status(&plan, MergeKey::AudioGain(audio_id)),
            Some(MergeStatus::Incoming)
        );
        assert_eq!(
            status(&plan, MergeKey::ClipLook(id)),
            Some(MergeStatus::Incoming)
        );
        let applied = plan.apply(&current, &[MergeKey::ClipLook(id)]).unwrap();
        let mut expected = current.clone();
        expected.base.clips[0].blur_frames = incoming.base.clips[0].blur_frames;
        expected.color_grades = incoming.color_grades.clone();
        expected.motion_blurs = incoming.motion_blurs.clone();
        assert_eq!(applied, expected);
        for bad in [
            vec![],
            vec![MergeKey::ClipLook(id), MergeKey::ClipLook(id)],
            vec![MergeKey::ClipLook(id), MergeKey::ClipVolume(id2)],
            vec![MergeKey::ClipVolume(id)],
            vec![MergeKey::Other],
        ] {
            assert!(plan.apply(&current, &bad).is_err());
        }
        let mut stale = current.clone();
        stale
            .set_beat_markers(vec![BeatMarker { id: 1, sample: 551 }])
            .unwrap();
        assert!(plan.apply(&stale, &[MergeKey::ClipLook(id)]).is_err());
    }

    #[test]
    fn unsupported_structure_and_metadata_do_not_hide_an_unrelated_eligible_group() {
        let dir = tempfile::tempdir().unwrap();
        let base = fixtures(dir.path(), 3);
        let mut incoming = base.clone();
        let id = base.base.clips[0].id;
        let changed_source = base.base.clips[1].id;
        let audio = base.audio[0].id;
        incoming.base.clips[0].volume = 0.3;
        incoming.base.clips[1].media.path = dir.path().join("новый-исходник.mkv");
        incoming.base.clips[1].volume = 0.45;
        incoming.audio[0].in_ms += 10;
        incoming.audio[0].gain = 0.75;
        incoming
            .set_beat_markers(vec![BeatMarker { id: 1, sample: 550 }])
            .unwrap();
        let plan = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
        assert_eq!(
            status(&plan, MergeKey::ClipVolume(id)),
            Some(MergeStatus::Incoming)
        );
        for key in [
            MergeKey::TimelineStructure,
            MergeKey::Other,
            MergeKey::ClipVolume(changed_source),
            MergeKey::AudioGain(audio),
        ] {
            assert_eq!(
                status(&plan, key),
                Some(MergeStatus::Unsupported),
                "{key:?}"
            );
        }
        let out = plan.apply(&base, &[MergeKey::ClipVolume(id)]).unwrap();
        let mut expected = base.clone();
        expected.base.clips[0].volume = 0.3;
        assert_eq!(out, expected);
        let no_base = MergePlan::compare(None, &base, &incoming).unwrap();
        assert_eq!(
            status(&no_base, MergeKey::ClipVolume(id)),
            Some(MergeStatus::Unbased)
        );
        assert!(no_base.apply(&base, &[MergeKey::ClipVolume(id)]).is_err());
        let mut another = incoming.clone();
        another
            .set_beat_markers(vec![BeatMarker { id: 1, sample: 751 }])
            .unwrap();
        let another_plan = MergePlan::compare(Some(&base), &base, &another).unwrap();
        assert_eq!(plan.rows(), another_plan.rows()); // same opaque summaries
        assert_ne!(plan, another_plan); // whole revision identity still differs
    }

    #[test]
    fn same_duration_graph_adoption_does_not_change_wall_clock_or_neighbors() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = fixtures(dir.path(), 3);
        base.base.fps = 29;
        let id = base.base.clips[0].id;
        base.set_transition(id, Some((TransitionKind::Dissolve, 425)))
            .unwrap();
        let mut incoming = base.clone();
        let graph = TransitionPreset::iris();
        incoming
            .set_transition_graph(id, 425, graph.clone())
            .unwrap();
        let plan = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
        assert_eq!(
            status(&plan, MergeKey::Transition(id)),
            Some(MergeStatus::Incoming)
        );
        let out = plan.apply(&base, &[MergeKey::Transition(id)]).unwrap();
        assert_eq!(out, incoming);
        assert_eq!(out.transition_graph(id), Some(&graph));
        assert_eq!(out.video_spans(), base.video_spans());
        assert_eq!(out.duration_ms(), base.duration_ms());

        incoming.set_transition_graph(id, 500, graph).unwrap();
        let unsupported = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
        assert_eq!(
            status(&unsupported, MergeKey::Transition(id)),
            Some(MergeStatus::Unsupported)
        );
        assert!(unsupported
            .apply(&base, &[MergeKey::Transition(id)])
            .is_err());
        incoming.set_transition(id, None).unwrap();
        let removed = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
        assert_eq!(
            status(&removed, MergeKey::TimelineStructure),
            Some(MergeStatus::Unsupported)
        );
        assert!(removed
            .apply(&base, &[MergeKey::TimelineStructure])
            .is_err());
    }

    #[test]
    fn graph_review_explains_typed_reveal_and_ports_without_changing_summary_or_apply() {
        use crate::foundation::graph::{GraphNode, NodeId};
        let dir = tempfile::tempdir().unwrap();
        let mut base = fixtures(dir.path(), 3);
        let id = base.base.clips[0].id;
        let graph = TransitionPreset::iris();
        base.set_transition_graph(id, 360, graph.clone()).unwrap();
        let mut changed = graph.clone();
        for node in &mut changed.graph.nodes {
            match &mut node.kind {
                GraphNodeKind::Reveal { shape, feather, .. } => {
                    *shape = RevealShape::RightToLeft;
                    *feather = 0.075;
                }
                GraphNodeKind::Progress { ease } => *ease = GraphEase::Linear,
                _ => {}
            }
        }
        let mut incoming = base.clone();
        incoming
            .set_transition_graph(id, 360, changed.clone())
            .unwrap();
        let plan = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
        let row = &plan.rows()[0];
        assert_eq!(row.current, row.incoming);
        assert_eq!(row.status, MergeStatus::Incoming);
        let note = row.note.as_deref().unwrap();
        for phrase in [
            "радиально → справа налево",
            "0.1 → 0.075",
            "плавная → линейная",
            "#3",
            "#5",
        ] {
            assert!(note.contains(phrase), "missing {phrase} in {note}");
        }
        assert_eq!(plan.apply(&base, &[row.key]).unwrap(), incoming);

        let mut rewired = graph.clone();
        for node in &mut rewired.graph.nodes {
            if let GraphNodeKind::Crossfade { a, b, .. } = &mut node.kind {
                std::mem::swap(a, b);
            }
        }
        let note = graph_review_note(&graph, &rewired).unwrap();
        assert!(note.contains("#1/RGBA → #2/RGBA"), "{note}");
        let prev_output = rewired.graph.output.node;
        let kind = rewired
            .graph
            .nodes
            .iter()
            .find(|node| node.id == prev_output)
            .unwrap()
            .kind;
        let output = NodeId(6);
        rewired.graph.nodes.push(GraphNode { id: output, kind });
        rewired.graph.output = PortRef::rgba(output);
        rewired.name.push_str(" 2");
        rewired.validate().unwrap();
        let note = graph_review_note(&graph, &rewired).unwrap();
        assert!(
            note.contains("имя пресета изменено") && note.contains("выход #4/RGBA → #6/RGBA"),
            "{note}"
        );
        assert!(note.chars().count() < 500);
    }

    #[test]
    fn selection_is_validated_as_one_transaction_at_the_graph_cap() {
        let dir = tempfile::tempdir().unwrap();
        let n = crate::timeline::MAX_TRANSITION_GRAPHS;
        let mut base = fixtures(dir.path(), n + 2);
        let ids: Vec<_> = base.base.clips.iter().map(|c| c.id).collect();
        base.set_transition(ids[0], Some((TransitionKind::Dissolve, 300)))
            .unwrap();
        for &id in &ids[1..=n] {
            base.set_transition_graph(id, 300, TransitionPreset::iris())
                .unwrap();
        }
        let mut incoming = base.clone();
        incoming
            .set_transition(ids[n], Some((TransitionKind::Dissolve, 300)))
            .unwrap();
        incoming
            .set_transition_graph(ids[0], 300, TransitionPreset::sweep())
            .unwrap();
        let plan = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
        assert!(plan.apply(&base, &[MergeKey::Transition(ids[0])]).is_err());
        // Growing the map first would temporarily exceed the limit. Final validation
        // is what matters, and the selection order doesn't change the result.
        let both = [MergeKey::Transition(ids[0]), MergeKey::Transition(ids[n])];
        assert_eq!(plan.apply(&base, &both).unwrap(), incoming);
        assert_eq!(plan.apply(&base, &[both[1], both[0]]).unwrap(), incoming);
    }

    #[test]
    fn comparison_never_silently_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let base = fixtures(dir.path(), MAX_MERGE_ROWS + 1);
        let mut incoming = base.clone();
        for clip in &mut incoming.base.clips[..MAX_MERGE_ROWS] {
            clip.volume = 0.75;
        }
        assert_eq!(
            MergePlan::compare(Some(&base), &base, &incoming)
                .unwrap()
                .rows()
                .len(),
            MAX_MERGE_ROWS
        );
        incoming.base.clips[MAX_MERGE_ROWS].volume = 0.75;
        assert!(MergePlan::compare(Some(&base), &base, &incoming).is_err());
    }
}

#[cfg(test)]
mod native_clock_comparison_tests {
    use super::*;
    use crate::autocut::{plan_autocut, AutoCutOptions};
    use crate::autocut_grid::AutoCutGrid;
    use crate::model::Media;
    use crate::precision_edit::{plan_native, Operation};

    #[test]
    fn exact_v1_format_is_not_a_legacy_branch_merge_or_autocut_input() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut v2 = Timeline::default();
        v2.base.fps = 120;
        let id = v2.append_video(Media {
            path: dir.path().join("fixture.mp4"),
            duration_ms: 2_000,
            has_audio: false,
        })?;
        v2.trim_video(0, 250, 1_000)?;
        let native = plan_native(&v2, id, Operation::Slip, 1, false)?
            .context("missing native forward edit")?
            .timeline;
        let v18 = plan_native(&native, id, Operation::Slip, -1, false)?
            .context("missing native return edit")?
            .timeline;
        assert_eq!(v2.base, v18.base);
        assert!(v18.native_v1.is_some());
        let plan = MergePlan::compare(Some(&v2), &v2, &v18)?;
        let row = plan
            .rows()
            .iter()
            .find(|r| r.key == MergeKey::TimelineStructure)
            .context("missing exact-clock change")?;
        assert_eq!(row.status, MergeStatus::Unsupported);
        assert!(row.note.as_deref().is_some_and(|s| s.contains("кадровые")));
        let grid = AutoCutGrid {
            audio_id: 1,
            samples: vec![0, 24_000, 48_000, 72_000],
            confidence: None,
        };
        let error = plan_autocut(&v18, &grid, &[id], &[], AutoCutOptions::default())
            .expect_err("native clock must not be copied through the legacy AutoCut planner");
        assert!(error.to_string().contains("точные кадровые интервалы"));
        assert_eq!(v2.base, v18.base);
        Ok(())
    }
}

#[cfg(test)]
mod track_edit_merge_tests {
    use super::*;
    use crate::model::Media;

    #[test]
    fn selective_merge_does_not_bypass_a_current_v1_edit_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut common = Timeline::default();
        let id = common.append_video(Media {
            path: dir.path().join("one.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        let mut incoming = common.clone();
        incoming.base.clips[0].volume = 0.4;
        let mut current = common.clone();
        current.set_edit_lock(Lane::V1, true)?;
        let plan = MergePlan::compare(Some(&common), &current, &incoming)?;
        let row = plan
            .rows()
            .iter()
            .find(|r| r.key == MergeKey::ClipVolume(id))
            .context("missing locked V1 gain row")?;
        assert_eq!(row.status, MergeStatus::Unsupported);
        assert!(plan.apply(&current, &[row.key]).is_err());
        assert_eq!(current.base, common.base);
        assert!(current.track_locks.is_edit_locked(Lane::V1));
        Ok(())
    }
}
