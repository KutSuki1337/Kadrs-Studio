//! Latest-only display state for the stopped Program waveform.
//!
//! The caller supplies the current eligible frame at each navigation change,
//! not just when a worker finishes. A completion can only describe pixels
//! already authenticated for the corresponding Program upload by that caller.

use crate::program_scope::Waveform;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_REASON_BYTES: usize = 1024;

// A new request has a distinct generation even after closing/reopening a
// panel, leaving/returning to the same key, or replacing the panel state.
// Relaxed ordering is enough: the counter confers identity, not ownership or
// synchronization of the worker's pixel data. Never allow it to wrap.
static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);

fn next_generation(counter: &AtomicU64) -> Option<u64> {
    let mut observed = counter.load(Ordering::Relaxed);
    loop {
        let next = observed.checked_add(1)?;
        match counter.compare_exchange_weak(observed, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(observed),
            Err(current) => observed = current,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub revision: u64,
    pub frame: u64,
    pub full: bool,
}

/// A single request in one uninterrupted open/eligible interval. Can travel
/// to the existing still worker; only the issuing pending slot accepts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    key: Key,
    generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScopeView<'a> {
    Closed,
    NoFrame,
    Pending(Key),
    Ready(Key, &'a Waveform),
    Unavailable(Key, &'a str),
}

#[derive(Default)]
enum Slot {
    #[default]
    Idle,
    Pending(Ticket),
    Ready(Waveform),
    Unavailable(Box<str>),
}

/// Owns at most one waveform or bounded failure reason. This is view state:
/// no decoded frame, queue, thread, project data, or retry policy lives here.
#[derive(Default)]
pub struct ProgramScopeState {
    open: bool,
    current: Option<Key>,
    slot: Slot,
}

impl ProgramScopeState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        if self.open != open {
            self.open = open;
            self.slot = Slot::Idle;
        }
    }

    /// Use `None` when playing, empty, or no stopped Program view is eligible.
    /// Keep this in sync even when the panel is closed so reopening can issue
    /// one fresh request for the then-current key without retaining pixels.
    pub fn sync(&mut self, current: Option<Key>) {
        if self.current != current {
            self.current = current;
            self.slot = Slot::Idle;
        }
    }

    /// Issue at most one ticket per uninterrupted open/current interval.
    /// Report a terminal failure with `complete(ticket, Err(reason))`,
    /// including if dispatch fails. Repainting alone won't retry.
    pub fn request(&mut self) -> Option<Ticket> {
        if !self.open || !matches!(self.slot, Slot::Idle) {
            return None;
        }
        let key = self.current?;
        let Some(generation) = next_generation(&NEXT_TICKET) else {
            self.slot = Slot::Unavailable("Исчерпаны идентификаторы запросов осциллограммы".into());
            return None;
        };
        let ticket = Ticket { key, generation };
        self.slot = Slot::Pending(ticket);
        Some(ticket)
    }

    /// Publish exactly once, but only for the ticket still pending now.
    /// The caller checks the actual Program upload before providing success.
    pub fn complete(&mut self, ticket: Ticket, result: Result<Waveform, String>) -> bool {
        if !matches!(&self.slot, Slot::Pending(pending) if *pending == ticket) {
            return false;
        }
        self.slot = match result {
            Ok(waveform) => Slot::Ready(waveform),
            Err(reason) => Slot::Unavailable(bounded_reason(reason)),
        };
        true
    }

    pub fn view(&self) -> ScopeView<'_> {
        if !self.open {
            return ScopeView::Closed;
        }
        let Some(key) = self.current else {
            return ScopeView::NoFrame;
        };
        match &self.slot {
            Slot::Idle | Slot::Pending(_) => ScopeView::Pending(key),
            Slot::Ready(waveform) => ScopeView::Ready(key, waveform),
            Slot::Unavailable(reason) => ScopeView::Unavailable(key, reason),
        }
    }
}

fn bounded_reason(reason: String) -> Box<str> {
    if reason.len() <= MAX_REASON_BYTES {
        return reason.into_boxed_str();
    }
    let mut end = MAX_REASON_BYTES - '…'.len_utf8();
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    let mut short = String::with_capacity(MAX_REASON_BYTES);
    short.push_str(&reason[..end]);
    short.push('…');
    short.into_boxed_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program_scope::from_rgba;

    const DRAFT: Key = Key {
        revision: 13,
        frame: 71,
        full: false,
    };

    fn waveform(gray: u8) -> Waveform {
        from_rgba(1, 1, &[gray, gray, gray, 255]).unwrap()
    }

    fn pending(state: &mut ProgramScopeState, key: Key) -> Ticket {
        assert_eq!(state.view(), ScopeView::Pending(key));
        let ticket = state.request().expect("new request");
        assert_eq!(state.view(), ScopeView::Pending(key));
        assert_eq!(state.request(), None);
        ticket
    }

    #[test]
    fn closed_pending_and_ready_hold_at_most_one_attempt_for_the_current_key() {
        let mut state = ProgramScopeState::default();
        assert!(!state.is_open());
        assert_eq!(state.view(), ScopeView::Closed);
        assert_eq!(state.request(), None);
        state.sync(Some(DRAFT));
        assert_eq!(state.view(), ScopeView::Closed);
        assert_eq!(state.request(), None);

        state.set_open(true);
        assert!(state.is_open());
        let ticket = pending(&mut state, DRAFT);
        state.set_open(true);
        state.sync(Some(DRAFT));
        assert_eq!(state.request(), None);

        let scope = waveform(64);
        assert!(state.complete(ticket, Ok(scope.clone())));
        state.sync(Some(DRAFT));
        state.set_open(true);
        assert_eq!(state.view(), ScopeView::Ready(DRAFT, &scope));
        assert!(!state.complete(ticket, Err("duplicate".into())));
        assert!(!state.complete(ticket, Ok(waveform(255))));
        assert_eq!(state.view(), ScopeView::Ready(DRAFT, &scope));
        assert_eq!(state.request(), None);
    }

    #[test]
    fn seek_away_and_back_retires_both_old_success_and_old_error() {
        let mut state = ProgramScopeState::default();
        state.set_open(true);
        state.sync(Some(DRAFT));
        let old = pending(&mut state, DRAFT);
        let next = Key { frame: 72, ..DRAFT };
        state.sync(Some(next));
        let missed = pending(&mut state, next);

        state.sync(Some(DRAFT));
        assert!(!state.complete(old, Ok(waveform(40))));
        assert!(!state.complete(missed, Err("missed seek".into())));
        let latest = pending(&mut state, DRAFT);
        assert_ne!(old, latest);
        assert!(!state.complete(old, Err("old seek failed".into())));
        assert!(!state.complete(missed, Ok(waveform(72))));
        assert!(state.complete(latest, Ok(waveform(71))));
        assert_eq!(state.view(), ScopeView::Ready(DRAFT, &waveform(71)));
    }

    #[test]
    fn playing_empty_and_pause_have_no_old_plot_or_error() {
        let mut state = ProgramScopeState::default();
        state.set_open(true);
        assert_eq!(state.view(), ScopeView::NoFrame);
        assert_eq!(state.request(), None);
        state.sync(Some(DRAFT));
        let stopped = pending(&mut state, DRAFT);
        assert!(state.complete(stopped, Ok(waveform(230))));
        state.sync(None); // play: even the accepted plot disappears.
        assert_eq!(state.view(), ScopeView::NoFrame);
        assert_eq!(state.request(), None);

        state.sync(Some(DRAFT)); // pause on the same ordinal.
        let paused = pending(&mut state, DRAFT);
        assert_ne!(stopped, paused);
        state.sync(None); // an empty/different Program before return.
        assert!(!state.complete(paused, Err("old decode failed".into())));
        assert_eq!(state.view(), ScopeView::NoFrame);
        assert_eq!(state.request(), None);
        state.sync(Some(DRAFT));
        let reopened = pending(&mut state, DRAFT);
        assert_ne!(paused, reopened);
        assert!(!state.complete(paused, Ok(waveform(23))));
        assert!(state.complete(reopened, Ok(waveform(21))));
        assert_eq!(state.view(), ScopeView::Ready(DRAFT, &waveform(21)));
    }

    #[test]
    fn quality_and_same_frame_new_project_revision_are_independent_gates() {
        let mut state = ProgramScopeState::default();
        state.set_open(true);
        state.sync(Some(DRAFT));
        let draft = pending(&mut state, DRAFT);
        let full = Key {
            full: true,
            ..DRAFT
        };
        state.sync(Some(full));
        let resized = pending(&mut state, full);
        assert!(!state.complete(draft, Ok(waveform(12))));
        let new_project = Key {
            revision: 14,
            ..full
        };
        state.sync(Some(new_project));
        assert!(!state.complete(resized, Err("old Full".into())));
        let project = pending(&mut state, new_project);
        assert!(state.complete(project, Ok(waveform(240))));
        assert_eq!(state.view(), ScopeView::Ready(new_project, &waveform(240)));

        state.sync(Some(DRAFT));
        let late_draft = pending(&mut state, DRAFT);
        assert_ne!(draft, late_draft);
        assert!(!state.complete(draft, Ok(waveform(45))));
    }

    #[test]
    fn closing_or_replacing_the_panel_cannot_reuse_worker_identity() {
        fn transferable<T: Copy + Send + std::fmt::Debug + Eq>() {}
        transferable::<Ticket>();
        let mut state = ProgramScopeState::default();
        state.set_open(true);
        state.sync(Some(DRAFT));
        let original = pending(&mut state, DRAFT);
        state.set_open(false);
        assert_eq!(state.view(), ScopeView::Closed);
        assert!(!state.complete(original, Ok(waveform(1))));
        assert_eq!(state.request(), None);

        state.set_open(true);
        let reopened = pending(&mut state, DRAFT);
        assert_ne!(original, reopened);
        assert!(!state.complete(original, Err("old panel".into())));
        let mut replacement = ProgramScopeState::default();
        replacement.sync(Some(DRAFT));
        replacement.set_open(true);
        let replaced = pending(&mut replacement, DRAFT);
        assert_ne!(reopened, replaced);
        assert!(!replacement.complete(reopened, Ok(waveform(50))));
        assert!(replacement.complete(replaced, Ok(waveform(100))));
        assert_eq!(replacement.view(), ScopeView::Ready(DRAFT, &waveform(100)));
        replacement.set_open(false);
        assert_eq!(replacement.view(), ScopeView::Closed);
        replacement.set_open(true);
        assert_eq!(replacement.view(), ScopeView::Pending(DRAFT));
    }

    #[test]
    fn generation_never_wraps_into_a_reusable_ticket() {
        let serial = AtomicU64::new(u64::MAX - 2);
        assert_eq!(next_generation(&serial), Some(u64::MAX - 2));
        assert_eq!(next_generation(&serial), Some(u64::MAX - 1));
        assert_eq!(next_generation(&serial), None);
        assert_eq!(next_generation(&serial), None);
        assert_eq!(serial.load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn error_is_terminal_until_new_eligible_interval_and_retention_is_bounded() {
        let mut state = ProgramScopeState::default();
        state.set_open(true);
        state.sync(Some(DRAFT));
        let ticket = pending(&mut state, DRAFT);
        assert!(state.complete(ticket, Err("dispatch declined".into())));
        for _ in 0..16 {
            state.sync(Some(DRAFT));
            state.set_open(true);
            assert_eq!(state.request(), None);
            assert_eq!(
                state.view(),
                ScopeView::Unavailable(DRAFT, "dispatch declined")
            );
        }
        assert!(!state.complete(ticket, Ok(waveform(99))));
        state.sync(None);
        state.sync(Some(DRAFT));
        let fresh = pending(&mut state, DRAFT);
        assert!(state.complete(fresh, Err("🎞".repeat(4096))));
        match state.view() {
            ScopeView::Unavailable(key, reason) => {
                assert_eq!(key, DRAFT);
                assert!(reason.len() <= MAX_REASON_BYTES);
                assert!(reason.ends_with('…'));
                assert!(reason.strip_suffix('…').unwrap().chars().all(|c| c == '🎞'));
            }
            other => panic!("expected bounded error, got {other:?}"),
        }
        assert_eq!(state.request(), None);
    }
}
