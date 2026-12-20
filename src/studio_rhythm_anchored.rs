//! Finite markers authored from two explicit Program sample positions.
use super::*;
use kadrs::rhythm_anchored_review::{
    prepare_anchored_rhythm_review, AnchoredRhythmReview, AnchoredRhythmSelection,
};

const STALE: &str = "Условия изменились. Проверьте ручную сетку заново. Маркеры не изменились.";

#[derive(Default)]
pub(super) struct AnchoredUi {
    fields: Fields,
    checked: Option<Checked>,
    notice: Option<(String, bool)>,
    last_pass: Option<u64>,
}

#[derive(Default)]
struct Fields {
    first: String,
    second: String,
    count: String,
}

impl Fields {
    fn parse(
        &self,
        clip_id: u64,
        offset_ms: u64,
        duration_ms: u64,
    ) -> Option<AnchoredRhythmSelection> {
        let first = unsigned(&self.first)?;
        let second = unsigned(&self.second)?;
        let count = unsigned(&self.count)?;
        (3..=64)
            .contains(&count)
            .then_some(AnchoredRhythmSelection {
                clip_id,
                offset_ms,
                duration_ms,
                first,
                second,
                count: count as usize,
            })
    }
}

fn unsigned(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

struct Checked {
    stamp: Stamp,
    receipt: AnchoredRhythmReview,
}

struct Stamp {
    project: Option<PathBuf>,
    rev: u64,
    selection: Option<Selection>,
    request: AnchoredRhythmSelection,
}

impl Stamp {
    fn matches(
        &self,
        project: Option<&Path>,
        rev: u64,
        selection: Option<Selection>,
        request: Option<AnchoredRhythmSelection>,
    ) -> bool {
        self.project.as_deref() == project
            && self.rev == rev
            && self.selection == selection
            && Some(self.request) == request
    }
}

impl AnchoredUi {
    pub(super) fn discard(&mut self) {
        self.checked = None;
        self.notice = None;
    }

    pub(super) fn retire_covered(&mut self) {
        if self.checked.take().is_some() {
            self.say(STALE, true);
        }
    }

    fn keep_visible_pass(&mut self, pass: u64) {
        if self
            .last_pass
            .replace(pass)
            .is_some_and(|previous| previous != pass && previous.wrapping_add(1) != pass)
        {
            self.retire_covered();
        }
    }

    fn say(&mut self, notice: impl Into<String>, error: bool) {
        self.notice = Some((notice.into(), error));
    }
}

pub(super) fn modal_action(
    was_anchored: bool,
    is_anchored: bool,
    top: bool,
    should_close: bool,
    action: Option<Action>,
) -> Option<Action> {
    if top && (should_close || matches!(action, Some(Action::Close))) {
        Some(Action::Close)
    } else if !top || was_anchored != is_anchored {
        None
    } else {
        action
    }
}

fn request(state: &RhythmUi) -> Option<AnchoredRhythmSelection> {
    let source = state.source.as_ref()?;
    state
        .anchored
        .fields
        .parse(source.id, state.offset_ms, state.duration_ms)
}

impl Studio {
    /// Busy checks affect only the anchored command. There is no decode job,
    /// no Preview scheduling, and no per-paint file-system operation.
    pub(super) fn anchored_rhythm_blocked(&self, ctx: &egui::Context) -> Option<&'static str> {
        if self.rhythm15.job.is_some()
            || self.progress.is_some()
            || self.export_cancel.is_some()
            || self.importing
            || self.branch_busy()
            || self.merge18.is_open()
            || self.export13.is_open()
            || self.autocut_write_busy()
            || self.pending.is_some()
            || self.media_proof_switch.is_some()
            || self.auto_caption_switch.is_some()
            || self.closing
            || self.exiting
            || self.recovery_blocks_editor()
            || ctx.input(|i| i.viewport().close_requested())
        {
            return Some("Сначала завершите текущую операцию. Маркеры не изменены.");
        }
        if self.autoplay || self.stream.is_some() {
            return Some("Остановите воспроизведение перед проверкой и применением.");
        }
        let ordinary_a1 = self.rhythm15.source.as_ref().is_some_and(|source| {
            source.track == 0 && !self.cut.detached_audio.contains_key(&source.id)
        });
        if !ordinary_a1 {
            return Some("Выберите отдельный исходный аудиоклип на A1 на вкладке «Анализ».");
        }
        if self.cut.track_locks.is_edit_locked(EditLane::Audio(0)) {
            return Some("Редактирование A1 заблокировано.");
        }
        None
    }

    pub(super) fn sync_anchored_rhythm(&mut self, ctx: &egui::Context, available: bool) {
        let state = &mut self.rhythm15;
        state.anchored.keep_visible_pass(ctx.cumulative_pass_nr());
        let stale = state.anchored.checked.as_ref().is_some_and(|checked| {
            !available
                || state.tab != Tab::Anchored
                || !checked.stamp.matches(
                    self.file.as_deref(),
                    self.rev,
                    self.choice,
                    request(state),
                )
        });
        if stale {
            state.anchored.retire_covered();
        }
    }

    fn anchored_request_now(&self, ctx: &egui::Context) -> Result<AnchoredRhythmSelection> {
        anyhow::ensure!(
            self.rhythm15.open && self.rhythm15.tab == Tab::Anchored,
            "{STALE}"
        );
        if let Some(reason) = self.anchored_rhythm_blocked(ctx) {
            bail!("{reason}");
        }
        self.rhythm15.selection_request()?;
        request(&self.rhythm15)
            .context("Укажите две целые позиции в сэмплах и число маркеров от 3 до 64.")
    }

    pub(super) fn review_anchored_rhythm(&mut self, ctx: &egui::Context) {
        self.rhythm15.anchored.discard();
        let result = (|| {
            let request = self.anchored_request_now(ctx)?;
            let receipt = prepare_anchored_rhythm_review(&self.cut, request)?;
            Ok::<_, anyhow::Error>(Checked {
                stamp: Stamp {
                    project: self.file.clone(),
                    rev: self.rev,
                    selection: self.choice,
                    request,
                },
                receipt,
            })
        })();
        match result {
            Ok(checked) => self.rhythm15.anchored.checked = Some(checked),
            Err(error) => self
                .rhythm15
                .anchored
                .say(format!("Ручная сетка не проверена. {error:#}"), true),
        }
    }

    pub(super) fn apply_anchored_rhythm(&mut self, ctx: &egui::Context) {
        // Taking the receipt up front makes every refusal one-shot, even if a
        // subsequent change restores identical input text or project content.
        let Some(checked) = self.rhythm15.anchored.checked.take() else {
            return;
        };
        let result = (|| {
            let request = self.anchored_request_now(ctx)?;
            anyhow::ensure!(
                checked
                    .stamp
                    .matches(self.file.as_deref(), self.rev, self.choice, Some(request))
                    && checked.receipt.request() == request,
                "{STALE}"
            );
            if checked.receipt.plan().added == 0 {
                return Ok(0);
            }
            // This is a metadata-only edit. The generic clip edit helper also
            // normalizes unrelated effect/transition rows; keep single-undo
            // publication here without invoking those repair routines.
            let mut next = self.cut.clone();
            let added = checked.receipt.apply(&mut next, request)?;
            let markers = std::mem::replace(&mut next.beat_markers, self.cut.beat_markers.clone());
            anyhow::ensure!(
                next == self.cut,
                "Ручная сетка изменила бы другие данные проекта. Маркеры не изменены."
            );
            next.beat_markers = markers;
            authorize_edit(&self.cut, &next)?;
            next.validate()?;
            let previous = std::mem::replace(&mut self.cut, next);
            push(&mut self.history, previous);
            self.redo.clear();
            self.invalidate();
            Ok(added)
        })();
        match result {
            Ok(0) => self.rhythm15.anchored.say("Все позиции уже отмечены. Ничего не изменилось.", false),
            Ok(added) => {
                self.rhythm15.anchored.say(
                    format!("Добавлено вручную: {added}. Существующие маркеры не изменились."),
                    false,
                );
                self.note(format!("Kadrs Rhythm: ручных маркеров добавлено — {added}."));
            }
            Err(error) => self.rhythm15.anchored.say(
                format!("Ручная сетка не применена. Маркеры не изменились. Проверьте сетку заново. {error:#}"),
                true,
            ),
        }
    }
}

fn exact_box(
    ui: &mut egui::Ui,
    key: &'static str,
    text: &mut String,
    hint: &'static str,
    max: usize,
) -> bool {
    ui.add(
        egui::TextEdit::singleline(text)
            .id_salt(key)
            .hint_text(hint)
            .font(egui::TextStyle::Monospace)
            // Retain invalid pasted suffixes instead of turning `64.0`
            // or an overlong sample into an accepted prefix. The parser
            // rejects every string over 20 characters, below this UI bound.
            .char_limit(64)
            .desired_width(if max == 2 { 55.0 } else { 142.0 }),
    )
    .changed()
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    rhythm: &mut RhythmUi,
    blocked: Option<&str>,
) -> Option<Action> {
    section(ui, "РУЧНАЯ СЕТКА · ДВЕ ОПОРЫ", design::MINT);
    ui.label("Вы задаёте два соседних бита и число маркеров. Это не результат распознавания.");
    if let Some(source) = rhythm.source.as_ref() {
        ui.label(
            Rich::new(format!(
                "A{} · {}",
                u16::from(source.track) + 1,
                name(&source.path)
            ))
            .strong(),
        );
        if let Ok(selection) = rhythm.selection_request() {
            if let Some((first, end)) = selection.origin_sample().ok().and_then(|first| {
                let size = selection.duration_ms.checked_mul(SAMPLES_PER_MS)?;
                Some((first, first.checked_add(size)?))
            }) {
                ui.weak(format!(
                    "Выбранный участок Program: [{first}, {end}) сэмплов · 48 кГц."
                ));
            }
        }
    }
    if ui.button("К выбору клипа и участка").clicked() {
        rhythm.anchored.discard();
        return Some(Action::AnchoredRegion);
    }
    if let Some(why) = blocked {
        ui.weak(why);
    }
    ui.separator();
    ui.label("Позиции от начала Program: целые сэмплы, 48 кГц. Не мс и не кадры.");
    let fields = &mut rhythm.anchored.fields;
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label("Первый бит");
        changed |= exact_box(
            ui,
            "kadrs.rhythm.anchored.first",
            &mut fields.first,
            "Сэмпл",
            20,
        );
        ui.label("Второй бит");
        changed |= exact_box(
            ui,
            "kadrs.rhythm.anchored.second",
            &mut fields.second,
            "Сэмпл",
            20,
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Число маркеров");
        changed |= exact_box(
            ui,
            "kadrs.rhythm.anchored.count",
            &mut fields.count,
            "3–64",
            2,
        );
        ui.weak("Включая оба опорных бита. Только вперёд, без округления.");
    });
    if changed {
        rhythm.anchored.discard();
    }
    let valid = request(rhythm).is_some();
    let checked = rhythm.anchored.checked.as_ref();
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !changed && blocked.is_none() && valid,
                egui::Button::new("Проверить ручную сетку"),
            )
            .on_disabled_hover_text("Выберите A1 и введите две целые позиции и число от 3 до 64.")
            .clicked()
        {
            action = Some(Action::ReviewAnchored);
        }
        if ui
            .add_enabled(
                !changed
                    && blocked.is_none()
                    && checked.is_some_and(|c| c.receipt.plan().added > 0),
                mint_button("Применить ручную сетку"),
            )
            .on_disabled_hover_text(
                "Сначала проверьте сетку. Если все позиции уже отмечены, применять нечего.",
            )
            .clicked()
        {
            action = Some(Action::ApplyAnchored);
        }
        if ui
            .add_enabled(checked.is_some(), egui::Button::new("Сбросить проверку"))
            .clicked()
        {
            action = Some(Action::DiscardAnchored);
        }
    });
    if let Some(checked) = checked {
        let plan = checked.receipt.plan();
        let x = checked.stamp.request;
        let last = plan.samples.last().copied().unwrap_or(x.second);
        ui.separator();
        section(ui, "ПРОВЕРЕНО · ЕЩЁ НЕ ПРИМЕНЕНО", design::MINT);
        ui.label(
            Rich::new(format!(
                "Первый {} · второй {} · последний {last}",
                x.first, x.second
            ))
            .monospace()
            .strong(),
        );
        ui.label(format!(
            "Шаг {} сэмплов · ≈{:.2} BPM · всего {} · новых {} · уже есть {}",
            plan.period,
            f64::from(RHYTHM_SAMPLE_RATE) * 60.0 / plan.period as f64,
            plan.samples.len(),
            plan.added,
            plan.reused
        ));
        ui.weak("Точные позиции Program, сэмплы. Существующие маркеры остаются на месте.");
        for row in plan.samples.chunks(8) {
            ui.horizontal_wrapped(|ui| {
                for sample in row {
                    ui.label(Rich::new(sample.to_string()).monospace());
                }
            });
        }
        if plan.added == 0 {
            ui.weak("Все позиции уже отмечены. История не изменится.");
        }
    }
    if let Some((notice, error)) = &rhythm.anchored.notice {
        ui.label(Rich::new(notice).color(if *error { C::LIGHT_RED } else { design::MUTED }));
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_fields_keep_exact_integer_sample_precision() {
        let mut fields = Fields {
            first: "33311".into(),
            second: "57328".into(),
            count: "64".into(),
        };
        let good = fields.parse(41, 125, 8500).unwrap();
        assert_eq!((good.first, good.second, good.count), (33311, 57328, 64));
        assert_eq!(
            (good.clip_id, good.offset_ms, good.duration_ms),
            (41, 125, 8500)
        );
        for bad in [
            "+33311",
            "33 311",
            "33311.0",
            " 33311",
            "٣٣٣١١",
            "18446744073709551616",
        ] {
            fields.first = bad.into();
            assert!(fields.parse(41, 125, 8500).is_none());
        }
        fields.first = "33311".into();
        for bad in ["", "2", "65", "64.0", "000000000000000000064"] {
            fields.count = bad.into();
            assert!(fields.parse(41, 125, 8500).is_none());
        }
    }

    #[test]
    fn modal_close_tab_switch_and_occlusion_cannot_commit_a_coalesced_apply() {
        let apply = Some(Action::ApplyAnchored);
        assert!(matches!(
            modal_action(true, true, true, true, apply),
            Some(Action::Close)
        ));
        assert!(modal_action(true, false, true, false, apply).is_none());
        assert!(modal_action(false, true, true, false, apply).is_none());
        assert!(modal_action(true, true, false, false, apply).is_none());
        assert!(matches!(
            modal_action(true, true, true, false, apply),
            Some(Action::ApplyAnchored)
        ));
    }

    #[test]
    fn authority_matches_project_revision_timeline_selection_and_integer_request() {
        let request = AnchoredRhythmSelection {
            clip_id: 41,
            offset_ms: 125,
            duration_ms: 8500,
            first: 33107,
            second: 57107,
            count: 8,
        };
        let project = PathBuf::from("fixture.kadrs");
        let selection = Some(Selection::Audio(41));
        let stamp = Stamp {
            project: Some(project.clone()),
            rev: 9,
            selection,
            request,
        };
        assert!(stamp.matches(Some(&project), 9, selection, Some(request)));
        assert!(!stamp.matches(Some(&project), 10, selection, Some(request)));
        assert!(!stamp.matches(Some(&project), 9, None, Some(request)));
        assert!(!stamp.matches(Some(Path::new("other.kadrs")), 9, selection, Some(request)));
        assert!(!stamp.matches(
            Some(&project),
            9,
            selection,
            Some(AnchoredRhythmSelection {
                duration_ms: 8450,
                ..request
            })
        ));
    }

    #[test]
    fn detached_manual_ui_writes_one_edit_and_never_resurrects_a_retired_review() -> Result<()> {
        let ctx = egui::Context::default();
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("owned-original.wav");
        // Metadata witness only: native/integration checks use real PCM.
        std::fs::write(&source, b"owned: metadata evidence only")?;
        let mut app = Studio::new(&ctx, Startup::default());
        app.cut.base.fps = 24;
        app.cut.append_video(Media {
            path: temp.path().join("owned-picture.mp4"),
            duration_ms: 2_000,
            has_audio: false,
        })?;
        // The validator admits this harmless inactive row even though the
        // standard clip-edit repair removes it. A metadata edit must keep it.
        let video_id = app.cut.base.clips[0].id;
        app.cut
            .motion_blurs
            .insert(video_id, kadrs::motion_blur::MotionBlur::default());
        app.cut.validate()?;
        let mut clip_edit_candidate = app.cut.clone();
        clip_edit_candidate.repair_tracks_fx();
        assert!(!clip_edit_candidate.motion_blurs.contains_key(&video_id));

        app.cut.audio.push(AudioClip {
            id: 41,
            path: source,
            source_duration_ms: 3_000,
            in_ms: 250,
            out_ms: 2250,
            start_ms: 375,
            gain: 0.75,
            track: 0,
        });
        app.cut.set_beat_markers(vec![BeatMarker {
            id: 300,
            sample: 57124,
        }])?;
        app.select(Selection::Audio(41)); // Selected inspector state isn't a busy flag.
        app.rhythm_open_at(&ctx, 41);
        app.rhythm15.tab = Tab::Anchored;
        app.rhythm15.set_range(125, 1500);
        app.rhythm15.anchored.fields = Fields {
            first: "33107".into(),
            second: "57124".into(),
            count: "3".into(),
        };
        let original = app.cut.clone();
        let rev = app.rev;

        app.review_anchored_rhythm(&ctx);
        assert_eq!(app.cut, original);
        assert!(app.history.is_empty());
        assert_eq!(
            app.rhythm15
                .anchored
                .checked
                .as_ref()
                .unwrap()
                .receipt
                .plan()
                .added,
            2
        );
        app.rhythm15.anchored.keep_visible_pass(6);
        app.rhythm15.anchored.keep_visible_pass(7);
        assert!(app.rhythm15.anchored.checked.is_some());
        app.rhythm15.anchored.keep_visible_pass(9);
        assert!(app.rhythm15.anchored.checked.is_none());
        app.apply_anchored_rhythm(&ctx);
        assert_eq!(app.rev, rev);

        app.review_anchored_rhythm(&ctx);
        app.rhythm15.anchored.fields.count = "4".into();
        app.apply_anchored_rhythm(&ctx); // Late stamp check, even without a paint.
        app.rhythm15.anchored.fields.count = "3".into();
        app.apply_anchored_rhythm(&ctx);
        assert_eq!(app.cut, original);
        assert!(app.history.is_empty());

        app.review_anchored_rhythm(&ctx);
        app.pending = Some(Switch::Quit);
        app.apply_anchored_rhythm(&ctx);
        app.pending = None;
        assert_eq!(app.cut, original);
        assert!(app.history.is_empty());

        app.review_anchored_rhythm(&ctx);
        app.apply_anchored_rhythm(&ctx);
        let result = app.cut.clone();
        let mut expected = original.clone();
        expected.set_beat_markers(vec![
            BeatMarker {
                id: 301,
                sample: 33107,
            },
            BeatMarker {
                id: 300,
                sample: 57124,
            },
            BeatMarker {
                id: 302,
                sample: 81141,
            },
        ])?;
        assert_eq!(result, expected);
        assert_eq!(app.history.len(), 1);
        assert_ne!(app.rev, rev);
        app.review_anchored_rhythm(&ctx);
        assert!(app
            .rhythm15
            .anchored
            .checked
            .as_ref()
            .is_some_and(|c| c.receipt.plan().added == 0));
        app.apply_anchored_rhythm(&ctx);
        assert_eq!(app.history.len(), 1);
        app.undo(false);
        assert_eq!(app.cut, original);
        app.undo(true);
        assert_eq!(app.cut, result);
        Ok(())
    }
}
