//! Exact three-point Insert at a checked existing Native V1 seam.
//! Existing source ordinals, gains and gaps are authoritative; only the
//! Program times of the native right suffix move. No media file is written.

use crate::{
    catalog_assets::Sha256,
    model::{Clip, Media},
    native_v1::{project_ms, NativeClip, NativeSpan, MAX_NATIVE_CLIPS},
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
pub struct InsertShift {
    pub id: u64,
    pub before: Range<u64>,
    pub after: Range<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InsertOutcome {
    pub inserted_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertPlan {
    fps: u32,
    right_id: u64,
    left_media: Media,
    right_media: Media,
    incoming_media: Media,
    left_source_out: u64,
    right_source_out: u64,
    incoming: Range<u64>,
    program: Range<u64>,
    shifted: Vec<InsertShift>,
    program_end_before: u64,
    program_end_after: u64,
    outcome: InsertOutcome,
    // Check an exact representation of all authored data, including
    // unrelated lane settings, without retaining a second project.
    scope_sha256: String,
}

impl InsertPlan {
    pub fn new(
        cut: &Timeline,
        right_id: u64,
        media: &Media,
        source_in: u64,
        source_out: u64,
        program_in: u64,
    ) -> Result<Self> {
        Self::prepare(cut, right_id, media, source_in, source_out, program_in).map(|(plan, _)| plan)
    }

    pub const fn fps(&self) -> u32 {
        self.fps
    }

    pub fn source_range(&self) -> Range<u64> {
        self.incoming.clone()
    }

    pub fn program_range(&self) -> Range<u64> {
        self.program.clone()
    }

    pub fn incoming_media(&self) -> &Media {
        &self.incoming_media
    }

    pub fn left_media(&self) -> &Media {
        &self.left_media
    }

    pub fn right_media(&self) -> &Media {
        &self.right_media
    }

    pub fn shifted(&self) -> &[InsertShift] {
        &self.shifted
    }

    pub const fn program_end_before(&self) -> u64 {
        self.program_end_before
    }

    pub const fn program_end_after(&self) -> u64 {
        self.program_end_after
    }

    /// The caller also checks its project/revision/selection and actual
    /// paused Program image. The model separately rejects changed authored
    /// data and stale or aliased originals before its one atomic swap.
    pub fn apply(
        &self,
        cut: &mut Timeline,
        incoming: &SourceProof,
        left: &SourceProof,
        right: &SourceProof,
    ) -> Result<InsertOutcome> {
        let (fresh, candidate) = Self::prepare(
            cut,
            self.right_id,
            &self.incoming_media,
            self.incoming.start,
            self.incoming.end,
            self.program.start,
        )
        .context("Таймлайн изменился или больше не допускает Insert; проверьте точки заново")?;
        ensure!(
            fresh == *self,
            "Таймлайн изменился после проверки Insert; проверьте точки заново"
        );
        ensure!(
            [incoming, left, right]
                .iter()
                .all(|proof| proof.fps() == self.fps),
            "Свидетельства исходников не совпадают с текущей частотой Program"
        );
        ensure!(
            self.incoming.end <= incoming.frame_count()
                && self.left_source_out <= left.frame_count()
                && self.right_source_out <= right.frame_count(),
            "Для Insert не доказаны все требуемые кадры исходников"
        );
        incoming.revalidate(&self.incoming_media)?;
        left.revalidate(&self.left_media)?;
        right.revalidate(&self.right_media)?;
        ensure!(
            !incoming.same_file(left)? && !incoming.same_file(right)?,
            "Для Insert нужен другой исходный файл, не ссылка на исходник любого соседа"
        );
        // A shared original for left/right is valid. These are separate
        // media/trim checks, not a requirement for three different files.
        incoming.revalidate(&self.incoming_media)?;
        left.revalidate(&self.left_media)?;
        right.revalidate(&self.right_media)?;
        *cut = candidate;
        Ok(self.outcome)
    }

    fn prepare(
        cut: &Timeline,
        right_id: u64,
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
            "Insert поддерживает только общий Native V1 и Program 24, 60 или 120 кадров/с"
        );
        check_scope(cut)?;
        cut.validate()
            .context("Исходный Native V1 не прошёл проверку")?;
        ensure!(
            native.clips.len() < MAX_NATIVE_CLIPS,
            "Insert требует свободного места для клипа: Native V1 поддерживает не больше {MAX_NATIVE_CLIPS}"
        );
        let before = native.spans()?;
        let at = before
            .iter()
            .position(|span| span.id == right_id)
            .context("Для Insert выберите существующий правый клип V1")?;
        let left_at = at
            .checked_sub(1)
            .context("Для Insert нужен соседний клип слева, не начало Program")?;
        let left_span = before[left_at];
        let right_span = before[at];
        ensure!(
            native.clips[at].gap == 0
                && left_span.end == program_in
                && right_span.start == program_in,
            "Поставьте Program IN точно на стык перед выбранным правым клипом V1, без зазора"
        );
        let left_media = &cut.base.clips[left_at].media;
        let right_media = &cut.base.clips[at].media;
        ensure!(
            local_media_path(media) && media.duration_ms > 0,
            "Для Insert выберите непустой локальный исходник MP4/MOV"
        );
        ensure!(
            media.path != left_media.path && media.path != right_media.path,
            "Для Insert выберите другой исходный файл, не исходник любого соседа"
        );
        let length = source_out
            .checked_sub(source_in)
            .filter(|&n| n > 0)
            .context("Source OUT должен следовать за Source IN")?;
        ensure!(
            u128::from(source_out) * 1_000 <= u128::from(media.duration_ms) * u128::from(fps),
            "Source OUT находится за границей доступных кадров исходника"
        );
        let checked_shift = |frame: u64| {
            frame
                .checked_add(length)
                .context("Insert выходит за кадровую шкалу Program")
        };
        let program_out = checked_shift(program_in)?;
        let program_end_before = before.last().context("Нет клипов V1 для Insert")?.end;
        let program_end_after = checked_shift(program_end_before)?;
        let inserted_id = cut.fresh_id()?;

        let mut next_clock = native.clone();
        next_clock.clips.insert(
            at,
            NativeClip {
                id: inserted_id,
                gap: 0,
                source_in,
                source_out,
            },
        );
        let after = next_clock.spans().context(
            "Insert превышает бюджет исходных кадров Native V1 или нарушает кадровую шкалу",
        )?;
        ensure!(
            before[..at] == after[..at]
                && after[at]
                    == NativeSpan {
                        id: inserted_id,
                        start: program_in,
                        end: program_out,
                        source_in,
                        source_out,
                    }
                && native.clips[..at] == next_clock.clips[..at]
                && native.clips[at..] == next_clock.clips[at + 1..]
                && after
                    .last()
                    .is_some_and(|span| span.end == program_end_after),
            "Insert не сохранил точные границы левой части или исходные обрезки и зазоры"
        );
        let mut shifted = Vec::with_capacity(before.len() - at);
        for (old, new) in before[at..].iter().zip(&after[at + 1..]) {
            ensure!(
                new.id == old.id
                    && new.source_in == old.source_in
                    && new.source_out == old.source_out
                    && new.start == checked_shift(old.start)?
                    && new.end == checked_shift(old.end)?,
                "Insert не сдвинул правый клип ровно на число вставляемых кадров"
            );
            shifted.push(InsertShift {
                id: old.id,
                before: old.start..old.end,
                after: new.start..new.end,
            });
        }

        let scope_sha256 = scope_digest(cut)?;
        let inserted = Clip {
            id: inserted_id,
            media: media.clone(),
            // The common projection assigns the actual compatibility trims.
            in_ms: 0,
            out_ms: media.duration_ms,
            blur_frames: 0,
            volume: 1.0,
        };
        let mut candidate = cut.clone();
        candidate.base.clips.insert(at, inserted);
        next_clock
            .apply_projection(&mut candidate)
            .context("Не удалось отразить точный Insert в совместимой шкале проекта")?;
        candidate.native_v1 = Some(next_clock);
        // Keep explicit zero gaps on existing IDs. Nonzero shadows on the
        // shifted suffix may round differently; native gap counts are unchanged.
        for (&id, &gap) in &cut.v1_gaps {
            if gap == 0 {
                ensure!(
                    candidate.gap_before(id) == 0,
                    "Insert не сохранил исходный зазор V1"
                );
                candidate.v1_gaps.insert(id, 0);
            }
        }
        candidate.validate()?;
        authorize_edit(cut, &candidate)?;
        ensure!(
            candidate.duration_ms() == project_ms(fps, program_end_after)?
                && cut.duration_ms() == project_ms(fps, program_end_before)?
                && candidate.base.clips[..at] == cut.base.clips[..at]
                && cut.base.clips[at..]
                    .iter()
                    .zip(&candidate.base.clips[at + 1..])
                    .all(|(old, new)| old.id == new.id
                        && old.media == new.media
                        && old.volume.to_bits() == new.volume.to_bits()
                        && old.blur_frames == new.blur_frames),
            "Insert изменил исходные клипы или длину Program вне заданной вставки"
        );

        Ok((
            Self {
                fps,
                right_id,
                left_media: left_media.clone(),
                right_media: right_media.clone(),
                incoming_media: media.clone(),
                left_source_out: left_span.source_out,
                right_source_out: right_span.source_out,
                incoming: source_in..source_out,
                program: program_in..program_out,
                shifted,
                program_end_before,
                program_end_after,
                outcome: InsertOutcome { inserted_id },
                scope_sha256,
            },
            candidate,
        ))
    }
}

fn check_scope(cut: &Timeline) -> Result<()> {
    ensure!(
        !cut.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед Insert"
    );
    ensure!(
        cut.track_locks.audio_sync.is_empty(),
        "Снимите защиту синхронизации аудиодорожек перед Insert"
    );
    ensure!(
        cut.detached_audio.is_empty(),
        "Верните отделённый исходный звук перед Insert"
    );
    ensure!(
        cut.audio.is_empty(),
        "Этот Insert не поддерживает независимые аудиоклипы"
    );
    ensure!(
        cut.transitions.is_empty()
            && cut.transition_projections.is_empty()
            && cut.transition_graphs.is_empty()
            && cut.motion_transitions.is_empty(),
        "Этот Insert не поддерживает переходы"
    );
    ensure!(
        cut.primary_retimes.is_empty() && cut.speed_curves.is_empty(),
        "Этот Insert не поддерживает изменение скорости V1"
    );
    ensure!(
        cut.color_grades.is_empty()
            && cut.v1_sdr_lut.is_none()
            && cut.motion_blurs.is_empty()
            && cut.base.clips.iter().all(|clip| clip.blur_frames == 0)
            && cut.temporal_strokes.is_empty()
            && cut.temporal_follows.is_empty()
            && cut.temporal_impacts.is_empty()
            && cut.motion_bindings.is_empty()
            && cut.visual_fx.is_empty()
            && cut.transform_fx.is_empty(),
        "Этот Insert не поддерживает цветокоррекцию и эффекты V1"
    );
    ensure!(
        cut.overlays.is_empty()
            && cut.track_matte.is_none()
            && cut.titles.is_empty()
            && cut.title_styles.is_empty()
            && cut.captions.is_empty()
            && cut.scene_clips.is_empty()
            && cut.scenes3d.is_empty(),
        "Этот Insert не поддерживает наложения, титры, субтитры и 3D"
    );
    ensure!(
        cut.impact_pulses.is_empty()
            && cut.impact_chroma.is_empty()
            && cut.beat_markers.is_empty()
            && cut.event_markers().is_empty(),
        "Этот Insert не поддерживает авторские метки Impact, Rhythm и наблюдений"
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
            .ok_or_else(|| io::Error::other("Точный снимок Insert превышает 16 МиБ"))?;
        self.sha.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn scope_digest(cut: &Timeline) -> Result<String> {
    let mut sha = Sha256::new();
    sha.update(b"kadrs.three-point.insert.v1\0");
    let mut wire = ScopeHash { sha, used: 0 };
    serde_json::to_writer(&mut wire, cut)
        .context("Не удалось закрепить исходное состояние Insert")?;
    Ok(wire.sha.finish_hex())
}
