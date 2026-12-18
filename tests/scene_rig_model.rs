use anyhow::Result;
use kadrs::{
    scene3d::SceneDocument,
    scene3d_motion::{evaluate_scene, SceneTime},
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig, MAX_PROJECT_RIGS, MAX_RIG_CHANNELS, MAX_RIG_JOINTS,
        MAX_RIG_KEYS_PER_CHANNEL, MAX_RIG_NODES, MAX_RIG_TIME_US, MAX_RIG_VERTICES, MAX_SCENE_RIGS,
    },
    timeline::Timeline,
};
use std::sync::{atomic::AtomicBool, Arc};

fn matrix(x: f32, y: f32, z: f32) -> [f32; 16] {
    [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., x, y, z, 1.]
}

fn trs(translation: [f32; 3]) -> RigLocal {
    RigLocal::Trs {
        translation,
        rotation_xyzw: [0., 0., 0., 2.],
        scale: [1.; 3],
    }
}

fn faces() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.5, 0., 0.], [0.5, 0., 0.], [0., 0.8, 0.]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [212, 115, 41],
            double_sided: true,
        }],
    }
}

fn channel(
    node: u16,
    target: RigProperty,
    interpolation: RigInterpolation,
    samples: &[(u32, [f32; 4])],
) -> RigChannel {
    RigChannel {
        node,
        target,
        interpolation,
        keys: samples
            .iter()
            .map(|&(time_us, value)| RigKey { time_us, value })
            .collect(),
    }
}

fn pair() -> SceneRig {
    SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: trs([1., 0., 0.]),
            },
            RigNode {
                parent: Some(0),
                bind: trs([0., 2., 0.]),
            },
        ],
        joints: vec![
            RigJoint {
                node: 0,
                inverse_bind: matrix(0., 0., 0.),
            },
            RigJoint {
                node: 1,
                inverse_bind: matrix(0., -2., 0.),
            },
        ],
        influences: vec![
            RigInfluence {
                joints: [0, 0, 0, 0],
                weights: [1., 0., 0., 0.],
            },
            RigInfluence {
                joints: [0, 1, 0, 0],
                weights: [0.25, 0.75, 0., 0.],
            },
            RigInfluence {
                joints: [0, 1, 0, 0],
                weights: [0.502, 0.502, 0., 0.],
            },
        ],
        animation: vec![channel(
            1,
            RigProperty::Translation,
            RigInterpolation::Linear,
            &[(41_667, [0., 2.4, 0., 0.]), (1_041_667, [0., 4.4, 0., 0.])],
        )],
        motion_amount: 1.,
    }
}

fn one() -> SceneRig {
    SceneRig {
        nodes: vec![RigNode {
            parent: None,
            bind: trs([0.; 3]),
        }],
        joints: vec![RigJoint {
            node: 0,
            inverse_bind: matrix(0., 0., 0.),
        }],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1., 0., 0., 0.]
            };
            3
        ],
        animation: Vec::new(),
        motion_amount: 1.,
    }
}

fn close(actual: [f32; 3], expected: [f64; 3]) {
    for (a, b) in actual.into_iter().zip(expected) {
        assert!(
            (f64::from(a) - b).abs() < 2.5e-7,
            "actual {a}, expected {b}"
        );
    }
}

#[test]
fn weighted_hierarchy_inverse_bind_and_fractional_clock_have_a_coordinate_oracle() -> Result<()> {
    let mesh = faces();
    let mut rig = pair();
    rig.validate(&mesh)?;
    assert_eq!(rig.duration_us(), 1_041_667);
    assert_eq!(rig.key_count(), 2);
    let cancel = AtomicBool::new(false);
    for (time, fraction) in [
        (0., 0.),
        (41_666.5, 0.),
        (541_667.5, 0.500_000_5),
        (2_000_000., 1.),
    ] {
        let shift = f64::from(2.4_f32) + (f64::from(4.4_f32) - f64::from(2.4_f32)) * fraction - 2.;
        let result = rig.skin_mesh(&mesh, time, &cancel)?;
        for (i, child_weight) in [0., 0.75, 0.5].into_iter().enumerate() {
            let p = mesh.positions[i].map(f64::from);
            close(
                result.positions[i],
                [p[0] + 1., p[1] + child_weight * shift, p[2]],
            );
        }
        assert_eq!(result.triangles, mesh.triangles);
    }
    let integer = rig.skin_mesh(&mesh, 541_667., &cancel)?;
    let fractional = rig.skin_mesh(&mesh, 541_667.5, &cancel)?;
    assert!(fractional.positions[1][1] > integer.positions[1][1]);
    rig.motion_amount = 0.25;
    let quarter = rig.skin_mesh(&mesh, 1_041_667., &cancel)?;
    close(
        quarter.positions[1],
        [1.5, 0.75 * 0.25 * (f64::from(4.4_f32) - 2.), 0.],
    );
    rig.motion_amount = 0.;
    assert!(!rig.has_motion());
    let bind = rig.skin_mesh(&mesh, 1_041_667., &cancel)?;
    assert_ne!(
        bind.positions, mesh.positions,
        "zero motion must still skin into the bind world"
    );
    for (actual, original) in bind.positions.iter().zip(&mesh.positions) {
        close(
            *actual,
            [
                f64::from(original[0]) + 1.,
                f64::from(original[1]),
                f64::from(original[2]),
            ],
        );
    }
    Ok(())
}

#[test]
fn column_major_parent_then_joint_then_inverse_bind_and_animated_ancestor() -> Result<()> {
    let mesh = faces();
    let mut rig = one();
    // Root: exact +90° about Z then translation [3,4,1].
    let root = [
        0., 1., 0., 0., -1., 0., 0., 0., 0., 0., 1., 0., 3., 4., 1., 1.,
    ];
    rig.nodes[0].bind = RigLocal::Matrix(root);
    rig.nodes.push(RigNode {
        parent: Some(0),
        bind: trs([2., 0., 0.]),
    });
    rig.joints[0] = RigJoint {
        node: 1,
        inverse_bind: matrix(-1., 0., 0.),
    };
    let result = rig.skin_mesh(&mesh, 0., &AtomicBool::new(false))?;
    for (actual, raw) in result.positions.iter().zip(&mesh.positions) {
        let [x, y, z] = raw.map(f64::from);
        close(*actual, [3. - y, 5. + x, 1. + z]);
    }

    rig.nodes[0].bind = trs([0.; 3]);
    rig.animation.push(channel(
        0,
        RigProperty::Translation,
        RigInterpolation::Linear,
        &[(0, [0.; 4]), (1_000_000, [4., 0., 0., 0.])],
    ));
    let result = rig.skin_mesh(&mesh, 500_000., &AtomicBool::new(false))?;
    close(result.positions[0], [2.5, 0., 0.]);
    Ok(())
}

#[test]
fn shortest_normalized_slerp_scale_and_step_edges_are_actual_pose_operations() -> Result<()> {
    let mut mesh = faces();
    mesh.positions = vec![[1., 0., 0.], [0., 2., 0.], [-1., -1., 0.]];
    let mut rig = one();
    // The second (deliberately antipodal, nonunit) quaternion describes
    // +120 degrees about Z. One quarter of its shortest arc is +30°.
    let angle = std::f64::consts::FRAC_PI_3;
    rig.animation = vec![
        channel(
            0,
            RigProperty::Rotation,
            RigInterpolation::Linear,
            &[
                (0, [0., 0., 0., 2.]),
                (
                    1_000_000,
                    [
                        0.,
                        0.,
                        (-3.0 * angle.sin()) as f32,
                        (-3.0 * angle.cos()) as f32,
                    ],
                ),
            ],
        ),
        channel(
            0,
            RigProperty::Scale,
            RigInterpolation::Linear,
            &[(0, [1., 1., 1., 0.]), (1_000_000, [3., 1., 1., 0.])],
        ),
    ];
    let stop = AtomicBool::new(false);
    let p = rig.skin_mesh(&mesh, 250_000., &stop)?.positions[0];
    let theta = 30.0_f64.to_radians();
    close(p, [1.5 * theta.cos(), 1.5 * theta.sin(), 0.]);
    rig.motion_amount = 0.5;
    let p = rig.skin_mesh(&mesh, 250_000., &stop)?.positions[0];
    let theta = 15.0_f64.to_radians();
    close(p, [1.25 * theta.cos(), 1.25 * theta.sin(), 0.]);

    rig.motion_amount = 1.;
    rig.animation = vec![channel(
        0,
        RigProperty::Translation,
        RigInterpolation::Step,
        &[(20, [2., 0., 0., 0.]), (100_000, [4., 0., 0., 0.])],
    )];
    for (time, x) in [(0., 3.), (99_999.5, 3.), (100_000., 5.), (1_000_000., 5.)] {
        close(rig.skin_mesh(&mesh, time, &stop)?.positions[0], [x, 0., 0.]);
    }
    Ok(())
}

#[test]
fn invalid_ancestry_matrices_keys_and_weights_fail_and_cancel_never_returns_a_pose() -> Result<()> {
    let mesh = faces();
    let base = pair();
    assert!(base
        .skin_mesh(&mesh, 0.0, &AtomicBool::new(true))
        .unwrap_err()
        .to_string()
        .contains("canceled"));
    for time in [
        f64::NAN,
        f64::INFINITY,
        -0.1,
        f64::from(MAX_RIG_TIME_US) + 0.1,
    ] {
        assert!(base
            .skin_mesh(&mesh, time, &AtomicBool::new(false))
            .is_err());
    }
    let cases: [fn(&mut SceneRig); 16] = [
        |r| r.nodes[0].parent = Some(0),
        |r| r.nodes[1].parent = None,
        |r| r.joints[1].node = 0,
        |r| r.joints[1].inverse_bind[3] = 0.01,
        |r| r.joints[1].inverse_bind[0] = 0.0,
        |r| r.joints[1].inverse_bind[0] = -1.0,
        |r| {
            let mut m = matrix(1., 0., 0.);
            m[0] = -1.;
            r.nodes[0].bind = RigLocal::Matrix(m);
        },
        |r| r.influences[1].joints[1] = 0,
        |r| r.influences[0].joints[3] = 8,
        |r| r.influences[0].weights = [0.5, 0., 0., 0.],
        |r| r.influences[1].weights[2] = f32::NAN,
        |r| {
            r.nodes[0].bind = RigLocal::Trs {
                translation: [0.; 3],
                rotation_xyzw: [0.; 4],
                scale: [1.; 3],
            }
        },
        |r| r.animation[0].keys[0].time_us = r.animation[0].keys[1].time_us,
        |r| r.animation[0].keys[1].value[3] = 1.0,
        |r| r.nodes[1].bind = RigLocal::Matrix(matrix(0., 2., 0.)),
        |r| r.nodes[0].bind = trs([100., 0., 0.]),
    ];
    for (n, mutate) in cases.into_iter().enumerate() {
        let mut rig = base.clone();
        mutate(&mut rig);
        assert!(rig.validate(&mesh).is_err(), "bad rig case {n}");
    }
    let mut unrelated = base.clone();
    unrelated.nodes.push(RigNode {
        parent: None,
        bind: trs([0.; 3]),
    });
    unrelated.animation[0].node = 2;
    assert!(unrelated.validate(&mesh).is_err());
    let mut out = one();
    out.animation.push(channel(
        0,
        RigProperty::Translation,
        RigInterpolation::Linear,
        &[(1_000_000, [100., 0., 0., 0.])],
    ));
    out.validate(&mesh)?;
    assert!(out
        .skin_mesh(&mesh, 1_000_000., &AtomicBool::new(false))
        .is_err());
    Ok(())
}

#[test]
fn streaming_deserialization_bounds_arrays_and_aggregate_rig_resources() -> Result<()> {
    let rig = pair();
    assert_eq!(
        serde_json::from_slice::<SceneRig>(&serde_json::to_vec(&rig)?)?,
        rig
    );
    let mut bad = rig.clone();
    bad.nodes.resize(MAX_RIG_NODES + 1, rig.nodes[0]);
    assert!(serde_json::from_slice::<SceneRig>(&serde_json::to_vec(&bad)?).is_err());
    bad = rig.clone();
    bad.joints.resize(MAX_RIG_JOINTS + 1, rig.joints[0]);
    assert!(serde_json::from_slice::<SceneRig>(&serde_json::to_vec(&bad)?).is_err());
    bad = rig.clone();
    bad.influences
        .resize(MAX_RIG_VERTICES + 1, rig.influences[0]);
    assert!(serde_json::from_slice::<SceneRig>(&serde_json::to_vec(&bad)?).is_err());
    bad = rig.clone();
    bad.animation
        .resize(MAX_RIG_CHANNELS + 1, rig.animation[0].clone());
    assert!(serde_json::from_slice::<SceneRig>(&serde_json::to_vec(&bad)?).is_err());
    let mut full = rig.animation[0].clone();
    full.keys.resize(MAX_RIG_KEYS_PER_CHANNEL, full.keys[0]);
    bad = rig.clone();
    bad.animation = vec![full.clone(); 15];
    full.keys.pop();
    bad.animation.push(full);
    bad.animation.push(rig.animation[0].clone());
    let err = serde_json::from_slice::<SceneRig>(&serde_json::to_vec(&bad)?).unwrap_err();
    assert!(err.to_string().contains("at most 1 rig keys"), "{err}");

    let mut timeline = Timeline::default();
    for _ in 0..=MAX_PROJECT_RIGS / MAX_SCENE_RIGS {
        let scene = timeline.new_scene_3d("Bounded rig scene".into())?;
        let doc = timeline.scenes3d.get_mut(&scene).unwrap();
        for _ in 0..MAX_SCENE_RIGS {
            doc.insert_skin(faces(), rig.clone(), "Retained")?;
        }
    }
    assert!(timeline.validate().is_err());
    assert!(serde_json::from_slice::<Timeline>(&serde_json::to_vec(&timeline)?).is_err());
    Ok(())
}

#[test]
fn draft_atomicity_cow_sample_and_save_keep_prior_s1_placement_and_v20_static_schema() -> Result<()>
{
    let mut timeline = Timeline::default();
    let scene = timeline.new_scene_3d("Rigged".into())?;
    timeline.add_scene_clip(scene, 25, 0, 4_000)?;
    let placements = timeline.scene_clips.clone();
    let mut doc = timeline.scenes3d[&scene].clone();
    let revision = doc.revision;
    let (plain, _) = doc.insert_mesh(faces(), "Static Geometry")?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("skin.kadrs");
    let mut static_timeline = timeline.clone();
    static_timeline.update_scene_3d(scene, doc.clone())?;
    static_timeline.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?["version"],
        20
    );
    assert!(serde_json::to_value(&doc)?.get("mesh_rigs").is_none());

    let mut long = pair();
    long.animation[0].keys[1].time_us = 4_000_001;
    let unchanged = doc.clone();
    assert!(doc
        .insert_skin(faces(), long.clone(), "Requires explicit duration")
        .is_err());
    assert_eq!(doc, unchanged);
    doc.duration_ms = 4_001;
    let (id, _) = doc.insert_skin(faces(), long, "Long Rig")?;
    assert_eq!(doc.revision, revision);
    let snapshot = doc.clone();
    assert!(Arc::ptr_eq(&doc.mesh_rigs[&id], &snapshot.mesh_rigs[&id]));
    assert!(doc.set_rig_motion_amount(id, f32::NAN).is_err());
    assert!(doc.set_rig_motion_amount(SceneMeshId(99), 0.5).is_err());
    assert_eq!(doc, snapshot);
    doc.set_rig_motion_amount(id, 0.)?;
    assert!(!Arc::ptr_eq(&doc.mesh_rigs[&id], &snapshot.mesh_rigs[&id]));
    assert!(Arc::ptr_eq(
        &doc.mesh_assets[&id],
        &snapshot.mesh_assets[&id]
    ));
    assert_eq!(snapshot.mesh_rigs[&id].motion_amount, 1.0);
    assert!(!doc.has_temporal_content());

    let pose = evaluate_scene(&doc, SceneTime::at_ms(500))?;
    assert!(
        pose.mesh_rigs.is_empty(),
        "sampled pose must not reapply the skin"
    );
    assert!(Arc::ptr_eq(
        &pose.mesh_assets[&plain],
        &doc.mesh_assets[&plain]
    ));
    assert_ne!(
        pose.mesh_assets[&id].positions,
        doc.mesh_assets[&id].positions
    );

    let mut orphan = doc.clone();
    orphan.mesh_assets.remove(&id);
    assert!(orphan.validate().is_err());
    let mut cap = SceneDocument::default();
    for _ in 0..MAX_SCENE_RIGS {
        cap.insert_skin(faces(), pair(), "Fits")?;
    }
    let prior = cap.clone();
    assert!(cap.insert_skin(faces(), pair(), "Excess").is_err());
    assert_eq!(cap, prior);
    cap.mesh_rigs.insert(SceneMeshId(77), Arc::new(pair()));
    assert!(serde_json::from_slice::<SceneDocument>(&serde_json::to_vec(&cap)?).is_err());

    timeline.update_scene_3d(scene, doc)?;
    assert_eq!(timeline.scene_clips, placements);
    assert_eq!(timeline.scenes3d[&scene].revision, revision + 1);
    timeline.save(&path)?;
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(json["version"], 21);
    assert_eq!(Timeline::load(&path)?, timeline);
    json["version"] = serde_json::json!(20);
    std::fs::write(&path, serde_json::to_vec(&json)?)?;
    assert!(Timeline::load(&path).is_err());
    Ok(())
}
