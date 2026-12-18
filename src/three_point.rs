//! Exact three-point Overwrite on an already opted-in Native V1 sequence.
//! No filesystem edits and no approximation through the legacy MS shadow.

use crate::{
    catalog_assets::Sha256,
    model::{Clip, Media},
    native_v1::{NativeClip, NativeSpan, MAX_NATIVE_CLIPS},
    three_point_source::SourceProof,
    timeline::Timeline,
    track_locks::{authorize_edit, Lane},
};
use anyhow::{ensure, Context, Result};
use std::{
    io::{self, Write},
    ops::Range,
};

const MAX_SCOPE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverwritePlan {
    fps: u32,
    target_id: u64,
    target_media: Media,
    incoming_media: Media,
    incoming: Range<u64>,
    program: Range<u64>,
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
        Self::prepare(cut, target, media, source_in, source_out, program_in).map(|(plan, _)| plan)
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
            self.program.start,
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
        program_in: u64,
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
        let program_out = program_in
            .checked_add(length)
            .context("Program OUT выходит за кадровую шкалу")?;
        ensure!(
            old.start < program_in && program_out < old.end,
            "Overwrite должен быть строго внутри выбранного клипа: оставьте хотя бы один кадр с каждой стороны"
        );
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
            volume: 1.0,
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
                target_program: old.start..old.end,
                target_source_out: old.source_out,
                outcome,
                scope_sha256,
            },
            candidate,
        ))
    }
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
