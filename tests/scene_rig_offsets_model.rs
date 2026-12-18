use anyhow::Result;
use kadrs::{
    scene3d::SceneDocument,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::{RigOffsetKey, RigOffsetTrack, RigOffsetTracks, MAX_RIG_OFFSET_KEYS},
    timeline::Timeline,
};
use std::sync::{atomic::AtomicBool, Arc};

fn identity() -> [f32; 16] {
    [
        1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
    ]
}

fn mesh() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.5, 0., 0.], [0.5, 0., 0.], [0., 0.5, 0.]],
        triangles: vec![MeshTriangle {
            indices: [1, 0, 2],
            color: [213, 92, 178],
            double_sided: true,
        }],
    }
}

fn rig() -> SceneRig {
    // Parent P rotates +90° about Z after nonuniform scale [2,3,1].
    // Child C, which has its own +90° rotation, translates +1/4 in X.
    // C*inverse(C)=I in bind, so each joint skinning matrix is just P.
    let p = [
        0., 2., 0., 0., -3., 0., 0., 0., 0., 0., 1., 0., 1., 2., 0., 1.,
    ];
    let c = [
        0., 1., 0., 0., -1., 0., 0., 0., 0., 0., 1., 0., 0.25, 0., 0., 1.,
    ];
    let inverse_c = [
        0., -1., 0., 0., 1., 0., 0., 0., 0., 0., 1., 0., 0., 0.25, 0., 1.,
    ];
    SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: RigLocal::Matrix(p),
            },
            RigNode {
                parent: Some(0),
                bind: RigLocal::Matrix(c),
            },
            // Retained ancestor/source node, not an actual selectable joint.
            RigNode {
                parent: Some(0),
                bind: RigLocal::Matrix(identity()),
            },
        ],
        joints: vec![
            RigJoint {
                node: 0,
                inverse_bind: identity(),
            },
            RigJoint {
                node: 1,
                inverse_bind: inverse_c,
            },
        ],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1., 0., 0., 0.],
            },
            RigInfluence {
                joints: [0, 1, 0, 0],
                weights: [0.25, 0.75, 0., 0.],
            },
            RigInfluence {
                joints: [1, 0, 0, 0],
                weights: [1., 0., 0., 0.],
            },
        ],
        animation: Vec::new(),
        motion_amount: 0.,
    }
}

fn key(time_us: u32, delta: [f32; 3]) -> RigOffsetKey {
    RigOffsetKey { time_us, delta }
}

fn offset(node: u16, keys: Vec<RigOffsetKey>) -> RigOffsetTracks {
    RigOffsetTracks {
        tracks: vec![RigOffsetTrack { node, keys }],
    }
}

fn close(got: [f32; 3], expected: [f64; 3]) {
    for (a, b) in got.into_iter().zip(expected) {
        assert!(
            (f64::from(a) - b).abs() < 0.000_001,
            "{got:?} versus {expected:?}"
        );
    }
}

#[test]
fn weighted_affine_joint_delta_follows_parent_axes_and_fractional_clock() -> Result<()> {
    let source_mesh = mesh();
    let source_rig = rig();
    let intact = serde_json::to_vec(&source_rig)?;
    let stops = AtomicBool::new(false);
    let tracks = offset(
        1,
        vec![key(1_000_001, [2., 0., 0.]), key(2_000_001, [4., 0., 0.])],
    );
    let regular = source_rig.skin_mesh(&source_mesh, 0., &stops)?;
    assert_eq!(
        regular,
        source_rig.skin_mesh_with_offsets(&source_mesh, 0., None, &stops)?
    );
    for (t, d) in [
        (0., 0.),
        (500_000.5, 1.),
        (1_000_001., 2.),
        (1_500_001.5, 3.000_001),
        (2_000_001., 4.),
        (3_000_000., 4.),
    ] {
        let shifted = source_rig.skin_mesh_with_offsets(&source_mesh, t, Some(&tracks), &stops)?;
        assert_eq!(shifted.triangles, source_mesh.triangles);
        close(shifted.positions[0], [1., 1., 0.]); // no child weight
        close(shifted.positions[1], [1., 3. + 0.75 * 2. * d, 0.]);
        close(shifted.positions[2], [-0.5, 2. + 2. * d, 0.]);
        let joints = source_rig.joint_world_positions(t, Some(&tracks), &stops)?;
        assert_eq!((joints[0].0, joints[1].0), (0, 1));
        close(joints[0].1, [1., 2., 0.]);
        close(joints[1].1, [1., 2.5 + 2. * d, 0.]); // actual joint, pre-inverse-bind
    }
    let integer =
        source_rig.skin_mesh_with_offsets(&source_mesh, 1_500_001., Some(&tracks), &stops)?;
    let fractional =
        source_rig.skin_mesh_with_offsets(&source_mesh, 1_500_001.5, Some(&tracks), &stops)?;
    assert!(fractional.positions[2][1] > integer.positions[2][1]);
    assert_eq!(serde_json::to_vec(&source_rig)?, intact);
    assert_eq!(source_mesh, mesh());
    Ok(())
}

#[test]
fn t_zero_key_is_immediate_and_offset_runs_after_imported_trs_blend_even_at_zero_motion(
) -> Result<()> {
    let mut scene_rig = rig();
    scene_rig.nodes[0].bind = RigLocal::Trs {
        translation: [1., 0., 0.],
        rotation_xyzw: [0., 0., 0., 1.],
        scale: [1.; 3],
    };
    scene_rig.animation = vec![RigChannel {
        node: 0,
        target: RigProperty::Translation,
        interpolation: RigInterpolation::Linear,
        keys: vec![RigKey {
            time_us: 0,
            value: [3., 0., 0., 0.],
        }],
    }];
    let offsets = offset(0, vec![key(0, [0.5, 0.25, -0.5])]);
    for (amount, x) in [(0., 1.5), (0.25, 2.), (1., 3.5)] {
        scene_rig.motion_amount = amount;
        let cancel = AtomicBool::new(false);
        let source = mesh();
        let skin = scene_rig.skin_mesh_with_offsets(&source, 0., Some(&offsets), &cancel)?;
        // Root translates both the root-only vertex and every child.
        close(skin.positions[0], [x - 0.5, 0.25, -0.5]);
        close(skin.positions[2], [x, 0.75, -0.5]);
        close(
            scene_rig.joint_world_positions(0., Some(&offsets), &cancel)?[0].1,
            [x, 0.25, -0.5],
        );
    }
    Ok(())
}

#[test]
fn solver_refuses_invalid_manual_tracks_samples_cancel_and_bad_deformation() -> Result<()> {
    let source = mesh();
    let scene_rig = rig();
    let stop = AtomicBool::new(false);
    for tracks in [
        offset(2, vec![key(0, [0.; 3])]), // valid node, not in joint table
        offset(1, Vec::new()),
        offset(1, vec![key(1, [0.; 3]), key(0, [0.; 3])]),
        offset(1, vec![key(0, [0.; 3]), key(0, [0.; 3])]),
        offset(1, vec![key(0, [f32::NAN, 0., 0.])]),
        offset(1, vec![key(0, [0., f32::INFINITY, 0.])]),
        offset(1, vec![key(0, [0., 0., -10.01])]),
        offset(1, vec![key(60_000_001, [0.; 3])]),
        RigOffsetTracks {
            tracks: vec![offset(1, vec![key(0, [0.; 3])]).tracks[0].clone(); 2],
        },
    ] {
        assert!(scene_rig
            .skin_mesh_with_offsets(&source, 0., Some(&tracks), &stop)
            .is_err());
        assert!(scene_rig
            .joint_world_positions(0., Some(&tracks), &stop)
            .is_err());
    }
    for t in [-0.01, f64::NAN, 60_000_000.000_001] {
        assert!(scene_rig
            .skin_mesh_with_offsets(&source, t, None, &stop)
            .is_err());
    }
    let cancelled = AtomicBool::new(true);
    assert!(scene_rig
        .skin_mesh_with_offsets(&source, 0., None, &cancelled)
        .is_err());
    assert!(scene_rig
        .joint_world_positions(0., None, &cancelled)
        .is_err());

    let mut near_edge = scene_rig;
    let RigLocal::Matrix(mut root) = near_edge.nodes[0].bind else {
        unreachable!()
    };
    root[12] = 98.;
    near_edge.nodes[0].bind = RigLocal::Matrix(root);
    near_edge.validate(&source)?;
    let over = offset(0, vec![key(0, [3., 0., 0.])]);
    assert!(near_edge
        .skin_mesh_with_offsets(&source, 0., Some(&over), &stop)
        .is_err());
    Ok(())
}

#[test]
fn edit_replaces_exact_time_preserves_source_and_history_and_rejects_bad_draft_atomically(
) -> Result<()> {
    let mut doc = SceneDocument::default();
    let (mesh_id, _) = doc.insert_skin(mesh(), rig(), "Weighted model")?;
    let revision = doc.revision;
    let source_rig = Arc::clone(&doc.mesh_rigs[&mesh_id]);
    let source_mesh = Arc::clone(&doc.mesh_assets[&mesh_id]);
    let original = doc.clone();
    for bad in [
        (mesh_id, 2, key(0, [0.; 3])),
        (mesh_id, 1, key(4_000_001, [0.; 3])),
        (mesh_id, 1, key(0, [f32::NAN, 0., 0.])),
        (SceneMeshId(99), 1, key(0, [0.; 3])),
    ] {
        assert!(doc.set_rig_joint_offset_key(bad.0, bad.1, bad.2).is_err());
        assert_eq!(doc, original);
    }
    doc.set_rig_joint_offset_key(mesh_id, 1, key(4_000_000, [1., 2., 3.]))?;
    doc.set_rig_joint_offset_key(mesh_id, 1, key(1_200_001, [3., 2., 1.]))?;
    let held = doc.clone();
    doc.set_rig_joint_offset_key(mesh_id, 1, key(1_200_001, [3., 2., 1.]))?;
    assert!(Arc::ptr_eq(
        &doc.mesh_rig_offsets[&mesh_id],
        &held.mesh_rig_offsets[&mesh_id]
    ));
    doc.set_rig_joint_offset_key(mesh_id, 1, key(1_200_001, [2., 3., 1.]))?;
    assert_eq!(
        doc.mesh_rig_offsets[&mesh_id].track(1).unwrap().keys,
        [key(1_200_001, [2., 3., 1.]), key(4_000_000, [1., 2., 3.])]
    );
    assert_eq!(
        held.mesh_rig_offsets[&mesh_id].track(1).unwrap().keys[0].delta,
        [3., 2., 1.]
    );
    assert!(Arc::ptr_eq(&doc.mesh_assets[&mesh_id], &source_mesh));
    assert!(Arc::ptr_eq(&doc.mesh_rigs[&mesh_id], &source_rig));
    assert_eq!(doc.revision, revision);
    assert!(!doc.remove_rig_joint_offset_key(mesh_id, 1, 1_200_000)?);
    assert!(doc.remove_rig_joint_offset_key(mesh_id, 1, 1_200_001)?);
    assert!(doc.remove_rig_joint_offset_key(mesh_id, 1, 4_000_000)?);
    assert_eq!(doc, original);
    assert!(doc.mesh_rig_offsets.is_empty());
    assert!(!doc.remove_rig_joint_offset_key(mesh_id, 1, 4_000_000)?);
    for time in 0..MAX_RIG_OFFSET_KEYS as u32 {
        doc.set_rig_joint_offset_key(mesh_id, 1, key(time, [0.; 3]))?;
    }
    let full = doc.clone();
    assert!(doc
        .set_rig_joint_offset_key(mesh_id, 1, key(MAX_RIG_OFFSET_KEYS as u32, [0.; 3]))
        .is_err());
    assert_eq!(doc, full);
    Ok(())
}

#[test]
fn serde_bounds_key_and_asset_lists_and_rejects_duplicate_or_orphan_storage() -> Result<()> {
    let plain = offset(1, vec![key(123, [0.5, -0.25, 2.0])]);
    assert_eq!(
        serde_json::from_slice::<RigOffsetTracks>(&serde_json::to_vec(&plain)?)?,
        plain
    );
    let long = offset(
        1,
        (0..=MAX_RIG_OFFSET_KEYS as u32)
            .map(|t| key(t, [0.; 3]))
            .collect(),
    );
    assert!(serde_json::from_slice::<RigOffsetTracks>(&serde_json::to_vec(&long)?).is_err());
    let many = RigOffsetTracks {
        tracks: (0..5)
            .map(|node| RigOffsetTrack {
                node,
                keys: vec![key(0, [0.; 3])],
            })
            .collect(),
    };
    assert!(serde_json::from_slice::<RigOffsetTracks>(&serde_json::to_vec(&many)?).is_err());
    let repeated = offset(1, vec![key(0, [0.; 3]); 2]);
    assert!(serde_json::from_slice::<RigOffsetTracks>(&serde_json::to_vec(&repeated)?).is_err());
    let repeated = RigOffsetTracks {
        tracks: vec![plain.tracks[0].clone(); 2],
    };
    assert!(serde_json::from_slice::<RigOffsetTracks>(&serde_json::to_vec(&repeated)?).is_err());
    let mut doc = SceneDocument::default();
    for id in 1..=3 {
        doc.mesh_rig_offsets
            .insert(SceneMeshId(id), Arc::new(plain.clone()));
    }
    assert!(serde_json::from_slice::<SceneDocument>(&serde_json::to_vec(&doc)?).is_err());
    doc.mesh_rig_offsets.clear();
    doc.mesh_rig_offsets
        .insert(SceneMeshId(1), Arc::new(plain.clone()));
    assert!(doc.validate().is_err()); // typed map may precede the matching rig in JSON
    let mut dup = serde_json::to_string(&SceneDocument::new(doc.id, "Duplicate IDs".into()))?;
    dup.pop();
    dup.push_str(",\"mesh_rig_offsets\":{");
    let tracks = serde_json::to_string(&plain)?;
    dup.push_str(&format!("\"1\":{tracks},\"1\":{tracks}"));
    dup.push_str("}}");
    assert!(serde_json::from_str::<SceneDocument>(&dup).is_err());
    Ok(())
}

#[test]
fn save_v22_reopen_and_remove_last_restores_v21_without_changing_scene_links() -> Result<()> {
    let mut timeline = Timeline::default();
    let scene = timeline.new_scene_3d("Joint Edit".into())?;
    timeline.add_scene_clip(scene, 50, 0, 1_000)?;
    timeline.add_scene_clip(scene, 1_500, 300, 1_500)?;
    let original_links = timeline.scene_clips.clone();
    let mut doc = timeline.scenes3d[&scene].clone();
    let (mesh_id, _) = doc.insert_skin(mesh(), rig(), "Local Rig")?;
    timeline.update_scene_3d(scene, doc)?;
    let before = timeline.clone();
    let rig_bytes = serde_json::to_vec(&*before.scenes3d[&scene].mesh_rigs[&mesh_id])?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Joint Edit.kadrs");
    timeline.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?["version"],
        21
    );

    let mut doc = timeline.scenes3d[&scene].clone();
    doc.set_rig_joint_offset_key(mesh_id, 1, key(1_200_001, [2., 0., 0.]))?;
    assert!(doc.has_temporal_content());
    timeline.update_scene_3d(scene, doc)?;
    assert_eq!(timeline.scene_clips, original_links);
    timeline.save(&path)?;
    let mut version: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(version["version"], 22);
    let mut reopened = Timeline::load(&path)?;
    assert_eq!(reopened, timeline);
    version["version"] = serde_json::json!(21);
    std::fs::write(&path, serde_json::to_vec(&version)?)?;
    assert!(Timeline::load(&path).is_err());
    let mut doc = reopened.scenes3d[&scene].clone();
    assert!(doc.remove_rig_joint_offset_key(mesh_id, 1, 1_200_001)?);
    assert!(!doc.has_temporal_content());
    reopened.update_scene_3d(scene, doc)?;
    reopened.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?["version"],
        21
    );
    assert_eq!(reopened.scene_clips, original_links);
    assert_eq!(
        serde_json::to_vec(&*reopened.scenes3d[&scene].mesh_rigs[&mesh_id])?,
        rig_bytes
    );
    Ok(())
}
