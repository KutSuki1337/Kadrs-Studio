//! Paint-only, elapsed-time button feedback for the Liquid Glass preview.
//!
//! This module does not read or synthesize input. The caller observes the
//! original egui Response and uses the returned values only for painting.
//! It must not move/resize the layout, hitbox, focus ring, or dispatch, guard,
//! debounce, or defer a command based on the animation state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ButtonInput {
    /// Effective enabled state of the existing control and its ancestors.
    pub enabled: bool,
    /// Existing hit-test result, not geometric containment in a painted rect.
    pub hovered: bool,
    /// The existing control is held by its real pointer/keyboard interaction.
    pub held: bool,
    /// A one-update pulse from that existing control's genuine activation.
    /// Used when a quick tap has no separately painted held frame.
    pub activated: bool,
    /// The caller's trusted existing/system accessibility preference.
    pub reduced_motion: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ButtonFrame {
    pub scale: f32,
    pub elevation_pt: f32,
    pub shadow_opacity: f32,
    pub edge_opacity: f32,
    pub inset_opacity: f32,
    /// Signed, subtle modulation of the existing face, not the foreground.
    pub face_brightness_delta: f32,
    /// True only while this control's animation is actually in progress.
    pub needs_repaint: bool,
}
impl ButtonFrame {
    const FLAT: Self = Self {
        scale: 1.0,
        elevation_pt: 0.0,
        shadow_opacity: 0.0,
        edge_opacity: 0.0,
        inset_opacity: 0.0,
        face_brightness_delta: 0.0,
        needs_repaint: false,
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Intent {
    #[default]
    Idle,
    Hover,
    Held,
}
impl Intent {
    fn from_input(input: ButtonInput) -> Self {
        if input.held {
            Self::Held
        } else if input.hovered {
            Self::Hover
        } else {
            Self::Idle
        }
    }

    fn rest(self) -> [f64; 3] {
        // Scale, raised light/material, contact/inset.
        match self {
            Self::Idle => [1.0, 0.0, 0.0],
            Self::Hover => [1.008, 1.0, 0.0],
            Self::Held => [0.974, 0.0, 1.0],
        }
    }

    fn flat_feedback(self) -> ButtonFrame {
        ButtonFrame {
            face_brightness_delta: match self {
                Self::Idle => 0.0,
                Self::Hover => 0.028,
                Self::Held => -0.045,
            },
            ..ButtonFrame::FLAT
        }
    }
}

#[derive(Clone, Copy)]
struct Spring {
    // M = 1. Parameters deliberately private: no app preferences added.
    stiffness: f64,
    damping: f64,
    deadline: f64,
}
impl Spring {
    const HOVER: Self = Self {
        stiffness: 1_521.0,
        damping: 76.0,
        deadline: 0.140,
    };
    const PRESS: Self = Self {
        stiffness: 5_329.0,
        damping: 146.0,
        deadline: 0.078,
    };
    const RELEASE: Self = Self {
        stiffness: 900.0,
        damping: 42.0,
        deadline: 0.210,
    };
    const EXIT: Self = Self {
        stiffness: 1_400.0,
        damping: 72.0,
        deadline: 0.160,
    };
}

#[derive(Clone, Copy)]
struct Sample {
    values: [f64; 3],
    velocity: [f64; 3],
}
impl Sample {
    fn settled(target: Intent) -> Self {
        Self {
            values: target.rest(),
            velocity: [0.0; 3],
        }
    }

    fn paint(self, needs_repaint: bool) -> ButtonFrame {
        let [scale, raise, contact] = self.values;
        let raise = raise.clamp(0.0, 1.0) as f32;
        let contact = contact.clamp(0.0, 1.0) as f32;
        ButtonFrame {
            scale: scale.clamp(0.960, 1.010) as f32,
            elevation_pt: 1.25 * raise,
            shadow_opacity: 0.09 * raise,
            edge_opacity: 0.085 * raise,
            inset_opacity: 0.075 * contact,
            face_brightness_delta: 0.028 * raise - 0.045 * contact,
            needs_repaint,
        }
    }
}

#[derive(Clone, Copy)]
struct Flight {
    initial: Sample,
    start: f64,
    spring: Spring,
}
impl Flight {
    fn sample(self, time: f64, target: Intent) -> Sample {
        let elapsed = (time - self.start).max(0.0);
        if elapsed >= self.spring.deadline {
            // Terminal state is exact. No residual shadow or scheduler loop.
            return Sample::settled(target);
        }

        // Closed-form solution of x'' + c*x' + k*x = 0 for displacement
        // from the target. Coefficients shared by all three material channels.
        // Our presets are underdamped or exactly critically damped.
        let alpha = self.spring.damping * 0.5;
        let omega_sq = self.spring.stiffness - alpha * alpha;
        let decay = (-alpha * elapsed).exp();
        let (cosine, sine_over_omega, d_cosine) = if omega_sq > 0.0 {
            let omega = omega_sq.sqrt();
            let (sine, cosine) = (omega * elapsed).sin_cos();
            (cosine, sine / omega, -omega * sine)
        } else {
            debug_assert!(omega_sq.abs() < f64::EPSILON);
            (1.0, elapsed, 0.0)
        };
        let goal = target.rest();
        let mut current = self.initial;
        for (i, &goal) in goal.iter().enumerate() {
            let delta = self.initial.values[i] - goal;
            let coefficient = self.initial.velocity[i] + alpha * delta;
            let core = cosine * delta + sine_over_omega * coefficient;
            current.values[i] = goal + decay * core;
            current.velocity[i] = decay * (d_cosine * delta + cosine * coefficient - alpha * core);
        }
        current
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct ButtonMotion {
    target: Intent,
    flight: Option<Flight>,
    last_time: Option<f64>,
}

impl ButtonMotion {
    /// Sample with an absolute monotonic UI clock in seconds. Clock faults
    /// freeze elapsed time rather than producing a negative or unbounded step.
    /// Changed input retargets from the previous *current* position/velocity.
    pub(super) fn update(&mut self, now_seconds: f64, input: ButtonInput) -> ButtonFrame {
        let now = if now_seconds.is_finite() {
            self.last_time
                .map_or(now_seconds, |prior| now_seconds.max(prior))
        } else {
            self.last_time.unwrap_or(0.0)
        };
        self.last_time = Some(now);

        if !input.enabled {
            self.flight = None;
            self.target = Intent::Idle;
            return ButtonFrame::FLAT;
        }

        let target = Intent::from_input(input);
        if input.reduced_motion {
            // No scale, lift, edge, inset, shadow, or animated repaint. Keep
            // instantaneous interaction color, and let focus/selection be
            // painted independently by the original widget.
            self.flight = None;
            self.target = Intent::Idle;
            return target.flat_feedback();
        }

        if self
            .flight
            .is_some_and(|flight| now >= flight.start + flight.spring.deadline)
        {
            self.flight = None;
        }
        let mut sample = self.flight.map_or_else(
            || Sample::settled(self.target),
            |flight| flight.sample(now, self.target),
        );

        let tapped = input.activated && target != Intent::Held && self.target != Intent::Held;
        if target != self.target || tapped {
            let spring = if target == Intent::Held {
                Spring::PRESS
            } else if self.target == Intent::Held || tapped {
                if tapped {
                    // A real click may arrive with no held repaint. Release
                    // from a modest contact pose rather than inventing a
                    // delayed click or losing all tactile feedback.
                    sample.values[0] = sample.values[0].min(0.987);
                    sample.values[2] = sample.values[2].max(0.25);
                }
                Spring::RELEASE
            } else if target == Intent::Hover {
                Spring::HOVER
            } else {
                Spring::EXIT
            };
            self.target = target;
            self.flight = Some(Flight {
                initial: sample,
                start: now,
                spring,
            });
        }
        sample.paint(self.flight.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: ButtonInput = ButtonInput {
        enabled: true,
        hovered: false,
        held: false,
        activated: false,
        reduced_motion: false,
    };
    const HOVER: ButtonInput = ButtonInput {
        hovered: true,
        ..IDLE
    };
    const HELD: ButtonInput = ButtonInput {
        held: true,
        ..HOVER
    };

    #[test]
    fn exact_idle_and_disabled_never_repaint_or_produce_depth() {
        let mut motion = ButtonMotion::default();
        for n in 0..10_000 {
            assert_eq!(motion.update(f64::from(n) / 144.0, IDLE), ButtonFrame::FLAT);
        }
        assert!(motion.update(100.0, HOVER).needs_repaint);
        let disabled = ButtonInput {
            enabled: false,
            held: true,
            activated: true,
            ..HOVER
        };
        assert_eq!(motion.update(100.05, disabled), ButtonFrame::FLAT);
        assert_eq!(motion.update(100.06, IDLE), ButtonFrame::FLAT);
    }

    #[test]
    fn hover_press_release_and_exit_have_bounded_physical_faces() {
        let mut motion = ButtonMotion::default();
        assert_eq!(motion.update(0.0, HOVER).scale, 1.0);
        let hover_mid = motion.update(0.07, HOVER);
        assert!(hover_mid.elevation_pt > 0.8 && hover_mid.elevation_pt < 1.25);
        let hover = motion.update(0.14, HOVER);
        assert_eq!(hover.scale, 1.008);
        assert_eq!(hover.elevation_pt, 1.25);
        assert!(!hover.needs_repaint);

        assert_eq!(motion.update(0.2, HELD).scale, hover.scale);
        let pressing = motion.update(0.24, HELD);
        assert!(pressing.scale < 0.99 && pressing.inset_opacity > 0.04);
        let pressed = motion.update(0.28, HELD);
        assert_eq!(pressed.scale, 0.974);
        assert_eq!(pressed.elevation_pt, 0.0);
        assert_eq!(pressed.shadow_opacity, 0.0);
        assert_eq!(pressed.face_brightness_delta, -0.045);
        assert!(!pressed.needs_repaint);

        let release_start = 0.30;
        motion.update(release_start, HOVER);
        let max_scale = (1..=210)
            .map(|ms| {
                motion
                    .update(release_start + f64::from(ms) / 1_000.0, HOVER)
                    .scale
            })
            .fold(0.0_f32, f32::max);
        assert!(max_scale > hover.scale && max_scale <= 1.010);
        assert_eq!(motion.update(0.511, HOVER), hover);

        assert!(motion.update(0.60, IDLE).needs_repaint);
        let exiting = motion.update(0.68, IDLE);
        assert!(exiting.shadow_opacity > 0.0 && exiting.shadow_opacity < hover.shadow_opacity);
        assert_eq!(motion.update(0.761, IDLE), ButtonFrame::FLAT);
        assert_eq!(motion.update(9.0, IDLE), ButtonFrame::FLAT);
    }

    #[test]
    fn rapid_reversal_keeps_position_and_velocity_continuous() {
        let mut motion = ButtonMotion::default();
        motion.update(0.0, HOVER);
        let before = motion.update(0.052, HOVER);
        let old = motion.flight.unwrap().sample(0.052, Intent::Hover);
        let after = motion.update(0.052, HELD);
        let new = motion.flight.unwrap().sample(0.052, Intent::Held);
        assert_eq!(before, after);
        for i in 0..3 {
            assert!((old.values[i] - new.values[i]).abs() < 1.0e-12);
            assert!((old.velocity[i] - new.velocity[i]).abs() < 1.0e-12);
        }
        for tick in 1..160 {
            let frame = motion.update(
                0.052 + f64::from(tick) * 0.003,
                match tick % 3 {
                    0 => HELD,
                    1 => HOVER,
                    _ => IDLE,
                },
            );
            assert!((0.960..=1.010).contains(&frame.scale));
            assert!((0.0..=0.09).contains(&frame.shadow_opacity));
        }
        motion.update(0.6, IDLE);
        assert_eq!(motion.update(1.0, IDLE), ButtonFrame::FLAT);
    }

    #[test]
    fn frame_rate_and_sparse_repaints_do_not_change_interaction_curve() {
        let scenario = |hz: u32| {
            let records = [
                (0.008, HOVER),
                (0.070, HOVER),
                (0.091, HELD),
                (0.127, HELD),
                (0.152, HOVER),
                (0.203, HOVER),
                (0.221, IDLE),
                (0.291, IDLE),
                (0.501, IDLE),
            ];
            let mut motion = ButtonMotion::default();
            let mut held = IDLE;
            let mut tick = 0_u32;
            records.map(|(at, next)| {
                if hz != 0 {
                    while f64::from(tick) / f64::from(hz) < at {
                        motion.update(f64::from(tick) / f64::from(hz), held);
                        tick += 1;
                    }
                }
                held = next;
                motion.update(at, next)
            })
        };
        let sparse = scenario(0);
        for hz in [30, 60, 120, 144, 240] {
            assert_eq!(scenario(hz), sparse, "{hz} Hz");
        }
    }

    #[test]
    fn reduced_motion_is_instant_flat_feedback_and_clears_previous_spring() {
        let mut motion = ButtonMotion::default();
        motion.update(1.0, HOVER);
        let flat_hover = motion.update(
            1.06,
            ButtonInput {
                reduced_motion: true,
                ..HOVER
            },
        );
        assert_eq!(flat_hover, Intent::Hover.flat_feedback());
        let flat_pressed = motion.update(
            1.08,
            ButtonInput {
                reduced_motion: true,
                ..HELD
            },
        );
        assert_eq!(flat_pressed, Intent::Held.flat_feedback());
        assert_eq!(motion.update(1.10, IDLE), ButtonFrame::FLAT);
    }

    #[test]
    fn actual_quick_or_keyboard_activation_has_release_but_not_fake_hold() {
        let mut motion = ButtonMotion::default();
        let tapped = motion.update(
            2.0,
            ButtonInput {
                activated: true,
                ..IDLE
            },
        );
        assert!(tapped.needs_repaint);
        assert_eq!(tapped.scale, 0.987);
        assert_eq!(tapped.shadow_opacity, 0.0);
        assert!(tapped.inset_opacity > 0.0);
        assert_eq!(motion.update(2.22, IDLE), ButtonFrame::FLAT);
    }

    #[test]
    fn malformed_or_backwards_clock_clamps_well() {
        let mut motion = ButtonMotion::default();
        motion.update(10.0, HOVER);
        let current = motion.update(10.05, HOVER);
        assert_eq!(motion.update(f64::NAN, HOVER), current);
        assert_eq!(motion.update(-999.0, HOVER), current);
        assert_eq!(motion.update(f64::INFINITY, HOVER), current);
        assert!(!motion.update(20.0, HOVER).needs_repaint);
    }
}
