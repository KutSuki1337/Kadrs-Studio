//! Timeline Branches first vertical slice: project-local named revisions and safe checkout.
use super::*;
use kadrs::branches::{BranchStore, Restored, Revision, RevisionId, RevisionRow, MAX_NAME_CHARS};

type Listing = Vec<RevisionRow>;
type Refreshed<T> = Result<(T, Result<Listing>)>;

enum Request {
    List,
    Snapshot(String, Box<Timeline>),
    SnapshotChild(String, Box<Timeline>, RevisionId),
    SnapshotNativeSlipChild(String, Box<Timeline>, RevisionId, u64),
    SnapshotWeightModeChild(String, Box<Timeline>, RevisionId, u64),
    Restore(RevisionId, u64, Box<Timeline>),
}
enum Response {
    List(Result<Listing>),
    Snapshot(Refreshed<Revision>),
    Restore(u64, Refreshed<Restored>),
}

#[derive(Default)]
pub(super) struct BranchUi {
    open: bool,
    name: String,
    items: Listing,
    selected: Option<RevisionId>,
    confirm: Option<RevisionId>,
    request: Option<mpsc::Receiver<Response>>,
    message: Option<(String, bool)>,
}

fn parent_badge(parent: Option<RevisionId>) -> String {
    parent.map_or_else(
        || "без род.".to_owned(),
        |id| format!("род. #{:02}", id.get()),
    )
}
fn parent_note(parent: Option<RevisionId>) -> String {
    parent.map_or_else(
        || "Обычная ревизия без заявленного родителя / No declared parent".to_owned(),
        |id| format!("Родитель #{:02} / Parent #{:02}", id.get(), id.get()),
    )
}

impl Studio {
    pub(super) fn branch_busy(&self) -> bool {
        self.branch11.request.is_some() || self.branch_merge_busy()
    }

    pub(super) fn branch_button(&mut self, ui: &mut egui::Ui) {
        let response = ui.add_enabled(
            self.file.is_some() && self.progress.is_none() && !self.importing,
            egui::Button::new("Ветки"),
        );
        let response = response.on_hover_text(if self.file.is_some() {
            "Именованные ревизии монтажа"
        } else {
            "Сохраните проект, чтобы создавать ветки монтажа."
        });
        if response.clicked() {
            ui.close_menu();
            self.branch11.open = !self.branch11.open;
            if self.branch11.open {
                self.branch_request(ui.ctx(), Request::List);
            }
        }
    }

    pub(super) fn branch_window(&mut self, ctx: &egui::Context) {
        let mut open = self.branch11.open;
        let mut action = None;
        let mut compare = false;
        let mut confirm = self.branch11.confirm;
        if open {
            egui::Window::new("Timeline Branches")
                .id(egui::Id::new("timeline-branches-v1"))
                .open(&mut open)
                .default_width(420.0)
                .min_width(330.0)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.weak("Save an edit revision without making copies of media.");
                    if let Some(path) = self.file.as_deref() {
                        ui.add(egui::Label::new(Rich::new(name(path)).strong()).truncate())
                            .on_hover_text(path.display().to_string());
                    }
                    if let Some((message, error)) = &self.branch11.message {
                        let color = if *error { C::LIGHT_RED } else { SOFT };
                        ui.label(Rich::new(message).color(color).small());
                    }
                    if self.branch_busy() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.weak("Working with local revisions…");
                        });
                    }
                    ui.add_enabled_ui(!self.branch_busy() && !self.merge18.is_open(), |ui| {
                        ui.horizontal(|ui| {
                            let name_field = egui::TextEdit::singleline(&mut self.branch11.name)
                                .hint_text("Revision name")
                                .desired_width(220.0)
                                .char_limit(MAX_NAME_CHARS);
                            let name_field = ui.add(name_field);
                            let create = ui.add_enabled(
                                !self.branch11.name.trim().is_empty(),
                                egui::Button::new("Save revision"),
                            );
                            if create.clicked()
                                || (name_field.lost_focus()
                                    && ui.input(|input| input.key_pressed(egui::Key::Enter))
                                    && !self.branch11.name.trim().is_empty())
                            {
                                confirm = None;
                                action = Some(Request::Snapshot(
                                    self.branch11.name.clone(),
                                    Box::new(self.cut.clone()),
                                ));
                            }
                        });
                        let parent = self.branch11.selected.and_then(|id| {
                            self.branch11.items.iter().filter_map(|row| row.revision.as_ref().ok())
                                .find(|revision| revision.id == id)
                        });
                        let weight_parent = parent.map(|revision| revision.id);
                        ui.horizontal_wrapped(|ui| {
                            let can_create_child = !self.branch11.name.trim().is_empty() && parent.is_some();
                            if ui.add_enabled(can_create_child, egui::Button::new("Сохранить дочерний снимок"))
                                .on_hover_text("Save a child of the selected named revision. Only V1 look or clip-volume changes are supported.")
                                .on_disabled_hover_text("Укажите имя снимка и выберите реального родителя в списке.")
                                .clicked()
                            {
                                if let Some(parent) = parent {
                                    confirm = None;
                                    action = Some(Request::SnapshotChild(
                                        self.branch11.name.clone(), Box::new(self.cut.clone()), parent.id,
                                    ));
                                }
                            }
                            if let Some(parent) = parent {
                                ui.weak(format!("Родитель: #{:02}", parent.id.get())).on_hover_text(&parent.name);
                            } else {
                                ui.weak("Выберите родителя / Select parent");
                            }
                        });
                        let slip_clip = match self.choice {
                            Some(Selection::Video(id)) => self
                                .cut
                                .native_v1
                                .as_ref()
                                .filter(|native| matches!(native.fps, 24 | 60 | 120))
                                .and_then(|native| native.clips.iter().find(|c| c.id == id))
                                .and_then(|_| self.cut.base.clips.iter().find(|c| c.id == id))
                                .filter(|clip| !clip.media.has_audio)
                                .map(|clip| clip.id),
                            _ => None,
                        };
                        if ui
                            .add_enabled(
                                !self.branch11.name.trim().is_empty()
                                    && parent.is_some()
                                    && slip_clip.is_some()
                                    && !self.cut.track_locks.is_edit_locked(kadrs::track_locks::Lane::V1),
                                egui::Button::new("Сохранить дочерний Native Slip"),
                            )
                            .on_hover_text("Именованный снимок выбранного Native V1-клипа с точным исходным окном относительно сохранённого родителя.")
                            .on_disabled_hover_text("Укажите имя, выберите родителя и один тихий клип на незаблокированном Native V1 (24/60/120 FPS).")
                            .clicked()
                        {
                            if let (Some(parent_id), Some(clip)) = (parent.map(|x| x.id), slip_clip) {
                                if let Err(err) = bounded_branch_snapshot(&self.cut) {
                                    self.branch_message(format!("Дочерний Native Slip не сохранён: {err:#}"), true);
                                } else {
                                    confirm = None;
                                    action = Some(Request::SnapshotNativeSlipChild(
                                        self.branch11.name.clone(),
                                        Box::new(self.cut.clone()),
                                        parent_id,
                                        clip,
                                    ));
                                }
                            }
                        }
                        let weight_left = self.selected_weight_mode_left();
                        ui.horizontal_wrapped(|ui| {
                            let hint = match (&weight_left, weight_parent, self.branch11.name.trim().is_empty()) {
                                (Err(error), _, _) => format!("{error:#}"),
                                (_, None, _) => "Выберите сохранённого родителя.".into(),
                                (_, _, true) => "Введите отдельное имя дочернего снимка.".into(),
                                _ => String::new(),
                            };
                            if ui.add_enabled(
                                hint.is_empty(),
                                egui::Button::new("Сохранить дочерний режим двух масок"),
                            )
                                .on_hover_text("Один выбранный левый V1, тот же стык и граф. От родителя может отличаться только Min/Max.")
                                .on_disabled_hover_text(hint)
                                .clicked()
                            {
                                if let (Some(parent_id), Ok(left)) = (weight_parent, &weight_left) {
                                    if let Err(error) = bounded_branch_snapshot(&self.cut) {
                                        self.branch_message(format!("Не удалось сохранить дочерний режим: {error:#}"), true);
                                    } else {
                                        confirm = None;
                                        action = Some(Request::SnapshotWeightModeChild(
                                            self.branch11.name.clone(),
                                            Box::new(self.cut.clone()),
                                            parent_id,
                                            *left,
                                        ));
                                    }
                                }
                            }
                            if let Ok(left) = weight_left {
                                ui.weak(format!("Стык после V1 #{left}"));
                            }
                        });
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.strong("Revisions");
                            ui.weak(format!("{}/{}", self.branch11.items.len(), kadrs::branches::MAX_REVISIONS));
                            if ui.small_button("Refresh").clicked() {
                                confirm = None;
                                action = Some(Request::List);
                            }
                        });
                        if self.branch11.items.is_empty() {
                            ui.weak("No named revisions yet.");
                        }
                        egui::ScrollArea::vertical()
                            .id_salt("timeline-revisions")
                            .max_height(240.0)
                            .show(ui, |ui| {
                                for row in &self.branch11.items {
                                    ui.horizontal(|ui| match &row.revision {
                                        Ok(revision) => {
                                            ui.monospace(format!("#{:02}", revision.id.get()));
                                            let label = egui::Button::new(Rich::new(&revision.name))
                                                .selected(self.branch11.selected == Some(revision.id))
                                                .wrap_mode(egui::TextWrapMode::Truncate);
                                            let response = ui.add_sized(
                                                [(ui.available_width() - 135.0).max(75.0), 24.0],
                                                label,
                                            ).on_hover_text(&revision.name);
                                            if response.clicked() {
                                                self.branch11.selected = Some(revision.id);
                                                confirm = None;
                                            }
                                            ui.label(Rich::new(parent_badge(revision.parent)).small().monospace().color(
                                                if revision.parent.is_some() { design::MINT } else { design::MUTED }
                                            )).on_hover_text(parent_note(revision.parent));
                                            ui.monospace(short_time(revision.duration_ms));
                                        }
                                        Err(error) => {
                                            ui.label(Rich::new(format!("#{:02} unavailable", row.id.get())).color(C::LIGHT_RED))
                                                .on_hover_text(format!("{error:#}"));
                                        }
                                    });
                                }
                            });
                        ui.separator();
                        if let Some(id) = confirm {
                            ui.label("The current edit will be checkpointed first. Restore is undoable and does not change the saved project.");
                            ui.horizontal(|ui| {
                                if ui.button(format!("Restore #{:02} now", id.get())).clicked() {
                                    action = Some(Request::Restore(id, self.rev, Box::new(self.cut.clone())));
                                    confirm = None;
                                }
                                if ui.button("Cancel").clicked() {
                                    confirm = None;
                                }
                            });
                        } else {
                            let selected = self.branch11.selected.filter(|id| {
                                self.branch11.items.iter().any(|row| row.id == *id && row.revision.is_ok())
                            });
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .add_enabled(selected.is_some(), egui::Button::new("Restore selected"))
                                    .clicked()
                                {
                                    confirm = selected;
                                }
                                let available = self.branch11.items.iter().any(|row| row.revision.is_ok());
                                if ui
                                    .add_enabled(available, egui::Button::new(Rich::new("Сравнить…").color(design::MINT)))
                                    .on_hover_text("Сравнить выбранную ревизию с текущим монтажом. Compare with current edit.")
                                    .clicked()
                                {
                                    compare = true;
                                }
                            });
                        }
                    });
                });
        } else {
            confirm = None;
        }
        self.branch11.open = open;
        self.branch11.confirm = if open { confirm } else { None };
        if let Some(action) = action {
            self.branch_request(ctx, action);
        } else if compare {
            let revisions = self.branch_merge_revisions();
            self.branch_merge_open(ctx, revisions);
        }
    }

    pub(super) fn branch_merge_revisions(&self) -> Vec<Revision> {
        let mut revisions: Vec<_> = self
            .branch11
            .items
            .iter()
            .filter_map(|row| row.revision.as_ref().ok().cloned())
            .collect();
        revisions.sort_by_key(|revision| self.branch11.selected != Some(revision.id));
        revisions
    }

    pub(super) fn branch_refresh_after_merge(&mut self, list: Result<Vec<RevisionRow>>) {
        self.branch_refresh(list);
    }

    fn branch_request(&mut self, ctx: &egui::Context, request: Request) {
        if self.branch_busy() {
            return;
        }
        let Some(path) = self.file.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.branch11.request = Some(rx);
        self.branch11.message = None;
        let ctx = ctx.clone();
        let launch = thread::Builder::new()
            .name("kadrs-branches".into())
            .spawn(move || {
                let store = BranchStore::for_project(&path);
                let result = match request {
                    Request::List => Response::List(store.and_then(|s| s.list())),
                    Request::Snapshot(name, cut) => Response::Snapshot(
                        store.and_then(|s| s.snapshot(&name, &cut).map(|rev| (rev, s.list()))),
                    ),
                    Request::SnapshotChild(name, cut, parent) => {
                        Response::Snapshot(store.and_then(|s| {
                            s.snapshot_child(&name, &cut, parent)
                                .map(|rev| (rev, s.list()))
                        }))
                    }
                    Request::SnapshotNativeSlipChild(name, cut, parent, clip) => {
                        Response::Snapshot(store.and_then(|s| {
                            s.snapshot_native_slip_child(&name, &cut, parent, clip)
                                .map(|rev| (rev, s.list()))
                        }))
                    }
                    Request::SnapshotWeightModeChild(name, cut, parent, left) => {
                        Response::Snapshot(store.and_then(|s| {
                            s.snapshot_weight_mode_child(&name, &cut, parent, left)
                                .map(|rev| (rev, s.list()))
                        }))
                    }
                    Request::Restore(id, expected, cut) => Response::Restore(
                        expected,
                        store
                            .and_then(|s| s.restore(id, &cut).map(|restored| (restored, s.list()))),
                    ),
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        if let Err(error) = launch {
            self.branch11.request = None;
            self.branch_message(format!("Could not start branch operation: {error}"), true);
        }
    }

    pub(super) fn branch_poll(&mut self) {
        let Some(request) = &self.branch11.request else {
            return;
        };
        let result = match request.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.branch11.request = None;
                self.branch_message("The branch worker stopped without a response.".into(), true);
                return;
            }
        };
        self.branch11.request = None;
        match result {
            Response::List(rows) => {
                self.branch_refresh(rows);
            }
            Response::Snapshot(Ok((revision, rows))) => {
                self.branch11.selected = Some(revision.id);
                self.branch11.name.clear();
                self.branch_message(
                    match revision.parent {
                        Some(parent) => format!(
                            "Сохранён дочерний снимок #{:02}: {} · родитель #{:02}",
                            revision.id.get(),
                            revision.name,
                            parent.get()
                        ),
                        None => format!(
                            "Saved revision #{:02}: {}",
                            revision.id.get(),
                            revision.name
                        ),
                    },
                    false,
                );
                self.branch_refresh(rows);
            }
            Response::Restore(expected, Ok((result, rows))) => {
                if self.rev != expected {
                    self.branch_message(
                        "The timeline changed while restoring. No edits were replaced.".into(),
                        true,
                    );
                } else if let Some(previous) = result.safety_revision {
                    let before = std::mem::replace(&mut self.cut, result.timeline);
                    push(&mut self.history, before);
                    self.redo.clear();
                    self.invalidate();
                    self.sync_edit();
                    self.remember_cut_media();
                    self.branch_message(
                        format!(
                            "Restored #{:02}: {}. Previous edit saved as #{:02}. Undo is available.",
                            result.revision.id.get(), result.revision.name, previous.id.get()
                        ),
                        false,
                    );
                } else {
                    self.branch_message(
                        "The current timeline already matches that revision.".into(),
                        false,
                    );
                }
                self.branch_refresh(rows);
            }
            Response::Snapshot(Err(error)) => {
                self.branch_message(format!("Could not save revision: {error:#}"), true)
            }
            Response::Restore(_, Err(error)) => {
                self.branch_message(format!("Could not restore revision: {error:#}"), true)
            }
        }
    }

    fn branch_refresh(&mut self, list: Result<Listing>) {
        match list {
            Ok(rows) => self.branch11.items = rows,
            Err(error) => {
                let previous = self
                    .branch11
                    .message
                    .take()
                    .map(|message| format!("{} ", message.0))
                    .unwrap_or_default();
                self.branch_message(
                    format!("{previous}Could not list revisions: {error:#}"),
                    true,
                );
            }
        }
    }

    fn branch_message(&mut self, message: String, error: bool) {
        self.branch11.message = Some((message.clone(), error));
        if error {
            self.err(message);
        } else {
            self.note(message);
        }
    }

    fn remember_cut_media(&mut self) {
        let items: Vec<_> = self
            .cut
            .base
            .clips
            .iter()
            .map(|c| Asset::Video(c.media.clone()))
            .chain(
                self.cut
                    .overlays
                    .iter()
                    .map(|o| Asset::Video(o.media.clone())),
            )
            .chain(
                self.cut
                    .audio
                    .iter()
                    .map(|a| Asset::Audio(a.path.clone(), a.source_duration_ms)),
            )
            .collect();
        for item in items {
            self.remember(item);
        }
        if self.bin_selection.is_none() && !self.assets.is_empty() {
            self.bin_selection = Some(0);
        }
    }
}

/// Enforce the existing 4 MiB branch cap before allocating an owned
/// specialized snapshot. No serialized buffer or I/O.
pub(super) fn bounded_branch_snapshot(t: &Timeline) -> Result<()> {
    const LIMIT: usize = 4 * 1024 * 1024;
    #[derive(Default)]
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
            let len = self.0.checked_add(piece.len()).filter(|n| *n <= LIMIT);
            self.0 = len.ok_or_else(|| std::io::Error::other("Размер снимка превышает 4 МиБ"))?;
            Ok(piece.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget::default(), t)?;
    Ok(())
}
