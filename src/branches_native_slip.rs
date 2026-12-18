//! Pure, deliberately separate Native V1 Slip review. The Branch Store
//! proves parentage; the source worker proves the physical file. This
//! layer proves the only possible timeline edit, without touching storage.

use crate::{
    catalog_assets::Sha256,
    model::Media,
    native_v1::NativeSpan,
    precision_edit::{plan_native, Operation},
    timeline::Timeline,
    track_locks::Lane,
};
use anyhow::{ensure, Context, Result};
use std::{
    fmt,
    io::{self, Write},
    path::Path,
    sync::Arc,
};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeSlipChoice {
    KeepCurrent,
    TakeIncoming,
}

/// A validated, detached review. Captured children are shared by clones,
/// not re-cloned in the worker queue. The fingerprints bind the separate
/// source witness, but all state comparisons here also require exact bytes.
#[derive(Clone)]
pub struct NativeSlipReview {
    clip_id: u64,
    fps: u32,
    media: Media,
    parent_span: NativeSpan,
    current_span: NativeSpan,
    incoming_span: NativeSpan,
    current: Arc<Timeline>,
    incoming: Arc<Timeline>,
    fingerprints: [String; 3],
}

impl fmt::Debug for NativeSlipReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeSlipReview")
            .field("clip_id", &self.clip_id)
            .field("fps", &self.fps)
            .field("parent_span", &self.parent_span)
            .field("current_span", &self.current_span)
            .field("incoming_span", &self.incoming_span)
            .field("conflict", &self.conflict())
            .finish_non_exhaustive()
    }
}

impl NativeSlipReview {
    /// Bound an authored snapshot before a caller clones it for a worker.
    /// This alone is not eligibility, ancestry, or a source proof.
    pub fn preflight_capture(timeline: &Timeline) -> Result<()> {
        write_bounded(timeline, io::sink())
    }

    /// Check a prospective sibling against its explicit parent. Identical
    /// children are allowed, e.g. to capture the current side before Slip.
    pub fn validate_child(parent: &Timeline, child: &Timeline, clip_id: u64) -> Result<()> {
        Self::preflight_capture(parent)?;
        Self::preflight_capture(child)?;
        let prior = eligible(parent, clip_id).context("Общий предок Native Slip не подходит")?;
        let next = eligible(child, clip_id).context("Дочерняя ветка Native Slip не подходит")?;
        prove_child(parent, prior, child, next)?;
        Ok(())
    }

    pub fn new(
        parent: &Timeline,
        current: &Timeline,
        incoming: &Timeline,
        clip_id: u64,
    ) -> Result<Self> {
        // Bound every input before either the native planner or this review
        // can clone it. Hashing is streaming and does not store three wires.
        let fingerprints = [
            snapshot_hash(parent)?,
            snapshot_hash(current)?,
            snapshot_hash(incoming)?,
        ];
        let prior = eligible(parent, clip_id).context("Общий предок Native Slip не подходит")?;
        let here = eligible(current, clip_id).context("Текущая ветка Native Slip не подходит")?;
        let there =
            eligible(incoming, clip_id).context("Входящая ветка Native Slip не подходит")?;
        prove_child(parent, prior, current, here)
            .context("Текущая ветка содержит не только выбранный Native Slip")?;
        let shift = prove_child(parent, prior, incoming, there)
            .context("Входящая ветка содержит не только выбранный Native Slip")?;
        ensure!(
            shift != 0,
            "Во входящей ветке нет сдвига выбранного клипа относительно общего предка"
        );
        Ok(Self {
            clip_id,
            fps: prior.fps,
            media: prior.media.clone(),
            parent_span: prior.span,
            current_span: here.span,
            incoming_span: there.span,
            current: Arc::new(current.clone()),
            incoming: Arc::new(incoming.clone()),
            fingerprints,
        })
    }

    pub fn clip_id(&self) -> u64 {
        self.clip_id
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn media(&self) -> &Media {
        &self.media
    }

    pub fn max_source_out(&self) -> u64 {
        self.parent_span
            .source_out
            .max(self.current_span.source_out)
            .max(self.incoming_span.source_out)
    }

    /// Both siblings shifted this clip away from the parent, differently.
    /// Identical shifts are already merged and must not write recovery data.
    pub fn conflict(&self) -> bool {
        self.current_span != self.parent_span && self.current_span != self.incoming_span
    }

    pub fn parent_span(&self) -> NativeSpan {
        self.parent_span
    }

    pub fn current_span(&self) -> NativeSpan {
        self.current_span
    }

    pub fn incoming_span(&self) -> NativeSpan {
        self.incoming_span
    }

    /// Bind an independently acquired source witness to these three full
    /// snapshots, in parent/current/incoming order.
    pub(crate) fn source_proof_binding(&self) -> [&str; 3] {
        self.fingerprints.each_ref().map(String::as_str)
    }

    /// A no-op choice is stale too if the live edit is no longer the one
    /// reviewed. Compare typed state and exact canonical persisted bytes.
    pub fn revalidate_live(&self, current: &Timeline) -> Result<()> {
        Self::preflight_capture(current)?;
        ensure!(
            exact_timeline(current, &self.current)?,
            "Текущий таймлайн изменился после просмотра Native Slip; проверьте ветки заново"
        );
        Ok(())
    }

    pub fn stage(
        &self,
        current: &Timeline,
        choice: Option<NativeSlipChoice>,
    ) -> Result<Option<Timeline>> {
        self.revalidate_live(current)?;
        let choice = choice.context(if self.conflict() {
            "Для разных сдвигов Native Slip явно выберите «Сохранить текущую» или «Взять входящую»"
        } else {
            "Подтвердите сохранение текущей или перенос входящей ветки Native Slip"
        })?;
        if choice == NativeSlipChoice::KeepCurrent || self.current_span == self.incoming_span {
            return Ok(None);
        }
        let rebuilt = reconstruct(current, self.current_span, self.incoming_span)?;
        ensure!(
            exact_timeline(&rebuilt, &self.incoming)?,
            "Проверенный Native Slip не восстановил полное состояние входящей ветки"
        );
        Ok(Some(rebuilt))
    }
}

#[derive(Clone, Copy)]
struct Eligible<'a> {
    fps: u32,
    span: NativeSpan,
    media: &'a Media,
}

fn eligible(timeline: &Timeline, clip_id: u64) -> Result<Eligible<'_>> {
    let native = timeline
        .native_v1
        .as_ref()
        .context("Для переноса нужен уже включённый Native V1")?;
    let fps = timeline.base.fps;
    ensure!(
        matches!(fps, 24 | 60 | 120) && native.fps == fps,
        "Перенос Native Slip поддерживает только общую кадровую сетку 24, 60 или 120 FPS"
    );
    ensure!(
        !timeline.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед переносом Native Slip"
    );
    ensure!(
        timeline.overlays.is_empty() && timeline.track_matte.is_none(),
        "Перенос Native Slip в этом режиме не поддерживает видеоналожения и маску дорожки"
    );
    let clip = timeline
        .base
        .clips
        .iter()
        .find(|clip| clip.id == clip_id)
        .context("Выберите существующий клип V1 для переноса Native Slip")?;
    ensure!(
        !clip.media.has_audio,
        "Для переноса Native Slip нужен исходник без встроенного звука; нулевая громкость не подходит"
    );
    ensure!(
        syntactically_local(&clip.media.path),
        "Для переноса Native Slip нужен локальный исходник с абсолютным путём"
    );
    ensure!(
        clip.blur_frames == 0
            && timeline.primary_retime(clip_id).is_identity()
            && !timeline.speed_curves.contains_key(&clip_id)
            && !timeline.color_grades.contains_key(&clip_id)
            && !timeline.motion_blurs.contains_key(&clip_id)
            && !timeline.temporal_strokes.contains_key(&clip_id)
            && !timeline.temporal_follows.contains_key(&clip_id)
            && !timeline.temporal_impacts.contains_key(&clip_id)
            && !timeline.motion_bindings.contains_key(&clip_id)
            && !timeline.visual_fx.contains_key(&clip_id)
            && !timeline.transform_fx.contains_key(&clip_id)
            && timeline
                .v1_sdr_lut
                .as_ref()
                .is_none_or(|lut| lut.clip_id != clip_id),
        "С выбранного клипа Native Slip нужно снять эффекты, LUT и изменения скорости"
    );
    timeline
        .validate()
        .context("Исходный Native V1 не прошёл проверку")?;
    let span = native
        .spans()?
        .into_iter()
        .find(|span| span.id == clip_id)
        .context("Выбранный клип V1 не имеет точного кадрового диапазона")?;
    Ok(Eligible {
        fps,
        span,
        media: &clip.media,
    })
}

fn syntactically_local(path: &Path) -> bool {
    if !path.is_absolute() || path.to_string_lossy().contains("://") {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    !path.to_string_lossy().starts_with("//")
}

fn prove_child(
    parent: &Timeline,
    prior: Eligible<'_>,
    child: &Timeline,
    after: Eligible<'_>,
) -> Result<i64> {
    ensure!(
        prior.fps == after.fps && prior.media == after.media,
        "Ветка изменила исходник или частоту выбранного клипа Native Slip"
    );
    // The Native planner canonically omits explicit zero gaps. In this
    // narrow transfer even a rewrite of those unrelated stored keys fails.
    ensure!(
        parent.v1_gaps == child.v1_gaps,
        "Ветка изменила сведения о зазорах V1, а Native Slip сохраняет их"
    );
    let delta = slip_delta(prior.span, after.span)?;
    let equal = if delta == 0 {
        exact_timeline(parent, child)?
    } else {
        let rebuilt = reconstruct(parent, prior.span, after.span)?;
        exact_timeline(&rebuilt, child)?
    };
    ensure!(
        equal,
        "Ветка изменила данные за пределами Source IN/OUT и совместимого отображения выбранного клипа"
    );
    Ok(delta)
}

fn slip_delta(from: NativeSpan, to: NativeSpan) -> Result<i64> {
    ensure!(
        (from.id, from.start, from.end) == (to.id, to.start, to.end),
        "Native Slip должен сохранить клип и обе точные границы Program"
    );
    let input = i128::from(to.source_in) - i128::from(from.source_in);
    let output = i128::from(to.source_out) - i128::from(from.source_out);
    ensure!(
        input == output,
        "Native Slip должен одинаково сдвинуть обе границы исходника"
    );
    i64::try_from(input).context("Сдвиг Native Slip вне допустимого кадрового диапазона")
}

fn reconstruct(timeline: &Timeline, from: NativeSpan, to: NativeSpan) -> Result<Timeline> {
    let delta = slip_delta(from, to)?;
    let planned = plan_native(timeline, from.id, Operation::Slip, delta, false)?
        .context("Native Slip не создал изменённого диапазона")?;
    let row = |span: NativeSpan| [span.start, span.end, span.source_in, span.source_out];
    ensure!(
        planned.proof_ids.as_slice() == [from.id]
            && matches!(planned.changes.as_slice(), [change]
                if change.id == from.id && change.before == row(from) && change.after == row(to))
            && planned.timeline.v1_gaps == timeline.v1_gaps,
        "Native Slip запланировал изменения за пределами выбранного диапазона"
    );
    Ok(planned.timeline)
}

struct Cap<W> {
    output: W,
    written: usize,
}

impl<W: Write> Write for Cap<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written = self
            .written
            .checked_add(bytes.len())
            .filter(|&len| len <= MAX_SNAPSHOT_BYTES)
            .ok_or_else(|| io::Error::other("Снимок Native Slip превышает лимит 16 МиБ"))?;
        self.output.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn write_bounded<W: Write>(timeline: &Timeline, output: W) -> Result<()> {
    serde_json::to_writer(Cap { output, written: 0 }, timeline)
        .context("Не удалось проверить ограниченный снимок Native Slip")
}

struct Digest(Sha256);
impl Write for Digest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn snapshot_hash(timeline: &Timeline) -> Result<String> {
    let mut hash = Digest(Sha256::new());
    hash.0.update(b"kadrs.branches.native-slip.snapshot.v1\0");
    write_bounded(timeline, &mut hash)?;
    Ok(hash.0.finish_hex())
}

#[derive(Default)]
struct Buffer(Vec<u8>);
impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let need = self.0.len() + bytes.len(); // Cap checked before dispatch.
        if need > self.0.capacity() {
            let reserve = need
                .max(self.0.capacity().saturating_mul(2))
                .min(MAX_SNAPSHOT_BYTES);
            self.0
                .try_reserve_exact(reserve - self.0.len())
                .map_err(io::Error::other)?;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ExactMatch<'a> {
    rest: &'a [u8],
    same: bool,
}

impl Write for ExactMatch<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(next) = self.rest.get(..bytes.len()) {
            self.same &= next == bytes;
            self.rest = &self.rest[bytes.len()..];
        } else {
            self.same = false;
            self.rest = &[];
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn exact_timeline(a: &Timeline, b: &Timeline) -> Result<bool> {
    // Typed equality also notices data omitted by .kadrs serialization;
    // exact wire comparison additionally detects signed zeros, not just
    // differences visible in Rust PartialEq. One bounded wire is enough.
    if a != b {
        return Ok(false);
    }
    let mut wire = Buffer::default();
    write_bounded(a, &mut wire)?;
    let mut compare = ExactMatch {
        rest: &wire.0,
        same: true,
    };
    write_bounded(b, &mut compare)?;
    Ok(compare.same && compare.rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        grade::ColorGrade,
        native_v1::{NativeClip, NativeV1},
        retime::Retime,
        timeline::{AudioClip, Overlay, Title},
    };
    use std::path::PathBuf;

    fn media(name: &str) -> Media {
        Media {
            path: PathBuf::from(format!("/offline-test-originals/{name}.mp4")),
            duration_ms: 7_000,
            has_audio: false,
        }
    }

    fn fixture(fps: u32) -> Result<(Timeline, [u64; 3])> {
        let mut t = Timeline::default();
        t.base.fps = fps;
        let ids = [
            t.base.append(media("left"))?,
            t.base.append(media("selected"))?,
            t.base.append(media("right"))?,
        ];
        // Includes a non-grid selected trim, leading/interior gaps, and a
        // separate A1 with no coupling to selected embedded audio data.
        let native = NativeV1 {
            fps,
            clips: vec![
                NativeClip {
                    id: ids[0],
                    gap: 1,
                    source_in: 4,
                    source_out: 22,
                },
                NativeClip {
                    id: ids[1],
                    gap: 7,
                    source_in: 19,
                    source_out: 54,
                },
                NativeClip {
                    id: ids[2],
                    gap: 4,
                    source_in: 9,
                    source_out: 33,
                },
            ],
        };
        native.apply_projection(&mut t)?;
        t.native_v1 = Some(native);
        t.audio.push(AudioClip {
            id: 101,
            path: PathBuf::from("/offline-test-originals/independent.wav"),
            source_duration_ms: 500,
            in_ms: 31,
            out_ms: 231,
            start_ms: 97,
            track: 0,
            gain: 0.0,
        });
        t.validate()?;
        Ok((t, ids))
    }

    fn edit(t: &Timeline, id: u64, op: Operation, delta: i64) -> Result<Timeline> {
        Ok(plan_native(t, id, op, delta, false)?
            .context("missing edit")?
            .timeline)
    }

    #[test]
    fn real_native_slip_planner_reconstructs_children_and_preserves_every_outside_frame(
    ) -> Result<()> {
        for fps in [24, 60, 120] {
            let (parent, [left, id, right]) = fixture(fps)?;
            let incoming = edit(&parent, id, Operation::Slip, 5)?;
            NativeSlipReview::validate_child(&parent, &parent, id)?;
            NativeSlipReview::validate_child(&parent, &incoming, id)?;
            let review = NativeSlipReview::new(&parent, &parent, &incoming, id)?;
            assert_eq!(review.clip_id(), id);
            assert_eq!(review.fps(), fps);
            assert_eq!(review.media(), &parent.base.clips[1].media);
            assert_eq!(
                (review.parent_span().start, review.parent_span().end),
                (26, 61)
            );
            assert_eq!(
                (
                    review.parent_span().source_in,
                    review.parent_span().source_out
                ),
                (19, 54)
            );
            assert_eq!(
                (
                    review.incoming_span().source_in,
                    review.incoming_span().source_out
                ),
                (24, 59)
            );
            assert_eq!(review.current_span(), review.parent_span());
            assert_eq!(review.max_source_out(), 59);
            assert!(!review.conflict());
            assert!(review.stage(&parent, None).is_err());
            assert!(review
                .stage(&parent, Some(NativeSlipChoice::KeepCurrent))?
                .is_none());

            let candidate = review
                .stage(&parent, Some(NativeSlipChoice::TakeIncoming))?
                .context("legitimate Slip should be adopted")?;
            assert!(exact_timeline(&candidate, &incoming)?);
            assert_eq!(candidate.audio, parent.audio);
            assert_eq!(candidate.duration_ms(), parent.duration_ms());
            for i in [0, 2] {
                assert_eq!(candidate.base.clips[i], parent.base.clips[i]);
                let was = parent.native_v1.as_ref().unwrap();
                let now = candidate.native_v1.as_ref().unwrap();
                assert_eq!(was.spans()?[i], now.spans()?[i]);
                assert_eq!(was.clips[i], now.clips[i]);
            }
            assert_eq!(candidate.gap_before(left), parent.gap_before(left));
            assert_eq!(candidate.gap_before(id), parent.gap_before(id));
            assert_eq!(candidate.gap_before(right), parent.gap_before(right));
            assert_eq!(parent.native_v1.as_ref().unwrap().clips[1].source_in, 19);
        }
        Ok(())
    }

    #[test]
    fn explicit_keep_take_and_already_identical_use_the_full_review_binding() -> Result<()> {
        let (parent, [_, id, _]) = fixture(120)?;
        let current = edit(&parent, id, Operation::Slip, 6)?;
        let incoming = edit(&parent, id, Operation::Slip, -3)?;
        let review = NativeSlipReview::new(&parent, &current, &incoming, id)?;
        assert!(review.conflict());
        assert_eq!(review.current_span().source_in, 25);
        assert_eq!(review.incoming_span().source_in, 16);
        assert_eq!(review.max_source_out(), 60);
        assert!(review.stage(&current, None).is_err());
        assert!(review
            .stage(&current, Some(NativeSlipChoice::KeepCurrent))?
            .is_none());
        assert!(exact_timeline(
            review
                .stage(&current, Some(NativeSlipChoice::TakeIncoming))?
                .as_ref()
                .unwrap(),
            &incoming,
        )?);
        assert_eq!(
            review.source_proof_binding(),
            review.clone().source_proof_binding()
        );
        assert!(review
            .source_proof_binding()
            .iter()
            .all(|key| key.len() == 64));

        let changed_incoming = edit(&parent, id, Operation::Slip, -2)?;
        let different = NativeSlipReview::new(&parent, &current, &changed_incoming, id)?;
        assert_eq!(review.max_source_out(), different.max_source_out());
        assert_ne!(
            review.source_proof_binding(),
            different.source_proof_binding()
        );

        let same = NativeSlipReview::new(&parent, &incoming, &incoming, id)?;
        assert!(!same.conflict());
        assert!(same
            .stage(&incoming, Some(NativeSlipChoice::TakeIncoming))?
            .is_none());
        assert!(NativeSlipReview::new(&parent, &current, &parent, id).is_err());
        Ok(())
    }

    #[test]
    fn signed_zero_is_detected_in_children_and_live_rechecks_for_every_choice() -> Result<()> {
        let (parent, [_, id, _]) = fixture(60)?;
        let current = edit(&parent, id, Operation::Slip, -1)?;
        let incoming = edit(&parent, id, Operation::Slip, 2)?;
        let mut forged = incoming.clone();
        forged.audio[0].gain = -0.0;
        assert_eq!(incoming, forged, "ordinary Rust equality hides signed zero");
        assert!(!exact_timeline(&incoming, &forged)?);
        assert!(NativeSlipReview::validate_child(&parent, &forged, id).is_err());
        assert!(NativeSlipReview::new(&parent, &current, &forged, id).is_err());

        let review = NativeSlipReview::new(&parent, &current, &incoming, id)?;
        let mut stale = current.clone();
        stale.audio[0].gain = -0.0;
        assert_eq!(current, stale);
        assert!(review.revalidate_live(&stale).is_err());
        for choice in [
            Some(NativeSlipChoice::KeepCurrent),
            Some(NativeSlipChoice::TakeIncoming),
            None,
        ] {
            assert!(review.stage(&stale, choice).is_err());
        }
        assert!(stale.audio[0].gain.is_sign_negative());
        assert!(!current.audio[0].gain.is_sign_negative());
        Ok(())
    }

    #[test]
    fn refuses_unrelated_clips_path_audio_scope_locks_and_another_native_operation() -> Result<()> {
        let (parent, [left, id, _]) = fixture(120)?;
        let other_clip = edit(&parent, left, Operation::Slip, 3)?;
        let ripple = edit(&parent, id, Operation::RippleHead, 1)?;
        let mut extra = edit(&parent, id, Operation::Slip, 2)?;
        extra.audio[0].gain = 0.1;
        assert!(NativeSlipReview::validate_child(&parent, &other_clip, id).is_err());
        assert!(NativeSlipReview::validate_child(&parent, &ripple, id).is_err());
        assert!(NativeSlipReview::validate_child(&parent, &extra, id).is_err());
        assert!(NativeSlipReview::new(&parent, &extra, &extra, id).is_err());
        assert!(NativeSlipReview::validate_child(&parent, &parent, 777).is_err());
        let mut renamed = edit(&parent, id, Operation::Slip, 3)?;
        renamed.base.clips[1].media.path = PathBuf::from("/offline-test-originals/renamed.mp4");
        assert!(NativeSlipReview::validate_child(&parent, &renamed, id).is_err());

        let mut audible = parent.clone();
        audible.base.clips[1].media.has_audio = true;
        audible.base.clips[1].volume = 0.0;
        let mut locked = parent.clone();
        locked.track_locks.v1_edit = true;
        let mut retimed = parent.clone();
        retimed
            .primary_retimes
            .insert(id, Retime::Forward { speed: 1.5 });
        let mut graded = parent.clone();
        graded.color_grades.insert(id, ColorGrade::default());
        let mut legacy = parent.clone();
        legacy.native_v1 = None;
        let (unsupported_fps, _) = fixture(30)?;
        let mut overlay = parent.clone();
        overlay.overlays.push(Overlay {
            id: 102,
            media: media("overlay"),
            in_ms: 0,
            out_ms: 100,
            start_ms: 0,
            x: 0.0,
            y: 0.0,
            width: 0.5,
            opacity: 1.0,
        });
        for wrong in [
            audible,
            locked,
            retimed,
            graded,
            legacy,
            unsupported_fps,
            overlay,
        ] {
            assert!(NativeSlipReview::validate_child(&wrong, &wrong, id).is_err());
        }
        Ok(())
    }

    #[test]
    fn refuses_even_unrelated_zero_gap_rewrites_and_preflights_memento_cap() -> Result<()> {
        let (mut parent, [_, id, right]) = fixture(120)?;
        // First give the right clip a real zero gap, then explicitly store
        // that zero in the shadow. A general Native planner normalizes it.
        let mut native = parent.native_v1.clone().unwrap();
        native.clips[2].gap = 0;
        native.apply_projection(&mut parent)?;
        parent.native_v1 = Some(native);
        parent.v1_gaps.insert(right, 0);
        parent.validate()?;
        NativeSlipReview::validate_child(&parent, &parent, id)?;
        let normalized = edit(&parent, id, Operation::Slip, 1)?;
        assert_eq!(normalized.gap_before(right), parent.gap_before(right));
        assert_ne!(normalized.v1_gaps, parent.v1_gaps);
        assert!(NativeSlipReview::validate_child(&parent, &normalized, id).is_err());

        let mut cap = Cap {
            output: io::sink(),
            written: MAX_SNAPSHOT_BYTES - 1,
        };
        cap.write_all(&[0])?;
        assert!(cap.write_all(&[0]).is_err());
        let mut unbounded = parent.clone();
        unbounded.titles.push(Title {
            id: 102,
            text: "x".repeat(MAX_SNAPSHOT_BYTES),
            start_ms: 0,
            end_ms: 100,
            x: 0.0,
            y: 0.0,
            size: 0.06,
            color: [255; 3],
        });
        let blocked = NativeSlipReview::new(&parent, &parent, &unbounded, id).unwrap_err();
        assert!(format!("{blocked:#}").contains("16 МиБ"), "{blocked:#}");
        Ok(())
    }
}
