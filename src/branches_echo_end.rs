//! Pure one-field review for the endpoint of an installed Frame Echo ramp.
//! This does not resolve source paths or prove saved sibling ancestry.
//! BranchStore owns those revision checks and the separate media witness.

use crate::{
    catalog_assets::Sha256,
    model::Media,
    temporal_brush::TemporalMode,
    timeline::Timeline,
    track_locks::{authorize_edit, Lane},
};
use anyhow::{ensure, Context, Result};
use std::{
    fmt,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
const RAMP_PROJECT_VERSION: u32 = 54;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EchoEndChoice {
    KeepCurrent,
    TakeIncoming,
}

/// Exact model-only review of three snapshots. It retains bounded seals
/// and one source locator, not a copy of each full timeline.
#[derive(Clone, PartialEq, Eq)]
pub struct EchoEndReview {
    clip_id: u64,
    stroke_id: u64,
    fps: u32,
    values: [u16; 3],
    source: Arc<Path>,
    seals: [Seal; 3],
}

impl fmt::Debug for EchoEndReview {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("EchoEndReview")
            .field("clip_id", &self.clip_id)
            .field("stroke_id", &self.stroke_id)
            .field("fps", &self.fps)
            .field("values", &self.values)
            .finish_non_exhaustive()
    }
}

impl EchoEndReview {
    /// A child without an end-key delta is allowed to explicitly capture
    /// Current. This only proves the model comparison, not parentage.
    pub fn validate_child(base: &Timeline, child: &Timeline, clip_id: u64) -> Result<()> {
        let base_seal = snapshot_seal(base)?;
        let child_seal = snapshot_seal(child)?;
        let before = eligible(base, clip_id).context("Общий предок Frame Echo не подходит")?;
        let after = eligible(child, clip_id).context("Дочерняя ветка Frame Echo не подходит")?;
        same_except_end(base, &base_seal, before, child, &child_seal, after, clip_id)
    }

    pub fn new(
        base: &Timeline,
        current: &Timeline,
        incoming: &Timeline,
        clip_id: u64,
    ) -> Result<Self> {
        // Bound all three inputs before validation or any normalization clone.
        let seals = [
            snapshot_seal(base)?,
            snapshot_seal(current)?,
            snapshot_seal(incoming)?,
        ];
        let before = eligible(base, clip_id).context("Общий предок Frame Echo не подходит")?;
        let here = eligible(current, clip_id).context("Текущая ветка Frame Echo не подходит")?;
        let there = eligible(incoming, clip_id).context("Входящая ветка Frame Echo не подходит")?;
        same_except_end(base, &seals[0], before, current, &seals[1], here, clip_id)
            .context("Текущая ветка изменила не только конечный ключ Frame Echo")?;
        same_except_end(base, &seals[0], before, incoming, &seals[2], there, clip_id)
            .context("Входящая ветка изменила не только конечный ключ Frame Echo")?;
        Ok(Self {
            clip_id,
            stroke_id: before.stroke_id,
            fps: before.fps,
            values: [before.end, here.end, there.end],
            source: Arc::from(before.media.path.as_path()),
            seals,
        })
    }

    pub fn clip_id(&self) -> u64 {
        self.clip_id
    }

    pub fn stroke_id(&self) -> u64 {
        self.stroke_id
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Common base, explicitly reviewed Current and Incoming, in that order.
    pub fn values(&self) -> [u16; 3] {
        self.values
    }

    pub fn source_path(&self) -> &Path {
        &self.source
    }

    pub fn can_take(&self) -> bool {
        let [base, current, incoming] = self.values;
        current == base && incoming != base
    }

    /// Recheck live Current before any outcome, including a no-op. On Take,
    /// return a detached clone matching Incoming, never mutate live data.
    pub fn stage(&self, current: &Timeline, choice: EchoEndChoice) -> Result<Option<Timeline>> {
        ensure!(
            snapshot_seal(current)? == self.seals[1],
            "Текущий таймлайн изменился после просмотра Frame Echo; проверьте ветки заново"
        );
        let here = eligible(current, self.clip_id)?;
        ensure!(
            here.fps == self.fps
                && here.stroke_id == self.stroke_id
                && here.end == self.values[1]
                && here.media.path.as_os_str() == self.source_path().as_os_str(),
            "Текущий мазок Frame Echo больше не совпадает с просмотренным"
        );
        let [base, here, incoming] = self.values;
        if choice == EchoEndChoice::KeepCurrent || here == incoming {
            return Ok(None);
        }
        ensure!(
            incoming != base,
            "Во входящей ветке нет изменения конечного ключа Frame Echo; текущий ключ сохранён"
        );
        ensure!(
            self.can_take(),
            "Конфликт конечного ключа Frame Echo: обе ветки изменили его по-разному; сохраните текущую"
        );

        let mut candidate = current.clone();
        write_end(&mut candidate, self.clip_id, self.stroke_id, incoming)?;
        candidate.validate()?;
        authorize_edit(current, &candidate)?;
        ensure!(
            snapshot_seal(&candidate)? == self.seals[2],
            "Перенос конечного ключа Frame Echo не восстановил точный входящий таймлайн"
        );
        Ok(Some(candidate))
    }
}

/// Pure authoring check before asking a worker to read one named original.
pub fn echo_end_target(timeline: &Timeline, clip_id: u64) -> Result<()> {
    snapshot_seal(timeline)?;
    eligible(timeline, clip_id).map(|_| ())
}

#[derive(Clone, Copy)]
struct Eligible<'a> {
    stroke_id: u64,
    fps: u32,
    end: u16,
    media: &'a Media,
}

fn eligible(t: &Timeline, clip_id: u64) -> Result<Eligible<'_>> {
    let [clip] = t.base.clips.as_slice() else {
        anyhow::bail!("Перенос ключа Frame Echo требует ровно один клип V1");
    };
    let fps = t.base.fps;
    ensure!(
        clip_id != 0
            && clip.id == clip_id
            && t.native_v1.is_none()
            && matches!(fps, 24 | 60 | 120)
            && t.temporal_enabled(clip_id),
        "Выберите единственный обычный клип V1 1× при 24, 60 или 120 кадрах/с"
    );
    ensure!(
        !t.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед переносом конечного ключа Frame Echo"
    );
    let [stroke] = t.temporal_strokes_for(clip_id) else {
        anyhow::bail!("На выбранном клипе нужен единственный установленный мазок Frame Echo");
    };
    let TemporalMode::FrameEcho {
        fps: stroke_fps,
        mix_end_permille: Some(end),
        ..
    } = stroke.mode
    else {
        anyhow::bail!("В обеих ветках и общем предке уже нужна линейная примесь Frame Echo");
    };
    ensure!(
        stroke_fps == fps
            && stroke.strength > 0.0
            && t.project_schema_version() == RAMP_PROJECT_VERSION,
        "Нужен активный мазок Frame Echo v54 с исходной кадровой сеткой"
    );
    ensure!(
        direct_local(&clip.media.path),
        "Для переноса ключа Frame Echo нужен однозначный абсолютный путь к локальному оригиналу"
    );
    // The existing active renderer has these shared-color restrictions.
    // Keep them as a pure early refusal; do not open unrelated sources.
    ensure!(
        t.gap_before(clip_id) == 0
            && t.transitions.is_empty()
            && t.scene_clips.is_empty()
            && t.track_matte.is_none()
            && !t.composite_overlays().iter().any(|overlay| {
                overlay.opacity > 0.0
                    || t.visual_fx.get(&overlay.id).is_some_and(|fx| !fx.keys.is_empty())
            }),
        "Активное Frame Echo требует V1 без начального зазора, переходов и других видимых видеослоёв"
    );
    // Timeline::validate includes the ordinary Echo validator: exact
    // authored clip/brush bounds, donor existence, masks and work budget.
    t.validate()
        .context("Исходный таймлайн Frame Echo недопустим")?;
    Ok(Eligible {
        stroke_id: stroke.id,
        fps,
        end,
        media: &clip.media,
    })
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
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
    {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    !raw.starts_with("//")
}

fn same_except_end(
    base: &Timeline,
    base_seal: &Seal,
    before: Eligible<'_>,
    child: &Timeline,
    child_seal: &Seal,
    after: Eligible<'_>,
    clip_id: u64,
) -> Result<()> {
    ensure!(
        before.stroke_id == after.stroke_id
            && before.fps == after.fps
            && before.media == after.media
            && before.media.path.as_os_str() == after.media.path.as_os_str(),
        "Ветка изменила ID мазка, кадровую сетку или исходник Frame Echo"
    );
    let identical = if before.end == after.end {
        base == child && base_seal == child_seal
    } else {
        let mut normalized = child.clone();
        write_end(&mut normalized, clip_id, before.stroke_id, before.end)?;
        &normalized == base && &snapshot_seal(&normalized)? == base_seal
    };
    ensure!(
        identical,
        "Допустимо изменение только конечного ключа; окно, начало, маска и все остальные данные проекта должны совпадать"
    );
    if before.end != after.end {
        // Preserve the actual editing policy, including audio SYNC gates
        // that are not reasons to refuse an unchanged snapshot.
        authorize_edit(base, child)?;
    }
    Ok(())
}

fn write_end(t: &mut Timeline, clip_id: u64, stroke_id: u64, value: u16) -> Result<()> {
    let strokes = t
        .temporal_strokes
        .get_mut(&clip_id)
        .context("Мазок Frame Echo не найден")?;
    let [stroke] = strokes.as_mut_slice() else {
        anyhow::bail!("Мазок Frame Echo перестал быть единственным на клипе V1");
    };
    ensure!(stroke.id == stroke_id, "Мазок Frame Echo изменил ID");
    let TemporalMode::FrameEcho {
        mix_end_permille: Some(last),
        ..
    } = &mut stroke.mode
    else {
        anyhow::bail!("У мазка больше нет конечного ключа линейной примеси Frame Echo");
    };
    *last = value;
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
            .ok_or_else(|| io::Error::other("Снимок Frame Echo превышает лимит 16 МиБ"))?;
        self.hash.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Exact canonical typed serialization, streamed under a fixed cap. The
/// seal distinguishes raw paths/signed zero without storing timeline bytes.
/// It does not record historical contents of any media file.
fn snapshot_seal(t: &Timeline) -> Result<Seal> {
    let mut out = BoundedDigest {
        bytes: 0,
        hash: Sha256::new(),
    };
    out.hash.update(b"kadrs.branches.echo-end.snapshot.v1\0");
    serde_json::to_writer(&mut out, t)
        .context("Не удалось проверить ограниченный снимок Frame Echo")?;
    Ok(Seal {
        bytes: out.bytes,
        sha256: out.hash.finish_hex(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        retime::Retime,
        temporal_brush::{frame_echo_frame_shadow_with_ramp, BrushPoint, TemporalStroke},
        timeline::AudioClip,
    };

    const STROKE: u64 = 10;
    const START: u16 = 250;

    fn fixture(fps: u32) -> Result<(Timeline, u64)> {
        let root = std::env::temp_dir().join("kadrs-echo-end-pure-never-opened");
        let mut cut = Timeline::default();
        cut.base.width = 96;
        cut.base.height = 64;
        cut.base.fps = fps;
        let clip_id = cut.append_video(Media {
            path: root.join("original.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        cut.trim_video(0, 250, 1_250)?;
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
        let input = u64::from(fps) / 4;
        let (start_frame, end_frame, delay_frames) = (input + 2, input + 7, 2);
        let (start_ms, end_ms) = frame_echo_frame_shadow_with_ramp(
            fps,
            start_frame,
            end_frame,
            delay_frames,
            START,
            Some(1000),
        )?;
        cut.set_temporal_strokes(
            clip_id,
            vec![TemporalStroke {
                id: STROKE,
                start_ms,
                end_ms,
                mode: TemporalMode::FrameEcho {
                    fps,
                    start_frame,
                    end_frame,
                    delay_frames,
                    mix_permille: START,
                    mix_end_permille: Some(1000),
                },
                points: vec![BrushPoint { x: 0.0, y: 0.625 }],
                radius: 0.15,
                feather: 0.375,
                strength: 0.75,
            }],
        )?;
        cut.validate()?;
        assert_eq!(cut.project_schema_version(), RAMP_PROJECT_VERSION);
        Ok((cut, clip_id))
    }

    fn with_endpoint(t: &Timeline, clip_id: u64, last: u16) -> Result<Timeline> {
        let mut copy = t.clone();
        let mut after = copy.temporal_strokes_for(clip_id).to_vec();
        let TemporalMode::FrameEcho {
            mix_end_permille, ..
        } = &mut after[0].mode
        else {
            panic!("expected installed Frame Echo");
        };
        *mix_end_permille = Some(last);
        copy.set_temporal_strokes(clip_id, after)?;
        Ok(copy)
    }

    #[test]
    fn exact_single_edit_and_all_take_keep_conflict_cases_at_real_program_rates() -> Result<()> {
        for fps in [24, 60, 120] {
            let (seed, id) = fixture(fps)?;
            echo_end_target(&seed, id)?;
            for parent_value in [0, 300, 1000] {
                for current_value in [0, 300, 1000] {
                    for incoming_value in [0, 300, 1000] {
                        let base = with_endpoint(&seed, id, parent_value)?;
                        let current = with_endpoint(&seed, id, current_value)?;
                        let incoming = with_endpoint(&seed, id, incoming_value)?;
                        EchoEndReview::validate_child(&base, &current, id)?;
                        EchoEndReview::validate_child(&base, &incoming, id)?;
                        let review = EchoEndReview::new(&base, &current, &incoming, id)?;
                        assert_eq!(review, review.clone());
                        assert_eq!(
                            (review.clip_id(), review.stroke_id(), review.fps()),
                            (id, STROKE, fps)
                        );
                        assert_eq!(
                            review.values(),
                            [parent_value, current_value, incoming_value]
                        );
                        assert_eq!(
                            review.source_path().as_os_str(),
                            seed.base.clips[0].media.path.as_os_str()
                        );
                        assert_eq!(
                            review.can_take(),
                            current_value == parent_value && incoming_value != parent_value
                        );
                        let current_wire = serde_json::to_vec(&current)?;
                        assert!(review
                            .stage(&current, EchoEndChoice::KeepCurrent)?
                            .is_none());
                        let take = review.stage(&current, EchoEndChoice::TakeIncoming);
                        if current_value == incoming_value {
                            assert!(take?.is_none());
                        } else if review.can_take() {
                            let adopted =
                                take?.expect("safe Take must return the detached candidate");
                            assert_eq!(adopted.project_schema_version(), RAMP_PROJECT_VERSION);
                            assert_eq!(adopted, incoming);
                            assert_eq!(
                                serde_json::to_vec(&adopted)?,
                                serde_json::to_vec(&incoming)?
                            );
                            assert_eq!(adopted.audio, current.audio);
                        } else {
                            let error = take.unwrap_err().to_string();
                            if incoming_value == parent_value {
                                assert!(error.contains("нет изменения"), "{error}");
                            } else {
                                assert!(error.contains("Конфликт"), "{error}");
                            }
                        }
                        assert_eq!(serde_json::to_vec(&current)?, current_wire);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn second_changes_and_raw_aliases_cannot_be_normalized_away() -> Result<()> {
        let (base, id) = fixture(120)?;
        let good = with_endpoint(&base, id, 300)?;
        let expect_refusal = |bad: &Timeline| {
            assert!(EchoEndReview::validate_child(&base, bad, id).is_err());
            assert!(EchoEndReview::new(&base, &base, bad, id).is_err());
        };

        let mut bad = good.clone();
        if let TemporalMode::FrameEcho { mix_permille, .. } =
            &mut bad.temporal_strokes.get_mut(&id).unwrap()[0].mode
        {
            *mix_permille = 111;
        }
        bad.validate()?;
        expect_refusal(&bad);

        let mut bad = good.clone();
        if let TemporalMode::FrameEcho { delay_frames, .. } =
            &mut bad.temporal_strokes.get_mut(&id).unwrap()[0].mode
        {
            *delay_frames = 1;
        }
        bad.validate()?;
        expect_refusal(&bad);

        let mut bad = good.clone();
        let stroke = &mut bad.temporal_strokes.get_mut(&id).unwrap()[0];
        stroke.id += 1;
        bad.validate()?;
        expect_refusal(&bad);

        let mut bad = good.clone();
        bad.temporal_strokes.get_mut(&id).unwrap()[0].feather = 0.25;
        bad.validate()?;
        expect_refusal(&bad);

        let mut bad = good.clone();
        bad.temporal_strokes.get_mut(&id).unwrap()[0].points[0].x = -0.0;
        assert_eq!(good, bad, "the typed comparison cannot detect signed zero");
        assert_ne!(serde_json::to_vec(&good)?, serde_json::to_vec(&bad)?);
        expect_refusal(&bad);

        let mut bad = good.clone();
        bad.audio[0].gain = 0.5;
        bad.validate()?;
        expect_refusal(&bad);

        let mut bad = good.clone();
        let a1 = &mut bad.audio[0].path;
        *a1 = a1.parent().unwrap().join(".").join("A1.wav");
        assert_ne!(good.audio[0].path.as_os_str(), a1.as_os_str());
        assert_eq!(good, bad, "the typed comparison normalizes a path spelling");
        expect_refusal(&bad);

        let mut bad = good.clone();
        let media = &mut bad.base.clips[0].media;
        media.path = media.path.parent().unwrap().join(".").join("original.mp4");
        assert_eq!(
            good, bad,
            "same normalized path is not a valid unchanged locator"
        );
        expect_refusal(&bad);

        let mut bad = good;
        bad.base.clips[0].media.duration_ms += 1;
        bad.validate()?;
        expect_refusal(&bad);
        Ok(())
    }

    #[test]
    fn noops_check_live_state_and_ineligible_legacy_or_locked_targets_refuse() -> Result<()> {
        let (base, id) = fixture(24)?;
        let incoming = with_endpoint(&base, id, 300)?;
        let review = EchoEndReview::new(&base, &base, &incoming, id)?;
        let same = EchoEndReview::new(&base, &incoming, &incoming, id)?;
        let take = EchoEndChoice::TakeIncoming;
        let keep = EchoEndChoice::KeepCurrent;

        // Both Take and Keep must recheck Current, including an already-equal
        // reviewed pair and changes outside Frame Echo.
        let mut stale = base.clone();
        stale.audio[0].start_ms += 1;
        for choice in [take, keep] {
            assert!(review.stage(&stale, choice).is_err());
            assert!(same.stage(&base, choice).is_err());
        }

        let mut static_echo = base.clone();
        let TemporalMode::FrameEcho {
            mix_end_permille, ..
        } = &mut static_echo.temporal_strokes.get_mut(&id).unwrap()[0].mode
        else {
            unreachable!();
        };
        *mix_end_permille = None;
        static_echo.validate()?;
        assert_eq!(static_echo.project_schema_version(), 52);
        assert!(echo_end_target(&static_echo, id).is_err());
        assert!(EchoEndReview::new(&static_echo, &base, &incoming, id).is_err());
        assert!(EchoEndReview::new(&base, &base, &static_echo, id).is_err());

        let mut dormant = base.clone();
        dormant.temporal_strokes.get_mut(&id).unwrap()[0].strength = 0.0;
        assert!(echo_end_target(&dormant, id).is_err());
        assert!(echo_end_target(&base, id + 20).is_err());

        let mut retimed = base.clone();
        retimed
            .primary_retimes
            .insert(id, Retime::Reverse { speed: 1.0 });
        assert!(echo_end_target(&retimed, id).is_err());

        let mut locked = base.clone();
        locked.set_edit_lock(Lane::V1, true)?;
        assert!(echo_end_target(&locked, id).is_err());
        assert!(review.stage(&locked, keep).is_err());

        let mut sync = base.clone();
        sync.set_sync_lock(0, true)?;
        assert!(EchoEndReview::new(&sync, &sync, &sync, id)?
            .stage(&sync, keep)?
            .is_none());
        let mut unauthorized = sync.clone();
        write_end(&mut unauthorized, id, STROKE, 300)?;
        assert!(EchoEndReview::validate_child(&sync, &unauthorized, id).is_err());

        let mut multi = base;
        let mut extra = multi.base.clips[0].clone();
        extra.id = multi.fresh_id()?;
        multi.base.clips.push(extra);
        assert!(echo_end_target(&multi, id).is_err());
        Ok(())
    }

    #[test]
    fn serialization_cap_refuses_an_extra_byte_before_hashing_it() -> Result<()> {
        let mut out = BoundedDigest {
            bytes: MAX_SNAPSHOT_BYTES - 1,
            hash: Sha256::new(),
        };
        assert_eq!(out.write(b"ab").unwrap_err().kind(), io::ErrorKind::Other);
        assert_eq!(out.bytes, MAX_SNAPSHOT_BYTES - 1);
        assert_eq!(out.write(b"a")?, 1);
        assert_eq!(out.bytes, MAX_SNAPSHOT_BYTES);
        assert!(out.write(b"b").is_err());
        let mut expected = Sha256::new();
        expected.update(b"a");
        assert_eq!(out.hash.finish_hex(), expected.finish_hex());
        Ok(())
    }
}
