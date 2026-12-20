//! Exact three-point Overwrite on an already opted-in Native V1 sequence.
//! Includes a two-angle placement with a separately authored locked A1.
//! No filesystem edits and no approximation through the legacy MS shadow.

use crate::{
    catalog_assets::Sha256,
    model::{Clip, Media},
    native_v1::{NativeClip, NativeSpan, MAX_NATIVE_CLIPS},
    three_point_source::SourceProof,
    timeline::{Timeline, TrackKind},
    track_locks::{authorize_edit, Lane},
};
use anyhow::{ensure, Context, Result};
use std::{
    io::{self, Write},
    ops::Range,
};

const MAX_SCOPE_BYTES: usize = 16 * 1024 * 1024;
const A1_TRACK: u8 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Ordinary(u64),
    Angle {
        program_anchor: u64,
        source_anchor: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverwritePlan {
    fps: u32,
    target_id: u64,
    target_media: Media,
    incoming_media: Media,
    incoming: Range<u64>,
    program: Range<u64>,
    placement: Placement,
    target_program: Range<u64>,
    target_source_out: u64,
    outcome: OverwriteOutcome,
    // Snapshot the authored state, including unrelated independent lanes,
    // without retaining a second giant project in a review window.
    scope_sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverwriteOutcome {
    pub left_id: u64,
    pub replacement_id: u64,
    pub right_id: u64,
}

impl OverwritePlan {
    pub fn new(
        cut: &Timeline,
        target: u64,
        media: &Media,
        source_in: u64,
        source_out: u64,
        program_in: u64,
    ) -> Result<Self> {
        Self::prepare(
            cut,
            target,
            media,
            source_in,
            source_out,
            Placement::Ordinary(program_in),
        )
        .map(|(plan, _)| plan)
    }

    /// Place one B window at the offset implied by a separate A/B anchor
    /// pair. The locked original A1 is not cut or switched with the picture.
    pub fn new_angle(
        cut: &Timeline,
        target: u64,
        media: &Media,
        program_anchor: u64,
        source_anchor: u64,
        source_in: u64,
        source_out: u64,
    ) -> Result<Self> {
        Self::prepare(
            cut,
            target,
            media,
            source_in,
            source_out,
            Placement::Angle {
                program_anchor,
                source_anchor,
            },
        )
        .map(|(plan, _)| plan)
    }

    /// Explicit (Program A, Source B) physical frame ordinals, not an
    /// edited range start and not a claim that the footage was auto-synced.
    pub fn angle_anchors(&self) -> Option<(u64, u64)> {
        match self.placement {
            Placement::Ordinary(_) => None,
            Placement::Angle {
                program_anchor,
                source_anchor,
            } => Some((program_anchor, source_anchor)),
        }
    }

    pub const fn fps(&self) -> u32 {
        self.fps
    }

    pub fn target_media(&self) -> &Media {
        &self.target_media
    }

    pub fn incoming_media(&self) -> &Media {
        &self.incoming_media
    }

    pub fn source_range(&self) -> Range<u64> {
        self.incoming.clone()
    }

    pub fn program_range(&self) -> Range<u64> {
        self.program.clone()
    }

    /// The original containing clip's whole Program interval, on the same
    /// integer timeline grid as program_range.
    pub fn target_range(&self) -> Range<u64> {
        self.target_program.clone()
    }

    /// Re-stage from the current authored snapshot and revalidate both
    /// actual videos before the one swap. The GUI independently guards the
    /// review session, the current selection and the displayed cursor.
    pub fn apply(
        &self,
        cut: &mut Timeline,
        incoming: &SourceProof,
        target: &SourceProof,
    ) -> Result<OverwriteOutcome> {
        let (fresh, candidate) = Self::prepare(
            cut,
            self.target_id,
            &self.incoming_media,
            self.incoming.start,
            self.incoming.end,
            self.placement,
        )
        .context("Таймлайн изменился или больше не допускает Overwrite; проверьте точки заново")?;
        ensure!(
            fresh == *self,
            "Таймлайн изменился после проверки Overwrite; проверьте точки заново"
        );
        ensure!(
            incoming.fps() == self.fps && target.fps() == self.fps,
            "Свидетельства исходников не совпадают с текущей частотой Program"
        );
        ensure!(
            self.incoming.end <= incoming.frame_count()
                && self.target_source_out <= target.frame_count(),
            "Для Overwrite не доказаны все требуемые кадры исходников"
        );
        if let Some((_, source_anchor)) = self.angle_anchors() {
            ensure!(
                source_anchor < incoming.frame_count(),
                "Опорный кадр B вне подтверждённого физического диапазона исходника"
            );
        }
        incoming.revalidate(&self.incoming_media)?;
        target.revalidate(&self.target_media)?;
        ensure!(
            !incoming.same_file(target)?,
            "Для Overwrite нужен другой исходный файл, а не ссылка на исходник цели"
        );
        incoming.revalidate(&self.incoming_media)?;
        target.revalidate(&self.target_media)?;
        *cut = candidate;
        Ok(self.outcome)
    }

    fn prepare(
        cut: &Timeline,
        target: u64,
        media: &Media,
        source_in: u64,
        source_out: u64,
        placement: Placement,
    ) -> Result<(Self, Timeline)> {
        let native = cut
            .native_v1
            .as_ref()
            .context("Сначала включите точную кадровую сетку Native V1")?;
        let fps = cut.base.fps;
        ensure!(
            matches!(fps, 24 | 60 | 120) && native.fps == fps,
            "Overwrite поддерживает только общий Native V1 и Program 24, 60 или 120 кадров/с"
        );
        ensure!(
            !cut.track_locks.is_edit_locked(Lane::V1),
            "Снимите блокировку V1 перед Overwrite"
        );
        ensure!(
            cut.track_locks.audio_sync.is_empty(),
            "Снимите защиту синхронизации аудиодорожек перед Overwrite"
        );
        ensure!(
            cut.v1_sdr_lut.is_none(),
            "Этот Overwrite не поддерживает Native V1 с SDR LUT; сначала снимите привязку LUT"
        );
        ensure!(
            cut.detached_audio.is_empty(),
            "Верните отделённый исходный звук перед Overwrite"
        );
        ensure!(
            cut.transitions.is_empty()
                && cut.transition_projections.is_empty()
                && cut.transition_graphs.is_empty()
                && cut.motion_transitions.is_empty(),
            "Точный Overwrite в Native V1 не поддерживает переходы"
        );
        ensure!(
            cut.overlays.is_empty()
                && cut.titles.is_empty()
                && cut.captions.is_empty()
                && cut.scene_clips.is_empty()
                && cut.scenes3d.is_empty(),
            "Этот Overwrite поддерживает только V1 и независимые аудиодорожки: уберите наложения, титры, субтитры и 3D из копии проекта"
        );
        ensure!(
            cut.impact_pulses.is_empty() && cut.impact_chroma.is_empty(),
            "Для этого Overwrite уберите Impact из копии проекта"
        );
        cut.validate()
            .context("Исходный Native V1 не прошёл проверку")?;
        ensure!(
            native.clips.len().checked_add(2).is_some_and(|n| n <= MAX_NATIVE_CLIPS),
            "Overwrite требует двух дополнительных клипов; в Native V1 разрешено не больше {MAX_NATIVE_CLIPS}"
        );
        let before = native.spans()?;
        let index = before
            .iter()
            .position(|span| span.id == target)
            .context("Для Overwrite выберите существующий клип V1")?;
        let old = before[index];
        let target_clip = &cut.base.clips[index];

        ensure!(
            target_clip.blur_frames == 0
                && !cut.color_grades.contains_key(&target)
                && !cut.primary_retimes.contains_key(&target)
                && !cut.speed_curves.contains_key(&target)
                && !cut.temporal_strokes.contains_key(&target)
                && !cut.temporal_follows.contains_key(&target)
                && !cut.temporal_impacts.contains_key(&target)
                && !cut.motion_blurs.contains_key(&target)
                && !cut.motion_bindings.contains_key(&target)
                && !cut.visual_fx.contains_key(&target)
                && !cut.transform_fx.contains_key(&target),
            "Снимите эффекты и изменения скорости с выбранного клипа V1 перед Overwrite"
        );
        ensure!(
            local_media_path(media) && media.duration_ms > 0,
            "Для Overwrite выберите непустой локальный исходник MP4/MOV"
        );
        ensure!(
            media.path != target_clip.media.path,
            "Для Overwrite выберите другой исходный файл"
        );
        let length = source_out
            .checked_sub(source_in)
            .filter(|&n| n > 0)
            .context("Source OUT должен следовать за Source IN")?;
        ensure!(
            u128::from(source_out) * 1_000 <= u128::from(media.duration_ms) * u128::from(fps),
            "Source OUT находится за границей доступных кадров исходника"
        );
        let program_in = match placement {
            Placement::Ordinary(program_in) => program_in,
            Placement::Angle {
                program_anchor,
                source_anchor,
            } => {
                ensure!(
                    (old.start..old.end).contains(&program_anchor),
                    "Опорный кадр Program A должен находиться внутри выбранного клипа V1"
                );
                ensure!(
                    u128::from(source_anchor)
                        < u128::from(media.duration_ms) * u128::from(fps) / 1_000,
                    "Опорный кадр B вне доступного диапазона исходника"
                );
                // Perform the signed difference before narrowing. A negative
                // offset is allowed; a negative resulting Program start is not.
                u64::try_from(
                    i128::from(program_anchor) + i128::from(source_in) - i128::from(source_anchor),
                )
                .context("Две опоры помещают Source IN вне кадровой шкалы Program")?
            }
        };
        let program_out = program_in
            .checked_add(length)
            .context("Program OUT выходит за кадровую шкалу")?;
        ensure!(
            old.start < program_in && program_out < old.end,
            "Overwrite должен быть строго внутри выбранного клипа: оставьте хотя бы один кадр с каждой стороны"
        );
        let angle = matches!(placement, Placement::Angle { .. });
        if angle {
            require_angle_master(cut, target_clip, fps, program_in..program_out)?;
        }
        let cut_left = old
            .source_in
            .checked_add(program_in - old.start)
            .context("Левая граница исходника выходит за кадровую шкалу")?;
        let cut_right = cut_left
            .checked_add(length)
            .context("Правая граница исходника выходит за кадровую шкалу")?;

        let replacement_id = cut.fresh_id()?;
        let right_id = replacement_id
            .checked_add(1)
            .context("Недостаточно свободных ID для двух новых клипов")?;
        let outcome = OverwriteOutcome {
            left_id: target,
            replacement_id,
            right_id,
        };
        let mut next_clock = native.clone();
        let original_native = native.clips[index];
        next_clock.clips.splice(
            index..=index,
            [
                NativeClip {
                    source_out: cut_left,
                    ..original_native
                },
                NativeClip {
                    id: replacement_id,
                    gap: 0,
                    source_in,
                    source_out,
                },
                NativeClip {
                    id: right_id,
                    gap: 0,
                    source_in: cut_right,
                    source_out: old.source_out,
                },
            ],
        );
        // Includes the extra prefix needed to decode the right fragment
        // independently. Do not count only the retained frame lengths.
        let after = next_clock.spans().context(
            "Overwrite превышает бюджет исходных кадров Native V1 или нарушает кадровую шкалу",
        )?;
        ensure!(
            after[index]
                == NativeSpan {
                    id: target,
                    start: old.start,
                    end: program_in,
                    source_in: old.source_in,
                    source_out: cut_left,
                }
                && after[index + 1]
                    == NativeSpan {
                        id: replacement_id,
                        start: program_in,
                        end: program_out,
                        source_in,
                        source_out,
                    }
                && after[index + 2]
                    == NativeSpan {
                        id: right_id,
                        start: program_out,
                        end: old.end,
                        source_in: cut_right,
                        source_out: old.source_out,
                    }
                && before[..index] == after[..index]
                && before[index + 1..] == after[index + 3..],
            "Overwrite не сохранил точные внешние границы Native V1"
        );

        let scope_sha256 = scope_digest(cut)?;
        let replacement = Clip {
            id: replacement_id,
            media: media.clone(),
            // The common projection below assigns actual shadow trims.
            in_ms: 0,
            out_ms: media.duration_ms,
            blur_frames: 0,
            volume: if angle { 0.0 } else { 1.0 },
        };
        let right = Clip {
            id: right_id,
            ..target_clip.clone()
        };
        let mut candidate = cut.clone();
        candidate
            .base
            .clips
            .splice(index..=index, [target_clip.clone(), replacement, right]);
        next_clock
            .apply_projection(&mut candidate)
            .context("Не удалось отразить точный Overwrite в совместимой шкале проекта")?;
        candidate.native_v1 = Some(next_clock);
        // An explicitly stored zero on an existing ID is a valid legacy
        // shadow. Applying the common projection need not erase it here.
        for (&id, &gap) in &cut.v1_gaps {
            if gap == 0 {
                ensure!(
                    candidate.gap_before(id) == 0,
                    "Overwrite не сохранил исходный зазор V1"
                );
                candidate.v1_gaps.insert(id, 0);
            }
        }
        candidate.validate()?;
        authorize_edit(cut, &candidate)?;
        if angle {
            // Projection changes V1 only. Explicitly protect the raw
            // original, gain bits, placement, registry and edit lock.
            ensure!(
                candidate.audio == cut.audio
                    && candidate.audio[0].path.as_os_str() == cut.audio[0].path.as_os_str()
                    && candidate.audio[0].gain.to_bits() == cut.audio[0].gain.to_bits()
                    && candidate.audio_tracks == cut.audio_tracks
                    && candidate.track_locks == cut.track_locks
                    && candidate.base.clips[index + 1].volume == 0.0,
                "Смена ракурса изменила защищённый мастер A1 или включила звук B"
            );
        }
        ensure!(
            candidate.duration_ms() == cut.duration_ms()
                && candidate.base.clips[..index] == cut.base.clips[..index]
                && candidate.base.clips[index + 3..] == cut.base.clips[index + 1..],
            "Overwrite изменил соседний клип или длину Program"
        );

        Ok((
            Self {
                fps,
                target_id: target,
                target_media: target_clip.media.clone(),
                incoming_media: media.clone(),
                incoming: source_in..source_out,
                program: program_in..program_out,
                placement,
                target_program: old.start..old.end,
                target_source_out: old.source_out,
                outcome,
                scope_sha256,
            },
            candidate,
        ))
    }
}

fn require_angle_master(
    cut: &Timeline,
    target: &Clip,
    fps: u32,
    program: Range<u64>,
) -> Result<()> {
    ensure!(
        target.media.has_audio
            && local_media_path(&target.media)
            && cut.base.clips.iter().all(|clip| !clip.media.has_audio || clip.volume == 0.0),
        "Для двух ракурсов нужен исходник A со звуком и уже выключенный встроенный звук всех клипов V1"
    );
    let [master] = cut.audio.as_slice() else {
        anyhow::bail!("Для двух ракурсов нужен ровно один независимый мастер A1");
    };
    ensure!(
        master.track == A1_TRACK
            && master.gain > 0.0
            && cut.is_track_enabled(TrackKind::Audio, A1_TRACK)
            && cut.track_locks.is_edit_locked(Lane::Audio(A1_TRACK)),
        "Мастер A1 должен быть включён, иметь ненулевую громкость и быть заблокирован для редактирования"
    );
    ensure!(
        master.path.as_os_str() == target.media.path.as_os_str(),
        "Мастер A1 должен ссылаться на тот же исходный путь, что и клип A"
    );
    ensure!(
        cut.a1_gain_envelope.is_none() && cut.a1_bell_eq.is_none() && cut.a1_compressor.is_none(),
        "Снимите огибающую, Bell EQ и компрессор с мастера A1 в копии проекта"
    );

    // A1 stores whole milliseconds, but the edit's Native Program edges
    // are exact ordinals. Compare their rational times without MS shadows.
    let rate = u128::from(fps);
    ensure!(
        u128::from(master.start_ms) * rate <= u128::from(program.start) * 1_000
            && u128::from(program.end) * 1_000 <= u128::from(master.end_ms()) * rate,
        "Защищённый мастер A1 должен покрывать весь диапазон смены ракурса"
    );
    Ok(())
}

fn local_media_path(media: &Media) -> bool {
    if !media.path.is_absolute() || media.path.to_string_lossy().contains("://") {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(media.path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    true
}

struct ScopeHash {
    sha: Sha256,
    used: usize,
}

impl Write for ScopeHash {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.used = self
            .used
            .checked_add(bytes.len())
            .filter(|&total| total <= MAX_SCOPE_BYTES)
            .ok_or_else(|| io::Error::other("Точный снимок Overwrite превышает 16 МиБ"))?;
        self.sha.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn scope_digest(cut: &Timeline) -> Result<String> {
    let mut sha = Sha256::new();
    sha.update(b"kadrs.three-point.overwrite.v1\0");
    let mut wire = ScopeHash { sha, used: 0 };
    serde_json::to_writer(&mut wire, cut)
        .context("Не удалось закрепить исходное состояние Overwrite")?;
    Ok(wire.sha.finish_hex())
}

#[cfg(test)]
mod angle_tests {
    use super::*;
    use crate::{native_v1::NativeV1, timeline::AudioClip};
    use std::path::Path;

    const TARGET: u64 = 20;

    fn fixture(root: &Path, fps: u32) -> Result<(Timeline, Media)> {
        let media = |name| Media {
            path: root.join(name),
            duration_ms: 4_000,
            has_audio: true,
        };
        let a = media("angle-a.mp4");
        let b = media("angle-b.mov");
        let neighbor = Media {
            has_audio: false,
            ..media("adjacent.mp4")
        };
        let clip = |id, media: Media, volume| Clip {
            id,
            out_ms: media.duration_ms,
            media,
            in_ms: 0,
            blur_frames: 0,
            volume,
        };
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        cut.base.clips = vec![
            clip(11, neighbor.clone(), 1.0),
            clip(TARGET, a.clone(), 0.0),
            clip(21, neighbor, 0.55),
        ];
        let native = NativeV1 {
            fps,
            clips: vec![
                NativeClip {
                    id: 11,
                    gap: 0,
                    source_in: 3,
                    source_out: 15,
                },
                NativeClip {
                    id: TARGET,
                    gap: 3,
                    source_in: 5,
                    source_out: 65,
                },
                NativeClip {
                    id: 21,
                    gap: 2,
                    source_in: 11,
                    source_out: 23,
                },
            ],
        };
        native.apply_projection(&mut cut)?;
        cut.native_v1 = Some(native);
        cut.audio.push(AudioClip {
            id: 33,
            path: a.path,
            source_duration_ms: 4_000,
            in_ms: 137,
            out_ms: 3_137,
            start_ms: 125,
            gain: 0.75,
            track: A1_TRACK,
        });
        cut.set_edit_lock(Lane::Audio(A1_TRACK), true)?;
        cut.validate()?;
        Ok((cut, b))
    }

    #[test]
    fn angle_anchors_are_independent_and_only_the_mapped_interior_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (cut, b) = fixture(dir.path(), fps)?;
            let baseline = serde_json::to_vec(&cut)?;
            // PA=48 and SB=31 are both outside the mapped/selected windows.
            // PA + (9 - 31) = 26, with negative signed offset.
            let (checked, candidate) = OverwritePlan::prepare(
                &cut,
                TARGET,
                &b,
                9,
                17,
                Placement::Angle {
                    program_anchor: 48,
                    source_anchor: 31,
                },
            )?;
            assert_eq!(
                checked,
                OverwritePlan::new_angle(&cut, TARGET, &b, 48, 31, 9, 17)?
            );
            assert_eq!(checked.angle_anchors(), Some((48, 31)));
            assert_eq!(checked.target_range(), 15..75);
            assert_eq!(checked.source_range(), 9..17);
            assert_eq!(checked.program_range(), 26..34);
            assert_eq!(serde_json::to_vec(&cut)?, baseline);
            let spans = candidate.native_v1.as_ref().unwrap().spans()?;
            assert_eq!(
                spans[1..4]
                    .iter()
                    .map(|s| (s.id, s.start, s.end, s.source_in, s.source_out))
                    .collect::<Vec<_>>(),
                [
                    (20, 15, 26, 5, 16),
                    (34, 26, 34, 9, 17),
                    (35, 34, 75, 24, 65)
                ]
            );
            assert_eq!(candidate.base.clips[2].media, b);
            assert_eq!(candidate.base.clips[2].volume.to_bits(), 0.0_f32.to_bits());
            assert!(candidate.base.clips[2].media.has_audio);
            assert_eq!(
                (&candidate.base.clips[0], &candidate.base.clips[4]),
                (&cut.base.clips[0], &cut.base.clips[2])
            );
            assert_eq!(
                serde_json::to_vec(&candidate.audio)?,
                serde_json::to_vec(&cut.audio)?
            );
            assert_eq!(candidate.track_locks, cut.track_locks);
            assert_eq!(candidate.duration_ms(), cut.duration_ms());

            let same_ranges_but_new_anchors =
                OverwritePlan::new_angle(&cut, TARGET, &b, 49, 32, 9, 17)?;
            assert_eq!(
                same_ranges_but_new_anchors.program_range(),
                checked.program_range()
            );
            assert_ne!(same_ranges_but_new_anchors, checked);
            let (ordinary, ordinary_candidate) =
                OverwritePlan::prepare(&cut, TARGET, &b, 9, 17, Placement::Ordinary(26))?;
            assert_eq!(ordinary.angle_anchors(), None);
            assert_eq!(ordinary.program_range(), checked.program_range());
            assert_eq!(ordinary_candidate.base.clips[2].volume, 1.0);
        }
        Ok(())
    }

    #[test]
    fn angle_refuses_bad_anchors_eof_and_noninterior_mapping() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (cut, b) = fixture(dir.path(), 24)?;
        let baseline = serde_json::to_vec(&cut)?;
        for (pa, sb, input, output) in [
            (14, 17, 26, 34), // before target
            (75, 31, 9, 17),  // exclusive target OUT
            (15, 50, 10, 12), // signed underflow
            (30, 19, 4, 12),  // mapped IN at target IN
            (72, 9, 7, 12),   // mapped OUT at target OUT
            (48, 96, 9, 17),  // source anchor is the source OUT
            (48, u64::MAX, 9, 17),
            (48, 31, 9, u64::MAX),
            (48, 31, 17, 17),
        ] {
            assert!(OverwritePlan::new_angle(&cut, TARGET, &b, pa, sb, input, output).is_err());
        }
        let fractional = Media {
            duration_ms: 1_959,
            ..b
        };
        // ceil-ms shadow for 47 genuine 24fps frames: SB=46 is valid
        // independently of the earlier incoming IN/OUT; SB=47 is not.
        assert!(OverwritePlan::new_angle(&cut, TARGET, &fractional, 66, 46, 9, 17).is_ok());
        assert!(OverwritePlan::new_angle(&cut, TARGET, &fractional, 66, 47, 9, 17).is_err());
        assert_eq!(serde_json::to_vec(&cut)?, baseline);
        Ok(())
    }

    #[test]
    fn angle_requires_an_audible_raw_same_original_locked_whole_window_a1() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (cut, b) = fixture(dir.path(), 24)?;
        let review =
            |candidate: &Timeline| OverwritePlan::new_angle(candidate, TARGET, &b, 48, 31, 9, 17);
        assert!(review(&cut).is_ok());
        let reject = |candidate: &Timeline| -> Result<()> {
            let before = serde_json::to_vec(candidate)?;
            assert!(review(candidate).is_err());
            assert_eq!(serde_json::to_vec(candidate)?, before);
            Ok(())
        };

        let mut draft = cut.clone();
        draft.track_locks.audio_edit.clear();
        reject(&draft)?;
        // This is an Angle-only gate: identical ordinary Overwrite remains legal.
        assert!(OverwritePlan::new(&draft, TARGET, &b, 9, 17, 26).is_ok());
        draft = cut.clone();
        draft.set_track_enabled(TrackKind::Audio, A1_TRACK, false)?;
        reject(&draft)?;
        draft = cut.clone();
        draft.audio[0].gain = 0.0;
        reject(&draft)?;
        draft = cut.clone();
        draft.audio[0].track = 1;
        reject(&draft)?;
        draft = cut.clone();
        draft.audio[0].path = dir.path().join(".").join("angle-a.mp4");
        assert_eq!(draft, cut);
        assert_ne!(
            draft.audio[0].path.as_os_str(),
            cut.audio[0].path.as_os_str()
        );
        reject(&draft)?;
        draft = cut.clone();
        draft.base.clips[1].volume = 0.1;
        reject(&draft)?;
        draft = cut.clone();
        draft.base.clips[0].media.has_audio = true; // An audible neighbor also refuses.
        reject(&draft)?;
        draft = cut.clone();
        draft.base.clips[1].media.has_audio = false;
        reject(&draft)?;
        draft = cut.clone();
        let other = AudioClip {
            id: 36,
            track: 1,
            ..draft.audio[0].clone()
        };
        draft.audio.push(other);
        reject(&draft)?;

        // Program [26,34)/24 is [1083 1/3,1416 2/3) ms; the master
        // may be trimmed independently (with valid exact placement).
        draft = cut;
        draft.audio[0].start_ms = 1_083;
        draft.audio[0].out_ms = draft.audio[0].in_ms + 334; // end 1417ms
        assert!(review(&draft).is_ok());
        draft.audio[0].start_ms = 1_084;
        reject(&draft)?;
        draft.audio[0].start_ms = 1_083;
        draft.audio[0].out_ms -= 1; // end 1416ms
        reject(&draft)?;
        Ok(())
    }
}
