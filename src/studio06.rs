use super::*;
use kadrs::speed_curve::{CurveEase, SpeedCurve, SpeedKey};

pub(super) enum CurveAction {
    Set(SpeedCurve),
    Clear,
}

pub(super) struct CurveEditor {
    curve: SpeedCurve,
    key: SpeedKey,
    selected: Option<u64>,
    error: Option<String>,
    drag: Option<u64>,
}
impl Default for CurveEditor {
    fn default() -> Self {
        Self {
            curve: SpeedCurve::default(),
            key: SpeedKey {
                source_ms: 0,
                speed: 1.0,
                ease: CurveEase::Linear,
            },
            selected: None,
            error: None,
            drag: None,
        }
    }
}
impl CurveEditor {
    pub(super) fn read(&mut self, cut: &Timeline, selection: Option<Selection>) {
        *self = Self::default();
        if let Some(Selection::Video(id)) = selection {
            if let Some(curve) = cut.speed_curve(id) {
                self.curve = curve.clone();
                if let Some(first) = self.curve.keys.first().cloned() {
                    self.selected = Some(first.source_ms);
                    self.key = first;
                }
            }
        }
    }
    fn set(&mut self, key: SpeedKey, previous: Option<u64>) {
        let mut next = self.curve.clone();
        if let Some(previous) = previous {
            next.keys.retain(|point| point.source_ms != previous);
        }
        let source_ms = key.source_ms;
        match next.set_key(key.clone()) {
            Ok(()) => {
                self.curve = next;
                self.key = key;
                self.selected = Some(source_ms);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }
    fn pick(&mut self, source_ms: u64) {
        if let Some(key) = self
            .curve
            .keys
            .iter()
            .find(|k| k.source_ms == source_ms)
            .cloned()
        {
            self.key = key;
            self.selected = Some(source_ms);
            self.error = None;
        }
    }
    fn preset(&mut self, duration: u64, up: bool) {
        let curve = if up {
            vec![
                SpeedKey {
                    source_ms: 0,
                    speed: 0.5,
                    ease: CurveEase::Smooth,
                },
                SpeedKey {
                    source_ms: duration,
                    speed: 2.0,
                    ease: CurveEase::Hold,
                },
            ]
        } else {
            vec![
                SpeedKey {
                    source_ms: 0,
                    speed: 1.35,
                    ease: CurveEase::Smooth,
                },
                SpeedKey {
                    source_ms: duration / 3,
                    speed: 0.58,
                    ease: CurveEase::Hold,
                },
                SpeedKey {
                    source_ms: duration.saturating_mul(2) / 3,
                    speed: 0.58,
                    ease: CurveEase::Smooth,
                },
                SpeedKey {
                    source_ms: duration,
                    speed: 1.35,
                    ease: CurveEase::Hold,
                },
            ]
        };
        self.curve = SpeedCurve::default();
        for key in curve {
            if let Err(e) = self.curve.set_key(key) {
                self.error = Some(format!("{e:#}"));
                return;
            }
        }
        self.pick(0);
    }
    pub(super) fn form(
        &mut self,
        ui: &mut egui::Ui,
        clip: &Clip,
        source_at_playhead: Option<u64>,
    ) -> Option<CurveAction> {
        let mut action = None;
        egui::CollapsingHeader::new("Speed curve").id_salt(("speed-curve",clip.id)).show(ui,|ui|{
            let duration=clip.duration_ms();
            let src=source_at_playhead.map(|abs|abs.saturating_sub(clip.in_ms).min(duration));
            ui.label(Rich::new("SOURCE TIME  /  RATE").size(10.0).strong().color(BLUE));
            self.graph(ui,duration,src);
            ui.horizontal_wrapped(|ui|{
                if ui.button("Ramp up").clicked(){self.preset(duration,true);}
                if ui.button("Slow center").clicked(){self.preset(duration,false);}
                if ui.add_enabled(src.is_some(),egui::Button::new("Point at playhead")).clicked(){
                    if let Some(source_ms)=src{
                        let speed=self.curve.plan(duration).map_or(1.0,|p|p.speed_at(source_ms as f64)) as f32;
                        self.set(SpeedKey{source_ms,speed,ease:CurveEase::Linear},None);
                    }
                }
            });
            number(ui,"Point source (ms)",&mut self.key.source_ms,0,duration);
            ui.add(egui::Slider::new(&mut self.key.speed,0.5..=2.0).suffix("×").text("Point speed"));
            egui::ComboBox::from_id_salt(("curve-ease",clip.id)).selected_text(ease_label(self.key.ease)).show_ui(ui,|ui|{
                for mode in [CurveEase::Hold,CurveEase::Linear,CurveEase::Smooth]{
                    ui.selectable_value(&mut self.key.ease,mode,ease_label(mode));
                }
            });
            ui.horizontal(|ui|{
                if ui.button("Set point").clicked(){ self.set(self.key.clone(),self.selected); }
                if ui.add_enabled(self.selected.is_some(),egui::Button::new("Remove point")).clicked(){
                    if let Some(source_ms)=self.selected.take(){self.curve.keys.retain(|p|p.source_ms!=source_ms);}
                    self.error=None;
                }
            });
            let duration_text=self.curve.plan(duration).ok().map_or_else(||"Unavailable".into(),|plan|time(plan.duration_ms()));
            ui.label(Rich::new(format!("Source {}   →   V1 {}",time(duration),duration_text)).small().monospace().color(BLUE));
            if let Some(err)=&self.error{ui.colored_label(C::LIGHT_RED,err);}
            ui.horizontal(|ui|{
                if ui.button("Apply speed curve").clicked(){
                    match self.curve.validate(duration){
                        Ok(())=>{self.error=None;action=Some(CurveAction::Set(self.curve.clone()));}
                        Err(e)=>self.error=Some(format!("{e:#}")),
                    }
                }
                if ui.button("Clear curve").clicked(){action=Some(CurveAction::Clear);}
            });
            ui.weak("Double-click to add; drag points to edit. The graph shows source time. Apply the curve for picture and sound.");
        });
        action
    }

    fn graph(&mut self, ui: &mut egui::Ui, duration: u64, source: Option<u64>) {
        let dur = duration.max(1);
        let width = (ui.available_width() - 2.0).max(130.0);
        let (r, response) =
            ui.allocate_exact_size(egui::vec2(width, 139.0), Sense::click_and_drag());
        let chart = Rect::from_min_max(
            r.left_top() + egui::vec2(34.0, 11.0),
            r.right_bottom() - egui::vec2(11.0, 21.0),
        );
        let p = ui.painter_at(r);
        p.rect_filled(r, 5.0, MON);
        let xy = |ms: f64, speed: f64| {
            egui::pos2(
                chart.left() + chart.width() * (ms / dur as f64).clamp(0.0, 1.0) as f32,
                chart.bottom() - chart.height() * ((speed - 0.5) / 1.5).clamp(0.0, 1.0) as f32,
            )
        };
        let when = |pos: egui::Pos2| {
            (((pos.x - chart.left()) / chart.width()).clamp(0.0, 1.0) as f64 * dur as f64).round()
                as u64
        };
        let rate = |pos: egui::Pos2| {
            let v = 0.5 + 1.5 * ((chart.bottom() - pos.y) / chart.height()).clamp(0.0, 1.0);
            (v * 100.0).round() / 100.0
        };
        for s in [0.5, 1.0, 1.5, 2.0] {
            let y = xy(0.0, s).y;
            p.line_segment(
                [egui::pos2(chart.left(), y), egui::pos2(chart.right(), y)],
                Stroke::new(1.0_f32, if s == 1.0 { SOFT } else { BORDER }),
            );
            p.text(
                egui::pos2(chart.left() - 4.0, y),
                Align2::RIGHT_CENTER,
                format!("{s:.1}x"),
                FontId::monospace(9.0),
                design::PREVIEW_MUTED,
            );
        }
        for tick in 0..=4 {
            let at = dur as f64 * tick as f64 / 4.0;
            let x = xy(at, 0.5).x;
            p.line_segment(
                [egui::pos2(x, chart.top()), egui::pos2(x, chart.bottom())],
                Stroke::new(0.6_f32, BORDER),
            );
            if tick == 0 || tick == 4 {
                let ink = design::PREVIEW_MUTED;
                let label = p.layout_no_wrap(
                    format!("{:.2}s", at / 1000.0),
                    FontId::monospace(9.0),
                    ink,
                );
                let mut origin = Align2::CENTER_TOP
                    .anchor_size(egui::pos2(x, chart.bottom() + 8.0), label.size())
                    .min;
                if tick == 4 {
                    origin.x = end_tick_left(
                        origin.x,
                        label.mesh_bounds,
                        p.clip_rect(),
                        p.pixels_per_point(),
                    );
                }
                p.galley(origin, label, ink);
            }
        }
        let near = |pos: egui::Pos2, keys: &[SpeedKey]| {
            keys.iter()
                .map(|k| {
                    (
                        k.source_ms,
                        xy(k.source_ms as f64, f64::from(k.speed)).distance_sq(pos),
                    )
                })
                .filter(|(_, dd)| *dd < 100.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(ms, _)| ms)
        };
        let pointer = response.interact_pointer_pos();
        if response.double_clicked() {
            if let Some(pos) = pointer.filter(|pos| chart.contains(*pos)) {
                self.set(
                    SpeedKey {
                        source_ms: when(pos),
                        speed: rate(pos),
                        ease: CurveEase::Smooth,
                    },
                    None,
                );
            }
        } else if response.clicked() {
            if let Some(id) = pointer.and_then(|pos| near(pos, &self.curve.keys)) {
                self.pick(id);
            }
        }
        if response.drag_started() {
            let origin = ui.input(|i| i.pointer.press_origin()).or(pointer);
            if let Some(at) = origin.and_then(|pos| near(pos, &self.curve.keys)) {
                self.pick(at);
                self.drag = Some(at);
            }
        }
        if let (Some(old), Some(pos)) = (self.drag, pointer) {
            if response.dragged() || response.drag_stopped() {
                if let Some(i) = self.curve.keys.iter().position(|k| k.source_ms == old) {
                    let before = i
                        .checked_sub(1)
                        .map_or(0, |i| self.curve.keys[i].source_ms.saturating_add(1));
                    let after = self
                        .curve
                        .keys
                        .get(i + 1)
                        .map_or(dur, |k| k.source_ms.saturating_sub(1));
                    if before <= after {
                        let source_ms = when(pos).clamp(before, after);
                        let speed = rate(pos);
                        let ease = self.curve.keys[i].ease;
                        self.set(
                            SpeedKey {
                                source_ms,
                                speed,
                                ease,
                            },
                            Some(old),
                        );
                        if self.selected == Some(source_ms) {
                            self.drag = Some(source_ms);
                        }
                    }
                }
            }
        }
        if response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
            self.drag = None;
        }
        let sub = p.with_clip_rect(chart.expand(4.0));
        if let Ok(plan) = self.curve.plan(duration) {
            let mut line = Vec::with_capacity(172);
            for sample in 0..=144 {
                let t = dur as f64 * sample as f64 / 144.0;
                line.push(xy(t, plan.speed_at(t)));
            }
            // Paint discontinuities of HOLD at their exact positions, not
            // merely where the regular display sampling grid happens to fall.
            for pair in self.curve.keys.windows(2) {
                if pair[0].ease == CurveEase::Hold {
                    let t = pair[1].source_ms as f64;
                    line.push(xy(t, f64::from(pair[0].speed)));
                    line.push(xy(t, f64::from(pair[1].speed)));
                }
            }
            line.sort_by(|a, b| a.x.total_cmp(&b.x));
            sub.add(egui::Shape::line(line, Stroke::new(2.4_f32, BLUE)));
        }
        if let Some(at) = source {
            let x = xy(at as f64, 1.0).x;
            sub.line_segment(
                [egui::pos2(x, chart.top()), egui::pos2(x, chart.bottom())],
                Stroke::new(1.2_f32, GOLD),
            );
        }
        for k in &self.curve.keys {
            let pos = xy(k.source_ms as f64, f64::from(k.speed));
            let selected = self.selected == Some(k.source_ms);
            sub.circle_filled(
                pos,
                if selected { 5.7 } else { 4.3 },
                if selected { GOLD } else { WHITE },
            );
            sub.circle_stroke(
                pos,
                if selected { 5.7 } else { 4.3 },
                Stroke::new(1.2_f32, if selected { GOLD } else { BLUE }),
            );
        }
    }
}
// Keep the shaped right endpoint inside the existing chart painter. Its tick,
// pointer mapping and vertical position do not move.
fn end_tick_left(origin: f32, ink: Rect, clip: Rect, pixels_per_point: f32) -> f32 {
    if !origin.is_finite()
        || !ink.is_finite()
        || !ink.is_positive()
        || !clip.is_finite()
        || !clip.is_positive()
        || !pixels_per_point.is_finite()
        || pixels_per_point <= 0.0
    {
        return origin;
    }
    // egui snaps galley origins in physical pixels. Preserve the old logical
    // anchor if its snapped ink fits, and choose an integer pixel inward if not.
    let old_pixel = (origin * pixels_per_point).round();
    let leftmost = ((clip.left() - ink.left()) * pixels_per_point + 1.0).ceil();
    let rightmost = ((clip.right() - ink.right()) * pixels_per_point - 1.0).floor();
    if old_pixel.is_finite()
        && leftmost.is_finite()
        && rightmost.is_finite()
        && leftmost <= rightmost
        && old_pixel > rightmost
    {
        rightmost / pixels_per_point
    } else {
        origin
    }
}

fn ease_label(e: CurveEase) -> &'static str {
    match e {
        CurveEase::Hold => "Hold",
        CurveEase::Linear => "Linear",
        CurveEase::Smooth => "Smooth",
    }
}

#[cfg(test)]
mod graph_label_tests {
    use super::end_tick_left;
    use eframe::egui::{pos2, Rect};

    #[test]
    fn moves_only_the_last_label_left_if_its_ink_would_overflow() {
        let clip = Rect::from_min_max(pos2(100.25, 0.0), pos2(300.25, 140.0));
        let ink = Rect::from_min_max(pos2(2.25, 1.0), pos2(26.25, 9.0));
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let last = end_tick_left(279.0, ink, clip, scale);
            assert!(last < 279.0);
            let ink_end = (last * scale).round() + ink.right() * scale;
            let spare = clip.right() * scale - ink_end;
            assert!((0.999..2.001).contains(&spare));
            assert_eq!(end_tick_left(270.0, ink, clip, scale), 270.0);
        }
        // Already fits after rounding: return the original logical anchor.
        assert_eq!(end_tick_left(273.45, ink, clip, 1.0), 273.45);
    }

    #[test]
    fn leaves_the_old_anchor_when_the_ink_cannot_fit_or_geometry_is_invalid() {
        let ink = Rect::from_min_max(pos2(1.0, 2.0), pos2(25.0, 9.0));
        let narrow = Rect::from_min_max(pos2(0.0, 0.0), pos2(20.0, 140.0));
        assert_eq!(end_tick_left(17.0, ink, narrow, 1.0), 17.0);
        let clip = Rect::from_min_max(pos2(0.0, 0.0), pos2(300.0, 140.0));
        for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(end_tick_left(297.0, ink, clip, scale), 297.0);
        }
        assert_eq!(end_tick_left(297.0, Rect::NOTHING, clip, 1.0), 297.0);
    }
}
