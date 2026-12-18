use anyhow::Result;
use kadrs::{
    scene3d::{SceneDocument, SceneObject, ScenePrimitive, SceneTransform, MAX_SCENE_OBJECTS},
    scene3d_motion::{evaluate_scene, SceneObjectTrack, SceneTime, SceneTransformKey},
    scene_mesh::{
        MeshTriangle, SceneMesh, SceneMeshId, MAX_MESH_TRIANGLES, MAX_MESH_VERTICES,
        MAX_PROJECT_MESH_ASSETS, MAX_SCENE_MESHES, MAX_SCENE_MESH_TRIANGLES,
        MAX_SCENE_MESH_VERTICES,
    },
    timeline::Timeline,
};
use serde_json::{json, Value};
use std::sync::Arc;

fn mesh(vertices: usize, triangles: usize) -> SceneMesh {
    let mut positions = vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 0.8, 0.0]];
    positions.resize(vertices, [0.0; 3]);
    SceneMesh {
        positions,
        triangles: vec![
            MeshTriangle {
                indices: [0, 1, 2],
                color: [210, 149, 51],
                double_sided: true
            };
            triangles
        ],
    }
}

#[test]
fn rejects_bad_indices_nonfinite_and_zero_area_for_all_direct_or_serde_ingress() -> Result<()> {
    let valid = mesh(3, 1);
    valid.validate()?;
    assert_eq!(
        serde_json::from_slice::<SceneMesh>(&serde_json::to_vec(&valid)?)?,
        valid
    );
    let failures: [fn(&mut SceneMesh); 6] = [
        |g: &mut SceneMesh| {
            g.positions[2] = [0.0, 0.0, 0.0];
        },
        |g: &mut SceneMesh| {
            g.positions[2] = g.positions[1];
        },
        |g: &mut SceneMesh| {
            g.positions[1][0] = 100.01;
        },
        |g: &mut SceneMesh| {
            g.triangles[0].indices = [0, 1, 1];
        },
        |g: &mut SceneMesh| {
            g.triangles[0].indices = [0, 1, u32::MAX];
        },
        |g: &mut SceneMesh| {
            g.triangles.clear();
        },
    ];
    for failure in failures {
        let mut bad = valid.clone();
        failure(&mut bad);
        assert!(bad.validate().is_err());
        assert!(serde_json::from_slice::<SceneMesh>(&serde_json::to_vec(&bad)?).is_err());
    }
    let mut nonfinite = mesh(4, 1);
    nonfinite.positions[3][2] = f32::NAN; // validate even unused vertices
    assert!(nonfinite.validate().is_err());
    nonfinite.positions[3][2] = f32::INFINITY;
    assert!(nonfinite.validate().is_err());

    let mut with_url = serde_json::to_value(&valid)?;
    with_url["uri"] = "untouched-source.glb".into();
    assert!(serde_json::from_value::<SceneMesh>(with_url).is_err());
    let mut extra_face_field = serde_json::to_value(&valid)?;
    extra_face_field["triangles"][0]["material_path"] = "not-a-scene-field".into();
    assert!(serde_json::from_value::<SceneMesh>(extra_face_field).is_err());
    Ok(())
}

#[test]
fn mesh_insertion_is_atomic_keeps_old_data_and_uses_stable_ids_and_default_tint() -> Result<()> {
    let mut doc = SceneDocument::default();
    let before = doc.clone();
    let triangle = mesh(3, 1);
    let (a, first) = doc.insert_mesh(triangle.clone(), "  Треугольник  ")?;
    assert_eq!((a, first), (SceneMeshId(1), 4));
    let (b, second) = doc.insert_mesh(triangle.clone(), "Ещё")?;
    assert_eq!((b, second), (SceneMeshId(2), 5));
    assert_eq!(doc.revision, before.revision);
    assert_eq!(doc.camera, before.camera);
    assert_eq!(doc.light, before.light);
    assert_eq!(doc.animation, before.animation);
    assert_eq!(&doc.objects[..3], before.objects.as_slice());
    let imported = &doc.objects[3];
    assert_eq!(imported.name, "Треугольник");
    assert_eq!(imported.primitive, ScenePrimitive::Mesh(a));
    assert_eq!(imported.color, [255; 3]);
    assert_eq!(imported.transform, SceneTransform::default());
    assert_eq!(&*doc.mesh_assets[&a], &triangle);
    assert!(Arc::ptr_eq(
        &doc.mesh_assets[&a],
        &doc.clone().mesh_assets[&a]
    ));

    let before = doc.clone();
    assert!(doc.insert_mesh(mesh(3, 0), "invalid").is_err());
    assert!(doc.insert_mesh(triangle.clone(), " ").is_err());
    assert!(doc.insert_mesh(triangle.clone(), &"ъ".repeat(65)).is_err());
    assert_eq!(doc, before);
    assert!(Arc::ptr_eq(&doc.mesh_assets[&a], &before.mesh_assets[&a]));

    let mut full_objects = SceneDocument::default();
    while full_objects.objects.len() < MAX_SCENE_OBJECTS {
        full_objects.objects.push(SceneObject {
            id: full_objects.fresh_object_id()?,
            name: "Ordinary object".into(),
            primitive: ScenePrimitive::Cube,
            transform: SceneTransform::default(),
            color: [1, 2, 3],
        });
    }
    let unchanged = full_objects.clone();
    assert!(full_objects
        .insert_mesh(triangle.clone(), "over object limit")
        .is_err());
    assert_eq!(full_objects, unchanged);

    let mut overflow = SceneDocument::default();
    overflow
        .mesh_assets
        .insert(SceneMeshId(u64::MAX), Arc::new(triangle.clone()));
    let unchanged = overflow.clone();
    assert!(overflow.insert_mesh(triangle, "over ID limit").is_err());
    assert_eq!(overflow, unchanged);
    Ok(())
}

#[test]
fn scenes_reject_missing_or_zero_references_but_keep_uninstanced_mesh_resources() -> Result<()> {
    let mut doc = SceneDocument::default();
    let plain = serde_json::to_value(&doc)?;
    assert!(plain.get("mesh_assets").is_none());
    let older: SceneDocument = serde_json::from_value(plain)?;
    assert_eq!(older, doc);
    let (id, object) = doc.insert_mesh(mesh(3, 1), "Imported")?;
    let mut broken = doc.clone();
    broken.mesh_assets.remove(&id);
    assert!(broken.validate().is_err());
    let mut broken = doc.clone();
    broken
        .objects
        .iter_mut()
        .find(|item| item.id == object)
        .unwrap()
        .primitive = ScenePrimitive::Mesh(SceneMeshId(0));
    assert!(broken.validate().is_err());
    let mut broken = doc.clone();
    broken
        .mesh_assets
        .insert(SceneMeshId(0), Arc::clone(&doc.mesh_assets[&id]));
    let broken_bytes = serde_json::to_vec(&broken)?;
    assert!(serde_json::from_slice::<SceneDocument>(&broken_bytes).is_err());

    let saved_geometry = Arc::clone(&doc.mesh_assets[&id]);
    doc.objects.retain(|item| item.id != object);
    doc.validate()?;
    assert!(Arc::ptr_eq(&saved_geometry, &doc.mesh_assets[&id]));
    let reopened: SceneDocument = serde_json::from_slice(&serde_json::to_vec(&doc)?)?;
    assert_eq!(reopened, doc);
    assert!(reopened.mesh_assets.contains_key(&id));
    Ok(())
}

#[test]
fn both_per_asset_and_cumulative_limits_apply_inside_the_sequence_visitors() -> Result<()> {
    let too_many_vertices = serde_json::to_vec(&mesh(MAX_MESH_VERTICES + 1, 1))?;
    assert!(serde_json::from_slice::<SceneMesh>(&too_many_vertices)
        .unwrap_err()
        .to_string()
        .contains("4096 mesh vertices"));
    let too_many_triangles = serde_json::to_vec(&mesh(3, MAX_MESH_TRIANGLES + 1))?;
    assert!(serde_json::from_slice::<SceneMesh>(&too_many_triangles)
        .unwrap_err()
        .to_string()
        .contains("2048 mesh triangles"));

    let mut vertex_scene = SceneDocument::default();
    vertex_scene.insert_mesh(mesh(MAX_MESH_VERTICES, 1), "First")?;
    vertex_scene.insert_mesh(mesh(MAX_MESH_VERTICES - 26, 1), "Second")?;
    let before = vertex_scene.clone();
    assert!(vertex_scene
        .insert_mesh(mesh(27, 1), "Reject before insert")
        .is_err());
    assert_eq!(vertex_scene, before);
    // Construct oversized JSON without going through the checked app insert.
    vertex_scene
        .mesh_assets
        .insert(SceneMeshId(3), Arc::new(mesh(27, 1)));
    assert!(vertex_scene.validate().is_err());
    let err =
        serde_json::from_slice::<SceneDocument>(&serde_json::to_vec(&vertex_scene)?).unwrap_err();
    assert!(
        err.to_string().contains("at most 26 mesh vertices"),
        "{err}"
    );

    let mut triangle_scene = SceneDocument::default();
    triangle_scene.insert_mesh(mesh(3, MAX_MESH_TRIANGLES), "First")?;
    triangle_scene.insert_mesh(mesh(3, MAX_MESH_TRIANGLES - 1), "Second")?;
    triangle_scene
        .mesh_assets
        .insert(SceneMeshId(3), Arc::new(mesh(3, 2)));
    let err =
        serde_json::from_slice::<SceneDocument>(&serde_json::to_vec(&triangle_scene)?).unwrap_err();
    assert!(
        err.to_string().contains("at most 1 mesh triangles"),
        "{err}"
    );

    let mut slots = SceneDocument::default();
    for _ in 0..MAX_SCENE_MESHES {
        slots.insert_mesh(mesh(3, 1), "Sample")?;
    }
    let before = slots.clone();
    assert!(slots.insert_mesh(mesh(3, 1), "Slot above cap").is_err());
    assert_eq!(slots, before);
    slots
        .mesh_assets
        .insert(SceneMeshId(99), Arc::new(mesh(3, 1)));
    assert!(serde_json::from_slice::<SceneDocument>(&serde_json::to_vec(&slots)?).is_err());

    let mut duplicate = serde_json::to_string(&SceneDocument::default())?;
    duplicate.pop();
    duplicate.push_str(",\"mesh_assets\":{");
    let g = serde_json::to_string(&mesh(3, 1))?;
    duplicate.push_str(&format!("\"1\":{g},\"1\":{g}"));
    duplicate.push_str("}}");
    assert!(serde_json::from_str::<SceneDocument>(&duplicate)
        .unwrap_err()
        .to_string()
        .contains("repeated scene mesh ID 1"));
    Ok(())
}

#[test]
fn limits_total_geometry_and_unreferenced_asset_count_across_project_scenes() -> Result<()> {
    assert_eq!(MAX_SCENE_MESH_VERTICES, 2 * MAX_MESH_VERTICES);
    assert_eq!(MAX_SCENE_MESH_TRIANGLES, 2 * MAX_MESH_TRIANGLES);
    let mut many = Timeline::default();
    for _ in 0..3 {
        let s = many.new_scene_3d("Free scene".into())?;
        let doc = many.scenes3d.get_mut(&s).unwrap();
        doc.insert_mesh(mesh(MAX_MESH_VERTICES, MAX_MESH_TRIANGLES), "Half 1")?;
        doc.insert_mesh(mesh(MAX_MESH_VERTICES, MAX_MESH_TRIANGLES), "Half 2")?;
        doc.validate()?;
    }
    assert!(many.validate().is_err());
    let err = serde_json::from_slice::<Timeline>(&serde_json::to_vec(&many)?).unwrap_err();
    assert!(
        err.to_string().contains("Project supports at most") && err.to_string().contains("16384")
    );

    let mut too_many_resources = Timeline::default();
    for _ in 0..=MAX_PROJECT_MESH_ASSETS / MAX_SCENE_MESHES {
        let s = too_many_resources.new_scene_3d("Small chunks".into())?;
        let doc = too_many_resources.scenes3d.get_mut(&s).unwrap();
        for _ in 0..MAX_SCENE_MESHES {
            doc.insert_mesh(mesh(3, 1), "Retained even when unused")?;
        }
        doc.objects
            .retain(|object| !matches!(object.primitive, ScenePrimitive::Mesh(_)));
    }
    assert!(too_many_resources.validate().is_err());
    assert!(serde_json::from_slice::<Timeline>(&serde_json::to_vec(&too_many_resources)?).is_err());
    Ok(())
}

#[test]
fn keyframed_mesh_keeps_shared_geometry_tint_and_ids_and_roundtrips_as_v20() -> Result<()> {
    let mut timeline = Timeline::default();
    let scene = timeline.new_scene_3d("Shared Mesh".into())?;
    let mut doc = timeline.scenes3d[&scene].clone();
    let revision = doc.revision;
    let (asset, obj) = doc.insert_mesh(mesh(3, 1), "Панель")?;
    let object = doc.objects.iter_mut().find(|o| o.id == obj).unwrap();
    object.color = [240, 240, 15];
    doc.animation.objects.push(SceneObjectTrack {
        object_id: obj,
        keys: vec![SceneTransformKey {
            ms: 1_000,
            value: SceneTransform {
                translation: [2.0, 0.0, 0.0],
                ..SceneTransform::default()
            },
        }],
    });
    let shared = Arc::clone(&doc.mesh_assets[&asset]);
    timeline.update_scene_3d(scene, doc)?;
    let doc = &timeline.scenes3d[&scene];
    assert_eq!(doc.revision, revision + 1);
    let pose = evaluate_scene(doc, SceneTime::at_ms(500))?;
    let sampled = pose.objects.iter().find(|o| o.id == obj).unwrap();
    assert_eq!(sampled.primitive, ScenePrimitive::Mesh(asset));
    assert_eq!(sampled.transform.translation, [1.0, 0.0, 0.0]);
    assert_eq!(sampled.color, [240, 240, 15]);
    assert!(pose.animation.is_empty());
    assert!(Arc::ptr_eq(&shared, &doc.mesh_assets[&asset]));
    assert!(Arc::ptr_eq(&shared, &pose.mesh_assets[&asset]));

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("path-free-mesh.kadrs");
    timeline.save(&path)?;
    let bytes = std::fs::read(&path)?;
    let project: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(project["version"], json!(20));
    assert_eq!(Timeline::load(&path)?, timeline);

    let mut old_schema = project;
    old_schema["version"] = json!(17);
    std::fs::write(&path, serde_json::to_vec(&old_schema)?)?;
    assert!(Timeline::load(&path).is_err());
    Ok(())
}
