use super::*;
use kadrs::{
    effects::{Ease, Keyframe, Mask, MaskShape, VisualFx},
    event_markers::EventMarker,
    timeline::{Track, TrackKind},
};

#[derive(Default)]
pub(super) struct AdvancedUi {
    layer: Option<LayerEdit>,
    pub(super) transform_editor: crate::studio04::TransformUi,
    track_window: bool,
    track_selection: Option<(TrackKind, u8)>,
    track_name: String,
    pending_lock: Option<(u64, LockChange)>,
    snap_off: bool,
    dragging: Option<Drag>,
}

struct LayerEdit {
    track: u8,
    fx: VisualFx,
    parked_mask: Option<Mask>,
    key: Keyframe,
    error: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) struct MaskEdit {
    pub id: u64,
    pub before: Option<Mask>,
    pub next: Option<Mask>,
}

#[derive(Clone, Copy)]
pub(super) struct MaskContext {
    pub before: Option<Mask>,
    pub chroma: bool,
    pub visible: bool,
}

#[derive(Default)]
pub(super) struct OverlayControls {
    pub jump: Option<u64>,
    pub mask: Option<MaskEdit>,
}

pub(super) fn mask_with_chroma_supported(mask: Mask) -> bool {
    mask.shape == MaskShape::Rectangle && !mask.invert
}

fn set_mask_enabled(mask: &mut Option<Mask>, parked: &mut Option<Mask>, enabled: bool) {
    if enabled && mask.is_none() {
        *mask = Some(parked.take().unwrap_or_default());
    } else if !enabled && mask.is_some() {
        *parked = mask.take();
    }
}

pub(super) fn write_overlay_mask(
    fx: &mut VisualFx,
    next: Option<Mask>,
    chroma: bool,
) -> Result<()> {
    if let Some(mask) = next {
        mask.validate()?;
        if chroma && !mask_with_chroma_supported(mask) {
            bail!("Цветовой ключ на этом слое совместим только с прямоугольником без инверсии.");
        }
    }
    fx.mask = next;
    Ok(())
}

impl AdvancedUi {
    pub(super) fn read_layer(&mut self, cut: &Timeline, s: Option<Selection>) {
        self.transform_editor = crate::studio04::TransformUi::new(match s {
            Some(Selection::Overlay(id)) => cut.transform_fx.get(&id).cloned().unwrap_or_default(),
            _ => Default::default(),
        });
        self.layer = match s {
            Some(Selection::Overlay(id)) => cut.overlays.iter().find(|c| c.id == id).map(|c| {
                let fx = cut.visual_fx.get(&id).cloned().unwrap_or_default();
                let key = fx.keys.first().cloned().unwrap_or(Keyframe {
                    at_ms: 0,
                    x: c.x,
                    y: c.y,
                    opacity: c.opacity,
                    ease: Ease::Linear,
                });
                LayerEdit {
                    track: cut.overlay_track(id),
                    fx,
                    parked_mask: None,
                    key,
                    error: None,
                }
            }),
            _ => None,
        };
    }

    pub(super) fn layer_config(&self) -> Option<(u8, VisualFx)> {
        self.layer.as_ref().map(|l| (l.track, l.fx.clone()))
    }
    pub(super) fn effect_error(&self) -> Option<&str> {
        self.layer.as_ref().and_then(|l| l.error.as_deref())
    }

    pub(super) fn overlay_controls(
        &mut self,
        ui: &mut egui::Ui,
        c: &Overlay,
        playhead: u64,
        tracks: &[Track],
        mask_context: MaskContext,
    ) -> OverlayControls {
        let Some(l) = self.layer.as_mut() else {
            return OverlayControls::default();
        };
        let mut lane = Some(l.track);
        ui.horizontal(|ui| {
            ui.label("Track");
            track_picker(ui, "overlay.lane", TrackKind::Video, tracks, &mut lane);
        });
        if let Some(id) = lane {
            l.track = id;
        }
        ui.separator();
        let mask_edit = mask_form(ui, c.id, &mut l.fx.mask, &mut l.parked_mask, mask_context);
        ui.separator();
        section(ui, "KEYFRAMES / POSITION & OPACITY", BLUE);
        let duration = c.duration_ms();
        let local = playhead.saturating_sub(c.start_ms).min(duration);
        let eligible = (c.start_ms..=c.end_ms()).contains(&playhead);
        if ui
            .add_enabled(eligible, egui::Button::new("From playhead"))
            .clicked()
        {
            let [x, y, opacity] = l.fx.sample(local, [c.x, c.y, c.opacity]);
            l.key = Keyframe {
                at_ms: local,
                x,
                y,
                opacity,
                ease: Ease::Linear,
            };
        }
        number(ui, "Key time (ms)", &mut l.key.at_ms, 0, duration);
        ui.add(egui::Slider::new(&mut l.key.x, 0.0..=1.0).text("Key X"));
        ui.add(egui::Slider::new(&mut l.key.y, 0.0..=1.0).text("Key Y"));
        ui.add(egui::Slider::new(&mut l.key.opacity, 0.0..=1.0).text("Key opacity"));
        egui::ComboBox::from_id_salt("ease")
            .selected_text(ease_label(l.key.ease))
            .show_ui(ui, |ui| {
                for e in [Ease::Linear, Ease::Smooth, Ease::Hold] {
                    ui.selectable_value(&mut l.key.ease, e, ease_label(e));
                }
            });
        let mut jump = None;
        ui.horizontal(|ui| {
            if ui.button("Set key").clicked() {
                l.error = l.fx.set_key(l.key.clone()).err().map(|e| format!("{e:#}"));
            }
            if ui
                .add_enabled(
                    l.fx.keys.iter().any(|k| k.at_ms == l.key.at_ms),
                    egui::Button::new("Remove key"),
                )
                .clicked()
            {
                l.fx.keys.retain(|k| k.at_ms != l.key.at_ms);
                l.error = None;
            }
        });
        if !l.fx.keys.is_empty() {
            egui::ComboBox::from_id_salt("keys.list")
                .selected_text(format!("{} saved key(s)", l.fx.keys.len()))
                .show_ui(ui, |ui| {
                    for k in &l.fx.keys {
                        if ui
                            .selectable_label(
                                k.at_ms == l.key.at_ms,
                                format!("{} · {}", time(k.at_ms), ease_label(k.ease)),
                            )
                            .clicked()
                        {
                            l.key = k.clone();
                        }
                    }
                });
            if ui.small_button("Go to key").clicked() {
                jump = Some(c.start_ms.saturating_add(l.key.at_ms));
            }
        }
        ui.weak("Set key adds/replaces the point. Apply overlay updates the preview and saves your edit.");
        OverlayControls {
            jump,
            mask: mask_edit,
        }
    }
}

fn mask_form(
    ui: &mut egui::Ui,
    id: u64,
    draft: &mut Option<Mask>,
    parked: &mut Option<Mask>,
    status: MaskContext,
) -> Option<MaskEdit> {
    section(ui, "МАСКА СЛОЯ", VIOLET);
    if status.chroma {
        ui.weak("С цветовым ключом работает только прямоугольник без инверсии.");
    }
    if !status.visible && (status.chroma || status.before.is_some()) {
        ui.weak("Слой скрыт. Сохранённые эффекты не видны в Program.");
    }
    let mut enabled = draft.is_some();
    if ui.checkbox(&mut enabled, "Включить маску").changed() {
        set_mask_enabled(draft, parked, enabled);
    }
    if let Some(mask) = draft.as_mut() {
        egui::ComboBox::from_id_salt("mask.shape")
            .selected_text(mask_label(mask.shape))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut mask.shape, MaskShape::Rectangle, "Прямоугольник");
                ui.add_enabled_ui(!status.chroma, |ui| {
                    ui.selectable_value(&mut mask.shape, MaskShape::Ellipse, "Эллипс")
                        .on_disabled_hover_text(
                            "Чтобы применить эллипс, сначала снимите цветовой ключ.",
                        );
                });
            });
        for (label, value, min) in [
            ("Центр X", &mut mask.center_x, 0.0),
            ("Центр Y", &mut mask.center_y, 0.0),
            ("Ширина", &mut mask.width, 0.02),
            ("Высота", &mut mask.height, 0.02),
            ("Растушёвка", &mut mask.feather, 0.0),
        ] {
            // The previous slider clamped imported small geometries in a
            // passive paint; clamp only on intentional edits.
            ui.add(
                egui::Slider::new(value, min..=1.0)
                    .clamping(egui::SliderClamping::Edits)
                    .max_decimals(3)
                    .text(label),
            );
        }
        // If an earlier, unapplied draft was inverted, allow the user to
        // turn it off explicitly. Never write false just by opening the tab.
        ui.add_enabled(
            !status.chroma || mask.invert,
            egui::Checkbox::new(&mut mask.invert, "Инверсия"),
        )
        .on_disabled_hover_text("Чтобы включить инверсию, сначала снимите цветовой ключ.");
    }
    let changed = *draft != status.before;
    let incompatible = status.chroma && draft.is_some_and(|mask| !mask_with_chroma_supported(mask));
    if incompatible {
        ui.label(Rich::new("Эта черновая маска не совместима с ключом. Выберите прямоугольник без инверсии или снимите ключ.").small().color(C::LIGHT_RED));
    } else if changed {
        ui.weak("Черновик маски. Program обновится после применения.");
    }
    let apply = ui.add_enabled(changed && !incompatible, egui::Button::new("Применить только маску"))
        .on_hover_text("Один шаг Undo. Цветовой ключ, позиция, ключи анимации и дорожка останутся без изменений.");
    apply.clicked().then_some(MaskEdit {
        id,
        before: status.before,
        next: *draft,
    })
}

fn track_picker(
    ui: &mut egui::Ui,
    key: &str,
    kind: TrackKind,
    tracks: &[Track],
    selected: &mut Option<u8>,
) {
    if selected.is_none_or(|id| !tracks.iter().any(|t| t.id == id)) {
        *selected = tracks.first().map(|t| t.id);
    }
    let label = tracks.iter().find(|t| Some(t.id) == *selected).map_or_else(
        || "No track".into(),
        |t| format!("{} {}", track_tag(kind, t.id), t.name),
    );
    egui::ComboBox::from_id_salt(key)
        .width(106.0)
        .selected_text(label)
        .show_ui(ui, |ui| {
            for track in tracks {
                ui.selectable_value(
                    selected,
                    Some(track.id),
                    format!(
                        "{} · {}{}",
                        track_tag(kind, track.id),
                        track.name,
                        if track.enabled { "" } else { " (off)" }
                    ),
                );
            }
        });
}
fn track_tag(kind: TrackKind, id: u8) -> String {
    match kind {
        TrackKind::Video => format!("V{}", u16::from(id) + 2),
        TrackKind::Audio => format!("A{}", u16::from(id) + 1),
    }
}
fn ease_label(e: Ease) -> &'static str {
    match e {
        Ease::Linear => "Linear",
        Ease::Smooth => "Smooth",
        Ease::Hold => "Hold",
    }
}
fn mask_label(m: MaskShape) -> &'static str {
    match m {
        MaskShape::Rectangle => "Прямоугольник",
        MaskShape::Ellipse => "Эллипс",
    }
}

enum TrackAction {
    Change(TrackKind, u8, bool),
    Rename(TrackKind, u8, String),
    Remove(TrackKind, u8),
    Reorder(TrackKind, u8, usize),
    Lock(LockChange, bool),
}

#[derive(Clone, Copy)]
enum LockChange {
    Edit(EditLane, bool),
    Sync(u8, bool),
}
impl LockChange {
    fn enabled(self) -> bool {
        match self {
            Self::Edit(_, on) | Self::Sync(_, on) => on,
        }
    }

    fn caption(self) -> String {
        match self {
            Self::Edit(lane, _) => format!("EDIT LOCK · {}", edit_lane_tag(lane)),
            Self::Sync(id, _) => format!("SYNC · {}", track_tag(TrackKind::Audio, id)),
        }
    }
}

fn lane_for(kind: TrackKind, id: u8) -> EditLane {
    match kind {
        TrackKind::Video => EditLane::Video(id),
        TrackKind::Audio => EditLane::Audio(id),
    }
}
fn edit_lane_tag(lane: EditLane) -> String {
    match lane {
        EditLane::V1 => "V1".into(),
        EditLane::Video(id) => track_tag(TrackKind::Video, id),
        EditLane::Audio(id) => track_tag(TrackKind::Audio, id),
    }
}
impl Studio {
    fn add_lane(&mut self, kind: TrackKind) {
        let number = self.cut.tracks(kind).len() + 1;
        let name = match kind {
            TrackKind::Video => format!("Overlay {number}"),
            TrackKind::Audio => format!("Audio {number}"),
        };
        if let Some(id) = self.mutate(|t| t.add_track(kind, name)) {
            self.advanced.track_selection = Some((kind, id));
            if let Some(track) = self.cut.tracks(kind).iter().find(|t| t.id == id) {
                self.advanced.track_name = track.name.clone();
            }
            self.note(format!(
                "Added {}. Pick it in the media bin or drag a clip onto it.",
                track_tag(kind, id)
            ));
        }
    }

    pub(super) fn open_track_manager(&mut self, lane: Option<EditLane>) {
        self.advanced.track_window = true;
        self.advanced.pending_lock = None;
        self.advanced.track_selection = match lane {
            Some(EditLane::Video(id)) => Some((TrackKind::Video, id)),
            Some(EditLane::Audio(id)) => Some((TrackKind::Audio, id)),
            _ => None,
        };
        if let Some((kind, id)) = self.advanced.track_selection {
            if let Some(track) = self.cut.tracks(kind).iter().find(|t| t.id == id) {
                self.advanced.track_name = track.name.clone();
            }
        }
    }

    pub(super) fn manage_tracks_window(&mut self, ctx: &egui::Context) {
        if !self.advanced.track_window {
            return;
        }
        if self
            .advanced
            .pending_lock
            .is_some_and(|(rev, _)| rev != self.rev)
        {
            self.advanced.pending_lock = None;
        }
        let mut open = self.advanced.track_window;
        let mut action = None;
        let mut add = None;
        egui::Window::new("Настройка дорожек")
            .id(egui::Id::new("kadrs.track-manager"))
            .open(&mut open)
            .default_width(493.0)
            .show(ctx, |ui| {
                ui.label(Rich::new("Защита дорожек").strong().color(design::MINT));
                ui.weak("EDIT LOCK блокирует правки клипов и дорожки, но не её просмотр или выключение звука.");
                ui.weak("SYNC на A-дорожке сохраняет позицию, обрезку и источник звука. Не двигает звук за видео.");
                ui.weak("Правка V1 отклоняется, если под защищённым звуком изменятся показываемые кадры или это нельзя проверить.");
                let format = if self.cut.has_manual_scene_rig_rotations() { 23 } else if self.cut.has_manual_scene_rig_offsets() { 22 } else if self.cut.has_imported_scene_skins() { 21 } else if self.cut.has_imported_scene_meshes() { 20 } else { 19 };
                if self.cut.track_locks.is_empty() {
                    ui.weak(format!("С защитой проект сохраняется в формате v{format}. Для резервной копии используйте «Сохранить как…» перед включением."));
                } else {
                    ui.label(Rich::new(format!("Формат проекта с защитой: v{format}")).small().color(GOLD));
                }
                if let Some((_, pending)) = self.advanced.pending_lock {
                    ui.separator();
                    ui.label(Rich::new(format!("Первая защита: {}", pending.caption())).strong().color(GOLD));
                    ui.weak("Старые версии Kadrs не откроют файл после сохранения с защитой.");
                    ui.horizontal_wrapped(|ui| {
                        if ui.button(format!("Включить защиту в v{format}")).clicked() {
                            action = Some(TrackAction::Lock(pending, true));
                            self.advanced.pending_lock = None;
                        }
                        if ui.button("Отмена").clicked() {
                            self.advanced.pending_lock = None;
                        }
                    });
                }
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("+ Видеослой").clicked() { add = Some(TrackKind::Video); }
                    if ui.button("+ Аудиодорожка").clicked() { add = Some(TrackKind::Audio); }
                });
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui.selectable_label(self.advanced.track_selection.is_none(), "V1 · Основное видео").clicked() {
                        self.advanced.track_selection = None;
                    }
                    let mut locked = self.cut.track_locks.is_edit_locked(EditLane::V1);
                    if ui.checkbox(&mut locked, "EDIT LOCK").on_hover_text(EDIT_LOCK_HINT).changed() {
                        action = Some(TrackAction::Lock(LockChange::Edit(EditLane::V1, locked), false));
                    }
                });
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                    for kind in [TrackKind::Video, TrackKind::Audio] {
                        section(ui, if kind == TrackKind::Video { "ВИДЕОСЛОИ" } else { "АУДИОДОРОЖКИ" }, if kind == TrackKind::Video { VIOLET } else { AQUA });
                        for t in self.cut.tracks(kind) {
                            let lane = lane_for(kind, t.id);
                            ui.push_id((track_tag(kind, t.id), "manager"), |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let mut enabled = t.enabled;
                                    let state = if kind == TrackKind::Video { "Вид" } else { "Звук" };
                                    if ui.checkbox(&mut enabled, state).on_hover_text("Участие дорожки в просмотре и экспорте").changed() {
                                        action = Some(TrackAction::Change(kind, t.id, enabled));
                                    }
                                    if ui.selectable_label(self.advanced.track_selection == Some((kind, t.id)), format!("{} · {}", track_tag(kind, t.id), t.name)).clicked() {
                                        self.advanced.track_selection = Some((kind, t.id));
                                        self.advanced.track_name = t.name.clone();
                                    }
                                    let mut locked = self.cut.track_locks.is_edit_locked(lane);
                                    if ui.checkbox(&mut locked, "EDIT LOCK").on_hover_text(EDIT_LOCK_HINT).changed() {
                                        action = Some(TrackAction::Lock(LockChange::Edit(lane, locked), false));
                                    }
                                    if kind == TrackKind::Audio {
                                        let mut sync = self.cut.track_locks.is_sync_locked(t.id);
                                        if ui.checkbox(&mut sync, "SYNC").on_hover_text(SYNC_LOCK_HINT).changed() {
                                            action = Some(TrackAction::Lock(LockChange::Sync(t.id, sync), false));
                                        }
                                    }
                                });
                            });
                        }
                    }
                });
                if let Some((kind, id)) = self.advanced.track_selection {
                    let tracks = self.cut.tracks(kind);
                    if let Some(index) = tracks.iter().position(|lane| lane.id == id) {
                        ui.separator();
                        ui.label(format!("{} · Настройки", track_tag(kind, id)));
                        let lane = lane_for(kind, id);
                        let locked = self.cut.track_locks.is_edit_locked(lane);
                        let sync = kind == TrackKind::Audio && self.cut.track_locks.is_sync_locked(id);
                        ui.add_enabled(!locked, egui::TextEdit::singleline(&mut self.advanced.track_name));
                        ui.horizontal_wrapped(|ui| {
                            if ui.add_enabled(!locked, egui::Button::new("Переименовать")).on_disabled_hover_text(EDIT_LOCK_HINT).clicked() {
                                action = Some(TrackAction::Rename(kind, id, self.advanced.track_name.clone()));
                            }
                            if ui.add_enabled(!locked && !sync, egui::Button::new("Удалить пустую дорожку"))
                                .on_disabled_hover_text(if locked { EDIT_LOCK_HINT } else { "Снимите SYNC перед удалением дорожки." }).clicked()
                            {
                                action = Some(TrackAction::Remove(kind, id));
                            }
                        });
                        let allow = |i: &usize| !locked && !self.cut.track_locks.is_edit_locked(lane_for(kind, tracks[*i].id));
                        let prev = index.checked_sub(1).filter(|i| allow(i));
                        let next = (index + 1 < tracks.len()).then_some(index + 1).filter(|i| allow(i));
                        let (up, down) = if kind == TrackKind::Video { (next, prev) } else { (prev, next) };
                        ui.horizontal_wrapped(|ui| {
                            if ui.add_enabled(up.is_some(), egui::Button::new("Выше"))
                                .on_disabled_hover_text("Граница списка или защищённая соседняя дорожка.").clicked()
                            {
                                if let Some(to) = up { action = Some(TrackAction::Reorder(kind, id, to)); }
                            }
                            if ui.add_enabled(down.is_some(), egui::Button::new("Ниже"))
                                .on_disabled_hover_text("Граница списка или защищённая соседняя дорожка.").clicked()
                            {
                                if let Some(to) = down { action = Some(TrackAction::Reorder(kind, id, to)); }
                            }
                        });
                    }
                }
            });
        self.advanced.track_window = open;
        if !open {
            self.advanced.pending_lock = None;
        }
        if let Some(kind) = add {
            self.add_lane(kind);
        }
        if let Some(action) = action {
            if let TrackAction::Lock(change, false) = &action {
                if change.enabled() && self.cut.track_locks.is_empty() {
                    if open {
                        self.advanced.pending_lock = Some((self.rev, *change));
                        ctx.request_repaint();
                    }
                    return;
                }
            }
            let lock_caption = match &action {
                TrackAction::Lock(change, _) => Some((change.caption(), change.enabled())),
                _ => None,
            };
            let result = self.mutate(|t| match action {
                TrackAction::Change(k, id, on) => t.set_track_enabled(k, id, on),
                TrackAction::Rename(k, id, label) => t.rename_track(k, id, label),
                TrackAction::Remove(k, id) => t.remove_track(k, id),
                TrackAction::Reorder(k, id, to) => t.reorder_track(k, id, to),
                TrackAction::Lock(LockChange::Edit(lane, on), _) => t.set_edit_lock(lane, on),
                TrackAction::Lock(LockChange::Sync(id, on), _) => t.set_sync_lock(id, on),
            });
            if result.is_some() {
                self.sync_edit();
                if let Some((name, enabled)) = lock_caption {
                    self.note(format!(
                        "{name}: {}. Отмена: Ctrl+Z.",
                        if enabled {
                            "включено"
                        } else {
                            "выключено"
                        }
                    ));
                } else {
                    self.note("Параметры дорожки обновлены.");
                }
            }
        }
    }
}

const RULER: f32 = 35.0;
#[derive(Clone, Copy, PartialEq, Eq)]
enum LaneId {
    Titles,
    Captions,
    Scene,
    Video(u8),
    Base,
    Audio(u8),
}
impl LaneId {
    fn edit_lane(self) -> Option<EditLane> {
        match self {
            Self::Base => Some(EditLane::V1),
            Self::Video(id) => Some(EditLane::Video(id)),
            Self::Audio(id) => Some(EditLane::Audio(id)),
            _ => None,
        }
    }
}

fn paint_lock(painter: &egui::Painter, rect: Rect, locked: bool, sync: bool, color: C) {
    let center = rect.center();
    let lock_center = center - egui::vec2(if sync { 1.5 } else { 0.0 }, 0.0);
    let body = Rect::from_center_size(lock_center + egui::vec2(0.0, 2.0), egui::vec2(9.0, 6.0));
    if locked {
        painter.rect_filled(body, 1.1, color);
    } else {
        painter.rect_stroke(
            body,
            1.1,
            Stroke::new(1.0_f32, color),
            egui::StrokeKind::Inside,
        );
    }
    let add = if locked { 0.0 } else { 2.0 };
    painter.add(egui::Shape::line(
        vec![
            lock_center + egui::vec2(-2.6, -0.5 - add),
            lock_center + egui::vec2(-2.6, -3.1 - add),
            lock_center + egui::vec2(-1.4, -4.5 - add),
            lock_center + egui::vec2(1.3, -4.5 - add),
            lock_center + egui::vec2(2.6, -3.1 - add),
            lock_center + egui::vec2(2.6, -0.5),
        ],
        Stroke::new(1.0_f32, color),
    ));
    if sync {
        painter.circle_filled(center + egui::vec2(6.6, 3.2), 2.0, design::MINT);
    }
}

struct Lane {
    id: LaneId,
    tag: String,
    name: String,
    color: C,
    enabled: bool,
}
struct Block<'a> {
    row: usize,
    sel: Selection,
    from: u64,
    to: u64,
    label: String,
    wave: Option<Wave<'a>>,
    image: Option<&'a Media>,
}
#[derive(Clone, Copy)]
enum SceneEdge {
    In,
    Out,
}
#[derive(Clone, Copy)]
struct Drag {
    sel: Selection,
    lane: LaneId,
    duration: u64,
    original_from: u64,
    trim: Option<(SceneEdge, i128)>,
    grab_offset: u64,
    at: u64,
    snapped: bool,
}

fn scene_drag_range(clip: kadrs::scene3d::SceneClip, d: Drag) -> Result<(u64, u64, u64)> {
    match d.trim {
        Some((SceneEdge::In, _)) => {
            let input = i128::from(clip.in_ms) + i128::from(d.at) - i128::from(clip.start_ms);
            let input =
                u64::try_from(input).context("У сцены нет исходного времени до этого края.")?;
            Ok((d.at, input, clip.out_ms))
        }
        Some((SceneEdge::Out, _)) => {
            let duration =
                d.at.checked_sub(clip.start_ms)
                    .context("Правый край должен быть после начала клипа S1.")?;
            let output = clip
                .in_ms
                .checked_add(duration)
                .context("Время сцены выходит за пределы.")?;
            Ok((clip.start_ms, clip.in_ms, output))
        }
        None => Ok((d.at, clip.in_ms, clip.out_ms)),
    }
}

fn lanes(cut: &Timeline) -> Vec<Lane> {
    let mut list = vec![
        Lane {
            id: LaneId::Titles,
            tag: "T".into(),
            name: "Текст".into(),
            color: GOLD,
            enabled: true,
        },
        Lane {
            id: LaneId::Captions,
            tag: "CC".into(),
            name: "Субтитры".into(),
            color: studio10::CAPTION_COLOR,
            enabled: cut.captions_visible,
        },
        Lane {
            id: LaneId::Scene,
            tag: "S1".into(),
            name: "3D-сцены".into(),
            color: studio22::TINT,
            enabled: true,
        },
    ];
    list.extend(cut.tracks(TrackKind::Video).iter().rev().map(|t| Lane {
        id: LaneId::Video(t.id),
        tag: track_tag(TrackKind::Video, t.id),
        name: t.name.clone(),
        color: VIOLET,
        enabled: t.enabled,
    }));
    list.push(Lane {
        id: LaneId::Base,
        tag: "V1".into(),
        name: "Видео".into(),
        color: design::VIDEO,
        enabled: true,
    });
    list.extend(cut.tracks(TrackKind::Audio).iter().map(|t| Lane {
        id: LaneId::Audio(t.id),
        tag: track_tag(TrackKind::Audio, t.id),
        name: t.name.clone(),
        color: AQUA,
        enabled: t.enabled,
    }));
    list
}
// One coordinate model for row painting, exact selection and drag targets.
struct Rows(Vec<f32>);
impl Rows {
    fn new(lanes: &[Lane]) -> Self {
        let mut offsets = vec![RULER];
        for lane in lanes {
            let height = match lane.id {
                LaneId::Titles | LaneId::Captions => 32.0,
                LaneId::Scene => 34.0,
                LaneId::Video(_) => 35.0,
                LaneId::Base => 76.0,
                LaneId::Audio(_) => 47.0,
            };
            offsets.push(offsets.last().copied().unwrap_or(RULER) + height);
        }
        Self(offsets)
    }
    fn height(&self) -> f32 {
        *self.0.last().unwrap_or(&RULER)
    }
    fn at(&self, y: f32) -> Option<usize> {
        (y < self.height())
            .then(|| self.0.partition_point(|edge| *edge <= y))
            .and_then(|i| i.checked_sub(1))
    }
    fn strip(&self, r: Rect, row: usize) -> Rect {
        Rect::from_min_max(
            egui::pos2(r.left(), r.top() + self.0[row]),
            egui::pos2(r.right(), r.top() + self.0[row + 1]),
        )
    }
}
fn block_rect(
    x: &impl Fn(u64) -> f32,
    rows: &Rows,
    r: Rect,
    row: usize,
    from: u64,
    to: u64,
) -> Rect {
    let strip = rows.strip(r, row);
    Rect::from_min_max(
        egui::pos2(x(from), strip.top() + 2.0),
        egui::pos2(x(to).max(x(from) + 2.0), strip.bottom() - 2.0),
    )
}
fn timeline_action(
    ui: &mut egui::Ui,
    icon: design::Icon,
    label: &str,
    enabled: bool,
    on: bool,
) -> bool {
    ui.add_enabled_ui(enabled, |ui| design::icon_action(ui, icon, label, true, on))
        .inner
        .clicked()
}
fn film_source(cut: &Timeline, b: &Block<'_>, tile: usize, count: usize) -> Option<u64> {
    let duration = b.to.checked_sub(b.from)?;
    if duration == 0 {
        return None;
    }
    let local = (u128::from(duration) * (2 * tile + 1) as u128 / (2 * count) as u128) as u64;
    match b.sel {
        Selection::Video(id) => cut.primary_source_ms(id, b.from + local),
        Selection::Overlay(id) => cut
            .overlays
            .iter()
            .find(|c| c.id == id)
            .map(|c| (c.in_ms + local).min(c.out_ms - 1)),
        _ => None,
    }
}
fn filmstrip(
    ui: &egui::Ui,
    p: &egui::Painter,
    rect: Rect,
    b: &Block<'_>,
    cut: &Timeline,
    tools: &MediaTools,
) {
    let Some(media) = b.image else { return };
    if rect.width() < 26.0 || rect.height() < 10.0 {
        return;
    }
    let mut count = if matches!(b.sel, Selection::Video(_)) {
        if rect.width() >= 195.0 {
            3
        } else if rect.width() >= 104.0 {
            2
        } else {
            1
        }
    } else {
        1
    };
    // Source samples in one cache-time neighborhood (e.g. freeze frames)
    // should not masquerade as several distinct strip cells.
    while count > 1
        && (0..count - 1).any(|i| {
            film_source(cut, b, i, count)
                .zip(film_source(cut, b, i + 1, count))
                .is_none_or(|(a, b)| a.abs_diff(b) < 125)
        })
    {
        count -= 1;
    }
    let width = rect.width() / count as f32;
    for i in 0..count {
        let tile = Rect::from_min_size(
            egui::pos2(rect.left() + width * i as f32, rect.top()),
            egui::vec2(width - 1.0, rect.height()),
        );
        if !ui.is_rect_visible(tile) {
            continue;
        }
        p.rect_filled(tile, 0.0, C::from_rgb(27, 38, 51));
        let Some(source_ms) = film_source(cut, b, i, count) else {
            continue;
        };
        let Some(texture) = design::thumbnail_at(ui.ctx(), tools, media, source_ms) else {
            continue;
        };
        let dim = texture.size_vec2();
        let aspect = (tile.width() / tile.height()) / (dim.x / dim.y);
        let (u, v) = if aspect >= 1.0 {
            (0.5, 0.5 / aspect)
        } else {
            (aspect * 0.5, 0.5)
        };
        p.image(
            texture.id(),
            tile,
            Rect::from_min_max(egui::pos2(0.5 - u, 0.5 - v), egui::pos2(0.5 + u, 0.5 + v)),
            C::WHITE,
        );
    }
}
fn paint_seam(p: &egui::Painter, r: Rect, color: C) {
    let h = (r.width().min(r.height()) * 0.27).clamp(2.0, 7.0);
    let c = r.center();
    let at = |x, y| c + egui::vec2(x, y) * h;
    let stroke = Stroke::new(1.35_f32, color);
    for points in [
        [at(-1.0, -0.77), c, at(-1.0, 0.77)],
        [at(1.0, -0.77), c, at(1.0, 0.77)],
    ] {
        p.add(egui::Shape::closed_line(points.to_vec(), stroke));
    }
}
fn sel_id(sel: Selection) -> u64 {
    match sel {
        Selection::Video(id)
        | Selection::Overlay(id)
        | Selection::Audio(id)
        | Selection::Title(id)
        | Selection::Caption(id)
        | Selection::Scene(id) => id,
    }
}
fn compatible(sel: Selection, id: LaneId) -> bool {
    matches!(
        (sel, id),
        (Selection::Video(_), LaneId::Base)
            | (Selection::Overlay(_), LaneId::Video(_))
            | (Selection::Audio(_), LaneId::Audio(_))
            | (Selection::Title(_), LaneId::Titles)
            | (Selection::Caption(_), LaneId::Captions)
            | (Selection::Scene(_), LaneId::Scene)
    )
}
fn paint_key(p: &egui::Painter, x: f32, y: f32, color: C) {
    let shape = vec![
        egui::pos2(x, y - 3.5),
        egui::pos2(x + 3.5, y),
        egui::pos2(x, y + 3.5),
        egui::pos2(x - 3.5, y),
    ];
    p.add(egui::Shape::convex_polygon(shape, color, Stroke::NONE));
}
fn observation_label(mark: &EventMarker) -> String {
    format!("Наблюдение · кадр #{} · {} кадр/с", mark.frame, mark.fps)
}

fn observation_source(mark: &EventMarker) -> String {
    format!(
        "Исходник #{} · PTS {} · {}/{} с",
        mark.stamp.ordinal, mark.stamp.pts, mark.stamp.num, mark.stamp.den
    )
}

fn observation_in_ruler(mark: &EventMarker, end_ms: u64) -> bool {
    mark.fps != 0 && u128::from(mark.frame) * 1000 < u128::from(end_ms) * u128::from(mark.fps)
}

/// Geometry and cursor identity from this paint pass only. Carries neither a
/// time calculation nor an interactive widget to the later Program painter.
pub(super) struct TimelineReadoutSurface {
    pub(super) painter: egui::Painter,
    pub(super) row: Rect,
    pub(super) left_end: f32,
    pub(super) right_start: f32,
    pub(super) cursor: (u64, u64),
}

impl Studio {
    pub(super) fn timeline(&mut self, ui: &mut egui::Ui) -> Option<TimelineReadoutSurface> {
        use design::Icon;
        let mut visible_cursor = None;
        let mut remove_observation = None;
        let mut observation_seek = None;
        let timeline_width = ui.available_width();
        let role_width = ui.fonts(|fonts| {
            ["Текст", "Субтитры", "3D-сцены", "Наложение", "Видео", "Аудио"]
                .iter().map(|text| fonts.layout_no_wrap((*text).to_owned(),
                    FontId::proportional(11.0), C::BLACK).size().x)
                .fold(0.0_f32, f32::max)
        });
        let label_width = crate::liquid_glass_layout::timeline_label_width(
            timeline_width, role_width, 280.0,
        ).unwrap_or_else(|_| (timeline_width * 0.125).clamp(115.0, 198.0));
        let toolbar = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui.available_width() >= 610.0 {
                ui.label(egui::RichText::new("Таймлайн").size(13.0).strong());
                ui.separator();
            }
            let v1_refusal = self.legacy_v1_refusal();
            let legacy_v1 = v1_refusal.is_none();
            if timeline_action(ui, Icon::Undo, "Отменить", !self.history.is_empty(), false)
            {
                self.undo(false);
            }
            if timeline_action(ui, Icon::Redo, "Повторить", !self.redo.is_empty(), false) {
                self.undo(true);
            }
            if timeline_action(
                ui,
                Icon::Split,
                if legacy_v1 {
                    "Разделить у курсора"
                } else {
                    v1_refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                },
                legacy_v1 && !self.cut.base.clips.is_empty(),
                false,
            ) {
                self.split();
            }
            ui.separator();
            let i = self.video_index();
            if timeline_action(
                ui,
                Icon::Back,
                if legacy_v1 {
                    "Передвинуть выбранный клип на одну позицию раньше в V1"
                } else {
                    v1_refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                },
                legacy_v1 && i.is_some_and(|i| i > 0),
                false,
            ) {
                self.reorder(false);
            }
            if timeline_action(
                ui,
                Icon::Forward,
                if legacy_v1 {
                    "Передвинуть выбранный клип на одну позицию позже в V1"
                } else {
                    v1_refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                },
                legacy_v1 && i.is_some_and(|i| i + 1 < self.cut.base.clips.len()),
                false,
            ) {
                self.reorder(true);
            }
            let delete_refusal = self.choice.and_then(|selected| {
                if matches!(selected, Selection::Video(_)) {
                    v1_refusal
                } else {
                    self.selection_edit_lane(selected)
                        .and_then(|lane| self.lane_timing_refusal(lane))
                }
            });
            if timeline_action(
                ui,
                Icon::Trash,
                delete_refusal.unwrap_or("Удалить выбранное"),
                self.choice.is_some() && delete_refusal.is_none(),
                false,
            ) {
                self.delete();
            }
            ui.separator();
            if timeline_action(
                ui,
                Icon::Tracks,
                "Настроить дорожки",
                true,
                self.advanced.track_window,
            ) {
                self.advanced.track_window = true;
            }
            if timeline_action(
                ui,
                Icon::Magnet,
                "Привязка клипов к стыкам и курсору",
                true,
                !self.advanced.snap_off,
            ) {
                self.advanced.snap_off = !self.advanced.snap_off;
            }
            if !self.cut.event_markers().is_empty() {
                ui.menu_button("Наблюдения…", |ui| {
                    ui.weak("Справочные метки. Они не участвуют в привязке или монтаже.");
                    egui::ScrollArea::vertical()
                        .id_salt("m53.all.observations")
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for mark in self.cut.event_markers() {
                                ui.push_id((mark.frame, mark.fps), |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(observation_label(mark));
                                        if !observation_in_ruler(mark, self.len()) {
                                            ui.weak("за концом");
                                        }
                                        if ui.small_button("Удалить наблюдение").clicked()
                                        {
                                            remove_observation = Some((mark.frame, mark.fps));
                                            ui.close_menu();
                                        }
                                    });
                                    ui.weak(observation_source(mark));
                                });
                            }
                        });
                });
            }
            let left_end = ui.available_rect_before_wrap().left();
            let right_start = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().slider_width = ui.available_width().clamp(46.0, 108.0);
                ui.add(egui::Slider::new(&mut self.zoom, 1.0..=8.0).suffix("×"))
                    .on_hover_text("Масштаб таймлайна")
                    .rect.left()
            }).inner;
            (ui.painter().clone(), left_end, right_start)
        });
        // Presentation colors only. Rows, hot zones, frame positions and
        // source thumbnail data are still owned by the original geometry.
        const RULER_FILL: C = C::from_rgb(244, 247, 252);
        const ROW_LIGHT: C = C::from_rgb(248, 250, 253);
        const ROW_COOL: C = C::from_rgb(241, 245, 251);
        const ROW_RULE: C = C::from_rgb(216, 224, 235);
        const TICK: C = C::from_rgb(148, 166, 190);
        const INK: C = C::from_rgb(20, 22, 26);
        const QUIET: C = C::from_rgb(82, 95, 114);
        const DISABLED: C = C::from_rgb(108, 121, 142);
        const CHOICE: C = C::from_rgb(0, 102, 214);
        const CHOICE_WASH: C = C::from_rgb(217, 234, 255);
        const WAVE_BLUE: C = C::from_rgb(27, 105, 204);
        const WAVE_MUTE: C = C::from_rgb(114, 132, 155);
        const KEY_AMBER: C = C::from_rgb(164, 80, 10);
        const IMPACT_TEAL: C = C::from_rgb(26, 107, 92);
        const OBS_VIOLET: C = C::from_rgb(99, 69, 160);
        const PLAYHEAD_LINE: C = C::from_rgb(185, 78, 4);
        const PLAYHEAD_ORANGE: C = C::from_rgb(255, 117, 0);
        const PLAYHEAD_GUARD: C = C::from_rgb(255, 247, 238);
        let row_fill = |row| if row % 2 == 0 { ROW_LIGHT } else { ROW_COOL };
        // Mix opaque UI swatches in their display code values. This is
        // never used on waveform samples, thumbnails, or output media.
        let swatch = |from: C, toward: C, amount: u16| {
            let channel = |a: u8, b: u8| {
                ((u16::from(a) * (100 - amount) + u16::from(b) * amount + 50) / 100) as u8
            };
            C::from_rgb(
                channel(from.r(), toward.r()),
                channel(from.g(), toward.g()),
                channel(from.b(), toward.b()),
            )
        };
        let lane_paint = |l: &Lane| match l.id {
            LaneId::Titles => (C::from_rgb(222, 210, 255), C::from_rgb(92, 67, 138)),
            LaneId::Audio(_) => (C::from_rgb(189, 217, 255), C::from_rgb(23, 90, 176)),
            LaneId::Base => (C::from_rgb(222, 233, 247), C::from_rgb(49, 93, 143)),
            // Other lanes retain their existing semantic hue (CC, 3D,
            // video layers), adapted to a light fill and contrasting ink.
            _ => (swatch(l.color, ROW_LIGHT, 70), swatch(l.color, INK, 68)),
        };
        let lane = lanes(&self.cut);
        let row_of = |id| lane.iter().position(|l| l.id == id);
        let len = self.len().max(1);
        let visual_len = if self.len() == 0 {
            10_000
        } else {
            len.saturating_add((len / 45).max(120))
        };
        let rows = Rows::new(&lane);
        let height = rows.height();
        let mut toggle = None;
        let mut lock_manager = None;
        let mut seek = None;
        let mut selected = None;
        let mut seam_clicked = false;
        let mut graph_double_click = None;
        let mut scene_double_click = None;
        let mut impact_clicked = None;
        let mut beat_clicked = None;
        let mut observation_clicked = false;
        let mut moved = None;
        egui::ScrollArea::vertical()
            .id_salt("timeline.track.vertical")
            .max_height((ui.available_height() - 3.0).max(56.0))
            .auto_shrink([false, false])
            .drag_to_scroll(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let (labels, _) =
                        ui.allocate_exact_size(egui::vec2(label_width, height), Sense::hover());
                    let p = ui.painter_at(labels);
                    p.rect_filled(labels, design::TRACK_RADIUS, RULER_FILL);
                    p.text(
                        labels.left_top() + egui::vec2(10.0, 14.0),
                        Align2::LEFT_CENTER,
                        "ДОРОЖКИ",
                        FontId::proportional(10.0),
                        QUIET,
                    );
                    for (row, l) in lane.iter().enumerate() {
                        let strip = rows.strip(labels, row);
                        p.rect_filled(strip, 0.0, row_fill(row));
                        p.line_segment(
                            [strip.left_top(), strip.right_top()],
                            Stroke::new(1.0_f32, ROW_RULE),
                        );
                        let text = p.with_clip_rect(strip.shrink(2.0));
                        let icon = match l.id {
                            LaneId::Titles => Icon::Text,
                            LaneId::Captions => Icon::ClosedCaption,
                            LaneId::Scene => Icon::Effects,
                            LaneId::Audio(_) => Icon::Audio,
                            LaneId::Video(_) | LaneId::Base => Icon::Video,
                        };
                        let y = strip.center().y;
                        let tint = if l.enabled { lane_paint(l).1 } else { DISABLED };
                        design::glyph(
                            &text,
                            Rect::from_center_size(
                                egui::pos2(labels.left() + 14.0, y),
                                egui::Vec2::splat(15.0),
                            ),
                            icon,
                            tint,
                        );
                        text.text(
                            egui::pos2(labels.left() + 27.0, y),
                            Align2::LEFT_CENTER,
                            &l.tag,
                            FontId::monospace(11.0),
                            tint,
                        );
                        let toggle_info = match l.id {
                            LaneId::Audio(_) => Some((
                                if l.enabled {
                                    Icon::Volume
                                } else {
                                    Icon::VolumeOff
                                },
                                if l.enabled {
                                    "Выключить звук дорожки"
                                } else {
                                    "Включить звук дорожки"
                                },
                            )),
                            LaneId::Captions | LaneId::Video(_) => Some((
                                if l.enabled { Icon::Eye } else { Icon::EyeOff },
                                if l.enabled {
                                    "Скрыть дорожку"
                                } else {
                                    "Показать дорожку"
                                },
                            )),
                            _ => None,
                        };
                        if let Some(edit_lane) = l.id.edit_lane() {
                            let locked = self.cut.track_locks.is_edit_locked(edit_lane);
                            let sync = matches!(edit_lane, EditLane::Audio(id) if self.cut.track_locks.is_sync_locked(id));
                            let right = if toggle_info.is_some() { 37.0 } else { 14.0 };
                            let button = Rect::from_center_size(egui::pos2(labels.right() - right, y), egui::Vec2::splat(21.0));
                            let response = ui.interact(button, ui.id().with(("lane-lock", row)), Sense::click());
                            let label = if locked { "EDIT LOCK включён" } else { "EDIT LOCK выключен" };
                            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label));
                            if locked || sync || response.hovered() || response.has_focus() {
                                text.rect_filled(button, 4.0, CHOICE_WASH);
                            }
                            if response.has_focus() {
                                text.rect_stroke(button, 4.0, Stroke::new(1.0_f32, CHOICE), egui::StrokeKind::Inside);
                            }
                            paint_lock(&text, button, locked, sync, if locked || response.hovered() { CHOICE } else { QUIET });
                            let info = if matches!(edit_lane, EditLane::Audio(_)) {
                                format!("{label} · SYNC {}\nНастроить защиту дорожки", if sync { "включён (точка)" } else { "выключен" })
                            } else {
                                format!("{label}\nНастроить защиту дорожки")
                            };
                            if response.on_hover_text(info).clicked() {
                                lock_manager = Some(edit_lane);
                            }
                        }
                        let reserve = if toggle_info.is_some() { 26.0 } else { 4.0 }
                            + if l.id.edit_lane().is_some() { 23.0 } else { 0.0 };
                        let name_rect = Rect::from_min_max(strip.min, strip.max - egui::vec2(reserve, 0.0));
                        let label = if l.name == l.tag {
                            match l.id {
                                LaneId::Video(_) => "Наложение",
                                LaneId::Audio(_) => "Аудио",
                                _ => &l.name,
                            }
                        } else {
                            &l.name
                        };
                        text.with_clip_rect(name_rect).text(
                            egui::pos2(labels.left() + 51.0, y),
                            Align2::LEFT_CENTER,
                            label,
                            FontId::proportional(11.0),
                            if l.enabled { INK } else { DISABLED },
                        );
                        if let Some((ic, tip)) = toggle_info {
                            let button = Rect::from_center_size(
                                egui::pos2(labels.right() - 14.0, y),
                                egui::Vec2::splat(23.0),
                            );
                            let response = ui.interact(
                                button,
                                ui.id().with(("lane-toggle", row)),
                                Sense::click(),
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    tip,
                                )
                            });
                            if response.hovered() || response.has_focus() {
                                text.rect_filled(button, 4.0, CHOICE_WASH);
                            }
                            if response.has_focus() {
                                text.rect_stroke(button, 4.0, Stroke::new(1.0_f32, CHOICE), egui::StrokeKind::Inside);
                            }
                            design::glyph(
                                &text,
                                button.shrink(4.0),
                                ic,
                                if response.hovered() || response.has_focus() {
                                    CHOICE
                                } else {
                                    QUIET
                                },
                            );
                            if response.on_hover_text(tip).clicked() {
                                toggle = Some(l.id);
                            }
                        }
                    }
                    let w = ui.available_width().max(180.0);
                    egui::ScrollArea::horizontal()
                        .id_salt("timeline.time.horiz")
                        .drag_to_scroll(false)
                        .show(ui, |ui| {
                            let (r, response) = ui.allocate_exact_size(
                                egui::vec2(w * self.zoom, height),
                                Sense::click_and_drag(),
                            );
                            let p = ui.painter_at(r);
                            p.rect_filled(r, design::TRACK_RADIUS, RULER_FILL);
                            let x = |ms: u64| {
                                r.left() + r.width() * (ms as f64 / visual_len as f64) as f32
                            };
                            let ms_at = |pos: egui::Pos2| -> u64 {
                                (((pos.x - r.left()) / r.width()).clamp(0.0, 1.25) as f64
                                    * visual_len as f64)
                                    .round() as u64
                            };
                            let row_at = |pos: egui::Pos2| rows.at(pos.y - r.top());
                            for (idx, _) in lane.iter().enumerate() {
                                let strip = rows.strip(r, idx);
                                p.rect_filled(strip, 0.0, row_fill(idx));
                                p.line_segment(
                                    [strip.left_top(), strip.right_top()],
                                    Stroke::new(1.0_f32, ROW_RULE),
                                );
                            }
                            let marks = (r.width() / 92.0).clamp(2.0, 70.0) as u64;
                            let step = nice_tick(visual_len.div_ceil(marks));
                            for ms in (0..visual_len.saturating_add(1)).step_by(step as usize) {
                                p.line_segment(
                                    [
                                        egui::pos2(x(ms), r.top() + 20.0),
                                        egui::pos2(x(ms), r.bottom()),
                                    ],
                                    Stroke::new(0.65_f32, ROW_RULE),
                                );
                                let label = short_time(ms);
                                let font = FontId::monospace(10.0);
                                let galley = p.layout_no_wrap(label, font, QUIET);
                                let label_x = (x(ms) + 5.0).min(r.right() - galley.size().x - 3.0);
                                p.galley(egui::pos2(label_x, r.top() + 5.0), galley, QUIET);
                            }
                            let minor = (step / 8).max(1);
                            if step >= 4 {
                                for ms in (0..visual_len.saturating_add(1)).step_by(minor as usize)
                                {
                                    p.line_segment(
                                        [
                                            egui::pos2(
                                                x(ms),
                                                r.top()
                                                    + if ms % step == 0 {
                                                        20.0
                                                    } else if ms % (minor * 4) == 0 {
                                                        26.0
                                                    } else {
                                                        30.0
                                                    },
                                            ),
                                            egui::pos2(x(ms), r.top() + RULER - 2.0),
                                        ],
                                        Stroke::new(0.7_f32, TICK),
                                    );
                                }
                            }
                            let beat_end = self.cut.duration_ms().saturating_mul(48);
                            for mark in &self.cut.beat_markers {
                                let milliseconds = mark.sample as f64 / 48.0;
                                if milliseconds > visual_len as f64 {
                                    continue;
                                }
                                let center = egui::pos2(
                                    r.left()
                                        + r.width() * (milliseconds / visual_len as f64) as f32,
                                    r.top() + 17.0,
                                );
                                let bounds = Rect::from_center_size(center, egui::vec2(16.0, 12.0))
                                    .intersect(r);
                                if !ui.is_rect_visible(bounds) {
                                    continue;
                                }
                                let response = ui.interact(
                                    bounds,
                                    ui.id().with(("rhythm-marker", mark.id)),
                                    Sense::click(),
                                );
                                let title =
                                    format!("Бит #{} · {:.3} с", mark.id, milliseconds / 1000.0);
                                response.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        true,
                                        &title,
                                    )
                                });
                                let color = if response.hovered() || response.has_focus() {
                                    CHOICE
                                } else if mark.sample < beat_end {
                                    KEY_AMBER
                                } else {
                                    DISABLED
                                };
                                p.add(egui::Shape::convex_polygon(
                                    vec![
                                        center - egui::vec2(4.5, 3.0),
                                        center + egui::vec2(4.5, -3.0),
                                        center + egui::vec2(0.0, 5.0),
                                    ],
                                    color,
                                    Stroke::NONE,
                                ));
                                if response.on_hover_text(title).clicked() {
                                    beat_clicked = Some(mark.id);
                                }
                            }
                            let impact_end = self.cut.impact_canvas_end_sample();
                            for pulse in &self.cut.impact_pulses {
                                let milliseconds = pulse.peak_sample as f64 / 48.0;
                                if milliseconds > visual_len as f64 {
                                    continue;
                                }
                                let center = egui::pos2(
                                    r.left()
                                        + r.width() * (milliseconds / visual_len as f64) as f32,
                                    r.top() + RULER - 6.0,
                                );
                                let target =
                                    Rect::from_center_size(center, egui::Vec2::splat(18.0))
                                        .intersect(r);
                                if !ui.is_rect_visible(target) {
                                    continue;
                                }
                                let response = ui.interact(
                                    target,
                                    ui.id().with(("impact-marker", pulse.id)),
                                    Sense::click(),
                                );
                                let active = pulse.peak_sample < impact_end
                                    && pulse.intensity > 0.0
                                    && pulse.flash.max(pulse.duck) > 0.0;
                                let title = format!(
                                    "Impact #{} · {:.3} с",
                                    pulse.id,
                                    milliseconds / 1000.0
                                );
                                response.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        true,
                                        &title,
                                    )
                                });
                                let color = if response.hovered() || response.has_focus() {
                                    CHOICE
                                } else if active {
                                    IMPACT_TEAL
                                } else {
                                    DISABLED
                                };
                                p.add(egui::Shape::convex_polygon(
                                    vec![
                                        center - egui::vec2(0.0, 5.0),
                                        center + egui::vec2(5.0, 0.0),
                                        center + egui::vec2(0.0, 5.0),
                                        center - egui::vec2(5.0, 0.0),
                                    ],
                                    if active { color } else { RULER_FILL },
                                    Stroke::new(1.0_f32, color),
                                ));
                                if response.on_hover_text(title).clicked() {
                                    impact_clicked = Some(pulse.id);
                                }
                            }
                            let end_ms = self.len();
                            for mark in self.cut.event_markers().iter().filter(|mark| observation_in_ruler(mark, end_ms)) {
                                let milliseconds = mark.frame as f64 * 1000.0 / f64::from(mark.fps);
                                // Upper strip is separate from Rhythm at y17
                                // and Impact near the lower ruler edge.
                                let center = egui::pos2(
                                    r.left() + r.width() * (milliseconds / visual_len as f64) as f32,
                                    r.top() + 6.0,
                                );
                                let bounds = Rect::from_center_size(center, egui::vec2(13.0, 10.0)).intersect(r);
                                if !ui.is_rect_visible(bounds) { continue; }
                                let response = ui.interact(
                                    bounds, ui.id().with(("observation-marker", mark.frame, mark.fps)), Sense::click(),
                                );
                                let label = observation_label(mark);
                                response.widget_info(|| egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button, true, &label,
                                ));
                                let color = if response.hovered() || response.has_focus() { CHOICE } else { OBS_VIOLET };
                                p.rect_filled(Rect::from_center_size(center, egui::vec2(7.0, 7.0)), 1.0, color);
                                p.line_segment([center + egui::vec2(0.0, 3.0),
                                    center + egui::vec2(0.0, 5.0)], Stroke::new(1.0_f32, color));
                                response.context_menu(|ui| {
                                    ui.label(&label);
                                    ui.weak(observation_source(mark));
                                    if ui.button("Удалить наблюдение").clicked() {
                                        remove_observation = Some((mark.frame, mark.fps));
                                        ui.close_menu();
                                    }
                                });
                                if response.on_hover_text(format!("{label}\n{}\nПКМ: удалить", observation_source(mark))).clicked() {
                                    observation_clicked = true;
                                    let at = (u128::from(mark.frame) * 1000 + u128::from(mark.fps) / 2)
                                        / u128::from(mark.fps);
                                    observation_seek = u64::try_from(at).ok();
                                }
                            }
                            let wave = |path: &Path, from: u64, to: u64, total: u64| {
                                self.peaks
                                    .get(path)
                                    .and_then(|v| v.as_deref())
                                    .map(|w| (w, from, to, total))
                            };
                            let mut blocks = Vec::new();
                            for t in &self.cut.titles {
                                blocks.push(Block {
                                    row: 0,
                                    sel: Selection::Title(t.id),
                                    from: t.start_ms,
                                    to: t.end_ms,
                                    label: t.text.lines().next().unwrap_or("").into(),
                                    wave: None,
                                    image: None,
                                });
                            }
                            let mut caption_ends = Vec::<u64>::new();
                            let mut caption_slots = HashMap::<u64, usize>::new();
                            if let Some(row) = row_of(LaneId::Captions) {
                                for c in &self.cut.captions {
                                    let slot = if let Some(slot) =
                                        caption_ends.iter().position(|end| *end <= c.start_ms)
                                    {
                                        caption_ends[slot] = c.end_ms;
                                        slot
                                    } else {
                                        caption_ends.push(c.end_ms);
                                        caption_ends.len() - 1
                                    };
                                    caption_slots.insert(c.id, slot);
                                    let label = c
                                        .text
                                        .lines()
                                        .next()
                                        .filter(|line| !line.trim().is_empty())
                                        .unwrap_or("Субтитр");
                                    blocks.push(Block {
                                        row,
                                        sel: Selection::Caption(c.id),
                                        from: c.start_ms,
                                        to: c.end_ms,
                                        label: label.to_owned(),
                                        wave: None,
                                        image: None,
                                    });
                                }
                            }
                            let caption_rows = caption_ends.len().clamp(1, 2);
                            let rect_for = |b: &Block<'_>| {
                                let rect = block_rect(&x, &rows, r, b.row, b.from, b.to);
                                let Selection::Caption(id) = b.sel else {
                                    return rect;
                                };
                                if caption_rows == 1 {
                                    return rect;
                                }
                                let slot = caption_slots
                                    .get(&id)
                                    .copied()
                                    .unwrap_or(0)
                                    .min(caption_rows - 1);
                                let strip = rect.height() / caption_rows as f32;
                                Rect::from_min_size(
                                    rect.left_top() + egui::vec2(0.0, strip * slot as f32),
                                    egui::vec2(rect.width(), (strip - 1.0).max(1.0)),
                                )
                            };
                            if let Some(row) = row_of(LaneId::Scene) {
                                for c in &self.cut.scene_clips {
                                    if let Some(scene) = self.cut.scenes3d.get(&c.scene_id) {
                                        blocks.push(Block {
                                            row,
                                            sel: Selection::Scene(c.id),
                                            from: c.start_ms,
                                            to: c.end_ms(),
                                            label: format!(
                                                "{} · {:.2} с",
                                                scene.name,
                                                c.duration_ms() as f64 / 1000.0
                                            ),
                                            wave: None,
                                            image: None,
                                        });
                                    }
                                }
                            }
                            for c in &self.cut.overlays {
                                if let Some(row) =
                                    row_of(LaneId::Video(self.cut.overlay_track(c.id)))
                                {
                                    blocks.push(Block {
                                        row,
                                        sel: Selection::Overlay(c.id),
                                        from: c.start_ms,
                                        to: c.end_ms(),
                                        label: name(&c.media.path),
                                        wave: None,
                                        image: Some(&c.media),
                                    });
                                }
                            }
                            let exact_spans = self.cut.native_v1.as_ref().and_then(|native| native.spans().ok());
                            let legacy_v1 = self.cut.native_v1.is_none();
                            let spans = self.cut.video_spans();
                            let base_row = row_of(LaneId::Base).expect("storyline row");
                            for span in &spans {
                                let c = &self.cut.base.clips[span.index];
                                let retime = self.cut.primary_retime(c.id);
                                let mut label = if self.cut.speed_curve(c.id).is_some() {
                                    format!("{}  ·  Кривая", name(&c.media.path))
                                } else {
                                    match crate::studio05::speed_label(retime) {
                                        Some(badge) => {
                                            format!("{}  ·  {}", name(&c.media.path), badge)
                                        }
                                        None => name(&c.media.path),
                                    }
                                };
                                if let Some(span) = exact_spans.as_ref().and_then(|spans| spans.iter().find(|span| span.id == c.id)) {
                                    label.push_str(&format!("  ·  {} к.", span.end.saturating_sub(span.start)));
                                }
                                if self
                                    .cut
                                    .motion_blur(c.id)
                                    .is_some_and(|blur| blur.is_active())
                                {
                                    label.push_str("  ·  MB");
                                }
                                if !self.cut.temporal_strokes_for(c.id).is_empty() {
                                    label.push_str("  ·  Кисть");
                                }
                                let linked = self.cut.linked_audio_for_video(c.id);
                                if let Some(audio) =
                                    linked.and_then(|id| self.cut.audio.iter().find(|a| a.id == id))
                                {
                                    label =
                                        format!("Звук A{} · {label}", u16::from(audio.track) + 1);
                                }
                                let waveform = match retime {
                                    _ if linked.is_some() => None,
                                    kadrs::retime::Retime::Freeze { .. } => None,
                                    kadrs::retime::Retime::Reverse { .. } => {
                                        wave(&c.media.path, c.out_ms, c.in_ms, c.media.duration_ms)
                                    }
                                    kadrs::retime::Retime::Forward { .. } => {
                                        wave(&c.media.path, c.in_ms, c.out_ms, c.media.duration_ms)
                                    }
                                };
                                blocks.push(Block {
                                    row: base_row,
                                    sel: Selection::Video(c.id),
                                    from: span.start_ms,
                                    to: span.end_ms,
                                    label,
                                    wave: waveform,
                                    image: Some(&c.media),
                                });
                            }
                            for c in &self.cut.audio {
                                if let Some(row) = row_of(LaneId::Audio(c.track)) {
                                    blocks.push(Block {
                                        row,
                                        sel: Selection::Audio(c.id),
                                        from: c.start_ms,
                                        to: c.end_ms(),
                                        label: self.cut.detached_audio.get(&c.id).map_or_else(
                                            || name(&c.path),
                                            |link| {
                                                format!(
                                                    "Связь V1 #{} · {}",
                                                    link.video_id,
                                                    name(&c.path)
                                                )
                                            },
                                        ),
                                        wave: wave(
                                            &c.path,
                                            c.in_ms,
                                            c.out_ms,
                                            c.source_duration_ms,
                                        ),
                                        image: None,
                                    });
                                }
                            }
                            let seams: Vec<_> = spans
                                .windows(2)
                                .filter_map(|pair| {
                                    let left = self.cut.base.clips[pair[0].index].id;
                                    let seam = self
                                        .cut
                                        .transitions
                                        .iter()
                                        .find(|seam| seam.after_id == left)?;
                                    let from = pair[1].start_ms;
                                    let to = pair[0].end_ms;
                                    (to > from).then(|| {
                                        (
                                            block_rect(&x, &rows, r, base_row, from, to),
                                            left,
                                            seam.kind,
                                        )
                                    })
                                })
                                .collect();
                            let pointer = response.interact_pointer_pos();
                            let hit = |pos: egui::Pos2| {
                                blocks.iter().rev().find(|b| rect_for(b).contains(pos))
                            };
                            if let (Some(spans), Some(pos)) = (&exact_spans, response.hover_pos()) {
                                if let Some(Selection::Video(id)) = hit(pos).map(|block| block.sel) {
                                    if let Some(span) = spans.iter().find(|s| s.id == id) {
                                        response.clone().on_hover_text(format!(
                                            "V1 #{id} · точные кадры\nТаймлайн: {}..{}  /  Источник: {}..{}\nКонечный кадр не включён.",
                                            span.start, span.end, span.source_in, span.source_out
                                        ));
                                    }
                                }
                            }
                            if !legacy_v1 && self.advanced.dragging.as_ref().is_some_and(|drag| matches!(drag.sel, Selection::Video(_))) {
                                self.advanced.dragging = None;
                            }
                            if response.drag_started() {
                                let origin =
                                    ui.input(|input| input.pointer.press_origin()).or(pointer);
                                if let Some((origin, b)) = origin
                                    .filter(|o| !seams.iter().any(|(rect, _, _)| rect.contains(*o)))
                                    .and_then(|o| hit(o).map(|b| (o, b)))
                                {
                                    if compatible(b.sel, lane[b.row].id)
                                        && (legacy_v1 || !matches!(b.sel, Selection::Video(_)))
                                        && lane[b.row].id.edit_lane().is_none_or(|id| self.lane_timing_refusal(id).is_none())
                                    {
                                        let rect = rect_for(b);
                                        let pointer_ms = ms_at(origin);
                                        let trim = if matches!(b.sel, Selection::Scene(_))
                                            && rect.width() >= 26.0
                                        {
                                            if origin.x - rect.left() <= 6.0 {
                                                Some((
                                                    SceneEdge::In,
                                                    i128::from(pointer_ms) - i128::from(b.from),
                                                ))
                                            } else if rect.right() - origin.x <= 6.0 {
                                                Some((
                                                    SceneEdge::Out,
                                                    i128::from(pointer_ms) - i128::from(b.to),
                                                ))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        };
                                        self.advanced.dragging = Some(Drag {
                                            sel: b.sel,
                                            lane: lane[b.row].id,
                                            duration: b.to.saturating_sub(b.from),
                                            original_from: b.from,
                                            trim,
                                            grab_offset: pointer_ms.saturating_sub(b.from),
                                            at: if matches!(trim, Some((SceneEdge::Out, _))) {
                                                b.to
                                            } else {
                                                b.from
                                            },
                                            snapped: false,
                                        });
                                        selected = Some(b.sel);
                                    }
                                }
                            }
                            if let Some(d) = self.advanced.dragging.as_mut() {
                                if let Some(pos) = pointer {
                                    let pointer_time = ms_at(pos);
                                    let desired = if let Some((_, offset)) = d.trim {
                                        (i128::from(pointer_time) - offset)
                                            .clamp(0, i128::from(u64::MAX))
                                            as u64
                                    } else {
                                        pointer_time.saturating_sub(d.grab_offset)
                                    };
                                    if let Some(row) = row_at(pos) {
                                        if compatible(d.sel, lane[row].id) {
                                            d.lane = lane[row].id;
                                        }
                                    }
                                    let tolerance = ((12.0_f64 / r.width().max(1.0) as f64)
                                        * visual_len as f64)
                                        .round()
                                        .clamp(1.0, 1000.0)
                                        as u64;
                                    d.at = if self.advanced.snap_off {
                                        desired
                                    } else {
                                        self.cut.snap_start(
                                            desired,
                                            if d.trim.is_some() { 0 } else { d.duration },
                                            Some(sel_id(d.sel)),
                                            self.at,
                                            tolerance,
                                        )
                                    };
                                    d.snapped = d.at != desired;
                                }
                                if response.drag_stopped() {
                                    moved = self.advanced.dragging.take();
                                } else if !ui.input(|i| i.pointer.primary_down()) {
                                    self.advanced.dragging = None;
                                }
                            } else if let Some(pos) = pointer {
                                if response.clicked()
                                    && impact_clicked.is_none()
                                    && beat_clicked.is_none()
                                    && !observation_clicked
                                {
                                    if let Some((_, left, kind)) =
                                        seams.iter().find(|(rect, _, _)| rect.contains(pos))
                                    {
                                        selected = Some(Selection::Video(*left));
                                        seam_clicked = true;
                                        if *kind == TransitionKind::Graph
                                            && response.double_clicked()
                                        {
                                            graph_double_click = Some(*left);
                                        }
                                    } else {
                                        selected = hit(pos).map(|b| b.sel);
                                        if response.double_clicked() {
                                            if let Some(Selection::Scene(id)) = selected {
                                                scene_double_click = Some(id);
                                            }
                                        }
                                    }
                                    seek = Some(ms_at(pos));
                                } else if response.dragged() {
                                    seek = Some(ms_at(pos));
                                }
                            }
                            for b in &blocks {
                                let rect = rect_for(b);
                                let (swatch_fill, color) = lane_paint(&lane[b.row]);
                                let active = self.choice == Some(b.sel);
                                if !ui.is_rect_visible(rect) {
                                    continue;
                                }
                                let lane_active = lane[b.row].enabled;
                                let fill = if !lane_active {
                                    swatch(swatch_fill, ROW_COOL, 76)
                                } else if active && matches!(b.sel, Selection::Video(_)) {
                                    CHOICE_WASH
                                } else {
                                    swatch_fill
                                };
                                p.rect_filled(rect, design::TRACK_RADIUS, fill);
                                let edge = Stroke::new(
                                    if active { 1.5_f32 } else { 0.75_f32 },
                                    if active {
                                        CHOICE
                                    } else {
                                        swatch(color, fill, 60)
                                    },
                                );
                                if rect.width() > 13.0 {
                                    let sub = p.with_clip_rect(rect.shrink(2.0));
                                    let media_header =
                                        b.image.is_some() || matches!(b.sel, Selection::Audio(_));
                                    let body_top = rect.top() + 19.0;
                                    let waveform_height = if matches!(b.sel, Selection::Video(_)) {
                                        13.0
                                    } else {
                                        rect.height() - 19.0
                                    };
                                    let film_bottom = rect.bottom()
                                        - if b.wave.is_some() {
                                            waveform_height
                                        } else {
                                            2.0
                                        };
                                    if b.image.is_some() && lane_active && !self.busy() {
                                        if let Ok(tools) = &self.tools {
                                            let strip = Rect::from_min_max(
                                                egui::pos2(rect.left() + 2.0, body_top),
                                                egui::pos2(rect.right() - 1.0, film_bottom),
                                            );
                                            filmstrip(ui, &sub, strip, b, &self.cut, tools);
                                        }
                                    }
                                    let planning = if let Selection::Video(id) = b.sel {
                                        self.cut.speed_curve(id).and_then(|curve| {
                                            self.cut
                                                .base
                                                .clips
                                                .iter()
                                                .find(|c| c.id == id)
                                                .and_then(|c| {
                                                    curve
                                                        .plan(c.duration_ms())
                                                        .ok()
                                                        .map(|plan| (curve, plan))
                                                })
                                        })
                                    } else {
                                        None
                                    };
                                    if let Some(w) = b.wave {
                                        let y = (rect.bottom() - waveform_height).max(body_top);
                                        let graph = Rect::from_min_max(
                                            egui::pos2(rect.left() + 2.0, y),
                                            egui::pos2(rect.right() - 2.0, rect.bottom() - 2.0),
                                        );
                                        let wave_painter = sub.with_clip_rect(graph);
                                        let wave_ink = if lane_active { WAVE_BLUE } else { WAVE_MUTE };
                                        if let Some((_, plan)) = planning.as_ref() {
                                            draw_curve_wave(&wave_painter, graph, w, plan, wave_ink);
                                        } else {
                                            draw_wave(&wave_painter, graph, w, wave_ink);
                                        }
                                    }
                                    if let Some((curve, plan)) = planning.as_ref() {
                                        for k in &curve.keys {
                                            let at = b.from.saturating_add(
                                                plan.output_at(k.source_ms as f64).round() as u64,
                                            );
                                            paint_key(&sub, x(at), rect.bottom() - 13.0, KEY_AMBER);
                                        }
                                    }
                                    let label_icon = match b.sel {
                                        Selection::Title(_) => Some(Icon::Text),
                                        Selection::Caption(_) if rect.height() >= 25.0 => {
                                            Some(Icon::ClosedCaption)
                                        }
                                        Selection::Video(_) | Selection::Overlay(_) => {
                                            Some(Icon::Video)
                                        }
                                        _ => None,
                                    }
                                    .filter(|_| rect.width() >= 56.0);
                                    let label_y = if media_header {
                                        rect.top() + 9.5
                                    } else {
                                        rect.center().y
                                    };
                                    if let Some(icon) = label_icon {
                                        design::glyph(
                                            &sub,
                                            Rect::from_center_size(
                                                egui::pos2(rect.left() + 12.0, label_y),
                                                egui::Vec2::splat(13.0),
                                            ),
                                            icon,
                                            if lane_active { INK } else { DISABLED },
                                        );
                                    }
                                    sub.text(
                                        egui::pos2(
                                            rect.left()
                                                + if label_icon.is_some() { 23.0 } else { 6.0 },
                                            label_y,
                                        ),
                                        Align2::LEFT_CENTER,
                                        &b.label,
                                        FontId::proportional(if rect.height() < 20.0 {
                                            9.0
                                        } else {
                                            11.5
                                        }),
                                        if lane_active { INK } else { DISABLED },
                                    );
                                    if let Selection::Overlay(id) = b.sel {
                                        if let Some(fx) = self.cut.transform_fx.get(&id) {
                                            for k in &fx.keys {
                                                paint_key(
                                                    &sub,
                                                    x(b.from.saturating_add(k.at_ms)),
                                                    rect.bottom() - 15.0,
                                                    IMPACT_TEAL,
                                                );
                                            }
                                        }
                                        if let Some(fx) = self.cut.visual_fx.get(&id) {
                                            for k in &fx.keys {
                                                paint_key(
                                                    &sub,
                                                    x(b.from.saturating_add(k.at_ms)),
                                                    rect.bottom() - 7.0,
                                                    KEY_AMBER,
                                                );
                                            }
                                        }
                                    }
                                }
                                p.rect_stroke(
                                    rect,
                                    design::TRACK_RADIUS,
                                    edge,
                                    egui::StrokeKind::Inside,
                                );
                                if active
                                    && matches!(b.sel, Selection::Scene(_))
                                    && rect.width() >= 26.0
                                {
                                    for x in [rect.left() + 3.0, rect.right() - 3.0] {
                                        p.line_segment(
                                            [
                                                egui::pos2(x, rect.center().y - 5.0),
                                                egui::pos2(x, rect.center().y + 5.0),
                                            ],
                                            Stroke::new(1.3_f32, color),
                                        );
                                    }
                                }
                            }
                            let mut end_before = 0;
                            for span in &spans {
                                if span.start_ms > end_before {
                                    let gap = block_rect(
                                        &x,
                                        &rows,
                                        r,
                                        base_row,
                                        end_before,
                                        span.start_ms,
                                    );
                                    p.rect_filled(gap, 3.0, C::from_rgb(232, 238, 246));
                                    if gap.width() > 30.0 {
                                        p.text(
                                            gap.center(),
                                            Align2::CENTER_CENTER,
                                            "Пауза",
                                            FontId::monospace(9.0),
                                            QUIET,
                                        );
                                    }
                                }
                                end_before = span.end_ms;
                            }
                            for (fx, left, kind) in seams {
                                let selected = self.choice == Some(Selection::Video(left));
                                let hover =
                                    response.hover_pos().is_some_and(|pos| fx.contains(pos));
                                let ink = if kind == TransitionKind::Graph {
                                    IMPACT_TEAL
                                } else if kind.is_projective() {
                                    C::from_rgb(35, 91, 131)
                                } else {
                                    QUIET
                                };
                                let edge = if selected || hover { CHOICE } else { ink };
                                let fill = if kind == TransitionKind::Graph {
                                    C::from_rgb(218, 241, 234)
                                } else if kind.is_projective() {
                                    C::from_rgb(219, 236, 248)
                                } else {
                                    C::from_rgb(231, 238, 248)
                                };
                                p.rect_filled(fx, 3.0, fill);
                                p.rect_stroke(
                                    fx,
                                    3.0,
                                    Stroke::new(if selected { 1.4_f32 } else { 1.0_f32 }, edge),
                                    egui::StrokeKind::Inside,
                                );
                                if fx.width() >= 8.0 {
                                    paint_seam(
                                        &p.with_clip_rect(fx.shrink(1.0)),
                                        fx,
                                        edge,
                                    );
                                }
                                if (kind.is_projective() || kind == TransitionKind::Graph)
                                    && fx.width() > 25.0
                                {
                                    p.text(
                                        fx.center_bottom() - egui::vec2(0.0, 5.0),
                                        Align2::CENTER_BOTTOM,
                                        if kind == TransitionKind::Graph {
                                            "LAB"
                                        } else {
                                            "3D"
                                        },
                                        FontId::monospace(9.0),
                                        edge,
                                    );
                                }
                                if hover {
                                    let mut label =
                                        format!("Переход · {}", studio08::short_label(kind));
                                    if let Some(preset) = self.cut.transition_graph(left) {
                                        label = format!(
                                            "{} · {} · двойной щелчок — редактировать",
                                            label, preset.name
                                        );
                                    }
                                    response.clone().on_hover_text(label);
                                }
                            }
                            let at = x(self.at);
                            let ruler_head = egui::pos2(at, r.top() + 17.0);
                            let visible_ruler = p.clip_rect().intersect(r);
                            // The fixed toolbar readout is not a locator for a
                            // scrolled-away cursor. Read the old head's real clip.
                            if visible_ruler.contains(ruler_head) {
                                visible_cursor = Some((self.rev, self.at));
                            }
                            let line = [egui::pos2(at, r.top() + 15.0), egui::pos2(at, r.bottom())];
                            // An opaque pale rim keeps the orange axis
                            // distinct over dark and saturated thumbnail pixels.
                            p.line_segment(line, Stroke::new(3.2_f32, PLAYHEAD_GUARD));
                            p.line_segment(line, Stroke::new(1.4_f32, PLAYHEAD_LINE));
                            p.add(egui::Shape::convex_polygon(
                                vec![
                                    egui::pos2(at - 4.0, r.top() + 13.0),
                                    egui::pos2(at + 4.0, r.top() + 13.0),
                                    egui::pos2(at + 4.0, r.top() + 20.0),
                                    egui::pos2(at, r.top() + 24.0),
                                    egui::pos2(at - 4.0, r.top() + 20.0),
                                ],
                                PLAYHEAD_ORANGE,
                                Stroke::new(1.0_f32, PLAYHEAD_LINE),
                            ));
                            if let Some(d) = self.advanced.dragging {
                                if let Some(row) = row_of(d.lane) {
                                    let old_end = d.original_from.saturating_add(d.duration);
                                    let (start, end) = match d.trim {
                                        Some((SceneEdge::In, _)) => {
                                            (d.at.min(old_end.saturating_sub(1)), old_end)
                                        }
                                        Some((SceneEdge::Out, _)) => (
                                            d.original_from,
                                            d.at.max(d.original_from.saturating_add(1)),
                                        ),
                                        None => (d.at, d.at.saturating_add(d.duration)),
                                    };
                                    let ghost = block_rect(&x, &rows, r, row, start, end);
                                    let color = if d.snapped { KEY_AMBER } else { CHOICE };
                                    p.rect_filled(ghost, 3.0, color.gamma_multiply(0.16));
                                    p.rect_stroke(
                                        ghost,
                                        4.0,
                                        Stroke::new(1.5_f32, color),
                                        egui::StrokeKind::Inside,
                                    );
                                    let label = if d.snapped {
                                        format!("{} · привязка", time(d.at))
                                    } else {
                                        time(d.at)
                                    };
                                    p.text(
                                        ghost.left_top() + egui::vec2(6.0, 5.0),
                                        Align2::LEFT_TOP,
                                        label,
                                        FontId::monospace(11.0),
                                        color,
                                    );
                                }
                            }
                        });
                });
            });
        if let Some(lane) = lock_manager {
            self.open_track_manager(Some(lane));
        }
        if let Some(id) = toggle {
            if self
                .mutate(|cut| match id {
                    LaneId::Captions => {
                        cut.captions_visible = !cut.captions_visible;
                        Ok(())
                    }
                    LaneId::Video(track) => cut.set_track_enabled(
                        TrackKind::Video,
                        track,
                        !cut.is_track_enabled(TrackKind::Video, track),
                    ),
                    LaneId::Audio(track) => cut.set_track_enabled(
                        TrackKind::Audio,
                        track,
                        !cut.is_track_enabled(TrackKind::Audio, track),
                    ),
                    _ => Ok(()),
                })
                .is_some()
            {
                self.sync_edit();
                self.note("Параметры дорожки обновлены.");
            }
        }
        if let Some(id) = beat_clicked {
            self.rhythm_open_marker(ui.ctx(), id);
        }
        if let Some(id) = impact_clicked {
            self.impact_open_at(ui.ctx(), id);
        }
        if let Some(at) = observation_seek.or(seek) {
            self.seek(at);
        }
        if let Some((frame, fps)) = remove_observation {
            if self
                .mutate(|timeline| timeline.remove_event_marker(frame, fps))
                .is_some()
            {
                self.note("Наблюдение удалено. Ctrl+Z вернёт метку.");
            }
        }
        if let Some(s) = selected {
            self.stop();
            self.select(s);
            if seam_clicked {
                self.quick_inspector(ui.ctx(), "transition");
            }
        }
        if let Some(id) = graph_double_click {
            self.transition_lab_open_at(ui.ctx(), id);
        }
        if let Some(id) = scene_double_click {
            self.scene_open_clip(ui.ctx(), id);
        }
        if let Some(d) = moved {
            self.commit_drag(d);
        }
        let (painter, left_end, right_start) = toolbar.inner;
        visible_cursor.map(|cursor| TimelineReadoutSurface {
            painter,
            row: toolbar.response.rect,
            left_end,
            right_start,
            cursor,
        })
    }

    fn commit_drag(&mut self, d: Drag) {
        if matches!(d.sel, Selection::Video(_)) && !self.legacy_v1_allowed() {
            return;
        }
        let refused = self
            .selection_edit_lane(d.sel)
            .and_then(|id| self.lane_timing_refusal(id))
            .or_else(|| {
                d.lane
                    .edit_lane()
                    .and_then(|id| self.lane_timing_refusal(id))
            });
        if let Some(reason) = refused {
            self.err(reason);
            return;
        }
        if self
            .mutate(|t| {
                match (d.sel, d.lane) {
                    (Selection::Video(id), LaneId::Base) => {
                        t.move_primary(id, d.at)?;
                    }
                    (Selection::Overlay(id), LaneId::Video(track)) => {
                        t.set_overlay_track(id, track)?;
                        t.overlays
                            .iter_mut()
                            .find(|c| c.id == id)
                            .context("Overlay not found")?
                            .start_ms = d.at;
                    }
                    (Selection::Audio(id), LaneId::Audio(track)) => {
                        if t.detached_audio.contains_key(&id) {
                            let clip = t.audio.iter().find(|c| c.id == id).context("Аудиоклип не найден")?;
                            anyhow::ensure!(clip.track == track, "Связанный звук остаётся на своей A-дорожке. Для переноса верните звук в V1 и отделите заново.");
                            t.update_detached_audio(id, clip.in_ms, clip.out_ms, d.at, clip.gain)?;
                        } else {
                            let c = t.audio.iter_mut().find(|c| c.id == id).context("Audio clip not found")?;
                            c.start_ms = d.at;
                            c.track = track;
                        }
                    }
                    (Selection::Scene(id), LaneId::Scene) => {
                        let clip = *t.scene_clips.iter().find(|clip| clip.id == id).context("Клип S1 не найден")?;
                        anyhow::ensure!(clip.start_ms == d.original_from && clip.duration_ms() == d.duration,
                            "Клип S1 изменился во время перетаскивания. Попробуйте снова.");
                        let (start, input, output) = scene_drag_range(clip, d)?;
                        t.edit_scene_clip(id, start, input, output)?;
                    }
                    (Selection::Title(id), LaneId::Titles) => {
                        let c = t
                            .titles
                            .iter_mut()
                            .find(|c| c.id == id)
                            .context("Title not found")?;
                        c.start_ms = d.at;
                        c.end_ms =
                            d.at.checked_add(d.duration)
                                .context("Timeline position overflow")?;
                    }
                    (Selection::Caption(id), LaneId::Captions) => {
                        let text = t
                            .captions
                            .iter()
                            .find(|c| c.id == id)
                            .context("Subtitle not found")?
                            .text
                            .clone();
                        let end_ms =
                            d.at.checked_add(d.duration)
                                .context("Subtitle position overflow")?;
                        t.update_caption(
                            id,
                            CaptionText {
                                start_ms: d.at,
                                end_ms,
                                text,
                            },
                        )?;
                    }
                    _ => bail!("Cannot place that item on this track."),
                }
                Ok(())
            })
            .is_some()
        {
            self.select(d.sel);
            self.note(format!(
                "Placed clip at {}{}.",
                time(d.at),
                if d.snapped { " (snapped)" } else { "" }
            ));
        }
    }
}

fn draw_curve_wave(
    p: &egui::Painter,
    r: Rect,
    (w, from, _, total): Wave<'_>,
    plan: &kadrs::speed_curve::CurvePlan,
    color: C,
) {
    if w.len() < 2 || total == 0 {
        return;
    }
    let n = (r.width() / 3.0).clamp(1.0, 360.0) as usize;
    let base = r.center().y;
    for i in 0..n {
        let q = (i as f64 + 0.5) / n as f64;
        let source = from as f64 + plan.source_at(q * plan.duration_ms() as f64);
        let sample = ((source / total as f64 * w.len() as f64) as usize).min(w.len() - 1);
        let x = r.left() + 2.0 + q as f32 * (r.width() - 4.0).max(0.0);
        let amp = (r.height() * 0.5 - 1.0).max(0.0) * w[sample].clamp(0.0, 1.0).sqrt();
        p.line_segment(
            [egui::pos2(x, base - amp), egui::pos2(x, base + amp)],
            Stroke::new(1.0_f32, color.gamma_multiply(0.85)),
        );
    }
}

#[cfg(test)]
mod timeline_paint_tests {
    use super::*;

    #[test]
    fn variable_rows_share_hit_regions_for_main_lane_and_neighbor_tracks() {
        let lane = lanes(&Timeline::default());
        let rows = Rows::new(&lane);
        let ruler = Rect::from_min_size(egui::pos2(14.0, 60.0), egui::vec2(740.0, rows.height()));
        for (i, label) in lane.iter().enumerate() {
            let strip = rows.strip(ruler, i);
            let clip = block_rect(&|ms| (ms as f32) + 10.0, &rows, ruler, i, 50, 180);
            assert_eq!(rows.at(strip.top() - ruler.top()), Some(i));
            assert_eq!(rows.at(clip.center().y - ruler.top()), Some(i));
            assert!(strip.contains(clip.min) && strip.contains(clip.max));
            if label.id == LaneId::Base {
                assert_eq!(strip.height(), 76.0);
            }
        }
        let scene = lane
            .iter()
            .position(|label| label.id == LaneId::Scene)
            .unwrap();
        assert_eq!(rows.strip(ruler, scene).height(), 34.0);
        assert!(matches!(lane[scene - 1].id, LaneId::Captions));
        assert!(matches!(lane[scene + 1].id, LaneId::Video(_)));
        assert_eq!(rows.height(), 338.0);
        assert_eq!(
            nice_tick(24_535u64.div_ceil((1326.0_f32 / 92.0) as u64)),
            2_000
        );
        assert_eq!(rows.at(RULER - 0.1), None);
        assert_eq!(rows.at(rows.height()), None);
    }
}

#[cfg(test)]
mod independent_mask_ui_tests {
    use super::*;

    #[test]
    fn toggling_draft_mask_off_and_on_retains_exact_fields() {
        let original = Mask {
            shape: MaskShape::Ellipse,
            invert: true,
            width: 0.004,
            feather: 0.377,
            ..Mask::default()
        };
        let mut draft = Some(original);
        let mut parked = None;
        set_mask_enabled(&mut draft, &mut parked, false);
        assert!(draft.is_none());
        assert_eq!(parked, Some(original));
        set_mask_enabled(&mut draft, &mut parked, true);
        assert_eq!(draft, Some(original));
        assert!(parked.is_none());
        assert!(!mask_with_chroma_supported(draft.unwrap()));
    }

    #[test]
    fn isolated_mask_edit_leaves_ordinary_visual_keys_and_rejects_unsupported_geometry(
    ) -> Result<()> {
        let key = Keyframe {
            at_ms: 5,
            x: 0.3,
            y: 0.4,
            opacity: 0.8,
            ease: Ease::Linear,
        };
        let mut fx = VisualFx {
            keys: vec![key],
            mask: None,
        };
        let rectangle = Mask {
            width: 0.69,
            ..Mask::default()
        };
        write_overlay_mask(&mut fx, Some(rectangle), true)?;
        assert_eq!(fx.mask, Some(rectangle));
        let rejected = Mask {
            shape: MaskShape::Ellipse,
            ..rectangle
        };
        assert!(write_overlay_mask(&mut fx, Some(rejected), true).is_err());
        assert_eq!(fx.mask, Some(rectangle));
        write_overlay_mask(&mut fx, None, true)?;
        assert!(fx.mask.is_none());
        assert_eq!(fx.keys, vec![key]);
        Ok(())
    }
}
