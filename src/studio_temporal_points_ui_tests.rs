//! Low-level real egui input batching at the existing Points gesture entry.
//! Studio/Program texture/history are intentionally tested in the native run.
use super::*;

const START: [BrushPoint; 3] = [
    BrushPoint { x: 0.2, y: 0.2 },
    BrushPoint { x: 0.6, y: 0.65 },
    BrushPoint { x: 0.85, y: 0.29 },
];

struct InputProbe {
    ctx: egui::Context,
    state: TemporalUi,
    fixture: tempfile::TempDir,
    canvas: Rect,
}

impl InputProbe {
    fn new() -> Result<Self> {
        let fixture = tempfile::tempdir()?;
        // This exercises only the named-file metadata check. It is not a
        // media fixture, a ready Programme, or a simulated FFmpeg proof.
        let path = fixture.path().join("guard-original.mp4");
        std::fs::write(&path, b"owned point freshness control")?;
        let source = PointFileStamp::read(&path).context("fresh test stamp unavailable")?;
        let saved = TemporalStroke {
            id: 9,
            start_ms: 250,
            end_ms: 750,
            mode: TemporalMode::Freeze { anchor_ms: 125 },
            points: START.to_vec(),
            radius: 0.075,
            feather: 0.45,
            strength: 1.0,
        };
        let mut state = TemporalUi::default();
        state.open = true;
        state.clip_id = Some(21);
        state.set_draft(Some(edit_existing(&saved)));
        state.points.active = true;
        state.points.stamp = Some(PointsStamp {
            rev: 1,
            project: None,
            selection: None,
            clip: 21,
            media: Media {
                path,
                duration_ms: 1_000,
                has_audio: false,
            },
            trim: (0, 1_000),
            saved,
            source,
        });
        state.points.select(2, START[2]);
        let mut probe = Self {
            ctx: egui::Context::default(),
            state,
            fixture,
            canvas: Rect::NOTHING,
        };
        probe.frame(vec![]);
        Ok(probe)
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..egui::RawInput::default()
        };
        let _ = self.ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let (outer, _) = ui.allocate_exact_size(egui::vec2(348.0, 180.0), Sense::hover());
                self.canvas = fit_canvas(outer, 0.8);
                let response = ui.interact(
                    self.canvas,
                    ui.id().with("temporal.points.canvas"),
                    Sense::click_and_drag(),
                );
                take_point_pointer(ui, &response, self.canvas, &mut self.state);
            });
        });
    }

    fn position(&self, slot: usize) -> egui::Pos2 {
        displayed(self.canvas, &START[slot])
    }

    fn path(&self) -> &[BrushPoint] {
        &self.state.draft.as_ref().unwrap().stroke.points
    }
}

fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

fn bits(point: BrushPoint) -> [u32; 2] {
    [point.x.to_bits(), point.y.to_bits()]
}

#[test]
fn one_pass_fast_drag_never_selects_the_release_handle_as_the_press_origin() -> Result<()> {
    let mut probe = InputProbe::new()?;
    let from = probe.position(0);
    let other = probe.position(1);
    probe.frame(vec![
        egui::Event::PointerMoved(from),
        button(from, true),
        egui::Event::PointerMoved(other),
        button(other, false),
    ]);
    // Both correctly completed-at-A and conservative abort are allowed
    // when egui cannot grant an unambiguous owner for the batched gesture.
    assert_ne!(
        probe.state.points.selected,
        Some(1),
        "release position armed the wrong point"
    );
    assert!(probe.state.points.gesture.is_none());
    assert_eq!(bits(probe.path()[1]), bits(START[1]));
    assert_eq!(bits(probe.path()[2]), bits(START[2]));
    Ok(())
}

#[test]
fn queued_release_then_next_handle_press_never_applies_previous_pointer_to_next_vertex(
) -> Result<()> {
    let mut probe = InputProbe::new()?;
    let first = probe.position(0);
    let end = first + egui::vec2(18.0, 12.0);
    let next = probe.position(1);
    probe.frame(vec![egui::Event::PointerMoved(first), button(first, true)]);
    assert_eq!(probe.state.points.selected, Some(0));
    assert!(
        probe.state.points.gesture.is_some(),
        "test must have a real captured prior gesture"
    );
    probe.frame(vec![
        egui::Event::PointerMoved(end),
        button(end, false),
        egui::Event::PointerMoved(next),
        button(next, true),
    ]);
    assert_eq!(
        bits(probe.path()[1]),
        bits(START[1]),
        "previous release moved the still-held next handle"
    );
    assert_eq!(bits(probe.path()[2]), bits(START[2]));
    if bits(probe.path()[0]) != bits(START[0]) {
        let delta = end - first;
        let moved = probe.path()[0];
        assert!((moved.x - (START[0].x + delta.x / probe.canvas.width())).abs() < 1e-6);
        assert!((moved.y - (START[0].y + delta.y / probe.canvas.height())).abs() < 1e-6);
    }
    probe.frame(vec![button(next, false)]);
    assert_eq!(
        bits(probe.path()[1]),
        bits(START[1]),
        "stationary second release moved a vertex"
    );
    assert!(probe.state.points.gesture.is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
fn replaced_same_byte_source_between_real_press_and_release_cannot_edit_draft() -> Result<()> {
    use std::{fs, os::unix::fs::MetadataExt};
    let mut probe = InputProbe::new()?;
    let from = probe.position(0);
    let end = from + egui::vec2(18.0, 12.0);
    probe.frame(vec![egui::Event::PointerMoved(from), button(from, true)]);
    assert!(probe.state.points.gesture.is_some());
    let original = probe.fixture.path().join("guard-original.mp4");
    let second = probe.fixture.path().join("same-bytes-new-file.mp4");
    let prior = fs::metadata(&original)?;
    fs::copy(&original, &second)?;
    fs::File::options()
        .write(true)
        .open(&second)?
        .set_times(fs::FileTimes::new().set_modified(prior.modified()?))?;
    assert_eq!(fs::read(&original)?, fs::read(&second)?);
    fs::rename(second, &original)?;
    let now = fs::metadata(original)?;
    assert_ne!((now.dev(), now.ino()), (prior.dev(), prior.ino()));
    assert_eq!(now.modified()?, prior.modified()?);
    probe.frame(vec![egui::Event::PointerMoved(end), button(end, false)]);
    assert!(!probe.state.points.edited);
    assert_eq!(
        probe.path().iter().copied().map(bits).collect::<Vec<_>>(),
        START.map(bits)
    );
    assert!(probe.state.points.note.is_some());
    Ok(())
}
