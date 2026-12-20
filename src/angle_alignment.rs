//! Exact persistent re-alignment of one ordinary Native V1 A/B/A triplet.
//! The authored binding has no paths. A live review separately holds both
//! actual local originals and their existing whole-source CFR proofs.

use crate::{
    catalog_assets::Sha256,
    media::{is_local, MediaTools},
    media_relink_identity::RelinkFingerprint,
    media_relink_source::{measure_relink_source, RelinkWitness},
    model::Media,
    native_v1::{NativeSpan, NativeV1},
    three_point_source::{SourceProof, SourceStill},
    timeline::{Timeline, TrackKind},
    track_locks::{authorize_edit, Lane},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{
    de::{self, value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{
    fmt,
    io::{self, Write},
    ops::Range,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const A1: u8 = 0;
const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AngleBinding {
    left_id: u64,
    middle_id: u64,
    right_id: u64,
    a1_id: u64,
    fps: u32,
    program_in: u64,
    program_out: u64,
    program_anchor: u64,
    a_source_anchor: u64,
    b_source_anchor: u64,
    a_fingerprint: RelinkFingerprint,
    b_fingerprint: RelinkFingerprint,
}

impl AngleBinding {
    pub fn middle_id(&self) -> u64 {
        self.middle_id
    }

    /// The confirmed (Program A, Source B) physical frame ordinals.
    pub fn anchors(&self) -> (u64, u64) {
        (self.program_anchor, self.b_source_anchor)
    }

    /// Physical Source A ordinal of the surviving authored Program anchor.
    pub fn a_source_anchor(&self) -> u64 {
        self.a_source_anchor
    }

    pub fn validate(&self) -> Result<()> {
        let ids = [self.left_id, self.middle_id, self.right_id, self.a1_id];
        ensure!(
            ids.iter()
                .enumerate()
                .all(|(i, id)| *id != 0 && !ids[..i].contains(id)),
            "Для привязки ракурса нужны четыре разных существующих ID"
        );
        ensure!(
            matches!(self.fps, 24 | 60 | 120)
                && self.program_in < self.program_out
                && !(self.program_in..self.program_out).contains(&self.program_anchor),
            "Неверная частота, диапазон B или опорный кадр A в привязке ракурса"
        );
        self.a_fingerprint.validate()?;
        self.b_fingerprint.validate()?;
        ensure!(
            self.a_fingerprint != self.b_fingerprint,
            "Нужны два разных оригинала ракурсов A и B"
        );
        Ok(())
    }
}

impl<'de> Deserialize<'de> for AngleBinding {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Named {
            left_id: u64,
            middle_id: u64,
            right_id: u64,
            a1_id: u64,
            fps: u32,
            program_in: u64,
            program_out: u64,
            program_anchor: u64,
            a_source_anchor: u64,
            b_source_anchor: u64,
            a_fingerprint: RelinkFingerprint,
            b_fingerprint: RelinkFingerprint,
        }
        struct OnlyMap;
        impl<'de> Visitor<'de> for OnlyMap {
            type Value = AngleBinding;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a named angle-alignment record")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let w = Named::deserialize(MapAccessDeserializer::new(map))?;
                let record = AngleBinding {
                    left_id: w.left_id,
                    middle_id: w.middle_id,
                    right_id: w.right_id,
                    a1_id: w.a1_id,
                    fps: w.fps,
                    program_in: w.program_in,
                    program_out: w.program_out,
                    program_anchor: w.program_anchor,
                    a_source_anchor: w.a_source_anchor,
                    b_source_anchor: w.b_source_anchor,
                    a_fingerprint: w.a_fingerprint,
                    b_fingerprint: w.b_fingerprint,
                };
                record.validate().map_err(de::Error::custom)?;
                Ok(record)
            }
        }
        d.deserialize_map(OnlyMap)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlignPlan {
    a: Media,
    b: Media,
    fps: u32,
    spans: [NativeSpan; 3],
    a1_id: u64,
    program_anchor: u64,
    a_source_anchor: u64,
    b_source_anchor: u64,
    source: Range<u64>,
    expected_originals: Option<[RelinkFingerprint; 2]>,
    seal: String,
}

impl AlignPlan {
    pub fn new(
        cut: &Timeline,
        middle_id: u64,
        program_anchor: u64,
        source_anchor: u64,
    ) -> Result<Self> {
        require_editable(cut)?;
        let shape = triplet(cut, middle_id)?;
        cut.validate().context("Исходный монтаж A/B/A недопустим")?;
        let a_source_anchor = shape.a_at(program_anchor)?;
        let source = shape.mapped_source(program_anchor, source_anchor)?;
        shape.adjusted_native(&source)?;
        let seal = snapshot_seal(cut)?;
        Ok(Self {
            a: shape.a.clone(),
            b: shape.b.clone(),
            fps: shape.fps,
            spans: shape.spans,
            a1_id: shape.a1_id,
            program_anchor,
            a_source_anchor,
            b_source_anchor: source_anchor,
            source,
            expected_originals: cut
                .angle_alignment()
                .map(|record| [record.a_fingerprint.clone(), record.b_fingerprint.clone()]),
            seal,
        })
    }

    pub fn a_media(&self) -> &Media {
        &self.a
    }

    pub fn b_media(&self) -> &Media {
        &self.b
    }

    pub fn old_source_range(&self) -> Range<u64> {
        self.spans[1].source_in..self.spans[1].source_out
    }

    pub fn source_range(&self) -> Range<u64> {
        self.source.clone()
    }

    pub fn program_range(&self) -> Range<u64> {
        self.spans[1].start..self.spans[1].end
    }

    pub fn anchors(&self) -> (u64, u64) {
        (self.program_anchor, self.b_source_anchor)
    }

    pub fn target_id(&self) -> u64 {
        self.spans[1].id
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Two bounded whole-file witnesses and real zero-origin CFR proofs.
    /// No source is copied, retimed, or decoded into a retained clip.
    pub fn verify(&self, tools: &MediaTools, cancel: &AtomicBool) -> Result<AlignReview> {
        check_cancel(cancel)?;
        let a_original = measure_relink_source(&self.a.path, cancel)
            .context("Не удалось закрепить исходный файл ракурса A")?;
        let b_original = measure_relink_source(&self.b.path, cancel)
            .context("Не удалось закрепить исходный файл ракурса B")?;
        ensure!(
            a_original.path().as_os_str() == self.a.path.as_os_str()
                && b_original.path().as_os_str() == self.b.path.as_os_str(),
            "Для ракурсов нужны прямые канонические пути двух локальных оригиналов"
        );
        ensure!(
            a_original.fingerprint() != b_original.fingerprint(),
            "Нужны два разных оригинала ракурсов A и B, а не копии одного файла"
        );
        if let Some([a, b]) = &self.expected_originals {
            ensure!(
                a_original.fingerprint() == a && b_original.fingerprint() == b,
                "Исходники не совпадают с сохранёнными отпечатками A/B"
            );
        }
        check_cancel(cancel)?;
        a_original.revalidate()?;
        b_original.revalidate()?;
        let a_proof = SourceProof::verify(tools, &self.a, self.fps, cancel)
            .context("Не подтверждён точный кадровый такт оригинала A")?;
        check_cancel(cancel)?;
        let b_proof = SourceProof::verify(tools, &self.b, self.fps, cancel)
            .context("Не подтверждён точный кадровый такт оригинала B")?;

        ensure!(
            self.spans[2].source_out <= a_proof.frame_count()
                && self.a_source_anchor < a_proof.frame_count()
                && self.spans[1].source_out <= b_proof.frame_count()
                && self.source.end <= b_proof.frame_count()
                && self.b_source_anchor < b_proof.frame_count(),
            "Опоры или границы обрезки выходят за физически подтверждённые кадры A/B"
        );
        ensure!(
            !a_proof.same_file(&b_proof)?,
            "Нужны два разных файла, а не две ссылки на один оригинал"
        );
        let review = AlignReview {
            plan: self.clone(),
            a_original,
            b_original,
            a_proof,
            b_proof,
        };
        review.revalidate()?;
        check_cancel(cancel)?;
        Ok(review)
    }

    fn binding(&self, a: &RelinkFingerprint, b: &RelinkFingerprint) -> AngleBinding {
        AngleBinding {
            left_id: self.spans[0].id,
            middle_id: self.spans[1].id,
            right_id: self.spans[2].id,
            a1_id: self.a1_id,
            fps: self.fps,
            program_in: self.spans[1].start,
            program_out: self.spans[1].end,
            program_anchor: self.program_anchor,
            a_source_anchor: self.a_source_anchor,
            b_source_anchor: self.b_source_anchor,
            a_fingerprint: a.clone(),
            b_fingerprint: b.clone(),
        }
    }

    fn stage_candidate(&self, cut: &Timeline, binding: AngleBinding) -> Result<Timeline> {
        let shape = triplet(cut, self.target_id())?;
        let native = shape.adjusted_native(&self.source)?;
        let mut candidate = cut.clone();
        let gaps = std::mem::take(&mut candidate.v1_gaps);
        native.apply_projection(&mut candidate)?;
        // A lawful authored zero gap is not part of this source-only edit.
        candidate.v1_gaps = gaps;
        candidate.native_v1 = Some(native);
        candidate.angle_alignment = Some(binding);
        candidate.validate()?;
        authorize_edit(cut, &candidate)?;
        ensure!(
            candidate.base.clips[0] == cut.base.clips[0]
                && candidate.base.clips[2] == cut.base.clips[2]
                && candidate.base.clips[1].id == cut.base.clips[1].id
                && candidate.base.clips[1].media == cut.base.clips[1].media
                && candidate.base.clips[1].media.path.as_os_str()
                    == cut.base.clips[1].media.path.as_os_str()
                && candidate.base.clips[1].volume.to_bits() == cut.base.clips[1].volume.to_bits()
                && candidate.audio == cut.audio
                && candidate.audio_tracks == cut.audio_tracks
                && candidate.track_locks == cut.track_locks
                && candidate.duration_ms() == cut.duration_ms(),
            "Перенастройка не сохранила исходный монтаж, кадры Program или защищённый A1"
        );
        Ok(candidate)
    }
}

#[derive(Debug)]
pub struct AlignReview {
    plan: AlignPlan,
    a_original: RelinkWitness,
    b_original: RelinkWitness,
    a_proof: SourceProof,
    b_proof: SourceProof,
}

impl AlignReview {
    pub fn plan(&self) -> &AlignPlan {
        &self.plan
    }

    /// A physical B still from the same reviewed original, not a cut bake.
    pub fn read_frame(
        &self,
        tools: &MediaTools,
        ordinal: u64,
        cancel: &AtomicBool,
    ) -> Result<SourceStill> {
        check_cancel(cancel)?;
        self.revalidate()?;
        let still = self.b_proof.read_frame(tools, ordinal, cancel)?;
        self.revalidate()?;
        check_cancel(cancel)?;
        Ok(still)
    }

    /// Cheap held local file/metadata revalidation; never restages hashes.
    pub fn revalidate(&self) -> Result<()> {
        self.a_original
            .revalidate()
            .context("Изменился оригинал A")?;
        self.a_proof
            .revalidate(self.plan.a_media())
            .context("Изменилась проверка кадров A")?;
        self.b_original
            .revalidate()
            .context("Изменился оригинал B")?;
        self.b_proof
            .revalidate(self.plan.b_media())
            .context("Изменилась проверка кадров B")?;
        Ok(())
    }

    pub fn apply(&self, cut: &mut Timeline) -> Result<()> {
        let (program, source) = self.plan.anchors();
        let fresh = AlignPlan::new(cut, self.plan.target_id(), program, source)
            .context("Монтаж или опоры изменились; проверьте ракурс заново")?;
        ensure!(
            fresh == self.plan,
            "Монтаж изменился после проверки ракурса; проверьте его заново"
        );
        self.revalidate()?;
        let binding = self
            .plan
            .binding(self.a_original.fingerprint(), self.b_original.fingerprint());
        if cut.angle_alignment() == Some(&binding)
            && self.plan.old_source_range() == self.plan.source_range()
        {
            return Ok(());
        }
        let candidate = self.plan.stage_candidate(cut, binding)?;
        self.revalidate()?;
        *cut = candidate;
        Ok(())
    }
}

/// Find the saved original at one actual surviving Program A ordinal.
/// This does not certify the live pixels, current playback, or file.
pub fn source_for_anchor(cut: &Timeline, middle_id: u64, program_frame: u64) -> Result<&Media> {
    let shape = triplet(cut, middle_id)?;
    shape.a_at(program_frame)?;
    Ok(shape.a)
}

/// Explicitly forget the binding without media reads or changes to the cut.
pub fn clear(cut: &mut Timeline, middle_id: u64) -> Result<bool> {
    let Some(binding) = cut.angle_alignment() else {
        return Ok(false);
    };
    ensure!(
        binding.middle_id == middle_id,
        "Выберите средний клип привязки ракурса B"
    );
    require_editable(cut)?;
    snapshot_seal(cut)?;
    let mut candidate = cut.clone();
    candidate.angle_alignment = None;
    candidate.validate()?;
    authorize_edit(cut, &candidate)?;
    *cut = candidate;
    Ok(true)
}

/// Save/load validation only. Never opens a file or recurses through the
/// whole Timeline validator. Existing portable locators describe the files.
pub(crate) fn validate_bound_state(cut: &Timeline, binding: &AngleBinding) -> Result<()> {
    binding.validate()?;
    let shape = triplet(cut, binding.middle_id)?;
    let [left, b, right] = shape.spans;
    ensure!(
        binding.fps == shape.fps
            && binding.left_id == left.id
            && binding.right_id == right.id
            && binding.a1_id == shape.a1_id
            && (binding.program_in, binding.program_out) == (b.start, b.end),
        "Изменились роли A/B/A, мастер A1 или фиксированные границы Program"
    );
    ensure!(
        shape.a_at(binding.program_anchor)? == binding.a_source_anchor,
        "Изменился исходный кадр выбранной опоры Program A"
    );
    ensure!(
        shape.mapped_source(binding.program_anchor, binding.b_source_anchor)?
            == (b.source_in..b.source_out),
        "Обрезка B не соответствует сохранённым опорам A/B"
    );
    Ok(())
}

struct Triplet<'a> {
    a: &'a Media,
    b: &'a Media,
    fps: u32,
    native: &'a NativeV1,
    spans: [NativeSpan; 3],
    a1_id: u64,
}

impl Triplet<'_> {
    fn a_at(&self, program: u64) -> Result<u64> {
        let [left, _, right] = self.spans;
        let span = [left, right]
            .into_iter()
            .find(|s| (s.start..s.end).contains(&program))
            .context(
                "Опорный кадр Program должен находиться на сохранившемся ракурсе A, вне окна B",
            )?;
        span.source_in
            .checked_add(program - span.start)
            .context("Номер исходного кадра A вышел за пределы")
    }

    fn mapped_source(&self, program_anchor: u64, source_anchor: u64) -> Result<Range<u64>> {
        let b = self.spans[1];
        let count = u128::from(self.b.duration_ms) * u128::from(self.fps) / 1_000;
        ensure!(
            u128::from(source_anchor) < count,
            "Опорный кадр B вне доступного диапазона исходника"
        );
        let start = u64::try_from(
            i128::from(source_anchor) + i128::from(b.start) - i128::from(program_anchor),
        )
        .context("Две опоры помещают Source IN B до начала кадровой шкалы")?;
        let end = start
            .checked_add(b.end - b.start)
            .context("Граница Source OUT B вышла за кадровую шкалу")?;
        ensure!(
            u128::from(end) <= count,
            "Новое окно Source B выходит за доступные кадры исходника"
        );
        Ok(start..end)
    }

    fn adjusted_native(&self, range: &Range<u64>) -> Result<NativeV1> {
        let mut native = self.native.clone();
        native.clips[1].source_in = range.start;
        native.clips[1].source_out = range.end;
        let spans = native
            .spans()
            .context("Новая обрезка B превышает исходный кадровый бюджет Native V1")?;
        let [left, b, right] = spans.as_slice() else {
            bail!("Монтаж больше не состоит из трёх ракурсов A/B/A");
        };
        ensure!(
            [*left, *right] == [self.spans[0], self.spans[2]]
                && (b.id, b.start, b.end)
                    == (self.spans[1].id, self.spans[1].start, self.spans[1].end),
            "Перенастройка ракурса не сохранила фиксированные границы Program"
        );
        Ok(native)
    }
}

fn triplet(cut: &Timeline, middle_id: u64) -> Result<Triplet<'_>> {
    let [left, middle, right] = cut.base.clips.as_slice() else {
        bail!("Нужен существующий монтаж ровно из трёх клипов A/B/A");
    };
    ensure!(
        middle.id == middle_id,
        "Выберите средний клип B существующего монтажа A/B/A"
    );
    let [master] = cut.audio.as_slice() else {
        bail!("Нужен ровно один независимый мастер A1");
    };
    ensure!(
        cut.transitions.is_empty()
            && cut.transition_projections.is_empty()
            && cut.transition_graphs.is_empty()
            && cut.motion_transitions.is_empty()
            && cut.detached_audio.is_empty()
            && cut.overlays.is_empty()
            && cut.overlay_tracks.is_empty()
            && cut.scenes3d.is_empty()
            && cut.scene_clips.is_empty()
            && cut.titles.is_empty()
            && cut.title_styles.is_empty()
            && cut.captions.is_empty()
            && cut.visual_fx.is_empty()
            && cut.transform_fx.is_empty()
            && cut.primary_retimes.is_empty()
            && cut.speed_curves.is_empty()
            && cut.color_grades.is_empty()
            && cut.motion_blurs.is_empty()
            && cut.motion_bindings.is_empty()
            && cut.motion_source_paced.is_empty()
            && cut.impact_pulses.is_empty()
            && cut.impact_chroma.is_empty()
            && cut.impact_duck_offsets.is_empty()
            && cut.impact_flash_offsets.is_empty()
            && cut.impact_x_displacement.is_none()
            && cut.motion_stabilize.is_none()
            && cut.temporal_strokes.is_empty()
            && cut.temporal_follows.is_empty()
            && cut.temporal_impacts.is_empty()
            && cut.track_matte.is_none()
            && cut.pip_chroma.is_none()
            && cut.source_relink_pin.is_none()
            && cut.source_relink_group_pin.is_none()
            && cut.hfr_pitch_audio.is_none()
            && cut.a1_gain_envelope.is_none()
            && cut.a1_bell_eq.is_none()
            && cut.a1_compressor.is_none()
            && cut.v1_sdr_lut.is_none()
            && cut.track_locks.audio_sync.is_empty(),
        "Перенастройка требует обычный монтаж A/B/A без эффектов, дополнительных слоёв и синхронных блокировок"
    );
    cut.base.validate()?;
    let native = cut
        .native_v1
        .as_ref()
        .context("Нужна точная кадровая сетка Native V1")?;
    let fps = cut.base.fps;
    ensure!(
        matches!(fps, 24 | 60 | 120) && native.fps == fps && native.clips.len() == 3,
        "Монтаж A/B/A должен использовать общий Native V1 при 24, 60 или 120 кадрах/с"
    );
    native.validate_against(cut)?;
    let [l, b, r]: [NativeSpan; 3] = native
        .spans()?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Native V1 не описывает три клипа A/B/A"))?;
    ensure!(
        l.start == 0
            && l.end == b.start
            && b.end == r.start
            && l.source_out.checked_add(b.end - b.start) == Some(r.source_in),
        "Нужен непрерывный монтаж A/B/A без зазоров и с непрерывной шкалой исходника A"
    );
    ensure!(
        left.media.has_audio
            && left.media == right.media
            && left.media.path.as_os_str() == right.media.path.as_os_str()
            && left.media.path != middle.media.path
            && direct_local(&left.media.path)
            && direct_local(&middle.media.path)
            && cut.base.clips.iter().all(|clip| clip.volume == 0.0),
        "Нужны два локальных оригинала A/B, один точный путь к обоим фрагментам A и выключенный звук V1"
    );
    ensure!(
        master.id != 0
            && ![l.id, b.id, r.id].contains(&master.id)
            && master.track == A1
            && master.path.as_os_str() == left.media.path.as_os_str()
            && master.gain > 0.0
            && master.gain <= 2.0
            && cut.is_track_enabled(TrackKind::Audio, A1)
            && cut.track_locks.is_edit_locked(Lane::Audio(A1)),
        "Мастер A1 должен быть отдельным, включённым, заблокированным и ссылаться на точный путь оригинала A"
    );
    let master_len = master
        .out_ms
        .checked_sub(master.in_ms)
        .filter(|&n| n != 0 && master.out_ms <= master.source_duration_ms)
        .context("Неверная обрезка мастера A1")?;
    let master_out = master
        .start_ms
        .checked_add(master_len)
        .context("Конец мастера A1 вне шкалы Program")?;
    let rate = u128::from(fps);
    ensure!(
        u128::from(master.start_ms) * rate <= u128::from(b.start) * 1_000
            && u128::from(b.end) * 1_000 <= u128::from(master_out) * rate,
        "Мастер A1 должен полностью покрывать фиксированное окно B"
    );
    Ok(Triplet {
        a: &left.media,
        b: &middle.media,
        fps,
        native,
        spans: [l, b, r],
        a1_id: master.id,
    })
}

fn direct_local(path: &Path) -> bool {
    path.is_absolute()
        && is_local(path)
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov"))
}

fn require_editable(cut: &Timeline) -> Result<()> {
    ensure!(
        !cut.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед изменением привязки ракурса"
    );
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка ракурсов A/B отменена"
    );
    Ok(())
}

fn snapshot_seal(cut: &Timeline) -> Result<String> {
    struct BoundedHash {
        sha: Sha256,
        remaining: usize,
    }
    impl Write for BoundedHash {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.remaining = self
                .remaining
                .checked_sub(data.len())
                .ok_or_else(|| io::Error::other("Снимок ракурсов A/B превышает 16 МиБ"))?;
            self.sha.update(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut sink = BoundedHash {
        sha: Sha256::new(),
        remaining: MAX_SNAPSHOT_BYTES,
    };
    sink.sha.update(b"kadrs.angle-alignment.review.v1\0");
    serde_json::to_writer(&mut sink, cut)
        .context("Не удалось закрепить точный снимок монтажа A/B/A")?;
    Ok(sink.sha.finish_hex())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Clip, native_v1::NativeClip, rhythm::BeatMarker, timeline::AudioClip};

    fn fixture(root: &Path, fps: u32) -> Result<Timeline> {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        let a = Media {
            path: root.join("first-a.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        };
        let b = Media {
            path: root.join("second-b.mov"),
            ..a.clone()
        };
        cut.base.clips = [a.clone(), b, a.clone()]
            .into_iter()
            .enumerate()
            .map(|(i, media)| Clip {
                id: i as u64 + 1,
                media,
                in_ms: 0,
                out_ms: 2_000,
                blur_frames: 0,
                volume: 0.0,
            })
            .collect();
        let native = NativeV1 {
            fps,
            clips: [(1, 4, 16), (2, 10, 22), (3, 28, 40)]
                .into_iter()
                .map(|(id, source_in, source_out)| NativeClip {
                    id,
                    gap: 0,
                    source_in,
                    source_out,
                })
                .collect(),
        };
        native.apply_projection(&mut cut)?;
        cut.native_v1 = Some(native);
        cut.v1_gaps.insert(1, 0);
        cut.audio.push(AudioClip {
            id: 4,
            path: a.path,
            track: 0,
            source_duration_ms: 2_000,
            in_ms: 137,
            out_ms: 1_937,
            start_ms: 55,
            gain: 0.75,
        });
        cut.set_edit_lock(Lane::Audio(0), true)?;
        cut.set_beat_markers(vec![BeatMarker {
            id: 10,
            sample: 7_213,
        }])?;
        cut.validate()?;
        Ok(cut)
    }

    fn hashes() -> [RelinkFingerprint; 2] {
        [
            RelinkFingerprint {
                bytes: 42,
                sha256: "1".repeat(64),
            },
            RelinkFingerprint {
                bytes: 43,
                sha256: "2".repeat(64),
            },
        ]
    }

    #[test]
    fn exact_surviving_a_ordinals_and_only_b_source_window_change() -> Result<()> {
        let root = tempfile::tempdir()?;
        let [a_hash, b_hash] = hashes();
        for fps in [24, 60, 120] {
            let cut = fixture(root.path(), fps)?;
            let baseline = serde_json::to_vec(&cut)?;
            assert_eq!(source_for_anchor(&cut, 2, 11)?, &cut.base.clips[0].media);
            assert_eq!(source_for_anchor(&cut, 2, 24)?, &cut.base.clips[2].media);
            assert!(source_for_anchor(&cut, 2, 12).is_err());
            assert!(source_for_anchor(&cut, 2, 23).is_err());
            assert!(source_for_anchor(&cut, 2, 36).is_err());
            assert!(source_for_anchor(&cut, 1, 8).is_err());
            assert!(AlignPlan::new(&cut, 2, 26, 13).is_err()); // Source IN = -1.
            let keep = AlignPlan::new(&cut, 2, 8, 6)?;
            assert_eq!(keep.source_range(), keep.old_source_range());
            let adopted = keep.stage_candidate(&cut, keep.binding(&a_hash, &b_hash))?;
            assert_eq!(adopted.base, cut.base);
            assert_eq!(adopted.angle_alignment().unwrap().a_source_anchor(), 12);
            let plan = AlignPlan::new(&adopted, 2, 26, 27)?;
            assert_eq!(plan.program_range(), 12..24);
            assert_eq!(plan.old_source_range(), 10..22);
            assert_eq!(plan.source_range(), 13..25);
            let fixed = plan.stage_candidate(&adopted, plan.binding(&a_hash, &b_hash))?;
            assert_eq!(fixed.angle_alignment().unwrap().anchors(), (26, 27));
            assert_eq!(fixed.angle_alignment().unwrap().a_source_anchor(), 30);
            assert_eq!(fixed.base.clips[0], cut.base.clips[0]);
            assert_eq!(fixed.base.clips[2], cut.base.clips[2]);
            assert_eq!(fixed.audio, cut.audio);
            assert_eq!(fixed.beat_markers, cut.beat_markers);
            assert_eq!(fixed.v1_gaps, cut.v1_gaps);
            assert_eq!(serde_json::to_vec(&cut)?, baseline);
        }
        Ok(())
    }

    #[test]
    fn strict_binding_and_clear_never_need_original_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let [a, b] = hashes();
        let input = fixture(root.path(), 24)?;
        let plan = AlignPlan::new(&input, 2, 26, 27)?;
        let binding = plan.binding(&a, &b);
        let wire = serde_json::to_string(&binding)?;
        assert_eq!(serde_json::from_str::<AngleBinding>(&wire)?, binding);
        for bad in [
            "null".to_owned(),
            "[1,2,3,4,24,12,24,26,30,27,42,43]".to_owned(),
            wire.replace("\"middle_id\":2", "\"middle_id\":2,\"middle_id\":2"),
            wire.replace(
                "\"middle_id\":2",
                "\"middle_id\":2,\"path\":\"unexpected.mov\"",
            ),
            wire.replace("\"middle_id\":2", "\"middle_id\":1"),
            wire.replace("\"program_anchor\":26", "\"program_anchor\":12"),
            wire.replace(&"2".repeat(64), &"1".repeat(64))
                .replace("\"bytes\":43", "\"bytes\":42"),
        ] {
            assert!(serde_json::from_str::<AngleBinding>(&bad).is_err(), "{bad}");
        }
        let mut cut = plan.stage_candidate(&input, binding)?;
        cut.track_locks.v1_edit = true;
        cut.validate()?; // Locking V1 does not make an installed binding unreadable.
        assert!(clear(&mut cut, 2).is_err());
        assert!(AlignPlan::new(&cut, 2, 26, 27).is_err());
        cut.track_locks.v1_edit = false;
        assert!(clear(&mut cut, 1).is_err());
        let mut normalized = cut.clone();
        normalized.angle_alignment = None;
        assert!(clear(&mut cut, 2)?);
        assert!(!clear(&mut cut, 2)?);
        assert_eq!(serde_json::to_vec(&cut)?, serde_json::to_vec(&normalized)?);
        Ok(())
    }

    #[test]
    fn altered_a_source_anchor_and_unprotected_audio_do_not_pass() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cut = fixture(root.path(), 24)?;
        let [a, b] = hashes();
        let plan = AlignPlan::new(&cut, 2, 26, 27)?;
        let fixed = plan.stage_candidate(&cut, plan.binding(&a, &b))?;
        let mut slipped = fixed.clone();
        let mut clock = slipped.native_v1.as_ref().unwrap().clone();
        for index in [0, 2] {
            clock.clips[index].source_in += 1;
            clock.clips[index].source_out += 1;
        }
        clock.apply_projection(&mut slipped)?;
        slipped.native_v1 = Some(clock);
        assert!(validate_bound_state(&slipped, slipped.angle_alignment().unwrap()).is_err());
        let mut variant = cut.clone();
        variant.audio[0].path = root.path().join(".").join("first-a.mp4");
        assert_eq!(variant, cut);
        assert!(AlignPlan::new(&variant, 2, 26, 27).is_err());
        variant = cut.clone();
        variant.track_locks.audio_edit.clear();
        assert!(AlignPlan::new(&variant, 2, 26, 27).is_err());
        variant = cut;
        variant.audio[0].start_ms = 501; // Actual B begins at 500 ms.
        assert!(AlignPlan::new(&variant, 2, 26, 27).is_err());
        Ok(())
    }
}
