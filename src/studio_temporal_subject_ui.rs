//! Transient ROI evidence for the existing Temporal Follow editor.
use super::*;
use crate::studio_motion_roi::{self as roi_ui, Receipt, Ticket};
use kadrs::motion_dna_roi::{SubjectRoi, SubjectRoiAnchor};

const LIVE_CHECK_INTERVAL: Duration = Duration::from_millis(750);

#[derive(Default)]
pub(super) struct SubjectFollow {
    pub(super) active: bool,
    picker: roi_ui::Subject,
    reviewed: Option<Receipt>,
    next_check: Option<Instant>,
}

#[derive(Clone)]
pub(super) enum Work {
    Global,
    Anchor(Ticket),
    Measure(Receipt),
}

pub(super) enum Output {
    Anchor(Box<SubjectRoiAnchor>),
    Motion(Box<TemporalFollow>),
}

impl Work {
    pub(super) fn subject(&self) -> bool {
        !matches!(self, Self::Global)
    }

    pub(super) fn run(
        self,
        tools: &MediaTools,
        timeline: &Timeline,
        clip: u64,
        stroke: u64,
        reference: u64,
        cancel: &AtomicBool,
    ) -> Result<Output> {
        use kadrs::temporal_follow_fit::{
            analyze_temporal_follow_subject, load_temporal_follow_subject_anchor,
        };
        match self {
            Self::Global => {
                analyze_temporal_follow(tools, timeline, clip, stroke, reference, cancel)
                    .map(|motion| Output::Motion(Box::new(motion)))
            }
            Self::Anchor(_) => load_temporal_follow_subject_anchor(
                tools, timeline, clip, stroke, reference, cancel,
            )
            .map(|anchor| Output::Anchor(Box::new(anchor))),
            Self::Measure(receipt) => analyze_temporal_follow_subject(
                tools,
                timeline,
                clip,
                stroke,
                reference,
                &receipt.anchor,
                fitted(receipt.rect),
                cancel,
            )
            .map(|motion| Output::Motion(Box::new(motion))),
        }
    }
}

fn fitted(rect: roi_ui::PixelBox) -> SubjectRoi {
    SubjectRoi {
        x0: rect.x,
        y0: rect.y,
        x1: rect.x.saturating_add(rect.width),
        y1: rect.y.saturating_add(rect.height),
    }
}

impl SubjectFollow {
    pub(super) fn sync(&mut self, scope: Option<roi_ui::Scope>) {
        self.picker.sync(scope);
    }

    pub(super) fn has_frame(&self) -> bool {
        self.picker.has_frame()
    }

    pub(super) fn can_load(&self) -> bool {
        self.picker.ticket().is_some()
    }

    pub(super) fn can_measure(&self) -> bool {
        self.picker.receipt().is_some()
    }

    pub(super) fn work(&mut self, load: bool) -> Result<Option<Work>> {
        self.reviewed = None;
        if load {
            self.picker.retire_anchor();
            self.next_check = None;
            return Ok(self.picker.ticket().map(Work::Anchor));
        }
        let Some(receipt) = self.picker.receipt() else {
            return Ok(None);
        };
        receipt.revalidate()?;
        Ok(Some(Work::Measure(receipt)))
    }

    pub(super) fn current(&self, work: &Work) -> bool {
        match work {
            Work::Global => !self.active,
            Work::Anchor(ticket) => self.active && self.picker.current(ticket),
            Work::Measure(receipt) => self.active && self.picker.matches(receipt),
        }
    }

    pub(super) fn install_frame(
        &mut self,
        ctx: &egui::Context,
        ticket: &Ticket,
        anchor: SubjectRoiAnchor,
    ) -> Result<()> {
        self.picker.install(ctx, ticket, anchor)
    }

    pub(super) fn review(&mut self, receipt: Receipt) -> Result<()> {
        anyhow::ensure!(
            self.picker.matches(&receipt),
            "Область или кадр уже изменились."
        );
        receipt.revalidate()?;
        self.reviewed = Some(receipt);
        self.next_check = None;
        Ok(())
    }

    pub(super) fn reviewed(&self) -> Option<&Receipt> {
        self.reviewed.as_ref().filter(|r| self.picker.matches(r))
    }

    pub(super) fn reject(&mut self) {
        self.reviewed = None;
    }

    pub(super) fn retire_anchor(&mut self) {
        self.picker.retire_anchor();
        self.reviewed = None;
        self.next_check = None;
    }

    pub(super) fn retire_moved_review(&mut self) -> bool {
        let retired = self.reviewed.is_some() && self.reviewed().is_none();
        if retired {
            self.reject();
        }
        retired
    }

    pub(super) fn watch_source(&mut self, ctx: &egui::Context) -> Result<()> {
        let Some(receipt) = self.picker.receipt() else {
            self.next_check = None;
            return Ok(());
        };
        let now = Instant::now();
        if self.next_check.is_none_or(|next| next <= now) {
            receipt.revalidate()?;
            self.next_check = Some(now + LIVE_CHECK_INTERVAL);
        }
        if let Some(next) = self.next_check {
            ctx.request_repaint_after(next.saturating_duration_since(now));
        }
        Ok(())
    }

    pub(super) fn draw(&mut self, ui: &mut egui::Ui) -> Option<String> {
        self.picker.draw(ui, |rect, width, height| {
            fitted(rect).validate(width, height)
        })
    }
}

/// Only accepted measured displacement; this view is not Program or a
/// rendered mask. Both axes use one scale in fitted source pixel space.
pub(super) fn draw_measured_path(ui: &mut egui::Ui, motion: &TemporalFollow) {
    let pixel = |sample: &kadrs::motion_dna::MotionSample| {
        egui::vec2(
            sample.x * motion.fit_width as f32,
            sample.y * motion.fit_height as f32,
        )
    };
    let samples = &motion.profile.samples;
    let Some(last) = samples.last().map(pixel) else {
        return;
    };
    let (min, max) = samples
        .iter()
        .map(pixel)
        .fold((egui::Vec2::ZERO, egui::Vec2::ZERO), |(min, max), p| {
            (min.min(p), max.max(p))
        });
    let (area, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().clamp(48.0, 384.0), 74.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(area);
    painter.rect_filled(area, 2_u8, design::BACKGROUND);
    let extent = max - min;
    let mid = (min + max) * 0.5;
    let scale =
        ((area.width() - 16.0) / extent.x.max(1.0)).min((area.height() - 16.0) / extent.y.max(1.0));
    let coord = |point| area.center() + (point - mid) * scale;
    let line: Vec<_> = samples.iter().map(|sample| coord(pixel(sample))).collect();
    painter.add(egui::Shape::line(line, Stroke::new(1.5_f32, design::MINT)));
    painter.circle_filled(coord(egui::Vec2::ZERO), 3.5, design::TITLE);
    painter.circle_filled(coord(last), 2.5, design::MINT);
    ui.weak(format!(
        "От первого до последнего кадра: X {:+.1}, Y {:+.1} px",
        last.x, last.y
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_anchor_job_does_not_revive_after_a_scope_aba() -> Result<()> {
        let scope = roi_ui::Scope {
            project: None,
            media: Media {
                path: PathBuf::from("editor-scope.mov"),
                duration_ms: 2000,
                has_audio: false,
            },
            start_ms: 500,
            duration_ms: 1000,
        };
        let mut subject = SubjectFollow {
            active: true,
            ..Default::default()
        };
        subject.sync(Some(scope.clone()));
        let first = subject
            .work(true)?
            .context("missing initial anchor request")?;
        assert!(subject.current(&first));
        subject.sync(None);
        subject.sync(Some(scope));
        assert!(!subject.current(&first));
        assert!(subject.can_load());
        assert!(!subject.can_measure());
        assert!(subject.reviewed().is_none());
        Ok(())
    }

    #[test]
    fn coalesced_apply_cannot_override_new_temporal_target_in_local_mode() {
        let mut state = TemporalUi::default();
        assert!(!subject_follow_keeps_prior_action(
            &state,
            Some(Action::Pick(2)),
            Action::ApplyFollow,
        ));
        state.follow.subject.active = true;
        assert!(subject_follow_keeps_prior_action(
            &state,
            Some(Action::Pick(2)),
            Action::ApplyFollow,
        ));
        assert!(!subject_follow_keeps_prior_action(
            &state,
            None,
            Action::ApplyFollow,
        ));
    }
}
