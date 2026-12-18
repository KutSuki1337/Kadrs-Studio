use super::*;
use kadrs::{
    effects::Ease,
    transform::{TransformFx, TransformKey},
};

pub(super) struct TransformUi {
    pub(super) fx: TransformFx,
    key: TransformKey,
    error: Option<String>,
}
impl Default for TransformUi {
    fn default() -> Self {
        Self::new(TransformFx::default())
    }
}
impl TransformUi {
    pub(super) fn new(fx: TransformFx) -> Self {
        let key = fx.keys.first().cloned().unwrap_or_else(|| fx.sample(0));
        Self {
            fx,
            key,
            error: None,
        }
    }

    pub(super) fn form(
        &mut self,
        ui: &mut egui::Ui,
        clip: &Overlay,
        playhead: u64,
    ) -> (Option<u64>, bool) {
        let mut jump = None;
        let mut apply = false;
        egui::CollapsingHeader::new("Transform keys  /  scale · rotation · crop")
            .id_salt(("transform-keys",clip.id)).show(ui,|ui|{
            let duration=clip.duration_ms();
            let at=playhead.saturating_sub(clip.start_ms).min(duration);
            if ui.add_enabled((clip.start_ms..=clip.end_ms()).contains(&playhead),
                egui::Button::new("Transform from playhead")).clicked(){
                self.key=self.fx.sample(at);
                self.key.at_ms=at;
            }
            number(ui,"Transform time (ms)",&mut self.key.at_ms,0,duration);
            ui.add(egui::Slider::new(&mut self.key.scale,0.10..=2.0).text("Scale"));
            ui.add(egui::Slider::new(&mut self.key.rotation_deg,-180.0..=180.0).text("Rotation °"));
            ui.label(Rich::new("CROP INSETS / TRANSPARENT OUTSIDE").small().strong().color(VIOLET));
            let left_max=(0.99-self.key.crop.right).max(0.0);
            let top_max=(0.99-self.key.crop.bottom).max(0.0);
            ui.add(egui::Slider::new(&mut self.key.crop.left,0.0..=left_max).text("Crop left"));
            ui.add(egui::Slider::new(&mut self.key.crop.top,0.0..=top_max).text("Crop top"));
            let right_max=(0.99-self.key.crop.left).max(0.0);
            let bottom_max=(0.99-self.key.crop.top).max(0.0);
            ui.add(egui::Slider::new(&mut self.key.crop.right,0.0..=right_max).text("Crop right"));
            ui.add(egui::Slider::new(&mut self.key.crop.bottom,0.0..=bottom_max).text("Crop bottom"));
            egui::ComboBox::from_id_salt(("transform-ease",clip.id)).selected_text(label(self.key.ease)).show_ui(ui,|ui|{
                for ease in [Ease::Linear,Ease::Smooth,Ease::Hold]{
                    ui.selectable_value(&mut self.key.ease,ease,label(ease));
                }
            });
            ui.horizontal(|ui|{
                if ui.button("Set transform key").clicked(){
                    self.error=self.fx.set_key(self.key.clone()).err().map(|e|format!("{e:#}"));
                }
                if ui.add_enabled(self.fx.keys.iter().any(|k|k.at_ms==self.key.at_ms),
                    egui::Button::new("Remove key")).clicked(){
                    self.fx.keys.retain(|k|k.at_ms!=self.key.at_ms);
                    self.error=None;
                }
            });
            if !self.fx.keys.is_empty(){
                egui::ComboBox::from_id_salt(("transforms-list",clip.id)).selected_text(format!("{} transform key(s)",self.fx.keys.len())).show_ui(ui,|ui|{
                    for key in &self.fx.keys{
                        if ui.selectable_label(key.at_ms==self.key.at_ms,format!("{} · {}",time(key.at_ms),label(key.ease))).clicked(){
                            self.key=key.clone();
                        }
                    }
                });
                if ui.small_button("Go to transform key").clicked(){jump=Some(clip.start_ms.saturating_add(self.key.at_ms));}
            }
            if let Some(message)=&self.error{ui.colored_label(C::LIGHT_RED,message);}
            if ui.button("Apply transform").clicked(){apply=true;}
            ui.weak("Set points before applying. Scale and rotation use the layer center. Crop reveals the layers below; it does not stretch the image.");
        });
        (jump, apply)
    }
}
fn label(ease: Ease) -> &'static str {
    match ease {
        Ease::Linear => "Linear",
        Ease::Smooth => "Smooth",
        Ease::Hold => "Hold",
    }
}
