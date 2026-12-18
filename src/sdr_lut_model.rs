//! Authored V1 assignment of one embedded local Cube LUT.
//! The payload contains no path or source-format proof; render preflight
//! authenticates the actual selected original stream independently.

use crate::sdr_lut::CubeLut;
use anyhow::{ensure, Result};
use serde::de::{self, Error as _, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const MAX_SDR_LUT_CLIP_MS: u64 = 12_000;
pub(super) const LUT_LOCATION_ERROR: &str =
    "SDR LUT должна быть в timeline.v1_sdr_lut версии 35 или 36";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SdrLutApplication {
    pub clip_id: u64,
    pub cube: CubeLut,
    pub strength: u8,
}

impl SdrLutApplication {
    pub fn is_active(&self) -> bool {
        self.strength != 0 && !self.cube.is_identity()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(self.clip_id != 0, "SDR LUT требует идентификатор клипа V1");
        ensure!(
            self.strength <= 100,
            "Интенсивность SDR LUT должна быть от 0 до 100%"
        );
        self.cube.validate()
    }
}

impl<'de> Deserialize<'de> for SdrLutApplication {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            cube: CubeLut,
            strength: u8,
        }

        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = SdrLutApplication;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named SDR LUT clip assignment")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let wire = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let application = SdrLutApplication {
                    clip_id: wire.clip_id,
                    cube: wire.cube,
                    strength: wire.strength,
                };
                application.validate().map_err(A::Error::custom)?;
                Ok(application)
            }
        }

        deserializer.deserialize_map(Named)
    }
}

pub(super) fn present_sdr_lut<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SdrLutApplication>, D::Error> {
    // Omission is the one wire representation of an empty binding.
    SdrLutApplication::deserialize(deserializer).map(Some)
}

pub(super) fn reject_misplaced_sdr_lut<'de, D: serde::Deserializer<'de>>(
    _deserializer: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(LUT_LOCATION_ERROR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        branches::BranchStore,
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        catalog_portable::{verify_portable_copy, write_portable_copy},
        cue_draft::SourceSeal,
        event_markers::EventMarker,
        grade::ColorGrade,
        killfeed_source::Stamp,
        model::Media,
        motion_blur::MotionBlur,
        native_v1::NativeV1,
        recovery::RecoveryStore,
        retime::Retime,
        timeline::{Overlay, Timeline, TrackKind, TrackMatte, TrackMatteMode, TransitionKind},
        track_locks::{authorize_edit, Lane},
    };
    use anyhow::Context;
    use serde_json::{json, Value};
    use std::{fs, path::Path, sync::atomic::AtomicBool};

    const EXAMPLE: &[u8] = b"TITLE \"Project lattice\"\nLUT_3D_SIZE 2\n1 0 0\n0 0 0\n1 1 0\n0 1 0\n1 0 1\n0 0 1\n1 1 1\n0 1 1\n";

    fn assignment(clip_id: u64) -> Result<SdrLutApplication> {
        Ok(SdrLutApplication {
            clip_id,
            cube: CubeLut::parse(EXAMPLE)?,
            strength: 64,
        })
    }

    fn stub_media(dir: &Path, name: &str, duration_ms: u64) -> Result<Media> {
        // This is a model/storage fixture, never used as a proof of video.
        let path = dir.join(name);
        fs::write(&path, format!("fixture bytes of {name}"))?;
        Ok(Media {
            path,
            duration_ms,
            has_audio: false,
        })
    }

    fn example(dir: &Path, fps: u32) -> Result<(Timeline, u64, u64)> {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        let a = cut.append_video(stub_media(dir, "left.mp4", 2000)?)?;
        let b = cut.append_video(stub_media(dir, "right.mp4", 2000)?)?;
        Ok((cut, a, b))
    }

    fn read_wire(path: &Path) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    #[test]
    fn locks_timing_gain_and_stable_ownership_at_all_supported_rates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut cut, a, b) = example(dir.path(), fps)?;
            let lut = assignment(b)?;
            let plain = cut.clone();
            assert!(lut.is_active());
            cut.set_edit_lock(Lane::V1, true)?;
            let locked = cut.clone();
            assert!(cut.set_v1_sdr_lut(Some(lut.clone())).is_err());
            assert_eq!(cut, locked);
            cut.set_edit_lock(Lane::V1, false)?;

            cut.set_v1_sdr_lut(Some(lut.clone()))?;
            assert_eq!(cut.base, plain.base);
            assert_eq!(cut.video_spans(), plain.video_spans());
            assert_eq!(cut.duration_ms(), plain.duration_ms());
            assert_eq!(cut.audio, plain.audio);
            assert_eq!(cut.project_schema_version(), 35);

            cut.set_edit_lock(Lane::V1, true)?;
            let locked = cut.clone();
            cut.set_v1_sdr_lut(Some(lut.clone()))?; // documented no-op
            assert!(cut.set_v1_sdr_lut(None).is_err());
            assert!(cut.remove_video(1).is_err());
            let mut bypass = cut.clone();
            bypass.v1_sdr_lut.as_mut().unwrap().strength = 8;
            assert!(authorize_edit(&cut, &bypass).is_err());
            assert_eq!(cut, locked);
            cut.set_edit_lock(Lane::V1, false)?;

            cut.reorder_video(1, 0)?;
            cut.set_gap_before(b, 500)?;
            cut.trim_video(0, 250, 1750)?;
            assert_eq!((cut.base.clips[0].id, cut.base.clips[1].id), (b, a));
            assert_eq!(cut.v1_sdr_lut.as_ref(), Some(&lut));
            let before_delete = cut.clone();
            cut.remove_video(1)?;
            assert_eq!(cut.v1_sdr_lut.as_ref(), Some(&lut));
            cut.remove_video(0)?;
            assert!(cut.v1_sdr_lut.is_none());
            assert!(cut.base.clips.is_empty());
            assert_eq!(before_delete.v1_sdr_lut.as_ref(), Some(&lut));
        }
        Ok(())
    }

    #[test]
    fn incompatible_edits_refuse_atomically_even_when_binding_is_inactive() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, a, b) = example(dir.path(), 60)?;
        let mut lut = assignment(b)?;
        lut.strength = 0;
        assert!(!lut.is_active());
        cut.set_v1_sdr_lut(Some(lut.clone()))?;
        let original = cut.clone();
        assert!(cut.split_video(1, 1000).is_err());
        assert!(cut.trim_video(1, 49, 1850).is_err());
        assert!(cut
            .set_primary_retime(b, Retime::Reverse { speed: 1.0 })
            .is_err());
        assert!(cut
            .set_motion_blur(
                b,
                Some(MotionBlur {
                    amount: 33,
                    ..Default::default()
                })
            )
            .is_err());
        let grade = ColorGrade {
            brightness: 0.15,
            ..ColorGrade::default()
        };
        assert!(cut.set_color_grade(b, grade).is_err());
        assert!(cut
            .set_transition(a, Some((TransitionKind::Dissolve, 300)))
            .is_err());
        assert_eq!(cut, original);
        cut.set_color_grade(a, grade)?;
        assert_eq!(cut.v1_sdr_lut.as_ref(), Some(&lut));
        let mut raw = cut.clone();
        raw.base.clips.remove(1);
        raw.repair_tracks_fx();
        assert!(raw.v1_sdr_lut.is_some());
        assert!(raw.validate().is_err());

        for fps in [25, 30, 240] {
            let (mut off_grid, _, target) = example(dir.path(), fps)?;
            assert!(off_grid.set_v1_sdr_lut(Some(assignment(target)?)).is_err());
        }
        let (mut too_long, _, _) = example(dir.path(), 60)?;
        let long = too_long.append_video(stub_media(dir.path(), "long.mp4", 12_050)?)?;
        assert!(too_long.set_v1_sdr_lut(Some(assignment(long)?)).is_err());
        too_long.trim_video(2, 50, 12_050)?;
        too_long.set_v1_sdr_lut(Some(assignment(long)?))?;
        Ok(())
    }

    fn marker() -> EventMarker {
        EventMarker {
            frame: 7,
            fps: 60,
            source: SourceSeal {
                bytes: 2048,
                sha256: "6f".repeat(32),
            },
            stamp: Stamp {
                ordinal: 2,
                pts: 4000,
                num: 1,
                den: 120_000,
            },
        }
    }

    #[test]
    fn version_35_roundtrip_named_bounded_payload_and_older_wire_unchanged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, _, b) = example(dir.path(), 60)?;
        let path = dir.path().join("state.kadrs");
        cut.save(&path)?;
        let old = fs::read(&path)?;
        let old_wire = read_wire(&path)?;
        assert_eq!(old_wire["version"], 10);
        assert!(old_wire["timeline"].get("v1_sdr_lut").is_none());
        let lut = assignment(b)?;
        cut.set_v1_sdr_lut(Some(lut.clone()))?;
        cut.save(&path)?;
        let bound = read_wire(&path)?;
        let assignment_wire = &bound["timeline"]["v1_sdr_lut"];
        assert_eq!(bound["version"], 35);
        assert!(assignment_wire.get("path").is_none());
        assert_eq!(assignment_wire["cube"]["title"], "Project lattice");
        assert_eq!(assignment_wire["cube"]["rows"].as_array().unwrap().len(), 8);
        assert_eq!(Timeline::load(&path)?, cut);
        let mut without = bound.clone();
        without["version"] = old_wire["version"].clone();
        without["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("v1_sdr_lut");
        assert_eq!(without, old_wire);

        for version in [2, 10, 14, 31, 33, 34] {
            let mut stale = bound.clone();
            stale["version"] = json!(version);
            fs::write(&path, serde_json::to_vec(&stale)?)?;
            assert!(
                Timeline::load(&path).is_err(),
                "v{version} must not read a v35 feature"
            );
        }

        let mut variants = Vec::new();
        let mut missing = bound.clone();
        missing["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("v1_sdr_lut");
        variants.push(missing);
        for value in [
            Value::Null,
            json!([b, assignment_wire["cube"], 64]),
            json!({"clip_id":b,"cube":assignment_wire["cube"],"strength":101}),
            json!({"clip_id":9009,"cube":assignment_wire["cube"],"strength":64}),
            json!({"clip_id":b,"cube":assignment_wire["cube"],"strength":64,"path":"x.cube"}),
        ] {
            let mut wrong = bound.clone();
            wrong["timeline"]["v1_sdr_lut"] = value;
            variants.push(wrong);
        }
        for location in ["/", "project", "base"] {
            let mut misplaced = old_wire.clone();
            let place = match location {
                "/" => &mut misplaced,
                "project" => &mut misplaced["project"],
                "base" => &mut misplaced["timeline"]["base"],
                _ => unreachable!(),
            };
            place["v1_sdr_lut"] = Value::Null;
            variants.push(misplaced.clone());
            misplaced["version"] = json!(35);
            misplaced["timeline"]["v1_sdr_lut"] = assignment_wire.clone();
            variants.push(misplaced);
        }
        let v1 = json!({"version":1, "project":old_wire["timeline"]["base"], "timeline":{"base":{"v1_sdr_lut":null}}});
        variants.push(v1);
        for (index, value) in variants.iter().enumerate() {
            fs::write(&path, serde_json::to_vec(value)?)?;
            assert!(Timeline::load(&path).is_err(), "malformed variant {index}");
        }
        let valid = serde_json::to_string(&bound)?;
        let duplicate_assignment =
            valid.replace("\"v1_sdr_lut\":", "\"v1_sdr_lut\":null,\"v1_sdr_lut\":");
        assert_ne!(duplicate_assignment, valid);
        fs::write(&path, duplicate_assignment)?;
        assert!(Timeline::load(&path).is_err());
        let duplicate_strength =
            valid.replace("\"strength\":64", "\"strength\":64,\"strength\":64");
        assert_ne!(duplicate_strength, valid);
        fs::write(&path, duplicate_strength)?;
        assert!(Timeline::load(&path).is_err());

        cut.set_v1_sdr_lut(None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, old);
        cut.insert_event_markers(&[marker()])?;
        cut.save(&path)?;
        let markers_only = fs::read(&path)?;
        assert_eq!(read_wire(&path)?["version"], 34);
        cut.set_v1_sdr_lut(Some(lut))?;
        cut.save(&path)?;
        assert_eq!(read_wire(&path)?["version"], 35);
        assert_eq!(Timeline::load(&path)?, cut);
        cut.set_v1_sdr_lut(None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, markers_only);
        Ok(())
    }

    #[test]
    fn existing_track_matte_version_persists_and_combinations_refuse_both_directions() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut cut, _, b) = example(dir.path(), 60)?;
        let donor_lane = cut.add_track(TrackKind::Video, "V3".into())?;
        for id in [20, 21] {
            cut.overlays.push(Overlay {
                id,
                media: stub_media(dir.path(), &format!("overlay-{id}.mp4"), 2000)?,
                in_ms: 100,
                out_ms: 1100,
                start_ms: 200,
                x: 0.2,
                y: 0.25,
                width: 0.4,
                opacity: 0.8,
            });
        }
        cut.set_overlay_track(21, donor_lane)?;
        let pair = TrackMatte {
            target_id: 20,
            donor_id: 21,
            mode: TrackMatteMode::Luma,
            strength_per_mille: 800,
        };
        cut.set_track_matte(Some(pair))?;
        let expected = cut.clone();
        let path = dir.path().join("matte.kadrs");
        cut.save(&path)?;
        assert_eq!(read_wire(&path)?["version"], 33);
        assert_eq!(Timeline::load(&path)?, expected);
        assert!(cut.set_v1_sdr_lut(Some(assignment(b)?)).is_err());
        assert_eq!(cut, expected);

        cut.set_track_matte(None)?;
        cut.set_v1_sdr_lut(Some(assignment(b)?))?;
        let expected = cut.clone();
        assert!(cut.set_track_matte(Some(pair)).is_err());
        assert_eq!(cut, expected);
        Ok(())
    }

    #[test]
    fn exact_storage_roundtrip_and_selective_branches_do_not_take_lut() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut saved, a, b) = example(dir.path(), 60)?;
        let path = dir.path().join("baseline.kadrs");
        let anchor = saved
            .save_with_recovery_anchor(&path)?
            .context("no anchor")?;
        let original = fs::read(&path)?;
        let branches = BranchStore::for_project(&path)?;
        let root = branches.snapshot("Original", &saved)?;
        let cube_path = dir.path().join("review-only.cube");
        fs::write(&cube_path, EXAMPLE)?;
        let mut lut = assignment(b)?;
        lut.cube = CubeLut::read(&cube_path)?;
        fs::remove_file(&cube_path)?;
        let mut incoming = saved.clone();
        incoming.set_v1_sdr_lut(Some(lut))?;
        incoming.base.clips[0].volume = 0.3;
        let rec = branches.snapshot("With LUT", &incoming)?;
        assert_eq!(branches.load(root.id)?.1, saved);
        assert_eq!(branches.load(rec.id)?.1, incoming);
        let compare = MergePlan::compare(Some(&saved), &saved, &incoming)?;
        let unsupported = compare
            .rows()
            .iter()
            .find(|row| row.key == MergeKey::Other)
            .context("LUT must appear as unsupported")?;
        assert_eq!(unsupported.status, MergeStatus::Unsupported);
        assert!(unsupported
            .note
            .as_deref()
            .unwrap_or("")
            .contains("SDR LUT"));
        assert!(compare.apply(&saved, &[MergeKey::Other]).is_err());
        let chosen = compare.apply(&saved, &[MergeKey::ClipVolume(a)])?;
        saved.base.clips[0].volume = 0.3;
        assert_eq!(chosen, saved);
        let mut other = incoming.clone();
        other.set_v1_sdr_lut(None)?;
        other.base.clips[0].volume = 0.4;
        let keep = MergePlan::compare(Some(&incoming), &incoming, &other)?;
        let keep = keep.apply(&incoming, &[MergeKey::ClipVolume(a)])?;
        assert_eq!(keep.v1_sdr_lut, incoming.v1_sdr_lut);

        let recovery = RecoveryStore::for_project(&path)?;
        recovery.snapshot_anchored(&anchor, &incoming)?;
        let offered = recovery.review(false)?.context("no v35 recovery")?;
        assert_eq!(offered.timeline, incoming);
        assert!(recovery.recheck(&offered)?);
        assert_eq!(fs::read(&path)?, original);
        let token = AtomicBool::new(false);
        let folder = dir.path().join("portable");
        let portable = write_portable_copy(&incoming, &folder, &token)?;
        assert_eq!(portable.assets, 2);
        let moved = dir.path().join("portable-renamed");
        fs::rename(&folder, &moved)?;
        for clip in &incoming.base.clips {
            fs::remove_file(&clip.media.path)?;
        }
        let opened = verify_portable_copy(&moved, &token)?;
        let loaded = Timeline::load(&opened.project_file)?;
        assert_eq!(read_wire(&opened.project_file)?["version"], 35);
        assert_eq!(loaded.v1_sdr_lut, incoming.v1_sdr_lut);
        assert!(loaded
            .base
            .clips
            .iter()
            .all(|clip| clip.media.path.starts_with(&moved)));
        Ok(())
    }

    fn set_native(
        cut: &mut Timeline,
        adjust: impl FnOnce(&mut [crate::native_v1::NativeClip]),
    ) -> Result<()> {
        let mut clock = NativeV1::from_legacy(cut)?;
        adjust(&mut clock.clips);
        clock.apply_projection(cut)?;
        cut.native_v1 = Some(clock);
        cut.validate()
    }

    #[test]
    fn native_exact_edges_and_one_frame_at_the_actual_source_end() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut cut, a, b) = example(dir.path(), fps)?;
            assert_eq!(cut.sdr_lut_native_span(b)?, None);
            set_native(&mut cut, |spans| {
                spans[0].gap = 3;
                spans[0].source_in = 5;
                spans[0].source_out = 21;
                spans[1].gap = 7;
                spans[1].source_in = 2 * u64::from(fps) - 1;
            })?;
            let middle = cut.sdr_lut_native_span(a)?.context("missing a")?;
            assert_eq!(
                [
                    middle.start,
                    middle.end,
                    middle.source_in,
                    middle.source_out
                ],
                [3, 19, 5, 21]
            );
            let target = cut.sdr_lut_native_span(b)?.context("missing b")?;
            assert_eq!(
                [
                    target.id,
                    target.start,
                    target.end,
                    target.source_in,
                    target.source_out
                ],
                [b, 26, 27, 2 * u64::from(fps) - 1, 2 * u64::from(fps)]
            );
            assert_ne!(
                u128::from(cut.base.clips[1].in_ms) * u128::from(fps) % 1000,
                0
            );
            assert!(cut.sdr_lut_native_span(b + 90).is_err());
            let mut mismatched = cut.clone();
            mismatched.base.clips[1].in_ms -= 1;
            assert!(mismatched.sdr_lut_native_span(b).is_err());
            let mut duplicate = cut.clone();
            duplicate.native_v1.as_mut().unwrap().clips[1].id = a;
            assert!(duplicate.sdr_lut_native_span(a).is_err());

            let clock = cut.native_v1.clone();
            let before = cut.base.clone();
            cut.set_v1_sdr_lut(Some(assignment(b)?))?;
            assert_eq!(cut.project_schema_version(), 36);
            assert_eq!(cut.native_v1, clock);
            assert_eq!(cut.base, before);
            assert_eq!(cut.sdr_lut_native_span(b)?, Some(target));
            assert!(crate::precision_edit::plan_native(
                &cut,
                b,
                crate::precision_edit::Operation::RippleTail,
                -1,
                false
            )
            .is_err());
        }
        let (mut thirty, _, b) = example(dir.path(), 30)?;
        set_native(&mut thirty, |_| {})?;
        assert!(thirty.sdr_lut_native_span(b)?.is_some());
        assert!(thirty.set_v1_sdr_lut(Some(assignment(b)?)).is_err());
        assert!(thirty.v1_sdr_lut.is_none());
        Ok(())
    }

    #[test]
    fn native_cap_is_frames_and_edit_cannot_cross_it_or_bypass_lock() -> Result<()> {
        use crate::precision_edit::{plan_native, Operation};
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut cut, _, _) = example(dir.path(), fps)?;
            let id = cut.append_video(stub_media(dir.path(), "long-native.mp4", 14_000)?)?;
            let max = 12 * u64::from(fps);
            set_native(&mut cut, |rows| {
                rows[2].gap = 3;
                rows[2].source_in = 5;
                rows[2].source_out = 5 + max;
            })?;
            let unbound = cut.clone();
            cut.set_v1_sdr_lut(Some(assignment(id)?))?;
            let target = cut.sdr_lut_native_span(id)?.unwrap();
            assert_eq!(
                (
                    target.source_out - target.source_in,
                    target.end - target.start
                ),
                (max, max)
            );
            let before = cut.clone();
            let err = plan_native(&cut, id, Operation::RippleTail, 1, false).unwrap_err();
            assert!(format!("{err:#}").contains("точных кадров"));
            assert!(plan_native(&unbound, id, Operation::RippleTail, 1, false)?.is_some());
            assert_eq!(cut, before);
            cut.set_edit_lock(Lane::V1, true)?;
            let locked = cut.clone();
            assert!(cut.set_v1_sdr_lut(None).is_err());
            assert!(plan_native(&cut, id, Operation::Slip, 1, false).is_err());
            assert!(cut.remove_video(2).is_err());
            assert_eq!(cut, locked);
            assert_eq!(cut.sdr_lut_native_span(id)?, Some(target)); // reads allowed under lock
        }
        Ok(())
    }

    #[test]
    fn native_precision_preserves_binding_id_and_three_point_keeps_its_old_scope() -> Result<()> {
        use crate::{
            precision_edit::{plan_native, Operation},
            three_point::OverwritePlan,
            three_point_insert::InsertPlan,
        };
        let dir = tempfile::tempdir()?;
        let insertion = stub_media(dir.path(), "three-point-other.mp4", 2000)?;
        for fps in [24, 60, 120] {
            let (mut cut, a, b) = example(dir.path(), fps)?;
            let c = cut.append_video(stub_media(dir.path(), "tail.mp4", 2000)?)?;
            set_native(&mut cut, |rows| {
                for row in rows {
                    row.source_in = 5;
                    row.source_out = 25;
                }
            })?;
            let raw = cut.clone();
            let assignment = assignment(b)?;
            cut.set_v1_sdr_lut(Some(assignment.clone()))?;
            let fixed = cut.clone();
            let old = cut.sdr_lut_native_span(b)?.unwrap();
            assert_eq!(
                [old.start, old.end, old.source_in, old.source_out],
                [20, 40, 5, 25]
            );
            let cases = [
                (Operation::Slip, [20, 40, 6, 26]),
                (Operation::RippleHead, [20, 39, 6, 25]),
                (Operation::RippleTail, [20, 41, 5, 26]),
                (Operation::Slide, [21, 41, 5, 25]),
                (Operation::Roll, [20, 41, 5, 26]),
            ];
            for (operation, known) in cases {
                let plan =
                    plan_native(&cut, b, operation, 1, false)?.context("no precision edit")?;
                assert_eq!(plan.timeline.v1_sdr_lut.as_ref(), Some(&assignment));
                assert_eq!(plan.timeline.project_schema_version(), 36);
                let new = plan.timeline.sdr_lut_native_span(b)?.unwrap();
                assert_eq!([new.start, new.end, new.source_in, new.source_out], known);
                assert_eq!(new.id, b);
                assert_eq!(
                    plan.timeline
                        .base
                        .clips
                        .iter()
                        .map(|x| x.id)
                        .collect::<Vec<_>>(),
                    [a, b, c]
                );
            }
            let suffix = plan_native(&cut, a, Operation::RippleTail, 1, false)?.unwrap();
            let shifted = suffix.timeline.sdr_lut_native_span(b)?.unwrap();
            assert_eq!(
                [
                    shifted.start,
                    shifted.end,
                    shifted.source_in,
                    shifted.source_out
                ],
                [21, 41, 5, 25]
            );
            assert_eq!(suffix.timeline.v1_sdr_lut.as_ref(), Some(&assignment));
            // The same requests are ordinarily admissible. A LUT on the
            // middle clip must not enlarge Three Point scope on a neighbor.
            assert!(OverwritePlan::new(&raw, a, &insertion, 1, 2, 10).is_ok());
            assert!(InsertPlan::new(&raw, c, &insertion, 1, 2, 40).is_ok());
            assert!(OverwritePlan::new(&cut, a, &insertion, 1, 2, 10).is_err());
            assert!(InsertPlan::new(&cut, c, &insertion, 1, 2, 40).is_err());
            assert!(cut.split_video(1, 100).is_err());
            assert!(cut.remove_video(1).is_err());
            assert_eq!(cut, fixed);
        }
        Ok(())
    }

    #[test]
    fn native_v36_wire_clear_recovery_branches_and_moved_portable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (mut ordinary, _, b) = example(root, 120)?;
        let application = assignment(b)?;
        let mut inactive = application.clone();
        inactive.strength = 0;
        ordinary.set_v1_sdr_lut(Some(application.clone()))?;
        let ordinary_file = root.join("ordinary.kadrs");
        ordinary.save(&ordinary_file)?;
        let old_ordinary_bytes = fs::read(&ordinary_file)?;
        assert_eq!(read_wire(&ordinary_file)?["version"], 35);
        let mut native = ordinary.clone();
        native.set_v1_sdr_lut(None)?;
        set_native(&mut native, |rows| {
            rows[0].gap = 3;
            rows[1].gap = 5;
            rows[1].source_in = 127;
            rows[1].source_out = 128;
        })?;
        let path = root.join("native.kadrs");
        let anchor = native
            .save_with_recovery_anchor(&path)?
            .context("missing Native anchor")?;
        let old_native_bytes = fs::read(&path)?;
        assert_eq!(read_wire(&path)?["version"], 18);
        let native_no_lut = native.clone();
        native.set_v1_sdr_lut(Some(inactive.clone()))?;
        let reviewed_span = native.sdr_lut_native_span(b)?.unwrap();
        let state = root.join("bound.kadrs");
        native.save(&state)?;
        let v36 = read_wire(&state)?;
        assert_eq!(v36["version"], 36); // Bypass still has an authored application.
        assert_eq!(Timeline::load(&state)?, native);
        let old_lut = read_wire(&ordinary_file)?["timeline"]["v1_sdr_lut"].clone();
        assert_eq!(v36["timeline"]["v1_sdr_lut"]["cube"], old_lut["cube"]);

        let malformed = root.join("bad.kadrs");
        for (version, missing) in [
            (18, None),
            (34, None),
            (35, None),
            (36, Some("native_v1")),
            (36, Some("v1_sdr_lut")),
        ] {
            let mut bad = v36.clone();
            bad["version"] = json!(version);
            if let Some(key) = missing {
                bad["timeline"].as_object_mut().unwrap().remove(key);
            }
            fs::write(&malformed, serde_json::to_vec(&bad)?)?;
            assert!(
                Timeline::load(&malformed).is_err(),
                "v{version}, missing={missing:?}"
            );
        }
        for (field, value) in [
            ("source_in", json!(128)), // Empty.
            ("source_in", json!(126)), // Stale shadow.
            ("id", json!(90001)),      // Unknown owner.
        ] {
            let mut bad = v36.clone();
            bad["timeline"]["native_v1"]["clips"][1][field] = value;
            fs::write(&malformed, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&malformed).is_err(), "{field}");
        }

        let branches = BranchStore::for_project(&path)?;
        let old = branches.snapshot("Native before LUT", &native_no_lut)?;
        let checked = branches.snapshot("Exact Native LUT", &native)?;
        assert_eq!(branches.load(old.id)?.1, native_no_lut);
        assert_eq!(branches.load(checked.id)?.1, native);
        let recovery = RecoveryStore::for_project(&path)?;
        recovery.snapshot_anchored(&anchor, &native)?;
        let candidate = recovery.review(false)?.context("no Native LUT recovery")?;
        assert_eq!(candidate.timeline, native);
        assert!(recovery.recheck(&candidate)?);
        assert_eq!(fs::read(&path)?, old_native_bytes);

        let token = AtomicBool::new(false);
        let folder = root.join("portable");
        let moved = root.join("portable-moved");
        assert_eq!(write_portable_copy(&native, &folder, &token)?.assets, 2);
        fs::rename(&folder, &moved)?;
        for clip in &native.base.clips {
            fs::remove_file(&clip.media.path)?;
        }
        let artifact = verify_portable_copy(&moved, &token)?;
        let portable = Timeline::load(&artifact.project_file)?;
        assert_eq!(read_wire(&artifact.project_file)?["version"], 36);
        assert_eq!(portable.v1_sdr_lut, Some(inactive));
        assert_eq!(portable.sdr_lut_native_span(b)?, Some(reviewed_span));
        assert!(portable
            .base
            .clips
            .iter()
            .all(|x| x.media.path.starts_with(&moved)));

        native.set_v1_sdr_lut(None)?;
        assert_eq!(native, native_no_lut);
        native.save(&state)?;
        assert_eq!(fs::read(&state)?, old_native_bytes);
        ordinary.save(&state)?;
        assert_eq!(fs::read(&state)?, old_ordinary_bytes);
        Ok(())
    }
}
