//! Detached authoring for one manually positioned Impact catalog marker.
//! This module has no media access or rendering. The review and ordinary
//! Apply paths use exactly the same immutable clock coordinates and shape.

use crate::{
    catalog_assets::Sha256,
    compose::canonical_program_frames,
    impact::{ImpactPulse, IMPACT_SAMPLE_RATE, MAX_IMPACT_PULSES},
    impact_preview::{MAX_IMPACT_REVIEW_ITEMS, MAX_IMPACT_REVIEW_MS},
    impact_v2::{ImpactChroma, ImpactPresetFx},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    io::{self, Write},
};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CatalogDraft {
    base: Timeline,
    base_digest: String,
    pulse: ImpactPulse,
    preset: ImpactPresetFx,
}

impl CatalogDraft {
    /// Check that an explicit Review can capture a bounded owned timeline
    /// before dispatching it to a worker. This never clones, hashes, validates
    /// media or retains the serialized bytes. `new` still performs the full
    /// authored and exact Programme validation once on the captured state.
    pub fn preflight_capture(cut: &Timeline) -> Result<()> {
        check_scope(cut)?;
        check_capacity(cut)?;
        serde_json::to_writer(SnapshotBudget::new(None), cut)
            .context("Нельзя закрепить ограниченный снимок проекта для Impact")
    }

    pub fn new(cut: &Timeline, peak_sample: u64, preset: ImpactPresetFx) -> Result<Self> {
        preset.validate().context("Неверные параметры Impact")?;
        ensure!(
            has_enabled_channel(preset),
            "Включите хотя бы один канал Impact с ненулевым действием"
        );
        check_scope(cut)?;
        check_capacity(cut)?;
        // Check bounded representation before cloning potentially nested
        // project metadata. No JSON allocation/retention or file I/O.
        let base_digest = catalog_snapshot_digest(cut)?;
        cut.validate()
            .context("Неверный таймлайн для каталога Impact")?;
        ensure!(
            peak_sample < catalog_peak_end_sample(cut)?,
            "Точка Impact находится за пределами доступной части программы"
        );
        ensure!(
            cut.impact_pulses
                .iter()
                .all(|marker| marker.peak_sample != peak_sample),
            "Эта точка уже занята маркером Impact; выберите другой сэмпл"
        );
        // Impact has its own ID namespace. Include existing dormant markers
        // as well, so the new pulse cannot claim any current marker's identity.
        let id = cut
            .impact_pulses
            .iter()
            .map(|p| p.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("Нет свободного идентификатора маркера Impact")?;
        let pulse = ImpactPulse::from_preset(id, peak_sample, preset.shape)?;
        Ok(Self {
            base: cut.clone(),
            base_digest,
            pulse,
            preset,
        })
    }

    pub fn pulse(&self) -> ImpactPulse {
        self.pulse
    }

    pub fn preset(&self) -> ImpactPresetFx {
        self.preset
    }

    pub fn preview_timeline(&self, live: &Timeline) -> Result<Timeline> {
        let (pulses, chroma) = self.reviewed_changes(live)?;
        let mut candidate = live.clone();
        candidate.set_impact_state(pulses, chroma)?;
        Ok(candidate)
    }

    pub fn apply(&self, live: &mut Timeline) -> Result<u64> {
        let (pulses, chroma) = self.reviewed_changes(live)?;
        // The ordinary setter checks both layers (and any locked Brush
        // links) before touching the live timeline. No full project clone
        // is needed next to the caller's own Undo snapshot.
        live.set_impact_state(pulses, chroma)?;
        Ok(self.pulse.id)
    }

    fn reviewed_changes(
        &self,
        live: &Timeline,
    ) -> Result<(Vec<ImpactPulse>, BTreeMap<u64, ImpactChroma>)> {
        ensure!(
            live == &self.base && catalog_snapshot_digest(live)? == self.base_digest,
            "Проект изменился после создания черновика Impact; проверьте маркер заново"
        );
        let mut pulses = live.impact_pulses.clone();
        pulses.push(self.pulse);
        let mut chroma = live.impact_chroma.clone();
        if let Some(fx) = self.preset.chroma {
            chroma.insert(self.pulse.id, fx);
        }
        // Every prior pulse/ID (including existing Brush links) survives.
        Ok((pulses, chroma))
    }
}

pub(crate) fn has_enabled_channel(preset: ImpactPresetFx) -> bool {
    let intensity = preset.shape.intensity;
    intensity > 0.0
        && (intensity * preset.shape.flash > 0.0
            || intensity * preset.shape.duck > 0.0
            || preset
                .chroma
                .is_some_and(|fx| f64::from(intensity) * f64::from(fx.amount) >= 1.0))
}

fn check_capacity(cut: &Timeline) -> Result<()> {
    ensure!(
        cut.impact_pulses.len() < MAX_IMPACT_PULSES,
        "В проекте уже {MAX_IMPACT_PULSES} маркеров Impact"
    );
    Ok(())
}

fn check_scope(cut: &Timeline) -> Result<()> {
    ensure!(
        matches!(cut.base.fps, 24 | 60 | 120),
        "Каталог Impact поддерживает 24, 60 или 120 кадров/с"
    );
    let count = [
        cut.base.clips.len(),
        cut.audio.len(),
        cut.overlays.len(),
        cut.titles.len(),
        cut.captions.len(),
        cut.scene_clips.len(),
    ]
    .into_iter()
    .fold(0usize, usize::saturating_add);
    ensure!(
        !cut.base.clips.is_empty() && count <= MAX_IMPACT_REVIEW_ITEMS,
        "Каталог Impact требует V1 и не более {MAX_IMPACT_REVIEW_ITEMS} элементов проекта"
    );
    ensure!(
        cut.transitions.len() < cut.base.clips.len(),
        "Стыки проекта не соответствуют списку клипов V1"
    );
    ensure!(
        (1..=MAX_IMPACT_REVIEW_MS).contains(&cut.duration_ms()),
        "Каталог Impact поддерживает проекты длительностью до 30 секунд"
    );
    Ok(())
}

/// Use the compositor's actual plan, including canonical Native spans,
/// clock rounding, and the extra frame for very short legacy intervals.
pub(crate) fn catalog_program_frames(cut: &Timeline) -> Result<u64> {
    check_scope(cut)?;
    let frames = canonical_program_frames(cut)?;
    ensure!(
        frames <= MAX_IMPACT_REVIEW_MS * u64::from(cut.base.fps) / 1000,
        "Каталог Impact поддерживает до 30 секунд фактически выводимых кадров"
    );
    Ok(frames)
}

/// A new pulse must be active on the existing authored Impact clock, and
/// must refer to an actual rendered stereo sample. Both are half-open;
/// prohibit the few virtual tail samples introduced by rounding either
/// clock when their endpoints differ. Attack/decay use the normal
/// compositor's clipped support, never a moved or clamped peak.
pub(crate) fn catalog_peak_end_sample(cut: &Timeline) -> Result<u64> {
    let frames = catalog_program_frames(cut)?;
    let per_frame = u64::from(IMPACT_SAMPLE_RATE / cut.base.fps);
    let end = frames
        .checked_mul(per_frame)
        .context("Переполнение шкалы сэмплов Impact")?;
    Ok(end.min(cut.impact_canvas_end_sample()))
}

/// Exact authored snapshot without retaining a second encoded project.
/// Typed equality also stays in the caller: omitted/normalized fields are
/// semantically compared there, while hashing catches signed zero edits.
pub(crate) fn catalog_snapshot_digest(cut: &Timeline) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(b"kadrs.impact.catalog-draft.v1\0");
    let mut sink = SnapshotBudget::new(Some(digest));
    serde_json::to_writer(&mut sink, cut)
        .context("Нельзя закрепить ограниченный снимок проекта для Impact")?;
    Ok(sink
        .digest
        .expect("snapshot digest initialized")
        .finish_hex())
}

struct SnapshotBudget {
    remaining: usize,
    digest: Option<Sha256>,
}

impl SnapshotBudget {
    fn new(digest: Option<Sha256>) -> Self {
        Self {
            remaining: MAX_SNAPSHOT_BYTES,
            digest,
        }
    }
}

impl Write for SnapshotBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("Снимок проекта для Impact превышает 16 МиБ"))?;
        if let Some(digest) = &mut self.digest {
            digest.update(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        branches::BranchStore,
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        catalog_portable::{verify_portable_copy, write_portable_copy},
        impact::{self, ImpactPreset},
        impact_v2::{
            read_impact_preset_fx, write_impact_preset_fx_new, ImpactChroma, ImpactChromaDirection,
        },
        model::Media,
        native_v1::NativeV1,
        sdr_lut::CubeLut,
        sdr_lut_model::SdrLutApplication,
        temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
        temporal_impact::TemporalImpactBinding,
        timeline::Title,
        track_locks::Lane,
    };
    use serde_json::Value;
    use std::{fs, path::Path, sync::atomic::AtomicBool};

    fn fixture(dir: &Path, fps: u32, duration_ms: u64) -> Result<Timeline> {
        let mut t = Timeline::default();
        t.base.fps = fps;
        let path = dir.join("authored asset.mp4");
        fs::write(
            &path,
            b"storage-only authored fixture; deliberately not decoded",
        )?;
        t.append_video(Media {
            path,
            duration_ms,
            has_audio: false,
        })?;
        Ok(t)
    }

    fn mixed() -> ImpactPresetFx {
        ImpactPresetFx {
            shape: ImpactPreset::default(),
            chroma: Some(ImpactChroma {
                amount: 6,
                direction: ImpactChromaDirection::Left,
                offset_samples: 1237,
            }),
        }
    }

    #[test]
    fn exact_review_apply_one_new_marker_and_keep_bound_brush_under_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut live = fixture(dir.path(), 120, 4000)?;
        let old = ImpactPulse::from_preset(12, 48_050, ImpactPreset::default())?;
        let old_chroma = mixed().chroma.unwrap();
        live.set_impact_state(vec![old], [(old.id, old_chroma)].into())?;
        let clip = live.base.clips[0].id;
        live.set_temporal_strokes(
            clip,
            vec![TemporalStroke {
                id: 2,
                start_ms: 250,
                end_ms: 2200,
                mode: TemporalMode::Freeze { anchor_ms: 0 },
                points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                radius: 0.15,
                feather: 0.3,
                strength: 0.4,
            }],
        )?;
        let brush = TemporalImpactBinding {
            pulse_id: old.id,
            amount_permille: 800,
        };
        live.set_temporal_impact(clip, 2, Some(brush))?;
        live.set_edit_lock(Lane::V1, true)?;
        let baseline = live.clone();
        let edited = mixed(); // An edited value-copy, not a global template.
        let peak = 48_051; // Exact adjacent sample; overlapping bell, distinct marker.
        let draft = CatalogDraft::new(&live, peak, edited)?;
        assert_eq!(draft.pulse().id, 13);
        assert_eq!(draft.pulse().peak_sample, peak);
        assert_eq!(draft.preset(), edited);
        let review = draft.preview_timeline(&live)?;
        assert_eq!(live, baseline);
        assert_eq!(review.impact_pulses, [old, draft.pulse()]);
        assert_eq!(review.impact_chroma.get(&old.id), Some(&old_chroma));
        assert_eq!(review.impact_chroma.get(&13), edited.chroma.as_ref());
        assert_eq!(review.temporal_impacts, baseline.temporal_impacts);
        assert_eq!(review.temporal_impact(clip, 2), Some(brush));
        let mut unchanged = review.clone();
        unchanged.set_impact_state(
            baseline.impact_pulses.clone(),
            baseline.impact_chroma.clone(),
        )?;
        assert_eq!(unchanged, baseline);
        assert_eq!(review.duration_ms(), baseline.duration_ms());

        assert_eq!(draft.apply(&mut live)?, 13);
        assert_eq!(live, review);
        assert!(draft.apply(&mut live).is_err());
        assert_eq!(live, review);

        let mut stale = baseline.clone();
        stale.base.clips[0].volume = 0.67;
        let snapshot = stale.clone();
        assert!(draft.preview_timeline(&stale).is_err());
        assert!(draft.apply(&mut stale).is_err());
        assert_eq!(stale, snapshot);
        assert_ne!(snapshot, baseline);
        // Model is pure and leaves review status, project identity and Undo
        // to Studio; a newly created draft after any change is independent.
        assert!(CatalogDraft::new(&stale, peak, edited).is_ok());
        stale.base.clips[0].volume = 0.0;
        let signed_zero = CatalogDraft::new(&stale, peak, edited)?;
        let positive = stale.clone();
        stale.base.clips[0].volume = -0.0;
        assert_eq!(positive, stale); // typed float equality alone misses this edit
        assert!(signed_zero.apply(&mut stale).is_err());
        assert_eq!(stale.base.clips[0].volume.to_bits(), (-0.0_f32).to_bits());
        Ok(())
    }

    #[test]
    fn admissible_program_sample_limits_match_existing_nominal_and_native_clocks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let legacy = fixture(dir.path(), fps, 1000)?;
            assert_eq!(catalog_program_frames(&legacy)?, u64::from(fps));
            let end = 48_000;
            assert_eq!(catalog_peak_end_sample(&legacy)?, end);
            assert_eq!(
                CatalogDraft::new(&legacy, 0, mixed())?.pulse().peak_sample,
                0
            );
            assert_eq!(
                CatalogDraft::new(&legacy, end - 1, mixed())?
                    .pulse()
                    .peak_sample,
                end - 1
            );
            assert!(CatalogDraft::new(&legacy, end, mixed()).is_err());
            assert!(CatalogDraft::new(&legacy, u64::MAX, mixed()).is_err());

            let mut native = legacy.clone();
            let mut clock = NativeV1::from_legacy(&native)?;
            clock.clips[0].source_in = 5;
            clock.clips[0].source_out = 7;
            clock.apply_projection(&mut native)?;
            native.native_v1 = Some(clock);
            assert_eq!(catalog_program_frames(&native)?, 2);
            let true_end = 2 * 48_000 / u64::from(fps);
            let authored_end = native.impact_canvas_end_sample();
            assert_ne!(true_end, authored_end);
            let bound = true_end.min(authored_end);
            assert_eq!(catalog_peak_end_sample(&native)?, bound);
            assert_eq!(
                CatalogDraft::new(&native, bound - 1, mixed())?
                    .pulse()
                    .peak_sample,
                bound - 1
            );
            assert!(CatalogDraft::new(&native, bound, mixed()).is_err());
        }

        // A one-millisecond item can still add a full compositor frame.
        // All side-lane frame lengths share the existing minimum-one rule.
        let mut extra = fixture(dir.path(), 24, 124)?;
        extra.titles.push(Title {
            id: 2,
            text: "short real title".into(),
            start_ms: 124,
            end_ms: 125,
            x: 0.5,
            y: 0.5,
            size: 0.5,
            color: [255; 3],
        });
        assert_eq!(catalog_program_frames(&extra)?, 4);
        assert_eq!(catalog_peak_end_sample(&extra)?, 6_000);

        let mut over_frames = fixture(dir.path(), 24, 29_998)?;
        let tail = over_frames.append_video(Media {
            path: dir.path().join("1ms.mp4"),
            duration_ms: 1,
            has_audio: false,
        })?;
        over_frames.set_gap_before(tail, 1)?;
        assert_eq!(over_frames.duration_ms(), 30_000);
        assert_eq!(canonical_program_frames(&over_frames)?, 722);
        assert!(CatalogDraft::new(&over_frames, 1, mixed()).is_err());
        Ok(())
    }

    #[test]
    fn invalid_limits_bad_channels_occupied_peak_and_id_overflow_leave_original_unchanged(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let t = fixture(dir.path(), 60, 2000)?;
        let snap = t.clone();
        let mut inactive = ImpactPresetFx::default();
        inactive.shape.intensity = 0.0;
        assert!(CatalogDraft::new(&t, 100, inactive).is_err());
        inactive.shape.intensity = f32::NAN;
        assert!(CatalogDraft::new(&t, 100, inactive).is_err());
        inactive.shape.intensity = 0.01;
        inactive.shape.flash = 0.0;
        inactive.shape.duck = 0.0;
        assert!(CatalogDraft::new(&t, 100, inactive).is_err());
        inactive.chroma = mixed().chroma;
        assert!(CatalogDraft::new(&t, 100, inactive).is_err());
        inactive.shape.intensity = 1.0;
        assert!(CatalogDraft::new(&t, 100, inactive).is_ok()); // Chroma only
        inactive.chroma = None;
        inactive.shape.duck = 0.5;
        assert!(CatalogDraft::new(&t, 100, inactive).is_ok()); // Duck only
        inactive.shape.decay_samples = 0;
        assert!(CatalogDraft::new(&t, 100, inactive).is_err());
        assert_eq!(t, snap);

        let mut occupied = t.clone();
        let marker = ImpactPulse::from_preset(8, 100, mixed().shape)?;
        occupied.set_impact_pulses(vec![marker])?;
        assert!(CatalogDraft::new(&occupied, 100, mixed()).is_err());
        assert_eq!(occupied.impact_pulses, [marker]);
        let overflow = ImpactPulse::from_preset(u64::MAX, 400, mixed().shape)?;
        occupied.set_impact_pulses(vec![overflow])?;
        assert!(CatalogDraft::new(&occupied, 100, mixed()).is_err());
        assert_eq!(occupied.impact_pulses, [overflow]);

        let mut crowded = snap.clone();
        crowded.set_impact_pulses(
            (1..=MAX_IMPACT_PULSES as u64)
                .map(|id| ImpactPulse::from_preset(id, id * 10, mixed().shape))
                .collect::<Result<Vec<_>>>()?,
        )?;
        let old = crowded.clone();
        assert!(CatalogDraft::new(&crowded, 1000, mixed()).is_err());
        assert_eq!(crowded, old);
        crowded.set_impact_pulses(Vec::new())?;
        for id in 2..=40 {
            crowded.titles.push(Title {
                id,
                text: "bounded".into(),
                start_ms: 0,
                end_ms: 200,
                x: 0.4,
                y: 0.4,
                size: 0.5,
                color: [130; 3],
            });
        }
        CatalogDraft::preflight_capture(&crowded)?;
        assert!(CatalogDraft::new(&crowded, 100, mixed()).is_ok());
        let extra = crowded.titles[0].clone();
        crowded.titles.push(Title { id: 41, ..extra });
        assert!(CatalogDraft::preflight_capture(&crowded).is_err());
        assert!(CatalogDraft::new(&crowded, 100, mixed()).is_err());
        let at_limit = fixture(dir.path(), 60, 30_000)?;
        assert!(CatalogDraft::new(&at_limit, 1, mixed()).is_ok());
        let too_long = fixture(dir.path(), 60, 30_001)?;
        assert!(CatalogDraft::new(&too_long, 1, mixed()).is_err());
        let unsupported = fixture(dir.path(), 30, 2000)?;
        assert!(CatalogDraft::new(&unsupported, 1, mixed()).is_err());
        let empty = Timeline::default();
        assert!(CatalogDraft::new(&empty, 1, mixed()).is_err());
        let sink = SnapshotBudget {
            remaining: 4,
            digest: None,
        };
        assert!(serde_json::to_writer(sink, &"body larger than four bytes").is_err());
        Ok(())
    }

    #[test]
    fn old_preset_writers_existing_branch_policy_and_v36_portable_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut base = fixture(root, 120, 2000)?;
        let native = NativeV1::from_legacy(&base)?;
        base.native_v1 = Some(native);
        base.set_v1_sdr_lut(Some(SdrLutApplication {
            clip_id: base.base.clips[0].id,
            strength: 0,
            cube: CubeLut::parse(
                b"LUT_3D_SIZE 2\n1 0 0\n0 0 0\n1 1 0\n0 1 0\n1 0 1\n0 0 1\n1 1 1\n0 1 1\n",
            )?,
        }))?;
        let project = root.join("program.kadrs");
        base.save(&project)?;
        let original = fs::read(&project)?;
        let draft = CatalogDraft::new(&base, 76_543, mixed())?;
        let result = draft.preview_timeline(&base)?;
        assert_eq!(result.v1_sdr_lut, base.v1_sdr_lut);
        assert_eq!(result.native_v1, base.native_v1);
        assert_eq!(result.project_schema_version(), 36);

        let plain_shape = ImpactPresetFx {
            chroma: None,
            ..draft.preset()
        };
        let legacy = root.join("literal-old.kimpact");
        let v1 = root.join("v1.kimpact");
        let v2 = root.join("v2.kimpact");
        impact::write_preset_new(&legacy, &plain_shape.shape)?;
        write_impact_preset_fx_new(&v1, &plain_shape)?;
        assert_eq!(fs::read(&legacy)?, fs::read(&v1)?);
        write_impact_preset_fx_new(&v2, &draft.preset())?;
        assert_eq!(read_impact_preset_fx(&v1)?, plain_shape);
        assert_eq!(read_impact_preset_fx(&v2)?, draft.preset());
        for (path, version) in [(&v1, 1), (&v2, 2)] {
            let wire: Value = serde_json::from_slice(&fs::read(path)?)?;
            assert_eq!(wire["version"], version);
            assert!(wire.get("id").is_none());
            assert!(wire.get("peak_sample").is_none());
            assert!(wire.get("catalog").is_none());
        }

        let branches = BranchStore::for_project(&project)?;
        let old = branches.snapshot("Base", &base)?;
        let next = branches.snapshot("Impact", &result)?;
        assert_eq!(branches.load(old.id)?.1, base);
        assert_eq!(branches.load(next.id)?.1, result);
        let plan = MergePlan::compare(Some(&base), &base, &result)?;
        assert!(plan
            .rows()
            .iter()
            .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
        assert!(plan.apply(&base, &[MergeKey::Other]).is_err());
        assert_eq!(fs::read(&project)?, original);

        let cancel = AtomicBool::new(false);
        let folder = root.join("bundle");
        let moved = root.join("bundle-moved");
        let receipt = write_portable_copy(&result, &folder, &cancel)?;
        assert_eq!(receipt.assets, 1);
        fs::rename(&folder, &moved)?;
        fs::remove_file(&result.base.clips[0].media.path)?;
        let reopened = verify_portable_copy(&moved, &cancel)?;
        let portable = Timeline::load(&reopened.project_file)?;
        assert_eq!(portable.native_v1, result.native_v1);
        assert_eq!(portable.v1_sdr_lut, result.v1_sdr_lut);
        assert_eq!(portable.impact_pulses, result.impact_pulses);
        assert_eq!(portable.impact_chroma, result.impact_chroma);
        assert!(portable.base.clips[0].media.path.starts_with(&moved));
        Ok(())
    }
}
