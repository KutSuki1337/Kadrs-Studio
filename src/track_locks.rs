//! Edit protection for V1, PiP lanes and independent audio lanes. Locks
//! do not mute or hide anything. T, CC, S1 and global events are not
//! edit-lockable in this version. Restore/Undo/Redo are snapshot operations,
//! not ordinary edits, and may deliberately replace the entire lock state.

use crate::timeline::{Timeline, Track, TrackKind, MAX_TRACKS_PER_KIND};
use anyhow::{ensure, Context, Result};
use serde::de::{Error as _, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lane {
    V1,
    Video(u8),
    Audio(u8),
}

/// A single persisted, bounded set of flags. Lane IDs are stable registry
/// IDs, not display indices. Audio synchronization and edit protection
/// are independent flags and may be enabled together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrackLocks {
    #[serde(skip_serializing_if = "is_false")]
    pub v1_edit: bool,
    #[serde(
        deserialize_with = "bounded_ids",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub video_edit: BTreeSet<u8>,
    #[serde(
        deserialize_with = "bounded_ids",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub audio_edit: BTreeSet<u8>,
    #[serde(
        deserialize_with = "bounded_ids",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub audio_sync: BTreeSet<u8>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl TrackLocks {
    pub fn is_empty(&self) -> bool {
        !self.v1_edit
            && self.video_edit.is_empty()
            && self.audio_edit.is_empty()
            && self.audio_sync.is_empty()
    }

    pub fn is_edit_locked(&self, lane: Lane) -> bool {
        match lane {
            Lane::V1 => self.v1_edit,
            Lane::Video(id) => self.video_edit.contains(&id),
            Lane::Audio(id) => self.audio_edit.contains(&id),
        }
    }

    pub fn is_sync_locked(&self, audio_id: u8) -> bool {
        self.audio_sync.contains(&audio_id)
    }

    pub fn validate(&self, timeline: &Timeline) -> Result<()> {
        for (kind, set) in [
            (TrackKind::Video, &self.video_edit),
            (TrackKind::Audio, &self.audio_edit),
            (TrackKind::Audio, &self.audio_sync),
        ] {
            ensure!(
                set.len() <= MAX_TRACKS_PER_KIND,
                "At most {MAX_TRACKS_PER_KIND} Track Lock IDs are supported per flag"
            );
            let registry = timeline.tracks(kind);
            for &id in set {
                ensure!(
                    registry.iter().any(|lane| lane.id == id),
                    "Track Lock refers to missing {kind:?} lane {id}"
                );
            }
        }
        Ok(())
    }
}

/// Authorize changes relative to the original snapshot; do not normalize
/// or apply the candidate. Validate the candidate's timeline invariants
/// separately before committing it. A policy change can only be committed
/// on its own, so removing a lock or adding one cannot conceal another edit.
pub fn authorize_edit(before: &Timeline, after: &Timeline) -> Result<()> {
    before.track_locks.validate(before)?;
    after.track_locks.validate(after)?;
    // Source paths can compare equal as PathBuf despite a changed raw
    // spelling. Protect the compressor owner even on the lock-only exit.
    before.authorize_a1_compressor_edit(after)?;
    before.authorize_pip_chroma_edit(after)?;
    before.authorize_impact_duck_offset_edit(after)?;
    before.authorize_impact_flash_offset_edit(after)?;
    before.authorize_impact_x_edit(after)?;
    before.authorize_motion_stabilize_edit(after)?;
    crate::transition_hold::authorize_edit(before, after)?;
    before.authorize_temporal_frame_echo_edit(after)?;
    if before.track_locks != after.track_locks {
        let mut content = after.clone();
        content.track_locks = before.track_locks.clone();
        ensure!(
            &content == before,
            "Меняйте блокировку отдельно от правок проекта; повторите правку после снятия блокировки"
        );
        return Ok(());
    }

    before.authorize_temporal_half_speed_edit(after)?;
    before.authorize_a1_bell_edit(after)?;
    before.authorize_a1_gain_edit(after)?;
    before.authorize_source_relink_group_edit(after)?;
    before.authorize_source_relink_edit(after)?;
    before.authorize_hfr_pitch_audio_edit(after)?;
    let locks = &before.track_locks;
    if before.track_matte != after.track_matte {
        // Attaching consumes the donor as an ordinary layer; neither that
        // change nor moving/resetting a role may bypass its video edit lock.
        // Look up roles in both snapshots to cover direct compound edits and
        // the participants of the displaced pair, not just the new target.
        for matte in [before.track_matte, after.track_matte]
            .into_iter()
            .flatten()
        {
            for id in matte.participants() {
                for timeline in [before, after] {
                    if timeline.overlays.iter().any(|clip| clip.id == id) {
                        let lane = timeline.overlay_track(id);
                        ensure!(
                            !locks.is_edit_locked(Lane::Video(lane)),
                            "Для изменения яркостной маски снимите блокировку дорожки цели или донора (№{lane})"
                        );
                    }
                }
            }
        }
    }
    if locks.v1_edit {
        ensure!(
            same_v1(before,after),
            "V1 заблокирована: нельзя менять исходники, обрезку, звук клипов, эффекты, стыки, зазоры или FPS"
        );
    }
    for &id in &locks.video_edit {
        check_registry(id, &before.video_tracks, &after.video_tracks)
            .with_context(|| format!("Видеодорожка №{id} заблокирована"))?;
        let old = before
            .overlays
            .iter()
            .filter(|clip| before.overlay_track(clip.id) == id);
        let new = after
            .overlays
            .iter()
            .filter(|clip| after.overlay_track(clip.id) == id);
        ensure!(
            old.clone().eq(new)
                && old.map(|clip| clip.id).all(|key| {
                    before.visual_fx.get(&key) == after.visual_fx.get(&key)
                        && before.transform_fx.get(&key) == after.transform_fx.get(&key)
                        && before.motion_bindings.get(&key) == after.motion_bindings.get(&key)
                        && before.motion_source_paced(key) == after.motion_source_paced(key)
                        && before.color_grades.get(&key) == after.color_grades.get(&key)
                }),
            "Видеодорожка №{id} заблокирована: её клипы, расположение и эффекты нельзя менять"
        );
    }
    for &id in &locks.audio_edit {
        check_registry(id, &before.audio_tracks, &after.audio_tracks)
            .with_context(|| format!("Аудиодорожка №{id} заблокирована"))?;
        let old = before.audio.iter().filter(|clip| clip.track == id);
        let new = after.audio.iter().filter(|clip| clip.track == id);
        ensure!(
            old.clone().eq(new)
                && old
                    .map(|clip| clip.id)
                    .all(|key| before.detached_audio.get(&key) == after.detached_audio.get(&key)),
            "Аудиодорожка №{id} заблокирована: её звук, громкость и связи нельзя менять"
        );
    }
    crate::track_sync::authorize_sync(before, after)
}

fn same_v1(before: &Timeline, after: &Timeline) -> bool {
    before.base.fps == after.base.fps
        && before.base.clips == after.base.clips
        && before.native_v1 == after.native_v1
        && before.v1_sdr_lut == after.v1_sdr_lut
        && before.motion_stabilize == after.motion_stabilize
        && before.v1_gaps == after.v1_gaps
        && before.primary_retimes == after.primary_retimes
        && before.speed_curves == after.speed_curves
        && before.motion_blurs == after.motion_blurs
        && before.temporal_strokes == after.temporal_strokes
        && before.temporal_follows == after.temporal_follows
        && before.temporal_impacts == after.temporal_impacts
        && before.preserves_bound_brush_pulses(&after.impact_pulses)
        && before.transitions == after.transitions
        && before.transition_projections == after.transition_projections
        && before.transition_graphs == after.transition_graphs
        && before.motion_transitions == after.motion_transitions
        && before.detached_audio == after.detached_audio
        && before
            .base
            .clips
            .iter()
            .all(|clip| before.color_grades.get(&clip.id) == after.color_grades.get(&clip.id))
}

/// Only the locked lane is in scope. Muting/hiding is not an edit; removing
/// an unrelated lane is fine if it does not reorder the surviving lanes
/// across the lock. Comparing relative order avoids treating a simple
/// index shift after deleting an unrelated lane as a reorder.
pub(crate) fn check_registry(id: u8, before: &[Track], after: &[Track]) -> Result<()> {
    let a = before
        .iter()
        .position(|lane| lane.id == id)
        .context("Не найдена дорожка до правки")?;
    let b = after
        .iter()
        .position(|lane| lane.id == id)
        .context("Заблокированную дорожку нельзя удалить")?;
    ensure!(
        before[a].name == after[b].name,
        "Заблокированную дорожку нельзя переименовать"
    );
    for (index, lane) in before.iter().enumerate() {
        if let Some(new_index) = after.iter().position(|new| new.id == lane.id) {
            ensure!(
                (index < a) == (new_index < b),
                "Нельзя менять порядок относительно заблокированной дорожки"
            );
        }
    }
    Ok(())
}

fn bounded_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<u8>, D::Error> {
    struct Ids;
    impl<'de> Visitor<'de> for Ids {
        type Value = BTreeSet<u8>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a list of at most {MAX_TRACKS_PER_KIND} different lane IDs"
            )
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut ids = BTreeSet::new();
            while ids.len() < MAX_TRACKS_PER_KIND {
                let Some(id) = seq.next_element::<u8>()? else {
                    return Ok(ids);
                };
                if !ids.insert(id) {
                    return Err(A::Error::custom(format!("Repeated Track Lock lane {id}")));
                }
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::custom(format!(
                    "At most {MAX_TRACKS_PER_KIND} Track Lock IDs are supported"
                )));
            }
            Ok(ids)
        }
    }
    deserializer.deserialize_seq(Ids)
}
