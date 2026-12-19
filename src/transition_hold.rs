//! One exact physical outgoing A sample under a hard rectangle on one
//! graph seam. The ordinary graph and every SoundPlan remain authoritative.
use crate::{
    compose::{legacy_authoring_frame_span, motion_transition_overlap_frames},
    foundation::{clock::FrameRate, graph::HoldRect},
    media::{local_file, MediaTools},
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    timeline::{Timeline, TransitionKind},
};
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SOURCE_FRAMES: u64 = 720;
const MAX_AUTHORED_MS: u64 = 6_000;
pub(crate) const MAX_CANVAS_WIDTH: u32 = 1280;
pub(crate) const MAX_CANVAS_HEIGHT: u32 = 720;
const MAX_OVERLAP: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HoldPlan {
    pub(crate) after_id: u64,
    pub(crate) left_id: u64,
    pub(crate) right_id: u64,
    pub(crate) start: u64,
    pub(crate) frames: u64,
    pub(crate) donor: u64,
    pub(crate) rect: HoldRect,
}

fn exact_frames(ms: u64, fps: u32) -> Result<u64> {
    let n = u128::from(ms) * u128::from(fps);
    ensure!(n % 1000 == 0, "Стоп-кадр A требует точных кадровых границ");
    u64::try_from(n / 1000).context("Стоп-кадр A: переполнение кадровой границы")
}

pub(crate) fn plan(t: &Timeline) -> Result<Option<HoldPlan>> {
    let mut enabled = t
        .transition_graphs
        .iter()
        .filter_map(|(&id, p)| p.outgoing_hold.map(|h| (id, h)));
    let Some((after_id, hold)) = enabled.next() else {
        return Ok(None);
    };
    ensure!(
        enabled.next().is_none(),
        "Разрешён только один стык со стоп-кадром A"
    );
    hold.validate()?;
    ensure!(
        matches!(t.base.fps, 24 | 60 | 120)
            && (2..=MAX_CANVAS_WIDTH).contains(&t.base.width)
            && (2..=MAX_CANVAS_HEIGHT).contains(&t.base.height)
            && t.base.width % 2 == 0
            && t.base.height % 2 == 0,
        "Стоп-кадр A поддерживает 24, 60 и 120 кадров/с и чётный холст до 1280×720"
    );
    let [left, right] = t.base.clips.as_slice() else {
        anyhow::bail!("Стоп-кадр A требует ровно два обычных клипа V1");
    };
    let [seam] = t.transitions.as_slice() else {
        anyhow::bail!("Стоп-кадр A требует ровно один существующий стык Graph");
    };
    ensure!(
        after_id == left.id && seam.after_id == after_id && seam.kind == TransitionKind::Graph,
        "Стоп-кадр A относится только к сохранённому перекрытию этих A/B клипов"
    );
    ensure!(
        t.native_v1.is_none()
            && t.hfr_pitch_audio.is_none()
            && t.primary_retimes.is_empty()
            && t.speed_curves.is_empty()
            && t.v1_gaps.is_empty()
            && t.temporal_strokes.is_empty()
            && t.temporal_follows.is_empty()
            && t.temporal_impacts.is_empty()
            && t.motion_blurs.is_empty()
            && t.motion_bindings.is_empty()
            && t.motion_transitions.is_empty()
            && t.transform_fx.is_empty()
            && t.visual_fx.is_empty()
            && t.color_grades.is_empty()
            && t.v1_sdr_lut.is_none()
            && t.source_relink_pin.is_none()
            && t.source_relink_group_pin.is_none()
            && t.detached_audio.is_empty()
            && t.overlays.is_empty()
            && t.pip_chroma.is_none()
            && t.track_matte.is_none()
            && t.scene_clips.is_empty()
            && left.blur_frames == 0
            && right.blur_frames == 0,
        "Стоп-кадр A доступен для двух простых клипов V1 1× без поддерживаемых отдельно эффектов или отсоединённого звука"
    );
    ensure!(
        left.media.path.as_os_str() != right.media.path.as_os_str(),
        "Стоп-кадр A требует два разных оригинала"
    );
    ensure!(
        t.duration_ms() <= 12_000,
        "Программа со стоп-кадром A должна быть не длиннее 12 секунд"
    );
    let fps = t.base.fps;
    let clip_exact = |c: &crate::model::Clip| -> Result<(u64, u64)> {
        ensure!(
            (1..=MAX_AUTHORED_MS).contains(&c.media.duration_ms)
                && c.out_ms <= c.media.duration_ms
                && c.in_ms < c.out_ms
                && c.media.path.extension().is_some_and(|e| {
                    e.eq_ignore_ascii_case("mov") || e.eq_ignore_ascii_case("mp4")
                }),
            "Стоп-кадр A требует короткие локальные оригиналы MOV/MP4 до 6 секунд"
        );
        let from = exact_frames(c.in_ms, fps)?;
        let to = exact_frames(c.out_ms, fps)?;
        ensure!(
            (2..=MAX_SOURCE_FRAMES).contains(&(to - from)),
            "Границы обрезки источника стоп-кадра A вне допустимого диапазона"
        );
        Ok((from, to))
    };
    let (a_in, a_out) = clip_exact(left)?;
    let (b_in, b_out) = clip_exact(right)?;
    let overlap = exact_frames(seam.duration_ms, fps)?;
    ensure!(
        (4..=MAX_OVERLAP).contains(&overlap) && overlap < a_out - a_in && overlap < b_out - b_in,
        "Стоп-кадр A требует перекрытие от 4 до 64 целых кадров внутри обоих клипов"
    );
    let a_span = legacy_authoring_frame_span(t, 0).context("Нет точного интервала Program A")?;
    let b_span = legacy_authoring_frame_span(t, 1).context("Нет точного интервала Program B")?;
    let (start, frames) = motion_transition_overlap_frames(t, after_id)
        .context("Нет реального перекрытия Graph для стоп-кадра A")?;
    ensure!(
        a_span == (0, a_out - a_in)
            && b_span == (start, start + b_out - b_in)
            && frames == overlap
            && start + frames == a_span.1,
        "Границы кадров Program расходятся с исходниками стоп-кадра A"
    );
    let rect = hold.rect();
    rect.pixel_bounds(t.base.width, t.base.height)?;
    Ok(Some(HoldPlan {
        after_id,
        left_id: left.id,
        right_id: right.id,
        start,
        frames,
        donor: a_out - frames,
        rect,
    }))
}

pub(crate) fn has_hold(t: &Timeline) -> bool {
    t.transition_graphs
        .values()
        .any(|p| p.outgoing_hold.is_some())
}

/// General history/edit gate: do not inherit an edit that quietly changes
/// the donor, geometry or rectangle's base graph. Clearing is its own
/// transaction. Snapshot Recall/Undo deliberately uses its existing path.
pub(crate) fn authorize_edit(before: &Timeline, after: &Timeline) -> Result<()> {
    if !has_hold(before) && !has_hold(after) {
        return Ok(());
    }
    let old = plan(before)?;
    let new = plan(after)?;
    match (old, new) {
        (None, Some(new)) => {
            ensure!(
                before.transition_graph(new.after_id).is_some(),
                "Сначала сохраните обычный переход Graph на выбранном стыке"
            );
            let mut cleared = after.clone();
            cleared
                .transition_graphs
                .get_mut(&new.after_id)
                .context("Отсутствует новый граф стоп-кадра A")?
                .set_outgoing_hold(None)?;
            ensure!(
                &cleared == before,
                "Стоп-кадр A разрешено назначать отдельно от изменения самого стыка"
            );
            Ok(())
        }
        (Some(old), None) => {
            let mut cleared = before.clone();
            cleared
                .transition_graphs
                .get_mut(&old.after_id)
                .context("Отсутствует исходный граф стоп-кадра A")?
                .set_outgoing_hold(None)?;
            ensure!(
                &cleared == after,
                "Сначала снимите стоп-кадр A отдельным действием"
            );
            Ok(())
        }
        (Some(old), Some(new)) => {
            let sources_same = before
                .base
                .clips
                .iter()
                .zip(&after.base.clips)
                .all(|(a, b)| {
                    a.id == b.id
                        && a.media == b.media
                        && a.media.path.as_os_str() == b.media.path.as_os_str()
                        && a.in_ms == b.in_ms
                        && a.out_ms == b.out_ms
                });
            let baseline = |t: &Timeline, id| -> Result<_> {
                let mut preset = t
                    .transition_graph(id)
                    .context("Отсутствует граф стоп-кадра A")?
                    .clone();
                preset.set_outgoing_hold(None)?;
                Ok(preset)
            };
            ensure!(
                old.after_id == new.after_id
                    && old.left_id == new.left_id
                    && old.right_id == new.right_id
                    && old.start == new.start
                    && old.frames == new.frames
                    && old.donor == new.donor
                    && before.base.fps == after.base.fps
                    && (before.base.width, before.base.height)
                        == (after.base.width, after.base.height)
                    && before.transitions == after.transitions
                    && sources_same
                    && baseline(before, old.after_id)? == baseline(after, new.after_id)?,
                "Сначала снимите стоп-кадр A перед сменой оригинала, графа или кадровых границ"
            );
            Ok(())
        }
        (None, None) => Ok(()),
    }
}

pub(crate) struct HoldWitness {
    left: VerifiedCfrSource,
    right: VerifiedCfrSource,
}

impl HoldWitness {
    pub(crate) fn left(&self) -> &VerifiedCfrSource {
        &self.left
    }
    pub(crate) fn revalidate(&self) -> Result<()> {
        self.left
            .revalidate()
            .context("Исходник A стоп-кадра изменился")?;
        self.right
            .revalidate()
            .context("Исходник B стыка изменился")
    }
}

pub(crate) fn prove_sources(
    tools: &MediaTools,
    t: &Timeline,
    p: &HoldPlan,
    cancel: &AtomicBool,
) -> Result<HoldWitness> {
    ensure!(
        plan(t)?.as_ref() == Some(p),
        "Кадровый план стоп-кадра A устарел"
    );
    let [left, right] = t.base.clips.as_slice() else {
        anyhow::bail!("Два оригинала стоп-кадра A не найдены")
    };
    let rate = FrameRate::new(t.base.fps, 1)?;
    let authorize = |c: &crate::model::Clip| -> Result<_> {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "Проверка стоп-кадра A отменена"
        );
        let (actual, info) = local_file(&c.media.path)?;
        ensure!(
            fs::symlink_metadata(&c.media.path)?.file_type().is_file()
                && (1..=MAX_SOURCE_BYTES).contains(&info.len()),
            "Стоп-кадр A требует обычный локальный MP4/MOV не более 64 МиБ"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                info.nlink() == 1,
                "Стоп-кадр A не использует оригиналы с жёсткими ссылками"
            );
        }
        let proof = authenticate_sdr_lut(tools, &c.media, rate, cancel)?;
        let (count, _, _) = proof
            .decoded_timing()
            .context("У исходника стыка нет физического кадрового такта")?;
        ensure!(
            proof.path() == actual
                && (1..=MAX_SOURCE_FRAMES).contains(&count)
                && exact_frames(c.out_ms, t.base.fps)? <= count,
            "Исходник не содержит все подтверждённые кадры стыка или превышает лимит 720 кадров"
        );
        Ok(proof)
    };
    let left = authorize(left).context("Не удалось проверить физический исходник A")?;
    let right = authorize(right).context("Не удалось проверить физический исходник B")?;
    ensure!(
        left.path() != right.path() && !same_file::is_same_file(left.path(), right.path())?,
        "Стоп-кадр A требует два различных оригинала"
    );
    let witness = HoldWitness { left, right };
    witness.revalidate()?;
    Ok(witness)
}
