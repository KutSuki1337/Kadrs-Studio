use anyhow::Result;
use kadrs::{
    scene3d::SceneDocument,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::{RigOffsetKey, RigOffsetTrack, RigOffsetTracks},
    scene_rig_rotations::{
        RigRotationKey, RigRotationTrack, RigRotationTracks, MAX_RIG_ROTATION_KEYS,
    },
    timeline::Timeline,
};
use std::sync::{atomic::AtomicBool, Arc};

fn matrix(t: [f32; 3]) -> [f32; 16] {
    [
        1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., t[0], t[1], t[2], 1.,
    ]
}
fn trs(translation: [f32; 3]) -> RigLocal {
    RigLocal::Trs {
        translation,
        rotation_xyzw: [0., 0., 0., 1.],
        scale: [1.; 3],
    }
}
fn face() -> SceneMesh {
    SceneMesh {
        positions: vec![[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
        triangles: vec![MeshTriangle {
            indices: [1, 0, 2],
            color: [213, 91, 178],
            double_sided: true,
        }],
    }
}
fn local() -> SceneRig {
    SceneRig {
        nodes: vec![RigNode {
            parent: None,
            bind: trs([0.; 3]),
        }],
        joints: vec![RigJoint {
            node: 0,
            inverse_bind: matrix([0.; 3]),
        }],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1., 0., 0., 0.]
            };
            3
        ],
        animation: Vec::new(),
        motion_amount: 0.,
    }
}
fn layered() -> SceneRig {
    let c = std::f32::consts::FRAC_1_SQRT_2;
    SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: RigLocal::Matrix([
                    0., 2., 0., 0., -3., 0., 0., 0., 0., 0., 1., 0., 1., 2., 0., 1.,
                ]),
            },
            RigNode {
                parent: Some(0),
                bind: trs([0.25, 0.5, 0.75]),
            },
            RigNode {
                parent: Some(1),
                bind: trs([0.; 3]),
            }, // retained, not an actual joint
        ],
        joints: vec![
            RigJoint {
                node: 0,
                inverse_bind: matrix([0.; 3]),
            },
            RigJoint {
                node: 1,
                inverse_bind: matrix([-0.25, -0.5, -0.75]),
            },
        ],
        influences: vec![
            RigInfluence {
                joints: [1, 0, 0, 0],
                weights: [1., 0., 0., 0.],
            },
            RigInfluence {
                joints: [0, 1, 0, 0],
                weights: [0.25, 0.75, 0., 0.],
            },
            RigInfluence {
                joints: [0; 4],
                weights: [1., 0., 0., 0.],
            },
        ],
        animation: vec![RigChannel {
            node: 1,
            target: RigProperty::Rotation,
            interpolation: RigInterpolation::Linear,
            keys: vec![RigKey {
                time_us: 0,
                value: [c, 0., 0., c],
            }],
        }],
        motion_amount: 1.,
    }
}
fn rotates(node: u16, keys: Vec<RigRotationKey>) -> RigRotationTracks {
    RigRotationTracks {
        tracks: vec![RigRotationTrack { node, keys }],
    }
}
fn z(time_us: u32, angle: f32) -> RigRotationKey {
    RigRotationKey::from_axis_angle(time_us, [0., 0., 1.], angle).unwrap()
}
fn close(got: [f32; 3], expected: [f64; 3]) {
    assert!(
        got.into_iter()
            .zip(expected)
            .all(|(a, b)| (f64::from(a) - b).abs() < 2e-6),
        "{got:?} versus {expected:?}"
    );
}

#[test]
fn noncommuting_import_x_then_local_z_with_affine_parent_and_xyz_has_true_axis_pivot() -> Result<()>
{
    let source = face();
    let mut rig = layered();
    let previous = serde_json::to_vec(&rig)?;
    let rotation = rotates(1, vec![z(0, 90.)]);
    let offsets = RigOffsetTracks {
        tracks: vec![RigOffsetTrack {
            node: 1,
            keys: vec![RigOffsetKey {
                time_us: 0,
                delta: [0.25, -0.25, 0.5],
            }],
        }],
    };
    let cancel = AtomicBool::new(false);
    let bind_api = rig.skin_mesh_with_offsets(&source, 0., Some(&offsets), &cancel)?;
    assert_eq!(
        bind_api,
        rig.skin_mesh_with_layers(&source, 0., Some(&offsets), None, &cancel)?
    );
    let layer = rig.skin_mesh_with_layers(&source, 0., Some(&offsets), Some(&rotation), &cancel)?;
    // Manual Z maps (x,y,z)->(-y,x,z), then source X maps to (-y,-z,x).
    // C adds [.5,.25,1.25] before parent P(X,Y,Z) = (1-3Y,2+2X,Z).
    // Vertex 1 uses 75% of this skin matrix, 25% of untouched P.
    for (p, want) in layer
        .positions
        .into_iter()
        .zip([[-2., 4., 2.], [-2., 2., 0.75], [1., 2., 1.]])
    {
        close(p, want);
    }
    assert_eq!(layer.triangles, source.triangles);
    let (origin, axes) =
        rig.joint_world_axes_with_layers(1, 0., Some(&offsets), Some(&rotation), &cancel)?;
    close(origin, [0.25, 3., 1.25]);
    for (endpoint, want) in
        axes.into_iter()
            .zip([[0.25, 3., 2.25], [0.25, 1., 1.25], [3.25, 3., 1.25]])
    {
        close(endpoint, want);
    }
    let old_marker = rig.joint_world_positions(0., Some(&offsets), &cancel)?;
    let new_marker =
        rig.joint_world_positions_with_layers(0., Some(&offsets), Some(&rotation), &cancel)?;
    assert_eq!(new_marker, old_marker); // the selected joint's own origin does not rotate
    assert_eq!(origin, new_marker[1].1);
    assert_eq!(serde_json::to_vec(&rig)?, previous);
    assert_eq!(source, face());
    rig.motion_amount = 0.;
    let (origin_zero, zero_axes) =
        rig.joint_world_axes_with_layers(1, 0., Some(&offsets), Some(&rotation), &cancel)?;
    assert_eq!(origin_zero, origin);
    close(zero_axes[0], [-2.75, 3., 1.25]);
    assert_ne!(axes, zero_axes);
    Ok(())
}

#[test]
fn shortest_179_crossing_antipodes_implicit_identity_and_fractional_ramp() -> Result<()> {
    let mesh = face();
    let rig = local();
    let cancel = AtomicBool::new(false);
    let across = rotates(0, vec![z(0, 179.), z(4, -179.)]);
    for (time, degrees) in [
        (0., 179.),
        (1., 179.5),
        (2., 180.),
        (3., 180.5),
        (4., 181.),
        (10., 181.),
    ] {
        let q = rig
            .skin_mesh_with_layers(&mesh, time, None, Some(&across), &cancel)?
            .positions[0];
        let angle = f64::to_radians(degrees);
        close(q, [angle.cos(), angle.sin(), 0.]);
    }
    let ramp = rotates(0, vec![z(90_001, 90.)]);
    for (time, degrees) in [(0., 0.), (45_000.5, 45.), (90_001., 90.), (95_000., 90.)] {
        let q = rig
            .skin_mesh_with_layers(&mesh, time, None, Some(&ramp), &cancel)?
            .positions[0];
        let angle = f64::to_radians(degrees);
        close(q, [angle.cos(), angle.sin(), 0.]);
    }
    let first = z(0, 85.);
    let opposite = RigRotationKey {
        time_us: 1000,
        rotation_xyzw: first.rotation_xyzw.map(|v| -v),
    };
    let same = rotates(0, vec![first, opposite]);
    assert!(!same.is_temporal());
    for time in [0., 73.5, 500., 1000., 5000.] {
        let q = rig
            .skin_mesh_with_layers(&mesh, time, None, Some(&same), &cancel)?
            .positions[0];
        let angle = 85.0_f64.to_radians();
        close(q, [angle.cos(), angle.sin(), 0.]);
    }
    assert!(ramp.is_temporal());
    assert!(!rotates(0, vec![z(7, 0.)]).is_temporal());
    assert!(rotates(0, vec![z(0, 0.), z(200, 0.000_001)]).is_temporal());
    Ok(())
}

#[test]
fn axis_angle_has_stable_hemisphere_finite_bounds_and_real_trs_only() -> Result<()> {
    let signed = RigRotationKey::from_axis_angle(1, [0., 4., 0.], -55.)?;
    let (axis, angle) = signed.axis_angle_degrees()?;
    assert_eq!(axis, [0., -1., 0.]);
    assert!((angle - 55.).abs() < 1e-5);
    let negative = RigRotationKey {
        time_us: 1,
        rotation_xyzw: signed.rotation_xyzw.map(|x| -x),
    };
    assert_eq!(negative.axis_angle_degrees()?, (axis, angle));
    assert_eq!(
        RigRotationKey::from_axis_angle(0, [-1., 0., 0.], 180.)?,
        RigRotationKey::from_axis_angle(0, [1., 0., 0.], 180.)?
    );
    let identity = RigRotationKey {
        time_us: 2,
        rotation_xyzw: [0., 0., 0., 1.0005],
    };
    assert_eq!(identity.axis_angle_degrees()?, ([0., 0., 1.], 0.));
    for q in [
        [0.; 4],
        [0., 0., 0., 0.998],
        [0., 0., 0., f32::NAN],
        [f32::INFINITY, 0., 0., 1.],
    ] {
        assert!(RigRotationKey {
            time_us: 0,
            rotation_xyzw: q
        }
        .validate()
        .is_err());
    }
    for (axis, degrees) in [
        ([0.; 3], 90.),
        ([0., 0., f32::NAN], 0.),
        ([0., 0., 1.], 181.),
    ] {
        assert!(RigRotationKey::from_axis_angle(0, axis, degrees).is_err());
    }
    let rig = layered();
    assert!(!rig.is_rotation_joint(0)); // actual Matrix-bound joint
    assert!(rig.is_rotation_joint(1));
    assert!(!rig.is_rotation_joint(2)); // actual TRS node, not a joint
    for node in [0, 2, 99] {
        let bad = rotates(node, vec![z(0, 5.)]);
        assert!(rig
            .skin_mesh_with_layers(&face(), 0., None, Some(&bad), &AtomicBool::new(false))
            .is_err());
    }
    assert!(rig
        .joint_world_axes_with_layers(1, 0., None, None, &AtomicBool::new(true))
        .is_err());
    assert!(rig
        .skin_mesh_with_layers(&face(), 0., None, None, &AtomicBool::new(true))
        .is_err());
    Ok(())
}

#[test]
fn strict_bounded_serde_and_invalid_time_order_do_not_repair_rotation_storage() -> Result<()> {
    let valid = rotates(1, vec![z(0, 0.), z(10, 45.)]);
    assert_eq!(
        serde_json::from_slice::<RigRotationTracks>(&serde_json::to_vec(&valid)?)?,
        valid
    );
    for invalid in [
        rotates(1, vec![z(10, 45.), z(0, 0.)]),
        rotates(1, vec![z(5, 45.), z(5, 0.)]),
        rotates(1, Vec::new()),
        rotates(
            1,
            (0..=MAX_RIG_ROTATION_KEYS as u32)
                .map(|t| z(t, 45.))
                .collect(),
        ),
        rotates(
            1,
            vec![RigRotationKey {
                time_us: 0,
                rotation_xyzw: [0.; 4],
            }],
        ),
        RigRotationTracks {
            tracks: vec![valid.tracks[0].clone(); 2],
        },
        RigRotationTracks {
            tracks: (0..5)
                .map(|node| RigRotationTrack {
                    node,
                    keys: vec![z(0, 45.)],
                })
                .collect(),
        },
    ] {
        assert!(
            serde_json::from_slice::<RigRotationTracks>(&serde_json::to_vec(&invalid)?).is_err()
        );
    }
    let mut doc = SceneDocument::default();
    doc.mesh_rig_rotations
        .insert(SceneMeshId(1), Arc::new(valid.clone()));
    assert!(doc.validate().is_err());
    for id in 2..=3 {
        doc.mesh_rig_rotations
            .insert(SceneMeshId(id), Arc::new(valid.clone()));
    }
    assert!(serde_json::from_slice::<SceneDocument>(&serde_json::to_vec(&doc)?).is_err());
    Ok(())
}

#[test]
fn draft_cow_atomic_replace_and_remove_preserve_xyzw_and_import_arcs() -> Result<()> {
    let mut doc = SceneDocument::default();
    let (id, _) = doc.insert_skin(face(), layered(), "Imported Rig")?;
    doc.set_rig_joint_offset_key(
        id,
        0,
        RigOffsetKey {
            time_us: 5,
            delta: [1., 0., 0.],
        },
    )?;
    let original = doc.clone();
    for (mesh, node, k) in [
        (id, 0, z(0, 30.)),
        (id, 2, z(0, 30.)),
        (id, 1, z(4_000_001, 30.)),
        (SceneMeshId(22), 1, z(0, 30.)),
    ] {
        assert!(doc.set_rig_joint_rotation_key(mesh, node, k).is_err());
        assert_eq!(doc, original);
    }
    doc.set_rig_joint_rotation_key(id, 1, z(1_200_001, 45.))?;
    doc.set_rig_joint_rotation_key(id, 1, z(4_000_000, 20.))?;
    let snapshot = doc.clone();
    doc.set_rig_joint_rotation_key(id, 1, z(1_200_001, 45.))?;
    assert!(Arc::ptr_eq(
        &snapshot.mesh_rig_rotations[&id],
        &doc.mesh_rig_rotations[&id]
    ));
    doc.set_rig_joint_rotation_key(id, 1, z(1_200_001, 90.))?;
    assert_eq!(
        snapshot.mesh_rig_rotations[&id].track(1).unwrap().keys,
        [z(1_200_001, 45.), z(4_000_000, 20.)]
    );
    assert_eq!(
        doc.mesh_rig_rotations[&id].track(1).unwrap().keys,
        [z(1_200_001, 90.), z(4_000_000, 20.)]
    );
    assert!(Arc::ptr_eq(
        &original.mesh_rig_offsets[&id],
        &doc.mesh_rig_offsets[&id]
    ));
    assert!(Arc::ptr_eq(
        &original.mesh_assets[&id],
        &doc.mesh_assets[&id]
    ));
    assert!(Arc::ptr_eq(&original.mesh_rigs[&id], &doc.mesh_rigs[&id]));
    assert!(!doc.remove_rig_joint_rotation_key(id, 1, 1_200_000)?);
    assert!(doc.remove_rig_joint_rotation_key(id, 1, 1_200_001)?);
    assert!(doc.remove_rig_joint_rotation_key(id, 1, 4_000_000)?);
    assert_eq!(doc, original);
    Ok(())
}

#[test]
fn identity_key_still_persists_v23_and_removal_restores_v22_without_touching_s1_links() -> Result<()>
{
    let mut timeline = Timeline::default();
    let sid = timeline.new_scene_3d("Joint orientation".into())?;
    timeline.add_scene_clip(sid, 41, 0, 1_000)?;
    timeline.add_scene_clip(sid, 1_400, 300, 1_500)?;
    let initial_links = timeline.scene_clips.clone();
    let mut doc = timeline.scenes3d[&sid].clone();
    let (id, _) = doc.insert_skin(face(), layered(), "Kinetic")?;
    doc.set_rig_joint_offset_key(
        id,
        1,
        RigOffsetKey {
            time_us: 2,
            delta: [0.25, 0., 0.],
        },
    )?;
    timeline.update_scene_3d(sid, doc)?;
    let initial = serde_json::to_vec(&*timeline.scenes3d[&sid].mesh_rigs[&id])?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Joint orientation.kadrs");
    timeline.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?["version"],
        22
    );

    let mut doc = timeline.scenes3d[&sid].clone();
    doc.set_rig_joint_rotation_key(id, 1, z(0, 0.))?;
    timeline.update_scene_3d(sid, doc)?;
    timeline.save(&path)?;
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(json["version"], 23);
    let mut reopened = Timeline::load(&path)?;
    assert_eq!(reopened, timeline);
    json["version"] = serde_json::json!(22);
    std::fs::write(&path, serde_json::to_vec(&json)?)?;
    assert!(Timeline::load(&path).is_err());

    let mut doc = reopened.scenes3d[&sid].clone();
    assert!(doc.remove_rig_joint_rotation_key(id, 1, 0)?);
    assert!(doc.mesh_rig_rotations.is_empty());
    reopened.update_scene_3d(sid, doc)?;
    reopened.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?["version"],
        22
    );
    assert_eq!(reopened.scene_clips, initial_links);
    assert_eq!(
        serde_json::to_vec(&*reopened.scenes3d[&sid].mesh_rigs[&id])?,
        initial
    );
    Ok(())
}

#[test]
fn neutral_manual_layer_preserves_exact_interpolated_v22_mesh_joint_and_axes_bits() -> Result<()> {
    let source = face();
    let mut rig = layered();
    rig.motion_amount = 0.673_41;
    rig.animation[0].keys = vec![
        RigKey {
            time_us: 0,
            value: z(0, 27.1).rotation_xyzw,
        },
        RigKey {
            time_us: 997_003,
            value: RigRotationKey::from_axis_angle(0, [3., 1., -2.], -109.3)?.rotation_xyzw,
        },
    ];
    let offsets = RigOffsetTracks {
        tracks: vec![RigOffsetTrack {
            node: 1,
            keys: vec![RigOffsetKey {
                time_us: 0,
                delta: [0.31, -0.07, 0.19],
            }],
        }],
    };
    let rotations = rotates(
        1,
        vec![
            RigRotationKey {
                time_us: 300_001,
                rotation_xyzw: [0., 0., 0., -1.0003],
            },
            z(997_003, 0.),
        ],
    );
    let cancel = AtomicBool::new(false);
    for time in [
        0.,
        127_130.25,
        300_001.,
        521_708.5,
        996_999.875,
        997_003.,
        1_003_000.,
    ] {
        let v22 = rig.skin_mesh_with_offsets(&source, time, Some(&offsets), &cancel)?;
        let v23 =
            rig.skin_mesh_with_layers(&source, time, Some(&offsets), Some(&rotations), &cancel)?;
        for (old, new) in v22.positions.into_iter().zip(v23.positions) {
            assert_eq!(old.map(f32::to_bits), new.map(f32::to_bits), "time {time}");
        }
        let (origin22, axes22) =
            rig.joint_world_axes_with_layers(1, time, Some(&offsets), None, &cancel)?;
        let (origin23, axes23) =
            rig.joint_world_axes_with_layers(1, time, Some(&offsets), Some(&rotations), &cancel)?;
        assert_eq!(origin22.map(f32::to_bits), origin23.map(f32::to_bits));
        assert_eq!(
            axes22.map(|p| p.map(f32::to_bits)),
            axes23.map(|p| p.map(f32::to_bits))
        );
    }
    Ok(())
}
