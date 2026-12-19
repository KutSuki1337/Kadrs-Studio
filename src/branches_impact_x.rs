//! Model-only confirmed siblings for one installed signed Impact X amount.
//! This checks scope and exact normalized project data. The store verifies
//! ancestry and the separate source witness owns all file/render operations.

use crate::{
    catalog_assets::Sha256, impact_x_displacement::ImpactXDisplacement, timeline::Timeline,
    track_locks::authorize_edit,
};
use anyhow::{ensure, Context, Result};
use std::{
    fmt,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
const IMPACT_X_PROJECT_VERSION: u32 = 57;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImpactXChoice {
    KeepCurrent,
    TakeIncoming,
}

/// Model review of exact typed siblings. Only bounded seals and the one/two
/// named locators are retained, never copies of the three timelines.
#[derive(Clone, PartialEq, Eq)]
pub struct ImpactXReview {
    clip_id: u64,
    pulse_id: u64,
    fps: u32,
    values: [i16; 3],
    active: bool,
    source: Arc<Path>,
    audio: Option<Arc<Path>>,
    seals: [Seal; 3],
}

impl fmt::Debug for ImpactXReview {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ImpactXReview")
            .field("clip_id", &self.clip_id)
            .field("pulse_id", &self.pulse_id)
            .field("fps", &self.fps)
            .field("values", &self.values)
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl ImpactXReview {
    /// An unchanged explicit Current child is valid. Only an observed exact
    /// normalized sibling delta, not its existence or ancestry, is checked.
    pub fn validate_child(base: &Timeline, child: &Timeline, clip_id: u64) -> Result<()> {
        let base_seal = snapshot_seal(base)?;
        let child_seal = snapshot_seal(child)?;
        let before = eligible(base, clip_id).context("Общий предок смещения X не подходит")?;
        let after = eligible(child, clip_id).context("Дочерняя ветка смещения X не подходит")?;
        same_except_amount(base, &base_seal, before, child, &child_seal, after)
    }

    pub fn new(
        base: &Timeline,
        current: &Timeline,
        incoming: &Timeline,
        clip_id: u64,
    ) -> Result<Self> {
        // Bound every subject before a possible normalization clone.
        let seals = [
            snapshot_seal(base)?,
            snapshot_seal(current)?,
            snapshot_seal(incoming)?,
        ];
        let before = eligible(base, clip_id).context("Общий предок смещения X не подходит")?;
        let here = eligible(current, clip_id).context("Текущая ветка смещения X не подходит")?;
        let there = eligible(incoming, clip_id).context("Входящая ветка смещения X не подходит")?;
        same_except_amount(base, &seals[0], before, current, &seals[1], here)
            .context("Текущая ветка изменила не только величину смещения X")?;
        same_except_amount(base, &seals[0], before, incoming, &seals[2], there)
            .context("Входящая ветка изменила не только величину смещения X")?;
        Ok(Self {
            clip_id,
            pulse_id: before.value.pulse_id(),
            fps: before.fps,
            values: [
                before.value.permille(),
                here.value.permille(),
                there.value.permille(),
            ],
            active: before.active,
            source: Arc::from(before.source),
            audio: before.audio.map(Arc::from),
            seals,
        })
    }

    pub fn clip_id(&self) -> u64 {
        self.clip_id
    }

    pub fn pulse_id(&self) -> u64 {
        self.pulse_id
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Common base, explicitly reviewed Current and Incoming, in that order.
    pub fn values(&self) -> [i16; 3] {
        self.values
    }

    pub fn source_path(&self) -> &Path {
        &self.source
    }

    pub fn audio_path(&self) -> Option<&Path> {
        self.audio.as_deref()
    }

    /// Model eligibility only. The caller still needs the actual distinct
    /// lattice schedule and real A/B witness; this never attests to pixels.
    pub fn can_take(&self) -> bool {
        let [base, current, incoming] = self.values;
        self.active && current == base && incoming != base
    }

    /// Recheck live Current even for explicit Keep. A model-level Take
    /// yields only a detached candidate; it neither publishes nor writes.
    pub fn stage(&self, current: &Timeline, choice: ImpactXChoice) -> Result<Option<Timeline>> {
        ensure!(
            snapshot_seal(current)? == self.seals[1],
            "Текущий таймлайн изменился после просмотра смещения X; проверьте ветки заново"
        );
        let here = eligible(current, self.clip_id)?;
        ensure!(
            here.fps == self.fps
                && here.value.pulse_id() == self.pulse_id
                && here.value.permille() == self.values[1]
                && here.active == self.active
                && here.source.as_os_str() == self.source_path().as_os_str()
                && raw_path_eq(here.audio, self.audio_path()),
            "Текущая привязка смещения X больше не совпадает с просмотренной"
        );
        if choice == ImpactXChoice::KeepCurrent {
            return Ok(None);
        }
        let [base, here, incoming] = self.values;
        ensure!(
            here != incoming,
            "В текущей и входящей ветках одинаковое смещение X; доступно только сохранение текущего"
        );
        ensure!(
            incoming != base,
            "Во входящей ветке нет изменения смещения X; доступно только сохранение текущего"
        );
        ensure!(
            here == base,
            "Конфликт смещения X: обе ветки изменили величину по-разному; доступно только сохранение текущего"
        );
        ensure!(
            self.can_take(),
            "Метка смещения X сейчас не действует в Program"
        );

        let mut candidate = current.clone();
        let value = ImpactXDisplacement::new(self.pulse_id, incoming)?;
        candidate.set_impact_x_displacement(Some(value))?;
        candidate.validate()?;
        authorize_edit(current, &candidate)?;
        ensure!(
            snapshot_seal(&candidate)? == self.seals[2],
            "Перенос величины смещения X не восстановил точный входящий таймлайн"
        );
        Ok(Some(candidate))
    }
}

/// Pure authoring and capture check, before any worker reads a local source.
pub fn impact_x_target(t: &Timeline, clip_id: u64) -> Result<()> {
    snapshot_seal(t)?;
    eligible(t, clip_id).map(|_| ())
}

#[derive(Clone, Copy)]
struct Eligible<'a> {
    value: ImpactXDisplacement,
    fps: u32,
    active: bool,
    source: &'a Path,
    audio: Option<&'a Path>,
}

fn eligible(t: &Timeline, clip_id: u64) -> Result<Eligible<'_>> {
    let [clip] = t.base.clips.as_slice() else {
        anyhow::bail!("Перенос смещения X требует ровно один обычный клип V1");
    };
    ensure!(
        clip_id != 0 && clip.id == clip_id,
        "Выберите единственный клип V1 проекта со смещением X"
    );
    ensure!(
        !t.track_locks.v1_edit && t.track_locks.video_edit.is_empty(),
        "Снимите блокировки редактирования видеодорожек перед переносом смещения X"
    );
    let value = t
        .impact_x_displacement
        .context("В общем предке и обеих ветках уже должно быть назначено смещение X")?;
    ensure!(
        t.project_schema_version() == IMPACT_X_PROJECT_VERSION,
        "Перенос смещения X требует существующую привязку проекта v57"
    );
    // Timeline validates the unique existing pulse, authored exact CFR scope,
    // a sole plain V1, and at most one independent contained A1 item.
    t.validate()
        .context("Исходный таймлайн смещения X недопустим")?;
    let source = clip.media.path.as_path();
    let audio = t.audio.first().map(|clip| clip.path.as_path());
    ensure!(
        direct_local(source) && audio.is_none_or(direct_local),
        "Для переноса смещения X нужны однозначные абсолютные пути к локальным оригиналам"
    );
    Ok(Eligible {
        value,
        fps: t.base.fps,
        active: t.impact_x_pulse().is_some(),
        source,
        audio,
    })
}

fn raw_path_eq(a: Option<&Path>, b: Option<&Path>) -> bool {
    a.map(Path::as_os_str) == b.map(Path::as_os_str)
}

fn direct_local(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if !path.is_absolute()
        || raw.contains("://")
        || raw.contains('\0')
        || path.file_name().is_none()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
    {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    !raw.starts_with("//")
}

fn same_except_amount(
    base: &Timeline,
    base_seal: &Seal,
    before: Eligible<'_>,
    child: &Timeline,
    child_seal: &Seal,
    after: Eligible<'_>,
) -> Result<()> {
    ensure!(
        before.value.pulse_id() == after.value.pulse_id()
            && before.fps == after.fps
            && before.active == after.active
            && before.source.as_os_str() == after.source.as_os_str()
            && raw_path_eq(before.audio, after.audio),
        "Ветка изменила метку, кадровую сетку или оригиналы смещения X"
    );
    let identical = if before.value == after.value {
        base == child && base_seal == child_seal
    } else {
        let mut normalized = child.clone();
        normalized.impact_x_displacement = Some(before.value);
        &normalized == base && &snapshot_seal(&normalized)? == base_seal
    };
    ensure!(
        identical,
        "Допустимо изменение только подписанной величины смещения X; все остальные данные проекта должны совпадать"
    );
    if before.value != after.value {
        authorize_edit(base, child)?;
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
struct Seal {
    bytes: usize,
    sha256: String,
}

struct BoundedDigest {
    bytes: usize,
    hash: Sha256,
}

impl Write for BoundedDigest {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(data.len())
            .filter(|&n| n <= MAX_SNAPSHOT_BYTES)
            .ok_or_else(|| io::Error::other("Снимок смещения X превышает лимит 16 МиБ"))?;
        self.hash.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Stream canonical serialization under a fixed cap; the seal preserves
/// path spelling and signed zero that typed equality alone may ignore.
/// It is not a digest of current or historical media contents.
fn snapshot_seal(t: &Timeline) -> Result<Seal> {
    let mut out = BoundedDigest {
        bytes: 0,
        hash: Sha256::new(),
    };
    out.hash.update(b"kadrs.branches.impact-x.snapshot.v1\0");
    serde_json::to_writer(&mut out, t)
        .context("Не удалось проверить ограниченный снимок смещения X")?;
    Ok(Seal {
        bytes: out.bytes,
        sha256: out.hash.finish_hex(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        impact::ImpactPulse,
        impact_duck_offset::ImpactDuckOffset,
        impact_flash_offset::ImpactFlashOffset,
        impact_v2::{ImpactChroma, ImpactChromaDirection},
        model::Media,
        timeline::AudioClip,
        track_locks::Lane,
    };

    const PULSE: u64 = 27;

    fn fixture(fps: u32, with_a1: bool) -> Result<(Timeline, u64)> {
        let root = std::env::temp_dir().join("kadrs-branches-impact-x-pure-never-opened");
        let mut cut = Timeline::default();
        cut.base.width = 640;
        cut.base.height = 360;
        cut.base.fps = fps;
        let clip_id = cut.append_video(Media {
            path: root.join("original.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        if with_a1 {
            let audio_id = cut.fresh_id()?;
            cut.audio.push(AudioClip {
                id: audio_id,
                path: root.join("A1.wav"),
                source_duration_ms: 1_000,
                in_ms: 125,
                out_ms: 725,
                start_ms: 125,
                gain: 0.75,
                track: 0,
            });
        }
        let first = ImpactPulse {
            id: PULSE,
            peak_sample: 24_000,
            attack_samples: 1_000,
            hold_samples: 4_000,
            decay_samples: 3_600,
            intensity: 1.0,
            flash: 0.2,
            duck: 0.3,
        };
        let spare = ImpactPulse {
            id: PULSE + 1,
            peak_sample: 72_000,
            ..first
        };
        cut.set_impact_state_with_offsets(
            vec![first, spare],
            [(
                PULSE,
                ImpactChroma {
                    amount: 3,
                    direction: ImpactChromaDirection::Right,
                    offset_samples: 40,
                },
            )]
            .into(),
            [(PULSE, ImpactDuckOffset::new(-63)?)].into(),
            [(PULSE, ImpactFlashOffset::new(19)?)].into(),
        )?;
        cut.set_impact_x_displacement(Some(ImpactXDisplacement::new(PULSE, 40)?))?;
        Ok((cut, clip_id))
    }

    fn amount(t: &Timeline, value: i16) -> Result<Timeline> {
        let mut copy = t.clone();
        let pulse_id = t
            .impact_x_displacement
            .context("fixture has no X")?
            .pulse_id();
        copy.set_impact_x_displacement(Some(ImpactXDisplacement::new(pulse_id, value)?))?;
        Ok(copy)
    }

    #[test]
    fn exact_field_and_all_choices_across_24_60_120() -> Result<()> {
        for fps in [24, 60, 120] {
            let (seed, id) = fixture(fps, fps != 24)?;
            impact_x_target(&seed, id)?;
            for parent_value in [-100, 19, 100] {
                for current_value in [-100, 19, 100] {
                    for incoming_value in [-100, 19, 100] {
                        let base = amount(&seed, parent_value)?;
                        let current = amount(&seed, current_value)?;
                        let incoming = amount(&seed, incoming_value)?;
                        ImpactXReview::validate_child(&base, &current, id)?;
                        ImpactXReview::validate_child(&base, &incoming, id)?;
                        let review = ImpactXReview::new(&base, &current, &incoming, id)?;
                        assert_eq!(review, review.clone());
                        assert_eq!(
                            (review.clip_id(), review.pulse_id(), review.fps()),
                            (id, PULSE, fps)
                        );
                        assert_eq!(
                            review.values(),
                            [parent_value, current_value, incoming_value]
                        );
                        assert_eq!(
                            review.source_path(),
                            seed.base.clips[0].media.path.as_path()
                        );
                        assert_eq!(
                            review.audio_path(),
                            seed.audio.first().map(|a| a.path.as_path())
                        );
                        let can_take =
                            current_value == parent_value && incoming_value != parent_value;
                        assert_eq!(review.can_take(), can_take);
                        let unchanged = serde_json::to_vec(&current)?;
                        assert!(review
                            .stage(&current, ImpactXChoice::KeepCurrent)?
                            .is_none());
                        let take = review.stage(&current, ImpactXChoice::TakeIncoming);
                        if can_take {
                            let next = take?.context("expected detached incoming candidate")?;
                            assert_eq!(next.project_schema_version(), IMPACT_X_PROJECT_VERSION);
                            assert_eq!(serde_json::to_vec(&next)?, serde_json::to_vec(&incoming)?);
                            assert_eq!(next.audio, current.audio);
                            assert_eq!(next.impact_chroma, current.impact_chroma);
                            assert_eq!(next.impact_duck_offsets, current.impact_duck_offsets);
                            assert_eq!(next.impact_flash_offsets, current.impact_flash_offsets);
                        } else {
                            assert!(take.is_err(), "unauthorized explicit Take");
                        }
                        assert_eq!(serde_json::to_vec(&current)?, unchanged);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn an_extra_property_or_a_new_x_owner_is_never_normalized_away() -> Result<()> {
        let (base, id) = fixture(60, true)?;
        let good = amount(&base, -60)?;
        ImpactXReview::validate_child(&base, &good, id)?;
        for mutation in [
            (|t: &mut Timeline| t.impact_pulses[0].peak_sample += 1) as fn(&mut Timeline),
            |t| t.impact_pulses[0].attack_samples += 1,
            |t| t.impact_pulses[0].hold_samples += 1,
            |t| t.impact_pulses[0].decay_samples += 1,
            |t| t.impact_pulses[0].intensity = 0.9,
            |t| t.impact_pulses[0].duck = 0.5,
            |t| t.impact_pulses[0].flash = 0.5,
            |t| t.impact_chroma.get_mut(&PULSE).unwrap().direction = ImpactChromaDirection::Left,
            |t| {
                t.impact_duck_offsets
                    .insert(PULSE, ImpactDuckOffset::new(10).unwrap());
            },
            |t| {
                t.impact_flash_offsets
                    .insert(PULSE, ImpactFlashOffset::new(95).unwrap());
            },
            |t| t.audio[0].gain = 0.25,
            |t| t.audio[0].start_ms += 1,
            |t| t.base.clips[0].volume = 0.875,
            |t| t.base.clips[0].media.has_audio = false,
            |t| t.base.clips[0].media.path.set_file_name("other.mp4"),
            |t| t.audio[0].path.set_file_name("other.wav"),
            |t| t.base.fps = 120,
            |t| t.captions_visible = !t.captions_visible,
            |t| t.impact_x_displacement = Some(ImpactXDisplacement::new(PULSE + 1, -60).unwrap()),
        ] {
            let mut other = good.clone();
            mutation(&mut other);
            other.validate()?; // these are real valid second changes, not malformed fixtures
            assert!(ImpactXReview::validate_child(&base, &other, id).is_err());
            assert!(ImpactXReview::new(&base, &base, &other, id).is_err());
            assert!(ImpactXReview::new(&base, &other, &good, id).is_err());
        }
        assert!(impact_x_target(&base, id + 1).is_err());
        let mut cleared = good.clone();
        cleared.set_impact_x_displacement(None)?;
        assert!(ImpactXReview::validate_child(&base, &cleared, id).is_err());
        assert!(ImpactXReview::validate_child(&cleared, &good, id).is_err());
        Ok(())
    }

    #[test]
    fn current_is_rechecked_for_keep_exact_bytes_and_raw_locators() -> Result<()> {
        let (mut base, id) = fixture(120, true)?;
        base.audio[0].gain = 0.0;
        let current = base.clone();
        let incoming = amount(&base, -60)?;
        let review = ImpactXReview::new(&base, &current, &incoming, id)?;
        let mut signed_zero = current.clone();
        signed_zero.audio[0].gain = -0.0;
        assert_eq!(signed_zero, current);
        assert_ne!(
            serde_json::to_vec(&signed_zero)?,
            serde_json::to_vec(&current)?
        );
        assert!(ImpactXReview::validate_child(&current, &signed_zero, id).is_err());
        for choice in [ImpactXChoice::KeepCurrent, ImpactXChoice::TakeIncoming] {
            assert!(review.stage(&signed_zero, choice).is_err());
        }
        let mut second_change = current.clone();
        second_change.impact_pulses[0].peak_sample += 1;
        assert!(review
            .stage(&second_change, ImpactXChoice::KeepCurrent)
            .is_err());
        #[cfg(unix)]
        for audio in [false, true] {
            let mut raw = current.clone();
            let path = if audio {
                &mut raw.audio[0].path
            } else {
                &mut raw.base.clips[0].media.path
            };
            let parent = path.parent().unwrap().display();
            let name = path.file_name().unwrap().to_string_lossy();
            *path = PathBuf::from(format!("{parent}/./{name}"));
            assert_eq!(raw, current);
            assert!(impact_x_target(&raw, id).is_err());
            assert!(review.stage(&raw, ImpactXChoice::KeepCurrent).is_err());
        }
        assert!(review
            .stage(&current, ImpactXChoice::KeepCurrent)?
            .is_none());
        Ok(())
    }

    #[test]
    fn locks_and_dormant_are_not_take_permissions() -> Result<()> {
        let (base, id) = fixture(60, true)?;
        let child = amount(&base, -60)?;
        for lane in [Lane::V1, Lane::Video(0)] {
            let mut locked = child.clone();
            locked.set_edit_lock(lane, true)?;
            locked.validate()?;
            assert!(impact_x_target(&locked, id).is_err());
            assert!(ImpactXReview::new(&locked, &locked, &locked, id).is_err());
            assert!(ImpactXReview::validate_child(&base, &locked, id).is_err());
        }
        let mut audio_locked = base.clone();
        audio_locked.set_edit_lock(Lane::Audio(0), true)?;
        audio_locked.set_sync_lock(0, true)?;
        let incoming = amount(&audio_locked, -95)?;
        let review = ImpactXReview::new(&audio_locked, &audio_locked, &incoming, id)?;
        assert!(review.can_take());
        assert_eq!(
            review.stage(&audio_locked, ImpactXChoice::TakeIncoming)?,
            Some(incoming)
        );
        for past_end in [false, true] {
            let mut dormant = base.clone();
            let mut pulses = dormant.impact_pulses.clone();
            if past_end {
                pulses[0].peak_sample = dormant.impact_canvas_end_sample();
            } else {
                pulses[0].intensity = 0.0;
            }
            dormant.set_impact_pulses(pulses)?;
            dormant.validate()?;
            assert!(dormant.impact_x_pulse().is_none());
            let incoming = amount(&dormant, -100)?;
            let review = ImpactXReview::new(&dormant, &dormant, &incoming, id)?;
            assert!(!review.can_take());
            assert!(review
                .stage(&dormant, ImpactXChoice::KeepCurrent)?
                .is_none());
            assert!(review.stage(&dormant, ImpactXChoice::TakeIncoming).is_err());
        }
        Ok(())
    }

    #[test]
    fn seal_budget_is_hard_and_does_not_allocate_timeline_bytes() -> Result<()> {
        let mut sink = BoundedDigest {
            bytes: MAX_SNAPSHOT_BYTES - 1,
            hash: Sha256::new(),
        };
        sink.write_all(b"1")?;
        assert_eq!(sink.bytes, MAX_SNAPSHOT_BYTES);
        assert!(sink.write_all(b"2").is_err());
        assert_eq!(sink.bytes, MAX_SNAPSHOT_BYTES);
        sink.bytes = usize::MAX;
        assert!(sink.write_all(b"3").is_err());
        assert_eq!(sink.bytes, usize::MAX);
        Ok(())
    }
}
