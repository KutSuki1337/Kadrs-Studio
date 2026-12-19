//! Same-project static/keyframed 3D scene editor and one bounded CPU viewport.
use super::*;
use kadrs::scene3d::{
    SceneCamera, SceneClip, SceneDocument, SceneId, SceneObject, ScenePrimitive, SceneTransform,
};
use kadrs::scene3d_motion::{
    evaluate_scene, project_rig_joint_axes, render_scene_rgb_at, render_scene_rgba_at,
    ProjectedRigAxes, SceneCameraKey, SceneObjectTrack, SceneTime, SceneTransformKey,
};
use kadrs::scene3d_render::render_scene_rgba;
use kadrs::{
    glb_import::{import_scene_glb, ImportedSceneGlb},
    scene_material::{SceneMaterial, MAX_MATERIAL_DIM, MAX_SCENE_MATERIALS},
    scene_mesh::{SceneMeshId, MAX_MESH_TRIANGLES, MAX_MESH_VERTICES, MAX_SCENE_MESHES},
    scene_rig::{SceneRig, MAX_SCENE_RIGS},
    scene_rig_offsets::{
        RigOffsetKey, MAX_RIG_OFFSET_ABS, MAX_RIG_OFFSET_KEYS, MAX_RIG_OFFSET_TRACKS,
    },
    scene_rig_rotations::{RigRotationKey, MAX_RIG_ROTATION_KEYS, MAX_RIG_ROTATION_TRACKS},
};

pub(super) const TINT: C = C::from_rgb(180, 147, 233);
const WINDOW: &str = "kadrs.scene3d.v23";
const PREVIEW_SIZE: (u32, u32) = (384, 216);
const PROJECT_LIMIT: u64 = 86_400_000;
const SCENE_LIMIT: u64 = 60_000;
const RIGGED_ALPHA_MANUAL_KEYS_REFUSAL: &str = "Для ручных ключей костей выключите прозрачный фон.";

#[derive(Default)]
pub(super) struct SceneUi {
    edit: Option<Session>,
    job: Option<ViewportJob>,
    pending_mesh: Option<MeshRequest>,
    mesh_job: Option<MeshJob>,
}
impl SceneUi {
    pub(super) fn is_open(&self) -> bool {
        self.edit.is_some()
    }

    fn mesh_busy(&self) -> bool {
        self.pending_mesh.is_some() || self.mesh_job.is_some()
    }

    fn cancel_mesh(&mut self) {
        self.pending_mesh = None;
        if let Some(job) = &self.mesh_job {
            job.cancel.store(true, Ordering::Release);
        }
    }

    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        self.cancel_mesh();
    }
}
impl Drop for SceneUi {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    Objects,
    Camera,
    Light,
    Keys,
    Bones,
    Material,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyTarget {
    Camera,
    Object(u64),
}
#[derive(Clone, Copy)]
enum Pose {
    Camera(SceneCamera),
    Object(SceneTransform),
}
#[derive(Clone, Copy)]
struct KeyDraft {
    target: KeyTarget,
    old_ms: Option<u64>,
    ms: u64,
    pose: Pose,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RigTarget {
    object_id: u64,
    mesh: SceneMeshId,
    node: u16,
}

#[derive(Clone, Copy)]
struct RigKeyDraft {
    target: RigTarget,
    old_us: Option<u32>,
    time_us: u32,
    delta: [f32; 3],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoneChannel {
    Translation,
    Rotation,
}

#[derive(Clone, Copy)]
struct RotationKeyDraft {
    target: RigTarget,
    old_us: Option<u32>,
    time_us: u32,
    axis: [f32; 3],
    degrees: f32,
}

struct Session {
    before: SceneDocument,
    draft: SceneDocument,
    selection: Option<u64>,
    panel: Panel,
    time: SceneTime,
    seek_ms: u64,
    refresh: bool,
    playing: Option<(Instant, u64)>,
    key_target: KeyTarget,
    key_draft: Option<KeyDraft>,
    rig_target: Option<RigTarget>,
    rig_key: Option<RigKeyDraft>,
    bone_channel: BoneChannel,
    rotation_key: Option<RotationKeyDraft>,
    rotation_status: Option<(String, bool)>,
    show_rig_axes: bool,
    rig_status: Option<(String, bool)>,
    position: u64,
    input: u64,
    output: u64,
    image: Option<Painted>,
    status: Option<(String, bool)>,
    mesh_status: Option<(String, bool)>,
    material_mesh: Option<SceneMeshId>,
    material_status: Option<String>,
}
impl Session {
    fn new(doc: SceneDocument, position: u64, time: SceneTime) -> Self {
        let selection = doc.objects.first().map(|object| object.id);
        let output = doc.duration_ms;
        Self {
            before: doc.clone(),
            draft: doc,
            selection,
            panel: Panel::Objects,
            time,
            seek_ms: time.rounded_ms(),
            refresh: false,
            playing: None,
            key_target: selection.map_or(KeyTarget::Camera, KeyTarget::Object),
            key_draft: None,
            rig_target: None,
            rig_key: None,
            bone_channel: BoneChannel::Translation,
            rotation_key: None,
            rotation_status: None,
            show_rig_axes: false,
            rig_status: None,
            position,
            input: 0,
            output,
            image: None,
            status: None,
            mesh_status: None,
            material_mesh: None,
            material_status: None,
        }
    }

    fn dirty(&self) -> bool {
        self.draft != self.before
    }

    fn set_transparent_background(&mut self, value: bool) -> Result<bool> {
        if self.draft.transparent_background == value {
            return Ok(false);
        }
        anyhow::ensure!(
            !value || self.draft.supports_transparent_background(),
            "{}",
            alpha_background_refusal(&self.draft)
        );
        self.draft.transparent_background = value;
        self.playing = None;
        self.seek(self.time);
        self.status = None;
        Ok(true)
    }

    fn alpha_edit(&self) -> bool {
        self.before.transparent_background
            || self.draft.transparent_background
            || self
                .image
                .as_ref()
                .is_some_and(|image| image.scene.transparent_background)
    }

    fn camera_image(&self, raster: (u32, u32)) -> Option<&Painted> {
        self.image.as_ref().filter(|image| {
            let crosses_alpha =
                self.draft.transparent_background || image.scene.transparent_background;
            !crosses_alpha || image.is_current(self, raster)
        })
    }

    fn can_apply(&self, busy: bool, raster: (u32, u32)) -> bool {
        !busy
            && self.dirty()
            && (!self.alpha_edit()
                || self
                    .image
                    .as_ref()
                    .is_some_and(|image| image.is_current(self, raster)))
    }

    fn set_rig_percent(&mut self, mesh: SceneMeshId, percent: f32) -> Result<()> {
        anyhow::ensure!(
            (0.0..=100.0).contains(&percent),
            "Движение скелета должно быть от 0 до 100%"
        );
        self.draft.set_rig_motion_amount(mesh, percent / 100.0)?;
        self.playing = None;
        self.seek(self.time);
        Ok(())
    }
    fn set_material_gain(&mut self, mesh: SceneMeshId, percent: u16) -> Result<bool> {
        let changed = self.draft.set_mesh_material_gain(mesh, percent)?;
        if changed {
            self.playing = None;
            self.seek(self.time);
        }
        Ok(changed)
    }

    fn rig_keys(&self, target: RigTarget) -> &[RigOffsetKey] {
        self.draft
            .mesh_rig_offsets
            .get(&target.mesh)
            .and_then(|offsets| offsets.track(target.node))
            .map_or(&[], |track| track.keys.as_slice())
    }

    fn rig_target_valid(&self, target: RigTarget) -> bool {
        self.draft.objects.iter().any(|object| {
            object.id == target.object_id && object.primitive == ScenePrimitive::Mesh(target.mesh)
        }) && self
            .draft
            .mesh_rigs
            .get(&target.mesh)
            .is_some_and(|rig| rig.joints.iter().any(|joint| joint.node == target.node))
    }

    fn preview_joint(&self) -> Option<RigTarget> {
        (self.panel == Panel::Bones)
            .then_some(self.rig_target)
            .flatten()
            .filter(|&target| self.rig_target_valid(target))
    }

    fn rig_time_limit(&self) -> u32 {
        (self.draft.duration_ms.min(SCENE_LIMIT) * 1000) as u32
    }

    fn rig_new_key(&mut self, target: RigTarget) {
        if let Err(error) = self.ensure_manual_rig_keys() {
            self.rig_status = Some((error.to_string(), true));
            return;
        }
        self.playing = None;
        let time_us = (self.time.as_microseconds_f64().round() as u32).min(self.rig_time_limit());
        if self
            .rig_keys(target)
            .iter()
            .any(|key| key.time_us == time_us)
        {
            self.rig_pick_key(target, time_us);
        } else {
            self.rig_key = Some(RigKeyDraft {
                target,
                old_us: None,
                time_us,
                delta: [0.0; 3],
            });
            self.rig_status = None;
        }
    }

    fn rig_pick_key(&mut self, target: RigTarget, time_us: u32) {
        if let Some(delta) = self
            .rig_keys(target)
            .iter()
            .find(|key| key.time_us == time_us)
            .map(|key| key.delta)
        {
            self.rig_key = Some(RigKeyDraft {
                target,
                old_us: Some(time_us),
                time_us,
                delta,
            });
            self.rig_status = None;
        }
    }

    fn rig_seek_key(&mut self) {
        if let Some(key) = self.rig_key {
            self.playing = None;
            self.seek(SceneTime::at_us(key.time_us.min(self.rig_time_limit())));
        }
    }

    fn ensure_manual_rig_keys(&self) -> Result<()> {
        anyhow::ensure!(
            !self.draft.has_rigged_transparent_background(),
            "{RIGGED_ALPHA_MANUAL_KEYS_REFUSAL}"
        );
        Ok(())
    }

    fn rig_store_key(&mut self) -> Result<()> {
        let Some(key) = self.rig_key else {
            return Ok(());
        };
        self.ensure_manual_rig_keys()?;
        let target = key.target;
        anyhow::ensure!(
            self.rig_target == Some(target) && self.rig_target_valid(target),
            "Выбранная кость уже недоступна"
        );
        anyhow::ensure!(
            key.time_us <= self.rig_time_limit(),
            "Время ключа выходит за длительность сцены"
        );
        anyhow::ensure!(
            key.old_us == Some(key.time_us)
                || self
                    .rig_keys(target)
                    .iter()
                    .all(|other| other.time_us != key.time_us),
            "На этом времени уже есть ключ. Выберите его из списка."
        );
        let mut candidate = self.draft.clone();
        if let Some(old) = key.old_us.filter(|&old| old != key.time_us) {
            anyhow::ensure!(
                candidate.remove_rig_joint_offset_key(target.mesh, target.node, old)?,
                "Ключ больше не найден"
            );
        }
        candidate.set_rig_joint_offset_key(
            target.mesh,
            target.node,
            RigOffsetKey {
                time_us: key.time_us,
                delta: key.delta,
            },
        )?;
        self.draft = candidate;
        self.rig_pick_key(target, key.time_us);
        self.rig_seek_key();
        self.rig_status = Some((
            "Ключ в черновике. Примените сцену для связанных S1.".into(),
            false,
        ));
        Ok(())
    }

    fn rig_remove_key(&mut self) -> Result<()> {
        let Some(RigKeyDraft {
            target,
            old_us: Some(old),
            ..
        }) = self.rig_key
        else {
            return Ok(());
        };
        anyhow::ensure!(
            self.rig_target == Some(target) && self.rig_target_valid(target),
            "Выбранная кость уже недоступна"
        );
        anyhow::ensure!(
            self.draft
                .remove_rig_joint_offset_key(target.mesh, target.node, old)?,
            "Ключ больше не найден"
        );
        self.rig_key = None;
        self.playing = None;
        self.seek(self.time);
        self.rig_status = Some(("Ключ удалён из черновика.".into(), false));
        Ok(())
    }

    fn rotation_keys(&self, target: RigTarget) -> &[RigRotationKey] {
        self.draft
            .mesh_rig_rotations
            .get(&target.mesh)
            .and_then(|rotations| rotations.track(target.node))
            .map_or(&[], |track| track.keys.as_slice())
    }

    fn rotation_target_valid(&self, target: RigTarget) -> bool {
        self.rig_target_valid(target)
            && self
                .draft
                .mesh_rigs
                .get(&target.mesh)
                .is_some_and(|rig| rig.is_rotation_joint(target.node))
    }

    fn rotation_new_key(&mut self, target: RigTarget) -> Result<()> {
        self.ensure_manual_rig_keys()?;
        anyhow::ensure!(
            self.rotation_target_valid(target),
            "Этот узел не поддерживает ручное вращение"
        );
        self.playing = None;
        let time_us = (self.time.as_microseconds_f64().round() as u32).min(self.rig_time_limit());
        if self
            .rotation_keys(target)
            .iter()
            .any(|key| key.time_us == time_us)
        {
            self.rotation_pick_key(target, time_us)?;
        } else {
            self.rotation_key = Some(RotationKeyDraft {
                target,
                old_us: None,
                time_us,
                axis: [0.0, 0.0, 1.0],
                degrees: 0.0,
            });
            self.rotation_status = None;
        }
        Ok(())
    }

    fn rotation_pick_key(&mut self, target: RigTarget, time_us: u32) -> Result<()> {
        let item = self
            .rotation_keys(target)
            .iter()
            .find(|key| key.time_us == time_us)
            .context("Ключ вращения больше не найден")?;
        let (axis, degrees) = item.axis_angle_degrees()?;
        self.rotation_key = Some(RotationKeyDraft {
            target,
            old_us: Some(time_us),
            time_us,
            axis,
            degrees,
        });
        self.rotation_status = None;
        Ok(())
    }

    fn rotation_seek_key(&mut self) {
        if let Some(key) = self.rotation_key {
            self.playing = None;
            self.seek(SceneTime::at_us(key.time_us.min(self.rig_time_limit())));
        }
    }

    fn rotation_store_key(&mut self) -> Result<()> {
        let Some(key) = self.rotation_key else {
            return Ok(());
        };
        self.ensure_manual_rig_keys()?;
        let target = key.target;
        anyhow::ensure!(
            self.rig_target == Some(target) && self.rotation_target_valid(target),
            "Ручное вращение доступно только для узлов TRS"
        );
        anyhow::ensure!(
            key.time_us <= self.rig_time_limit(),
            "Время ключа выходит за длительность сцены"
        );
        anyhow::ensure!(
            key.old_us == Some(key.time_us)
                || self
                    .rotation_keys(target)
                    .iter()
                    .all(|other| other.time_us != key.time_us),
            "На этом времени уже есть ключ вращения. Выберите его из списка."
        );
        // Moving an unchanged key must retain its exact quaternion bytes, without
        // an unnecessary roundtrip through editor axis/angle.
        let existing = key.old_us.and_then(|us| {
            self.rotation_keys(target)
                .iter()
                .find(|other| other.time_us == us)
        });
        let unchanged = existing.and_then(|old| {
            (old.axis_angle_degrees().ok()? == (key.axis, key.degrees)).then_some(old.rotation_xyzw)
        });
        let value = match unchanged {
            Some(rotation_xyzw) => RigRotationKey {
                time_us: key.time_us,
                rotation_xyzw,
            },
            None => RigRotationKey::from_axis_angle(key.time_us, key.axis, key.degrees)?,
        };
        let mut candidate = self.draft.clone();
        if let Some(old) = key.old_us.filter(|&old| old != key.time_us) {
            anyhow::ensure!(
                candidate.remove_rig_joint_rotation_key(target.mesh, target.node, old)?,
                "Ключ вращения больше не найден"
            );
        }
        candidate.set_rig_joint_rotation_key(target.mesh, target.node, value)?;
        self.draft = candidate;
        self.rotation_pick_key(target, key.time_us)?;
        self.rotation_seek_key();
        self.rotation_status = Some((
            "Ключ вращения в черновике. Примените сцену для связанных S1.".into(),
            false,
        ));
        Ok(())
    }

    fn rotation_remove_key(&mut self) -> Result<()> {
        let Some(RotationKeyDraft {
            target,
            old_us: Some(old),
            ..
        }) = self.rotation_key
        else {
            return Ok(());
        };
        anyhow::ensure!(
            self.rig_target == Some(target) && self.rotation_target_valid(target),
            "Выбранный узел уже недоступен"
        );
        anyhow::ensure!(
            self.draft
                .remove_rig_joint_rotation_key(target.mesh, target.node, old)?,
            "Ключ вращения больше не найден"
        );
        self.rotation_key = None;
        self.playing = None;
        self.seek(self.time);
        self.rotation_status = Some(("Ключ вращения удалён из черновика.".into(), false));
        Ok(())
    }

    fn note(&mut self, text: impl Into<String>, warning: bool) {
        self.status = Some((text.into(), warning));
    }

    fn seek(&mut self, time: SceneTime) {
        self.time = time;
        self.seek_ms = time.rounded_ms();
        self.refresh = true;
    }

    fn key_pose(&self) -> Result<Pose> {
        self.draft.validate()?;
        let sampled = evaluate_scene(&self.draft, self.time)?;
        match self.key_target {
            KeyTarget::Camera => Ok(Pose::Camera(sampled.camera)),
            KeyTarget::Object(id) => {
                let object = sampled
                    .objects
                    .iter()
                    .find(|object| object.id == id)
                    .context("Объект не найден в сцене")?;
                Ok(Pose::Object(object.transform))
            }
        }
    }

    fn pick_key(&mut self, ms: u64) {
        let pose = match self.key_target {
            KeyTarget::Camera => self
                .draft
                .animation
                .camera
                .iter()
                .find(|k| k.ms == ms)
                .map(|k| Pose::Camera(k.value)),
            KeyTarget::Object(id) => self
                .draft
                .animation
                .objects
                .iter()
                .find(|t| t.object_id == id)
                .and_then(|t| t.keys.iter().find(|k| k.ms == ms))
                .map(|k| Pose::Object(k.value)),
        };
        if let Some(pose) = pose {
            self.key_draft = Some(KeyDraft {
                target: self.key_target,
                old_ms: Some(ms),
                ms,
                pose,
            });
            self.seek(SceneTime::at_ms(ms));
        }
    }

    fn store_key(&mut self) -> Result<()> {
        let Some(key) = self.key_draft else {
            return Ok(());
        };
        anyhow::ensure!(
            !self.draft.transparent_background
                || self.draft.supports_animated_transparent_background(),
            "Для ключей в сцене с GLB выключите прозрачный фон."
        );
        let mut candidate = self.draft.clone();
        anyhow::ensure!(
            key.ms <= candidate.duration_ms,
            "Ключ должен быть в пределах длительности сцены"
        );
        match (key.target, key.pose) {
            (KeyTarget::Camera, Pose::Camera(value)) => {
                put_key(
                    &mut candidate.animation.camera,
                    key,
                    SceneCameraKey { ms: key.ms, value },
                    |item| item.ms,
                )?;
            }
            (KeyTarget::Object(id), Pose::Object(value)) => {
                anyhow::ensure!(
                    candidate.objects.iter().any(|o| o.id == id),
                    "Объект ключа удалён"
                );
                let track = match candidate
                    .animation
                    .objects
                    .iter()
                    .position(|t| t.object_id == id)
                {
                    Some(index) => index,
                    None => {
                        candidate.animation.objects.push(SceneObjectTrack {
                            object_id: id,
                            keys: Vec::new(),
                        });
                        candidate.animation.objects.len() - 1
                    }
                };
                put_key(
                    &mut candidate.animation.objects[track].keys,
                    key,
                    SceneTransformKey { ms: key.ms, value },
                    |item| item.ms,
                )?;
                candidate.animation.objects.sort_by_key(|t| t.object_id);
            }
            _ => bail!("Цель ключа изменилась"),
        }
        candidate.validate()?;
        self.draft = candidate;
        self.pick_key(key.ms);
        self.note(
            "Ключ записан в черновик. Для всех клипов S1 нажмите «Применить сцену».",
            false,
        );
        Ok(())
    }

    fn drop_key(&mut self) -> Result<()> {
        let Some(KeyDraft {
            target,
            old_ms: Some(ms),
            ..
        }) = self.key_draft
        else {
            return Ok(());
        };
        let mut candidate = self.draft.clone();
        match target {
            KeyTarget::Camera => candidate.animation.camera.retain(|key| key.ms != ms),
            KeyTarget::Object(id) => {
                if let Some(track) = candidate
                    .animation
                    .objects
                    .iter_mut()
                    .find(|track| track.object_id == id)
                {
                    track.keys.retain(|key| key.ms != ms);
                }
                candidate
                    .animation
                    .objects
                    .retain(|track| !track.keys.is_empty());
            }
        }
        candidate.validate()?;
        self.draft = candidate;
        self.key_draft = None;
        self.seek(self.time);
        self.note("Ключ удалён из черновика сцены.", false);
        Ok(())
    }

    fn add(&mut self, primitive: ScenePrimitive) -> Result<()> {
        anyhow::ensure!(self.draft.objects.len() < 16, "В сцене уже 16 объектов.");
        let id = self.draft.fresh_object_id()?;
        self.draft.objects.push(SceneObject {
            id,
            name: format!("{} {id}", primitive_name(primitive)),
            primitive,
            transform: SceneTransform::default(),
            color: [113, 197, 194],
        });
        self.selection = Some(id);
        Ok(())
    }
}

fn put_key<T>(items: &mut Vec<T>, draft: KeyDraft, value: T, ms: impl Fn(&T) -> u64) -> Result<()> {
    if let Some(old) = draft.old_ms {
        if old != draft.ms {
            anyhow::ensure!(
                items.binary_search_by_key(&draft.ms, &ms).is_err(),
                "В это время уже есть другой ключ. Выберите его или другое время."
            );
            let index = items
                .binary_search_by_key(&old, &ms)
                .map_err(|_| anyhow::anyhow!("Исходный ключ изменился"))?;
            items.remove(index);
        }
    }
    match items.binary_search_by_key(&draft.ms, &ms) {
        Ok(index) => items[index] = value,
        Err(index) => items.insert(index, value),
    }
    Ok(())
}

struct Painted {
    scene: SceneDocument,
    time: SceneTime,
    size: (u32, u32),
    texture: egui::TextureHandle,
    joint: Option<RigTarget>,
    projected_joint: Option<ProjectedRigAxes>,
}

impl Painted {
    fn is_current(&self, edit: &Session, raster: (u32, u32)) -> bool {
        self.scene == edit.draft
            && self.time == edit.time
            && self.size == raster
            && self.joint == edit.preview_joint()
    }
}

// The worker explicitly identifies the raster it rendered. A coherent
// checkerboard preview cannot be synthesized from a previous opaque texture.
enum ViewportPixels {
    OpaqueRgb(Vec<u8>),
    TransparentRgba(Vec<u8>),
}
impl ViewportPixels {
    fn into_image(self, size: (u32, u32), transparent: bool) -> Option<egui::ColorImage> {
        let size = [size.0 as usize, size.1 as usize];
        let count = size[0] * size[1];
        match self {
            Self::OpaqueRgb(rgb) if !transparent && rgb.len() == count * 3 => {
                Some(egui::ColorImage::from_rgb(size, &rgb))
            }
            Self::TransparentRgba(rgba) if transparent && rgba.len() == count * 4 => {
                Some(egui::ColorImage::from_rgba_unmultiplied(size, &rgba))
            }
            _ => None,
        }
    }
}

struct ViewportFrame {
    pixels: ViewportPixels,
    projected_joint: Option<ProjectedRigAxes>,
}

struct ViewportJob {
    scene: SceneDocument,
    time: SceneTime,
    size: (u32, u32),
    cancel: Arc<AtomicBool>,
    joint: Option<RigTarget>,
    result: mpsc::Receiver<Result<ViewportFrame>>,
}

struct MeshRequest {
    path: PathBuf,
    name: String,
    project: Option<PathBuf>,
    rev: u64,
    scene: SceneDocument,
    draft: SceneDocument,
}
impl MeshRequest {
    fn matches(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.project == app.file
            && app.cut.scenes3d.get(&self.scene.id) == Some(&self.scene)
            && app
                .scene22
                .edit
                .as_ref()
                .is_some_and(|edit| edit.before == self.scene && edit.draft == self.draft)
    }
}
struct MeshJob {
    request: MeshRequest,
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<ImportedSceneGlb>>,
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Open(SceneId),
    Reset,
    Apply,
    Render,
    Seek,
    Step(i32),
    Play,
    Stop,
    SampleKey,
    SelectKey(u64),
    WriteKey,
    DeleteKey,
    Add(ScenePrimitive),
    Remove(u64),
    PickMesh,
    CancelMesh,
    Place,
}

impl Studio {
    pub(super) fn scene_busy(&self) -> bool {
        self.scene22.job.is_some() || self.scene22.mesh_busy()
    }

    pub(super) fn scene_close(&mut self) {
        self.scene22.cancel();
        self.scene22.edit = None;
    }

    pub(super) fn scene_new(&mut self, ctx: &egui::Context) {
        if self.scene22.is_open() {
            return;
        }
        if self.scene_busy() {
            self.err("Работа в редакторе предыдущей сцены ещё останавливается.");
            return;
        }
        let title = format!("3D-сцена {}", self.cut.scenes3d.len() + 1);
        if let Some(id) = self.mutate(|cut| cut.new_scene_3d(title)) {
            self.note("3D-сцена создана в текущем проекте.");
            self.scene_open(ctx, id);
        }
    }

    pub(super) fn scene_open_first(&mut self, ctx: &egui::Context) {
        if let Some(scene) = self.cut.scenes3d.keys().next().copied() {
            self.scene_open(ctx, scene);
        }
    }

    pub(super) fn scene_open_clip(&mut self, ctx: &egui::Context, clip: u64) {
        let Some(link) = self
            .cut
            .scene_clips
            .iter()
            .find(|row| row.id == clip)
            .copied()
        else {
            return;
        };
        self.scene_open_at(ctx, link.scene_id, self.link_time(&link));
    }

    pub(super) fn scene_open(&mut self, ctx: &egui::Context, scene: SceneId) {
        let time = match self.choice {
            Some(Selection::Scene(id)) => self
                .cut
                .scene_clips
                .iter()
                .find(|clip| clip.id == id && clip.scene_id == scene)
                .map(|clip| self.link_time(clip))
                .unwrap_or_else(|| SceneTime::at_ms(0)),
            _ => SceneTime::at_ms(0),
        };
        self.scene_open_at(ctx, scene, time);
    }

    fn link_time(&self, clip: &SceneClip) -> SceneTime {
        let fps = self.cut.base.fps.max(1);
        let frame =
            ((u128::from(self.at) * u128::from(fps) + 500) / 1000).min(u128::from(u64::MAX)) as u64;
        SceneTime::for_clip_frame(clip, frame, fps).unwrap_or_else(|_| SceneTime::at_ms(clip.in_ms))
    }

    fn scene_open_at(&mut self, ctx: &egui::Context, scene: SceneId, time: SceneTime) {
        if self.scene22.is_open() && self.scene22.edit.as_ref().is_some_and(Session::dirty) {
            self.err("Сначала примените или сбросьте черновик открытой сцены.");
            return;
        }
        if self.scene_busy() {
            self.err("Дождитесь завершения работы в предыдущей сцене.");
            return;
        }
        let Some(doc) = self.cut.scenes3d.get(&scene).cloned() else {
            return;
        };
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        self.scene22.edit = Some(Session::new(doc, self.at, time));
        self.scene_render(ctx);
        ctx.request_repaint();
    }

    pub(super) fn scene_poll(&mut self, ctx: &egui::Context) {
        self.scene_poll_viewport(ctx);
        self.scene_poll_mesh(ctx);
        self.scene_launch_pending_mesh(ctx);
    }

    fn scene_poll_viewport(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.scene22.job else { return };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Поток предпросмотра завершился без кадра"))
            }
        };
        let job = self.scene22.job.take().expect("pending viewport");
        if job.cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(edit) = &mut self.scene22.edit else {
            return;
        };
        let raster = viewport_size(self.cut.base.width, self.cut.base.height);
        if edit.draft != job.scene
            || edit.time != job.time
            || job.size != raster
            || edit.preview_joint() != job.joint
        {
            return;
        }
        let transparent = job.scene.transparent_background;
        match result {
            Ok(frame) => {
                let Some(pixels) = frame.pixels.into_image(job.size, transparent) else {
                    edit.note(
                        if transparent {
                            "Получен неполный RGBA-кадр."
                        } else {
                            "Получен неполный RGB-кадр."
                        },
                        true,
                    );
                    ctx.request_repaint();
                    return;
                };
                let texture = if let Some(image) = &mut edit.image {
                    image.texture.set(pixels, egui::TextureOptions::LINEAR);
                    image.texture.clone()
                } else {
                    ctx.load_texture("kadrs-scene3d", pixels, egui::TextureOptions::LINEAR)
                };
                edit.image = Some(Painted {
                    scene: job.scene,
                    time: job.time,
                    size: job.size,
                    texture,
                    joint: job.joint,
                    projected_joint: frame.projected_joint,
                });
            }
            Err(error) => edit.note(format!("Кадр не построен: {error:#}"), true),
        }
        ctx.request_repaint();
    }

    fn scene_render(&mut self, ctx: &egui::Context) {
        let size = viewport_size(self.cut.base.width, self.cut.base.height);
        if self.scene_busy() {
            return;
        }
        let Some(edit) = &mut self.scene22.edit else {
            return;
        };
        edit.refresh = false;
        if let Err(error) = edit.draft.validate() {
            edit.playing = None;
            edit.note(format!("Проверьте параметры: {error:#}"), true);
            return;
        }
        let document = edit.draft.clone();
        let time = edit.time;
        let worker_doc = document.clone();
        let joint = edit.preview_joint();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let gate = self.render_gate.clone();
        let wake = ctx.clone();
        let (tx, result) = mpsc::channel();
        edit.status = None;
        match thread::Builder::new()
            .name("kadrs-scene3d-viewport".into())
            .spawn(move || {
                let frame = (|| {
                    let _guard = viewport_gate(&gate, &worker_cancel)?;
                    let (width, height) = size;
                    let pixels = render_viewport_pixels(&worker_doc, time, size, &worker_cancel)?;
                    let projected_joint = joint.and_then(|target| {
                        project_rig_joint_axes(
                            &worker_doc,
                            time,
                            target.object_id,
                            target.node,
                            width,
                            height,
                            &worker_cancel,
                        )
                        .ok()
                        .flatten()
                    });
                    Ok(ViewportFrame {
                        pixels,
                        projected_joint,
                    })
                })();
                let _ = tx.send(frame);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.scene22.job = Some(ViewportJob {
                    scene: document,
                    time,
                    size,
                    cancel,
                    joint,
                    result,
                })
            }
            Err(error) => edit.note(
                format!("Не удалось запустить CPU-предпросмотр: {error}"),
                true,
            ),
        }
    }

    fn scene_preview_tick(&mut self, ctx: &egui::Context) {
        if self.scene22.mesh_busy() {
            return;
        }
        let raster = viewport_size(self.cut.base.width, self.cut.base.height);
        let Some(edit) = &mut self.scene22.edit else {
            return;
        };
        if let Some(job) = &self.scene22.job {
            if job.scene != edit.draft
                || job.time != edit.time
                || job.size != raster
                || job.joint != edit.preview_joint()
            {
                job.cancel.store(true, Ordering::Release);
            }
            return;
        }
        if edit
            .image
            .as_ref()
            .is_some_and(|painted| painted.joint != edit.preview_joint())
        {
            edit.refresh = true;
        }
        if let Some((started, origin)) = edit.playing {
            let ticks = started.elapsed().as_millis().saturating_mul(12) / 1000;
            let ms = origin
                .saturating_add((ticks.saturating_mul(1000) / 12).min(u128::from(u64::MAX)) as u64)
                .min(edit.draft.duration_ms);
            if ms != edit.time.rounded_ms() {
                edit.seek(SceneTime::at_ms(ms));
            }
            if ms >= edit.draft.duration_ms {
                edit.playing = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(32));
            }
        }
        if edit.refresh {
            self.scene_render(ctx);
        }
    }

    pub(super) fn scene_window(&mut self, ctx: &egui::Context) {
        self.scene_preview_tick(ctx);
        let Some(edit) = &self.scene22.edit else {
            return;
        };
        if self.cut.scenes3d.get(&edit.before.id) != Some(&edit.before) {
            self.scene_close();
            self.err(
                "Сцена изменилась вне редактора. Откройте её заново; чужие изменения не затронуты.",
            );
            return;
        }
        let choices: Vec<_> = self
            .cut
            .scenes3d
            .iter()
            .map(|(&id, doc)| (id, doc.name.as_str()))
            .collect();
        let screen = ctx.screen_rect();
        let width = (screen.width() - 48.0).clamp(340.0, 1000.0);
        let height = (screen.height() - 216.0).clamp(250.0, 610.0);
        let busy = self.scene_busy();
        let project_has_rigs = self
            .cut
            .scenes3d
            .values()
            .any(|scene| !scene.mesh_rigs.is_empty());
        let project_has_offsets = self.cut.has_manual_scene_rig_offsets();
        let project_has_rotations = self.cut.has_manual_scene_rig_rotations();
        let other_rotations = self
            .cut
            .scenes3d
            .iter()
            .any(|(id, scene)| *id != edit.before.id && !scene.mesh_rig_rotations.is_empty());
        let project_has_materials = self.cut.has_scene_materials();
        let other_materials = self
            .cut
            .scenes3d
            .iter()
            .any(|(id, scene)| *id != edit.before.id && !scene.mesh_materials.is_empty());
        let other_alpha_version = self
            .cut
            .scenes3d
            .iter()
            .filter(|(id, _)| **id != edit.before.id)
            .filter_map(|(_, doc)| scene_alpha_version(doc))
            .max();
        let importing = self.scene22.mesh_busy();
        let import_cancelled = self
            .scene22
            .mesh_job
            .as_ref()
            .is_some_and(|job| job.cancel.load(Ordering::Acquire));
        let raster = viewport_size(self.cut.base.width, self.cut.base.height);
        let popup = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let mut alpha_changed = false;
        let response = egui::Modal::new(egui::Id::new(WINDOW))
            .backdrop_color(C::from_black_alpha(156))
            .frame(popup)
            .show(ctx, |ui| {
                ui.set_width(width);
                let edit = self.scene22.edit.as_mut().expect("shown scene");
                // Only the alpha workflow follows live property edits.
                // The old opaque and animated editor keeps its original refresh policy.
                let alpha_before = edit.draft.transparent_background;
                // No SceneDocument/Arc-map allocation on idle or pointer hover.
                // Explicit Add/Remove/Import/Seek use their own refresh paths.
                let editing_input = ui.input(|input| {
                    input.pointer.any_down()
                        || input.events.iter().any(|event| {
                            !matches!(
                                event,
                                egui::Event::PointerMoved(_) | egui::Event::MouseMoved(_)
                            )
                        })
                });
                let prior = (alpha_before && editing_input).then(|| edit.draft.clone());
                let action = form(
                    ui,
                    edit,
                    &choices,
                    busy,
                    project_has_rigs,
                    project_has_offsets,
                    project_has_rotations,
                    other_rotations,
                    project_has_materials,
                    other_materials,
                    other_alpha_version,
                    importing,
                    import_cancelled,
                    height,
                    raster,
                );
                alpha_changed = alpha_before != edit.draft.transparent_background
                    || prior.as_ref().is_some_and(|doc| *doc != edit.draft);
                if alpha_changed {
                    edit.seek(edit.time);
                }
                action
            });
        let close = response.should_close();
        let shortcut = !importing
            && !ctx.wants_keyboard_input()
            && ctx.input_mut(|input| {
                input.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    egui::Key::G,
                ))
            });
        // A coalesced Escape/backdrop and Apply must not save the alpha draft.
        // This priority is limited to the new workflow, not legacy opaque UI.
        let alpha_edit = self.scene22.edit.as_ref().is_some_and(Session::alpha_edit);
        if let Some(action) = (close && alpha_edit)
            .then_some(Action::Close)
            .or(response.inner)
            .or_else(|| close.then_some(Action::Close))
            .or_else(|| shortcut.then_some(Action::PickMesh))
        {
            self.scene_action(ctx, action);
            ctx.request_repaint();
        }
        if alpha_changed {
            self.scene_preview_tick(ctx);
            ctx.request_repaint();
        }
    }

    fn scene_action(&mut self, ctx: &egui::Context, action: Action) {
        if self.scene22.mesh_busy() && !matches!(action, Action::Close | Action::CancelMesh) {
            return;
        }
        match action {
            Action::Close => self.scene_close(),
            Action::PickMesh => self.scene_pick_mesh(ctx),
            Action::CancelMesh => {
                let pending = self.scene22.pending_mesh.is_some();
                self.scene22.cancel_mesh();
                if pending {
                    if let Some(edit) = &mut self.scene22.edit {
                        edit.mesh_status =
                            Some(("Импорт отменён. Черновик не изменён.".into(), false));
                    }
                }
            }
            Action::Open(id) => self.scene_open(ctx, id),
            Action::Render => {
                if let Some(edit) = &mut self.scene22.edit {
                    edit.refresh = true;
                }
                self.scene_preview_tick(ctx);
            }
            Action::Seek
            | Action::Step(_)
            | Action::Play
            | Action::Stop
            | Action::SampleKey
            | Action::SelectKey(_)
            | Action::WriteKey
            | Action::DeleteKey => {
                let Some(edit) = &mut self.scene22.edit else {
                    return;
                };
                match action {
                    Action::Seek => {
                        edit.playing = None;
                        edit.seek(SceneTime::at_ms(edit.seek_ms.min(edit.draft.duration_ms)));
                    }
                    Action::Step(delta) => {
                        edit.playing = None;
                        let fps = self.cut.base.fps.max(1);
                        let frame =
                            (edit.time.rounded_ms().saturating_mul(u64::from(fps)) + 500) / 1000;
                        let frame = if delta < 0 {
                            frame.saturating_sub(1)
                        } else {
                            frame.saturating_add(1)
                        };
                        let bounds = SceneClip {
                            id: 1,
                            scene_id: edit.draft.id,
                            start_ms: 0,
                            in_ms: 0,
                            out_ms: edit.draft.duration_ms.saturating_add(1),
                        };
                        let end = SceneTime::at_ms(edit.draft.duration_ms);
                        edit.seek(SceneTime::for_clip_frame(&bounds, frame, fps).unwrap_or(end));
                    }
                    Action::Play => {
                        let time = if edit.time.rounded_ms() >= edit.draft.duration_ms {
                            0
                        } else {
                            edit.time.rounded_ms()
                        };
                        edit.seek(SceneTime::at_ms(time));
                        edit.playing = Some((Instant::now(), time));
                    }
                    Action::Stop => edit.playing = None,
                    Action::SampleKey => {
                        edit.playing = None;
                        match edit.key_pose() {
                            Ok(pose) => {
                                edit.key_draft = Some(KeyDraft {
                                    target: edit.key_target,
                                    old_ms: None,
                                    ms: edit.time.rounded_ms().min(edit.draft.duration_ms),
                                    pose,
                                });
                                edit.status = None;
                            }
                            Err(error) => {
                                edit.note(format!("Позу не удалось получить: {error:#}"), true)
                            }
                        }
                    }
                    Action::SelectKey(ms) => {
                        edit.playing = None;
                        edit.pick_key(ms);
                    }
                    Action::WriteKey => {
                        edit.playing = None;
                        if let Err(error) = edit.store_key() {
                            edit.note(format!("Ключ не записан: {error:#}"), true);
                        }
                    }
                    Action::DeleteKey => {
                        edit.playing = None;
                        if let Err(error) = edit.drop_key() {
                            edit.note(format!("Ключ не удалён: {error:#}"), true);
                        }
                    }
                    _ => {}
                }
                self.scene_preview_tick(ctx);
            }
            Action::Reset => {
                if let Some(edit) = &mut self.scene22.edit {
                    edit.draft = edit.before.clone();
                    edit.selection = edit.draft.objects.first().map(|object| object.id);
                    edit.key_target = edit.selection.map_or(KeyTarget::Camera, KeyTarget::Object);
                    edit.key_draft = None;
                    edit.playing = None;
                    edit.seek(SceneTime::at_ms(
                        edit.time.rounded_ms().min(edit.draft.duration_ms),
                    ));
                    edit.status = None;
                    edit.mesh_status = None;
                }
            }
            Action::Add(shape) => {
                if let Some(edit) = &mut self.scene22.edit {
                    if let Err(error) = edit.add(shape) {
                        edit.note(format!("{error:#}"), true);
                    } else if edit.draft.transparent_background {
                        edit.seek(edit.time);
                    }
                }
            }
            Action::Remove(id) => {
                if let Some(edit) = &mut self.scene22.edit {
                    let count = edit
                        .draft
                        .animation
                        .objects
                        .iter()
                        .find(|track| track.object_id == id)
                        .map_or(0, |track| track.keys.len());
                    edit.draft
                        .animation
                        .objects
                        .retain(|track| track.object_id != id);
                    edit.draft.objects.retain(|object| object.id != id);
                    edit.selection = edit.draft.objects.first().map(|object| object.id);
                    if edit.key_target == KeyTarget::Object(id) {
                        edit.key_target =
                            edit.selection.map_or(KeyTarget::Camera, KeyTarget::Object);
                        edit.key_draft = None;
                    }
                    edit.playing = None;
                    edit.seek(edit.time);
                    edit.note(
                        format!("Объект и его ключи ({count}) удалены из черновика."),
                        false,
                    );
                }
            }
            Action::Apply => {
                let Some(edit) = &self.scene22.edit else {
                    return;
                };
                let raster = viewport_size(self.cut.base.width, self.cut.base.height);
                if !edit.can_apply(self.scene_busy(), raster) {
                    return;
                }
                let id = edit.before.id;
                let doc = edit.draft.clone();
                if self.mutate(|cut| cut.update_scene_3d(id, doc)).is_some() {
                    let actual = self.cut.scenes3d[&id].clone();
                    if let Some(edit) = &mut self.scene22.edit {
                        // Only the revision changes when the validated draft is committed.
                        if let Some(image) = &mut edit.image {
                            if image.scene == edit.draft {
                                image.scene = actual.clone();
                            }
                        }
                        edit.before = actual.clone();
                        edit.draft = actual;
                        edit.playing = None;
                        edit.mesh_status = None;
                        edit.note(
                            "Сцена обновлена во всех её клипах S1. Доступна отмена.",
                            false,
                        );
                    }
                    self.sync_edit();
                    self.note("Ресурс 3D-сцены обновлён.");
                } else if let Some(edit) = &mut self.scene22.edit {
                    edit.note(self.note.0.clone(), true);
                }
            }
            Action::Place => {
                let Some(edit) = &self.scene22.edit else {
                    return;
                };
                if edit.dirty() || self.scene_busy() {
                    return;
                }
                let (id, start, input, output) =
                    (edit.before.id, edit.position, edit.input, edit.output);
                if let Some(instance) =
                    self.mutate(|cut| cut.add_scene_clip(id, start, input, output))
                {
                    self.scene_close();
                    self.seek(start);
                    self.select(Selection::Scene(instance));
                    self.note("Клип 3D-сцены добавлен на дорожку S1.");
                } else if let Some(edit) = &mut self.scene22.edit {
                    edit.note(self.note.0.clone(), true);
                }
            }
        }
    }

    fn scene_pick_mesh(&mut self, ctx: &egui::Context) {
        let Some(edit) = self.scene22.edit.as_ref() else {
            return;
        };
        if !can_import_mesh(&edit.draft) {
            if let Some(edit) = &mut self.scene22.edit {
                edit.mesh_status = Some((mesh_import_refusal(&edit.draft).into(), true));
            }
            return;
        }
        if self.scene22.mesh_busy() {
            return;
        }
        // Real chooser is the release path; the scaffold may inject ONLY the
        // selected local path while a debug app is explicitly in QA mode.
        let chosen = self.scene_pick_glb_path();
        let Some(path) = chosen else { return };
        let Some(edit) = &mut self.scene22.edit else {
            return;
        };
        if !path.is_absolute() {
            edit.mesh_status = Some(("Выберите GLB по полному локальному пути.".into(), true));
            return;
        }
        edit.playing = None;
        edit.mesh_status = None;
        self.scene22.pending_mesh = Some(MeshRequest {
            name: mesh_object_name(&path),
            path,
            project: self.file.clone(),
            rev: self.rev,
            scene: edit.before.clone(),
            draft: edit.draft.clone(),
        });
        if let Some(viewport) = &self.scene22.job {
            viewport.cancel.store(true, Ordering::Release);
        }
        self.scene_launch_pending_mesh(ctx);
        ctx.request_repaint();
    }

    fn scene_pick_glb_path(&self) -> Option<PathBuf> {
        #[cfg(debug_assertions)]
        if self.qa.is_some() {
            if let Some(path) = env::var_os("KADRS_QA_GLB_PATH") {
                return Some(PathBuf::from(path));
            }
        }
        rfd::FileDialog::new()
            .set_title("Импорт сетки GLB")
            .add_filter("glTF Binary", &["glb"])
            .pick_file()
    }

    fn scene_launch_pending_mesh(&mut self, ctx: &egui::Context) {
        if self.scene22.job.is_some() || self.scene22.mesh_job.is_some() {
            return;
        }
        let Some(request) = self.scene22.pending_mesh.take() else {
            return;
        };
        if !request.matches(self) {
            if let Some(edit) = &mut self.scene22.edit {
                edit.mesh_status = Some(("Сцена изменилась. Импорт отменён.".into(), true));
            }
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let path = request.path.clone();
        let wake = ctx.clone();
        let (send, result) = mpsc::channel();
        match thread::Builder::new()
            .name("kadrs-scene3d-glb".into())
            .spawn(move || {
                let _ = send.send(import_scene_glb(&path, &worker_cancel));
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.scene22.mesh_job = Some(MeshJob {
                    request,
                    cancel,
                    result,
                })
            }
            Err(error) => {
                if let Some(edit) = &mut self.scene22.edit {
                    edit.mesh_status =
                        Some((format!("Не удалось запустить импорт GLB: {error}"), true));
                }
            }
        }
    }

    fn scene_poll_mesh(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.scene22.mesh_job else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Поток импорта завершился без сетки"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(110));
                return;
            }
        };
        let job = self.scene22.mesh_job.take().expect("completed GLB import");
        if !job.request.matches(self) {
            // An old result is not even inserted into a different draft.
            if let Some(edit) = &mut self.scene22.edit {
                edit.mesh_status = Some((
                    "Импорт не применён: проект или черновик сцены изменился.".into(),
                    true,
                ));
            }
            return;
        }
        let Some(edit) = &mut self.scene22.edit else {
            return;
        };
        if job.cancel.load(Ordering::Acquire) {
            edit.mesh_status = Some(("Импорт отменён. Черновик не изменён.".into(), false));
            return;
        }
        let result =
            result.and_then(|asset| with_imported_glb(&edit.draft, asset, &job.request.name));
        match result {
            Ok((candidate, object, details)) => {
                edit.draft = candidate;
                edit.selection = Some(object);
                edit.panel = if details.material.is_some() {
                    edit.material_mesh = Some(details.asset);
                    edit.material_status = None;
                    Panel::Material
                } else {
                    Panel::Objects
                };
                edit.key_target = KeyTarget::Object(object);
                edit.key_draft = None;
                edit.seek(edit.time);
                let rig_note = details.rig.map_or_else(String::new, |rig| {
                    format!(
                        " · костей {}, каналов {}, ключей {}",
                        rig.bones, rig.channels, rig.keys
                    )
                });
                let material_note = details.material.map_or_else(String::new, |material| {
                    format!(
                        " · цветовая карта {}×{} px",
                        material.width, material.height
                    )
                });
                edit.mesh_status = Some((
                    format!("GLB в черновике: {} · вершин {}, треугольников {}{rig_note}{material_note}. Примените сцену для сохранения.",
                        job.request.name, details.vertices, details.triangles),
                    false,
                ));
            }
            Err(error) => {
                edit.mesh_status = Some((format!("GLB не импортирован: {error:#}"), true))
            }
        }
        ctx.request_repaint();
    }
}

fn can_import_mesh(doc: &SceneDocument) -> bool {
    !doc.has_animated_transparent_background()
        && !doc.has_rigged_transparent_background()
        && doc.objects.len() < 16
        && doc.mesh_assets.len() < MAX_SCENE_MESHES
}

fn mesh_import_refusal(doc: &SceneDocument) -> &'static str {
    if doc.has_rigged_transparent_background() {
        "Чтобы добавить другой GLB, сначала выключите прозрачный фон сцены со скелетом."
    } else if doc.has_animated_transparent_background() {
        "Чтобы импортировать GLB, выключите прозрачный фон анимированной сцены."
    } else {
        "В сцене исчерпан лимит объектов или встроенных сеток."
    }
}

fn mesh_object_name(path: &Path) -> String {
    let candidate = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect::<String>();
    if candidate.trim().is_empty() {
        "Импортированная сетка".into()
    } else {
        candidate
    }
}

#[derive(Clone, Copy)]
struct RigDetails {
    bones: usize,
    channels: usize,
    keys: usize,
    first_us: Option<u32>,
    last_us: Option<u32>,
    amount: f32,
}
impl RigDetails {
    fn from_rig(rig: &SceneRig) -> Self {
        Self {
            bones: rig.joints.len(),
            channels: rig.animation.len(),
            keys: rig.key_count(),
            first_us: rig
                .animation
                .iter()
                .filter_map(|channel| channel.keys.first().map(|key| key.time_us))
                .min(),
            last_us: (!rig.animation.is_empty()).then(|| rig.duration_us()),
            amount: rig.motion_amount,
        }
    }

    fn has_animation(self) -> bool {
        self.channels != 0
    }

    fn mode_label(self) -> &'static str {
        if !self.has_animation() {
            "Поза привязки · в GLB нет анимации"
        } else if self.amount == 0.0 {
            "Поза привязки · 0%"
        } else {
            "Движение из GLB"
        }
    }
}

#[derive(Clone, Copy)]
struct MaterialDetails {
    width: u16,
    height: u16,
    faces: usize,
    gain: u16,
}
impl MaterialDetails {
    fn from_material(material: &SceneMaterial) -> Self {
        Self {
            width: material.base_color.width,
            height: material.base_color.height,
            faces: material.base_color.triangle_uv.len(),
            gain: material.gain_percent,
        }
    }
}

struct ImportedDetails {
    asset: SceneMeshId,
    vertices: usize,
    triangles: usize,
    rig: Option<RigDetails>,
    material: Option<MaterialDetails>,
}
fn with_imported_glb(
    doc: &SceneDocument,
    asset: ImportedSceneGlb,
    name: &str,
) -> Result<(SceneDocument, u64, ImportedDetails)> {
    anyhow::ensure!(
        !doc.has_animated_transparent_background() && !doc.has_rigged_transparent_background(),
        "{}",
        mesh_import_refusal(doc)
    );
    let ImportedSceneGlb {
        mesh,
        rig,
        material,
    } = asset;
    anyhow::ensure!(
        !doc.transparent_background || rig.is_none(),
        "Чтобы добавить GLB со скелетом, выключите прозрачный фон."
    );
    let vertices = mesh.positions.len();
    let triangles = mesh.triangles.len();
    let rig_details = rig.as_ref().map(RigDetails::from_rig);
    let material_details = material.as_ref().map(MaterialDetails::from_material);
    if let Some(rig) = &rig {
        let needed_ms = u64::from(rig.duration_us()).div_ceil(1000);
        anyhow::ensure!(
            doc.duration_ms >= needed_ms,
            "Анимация GLB требует сцену не короче {needed_ms} мс. Увеличьте «Длительность, мс» в черновике и повторите импорт. Размещение S1 не меняется."
        );
    }
    let mut candidate = doc.clone();
    let (asset, object) = candidate.insert_mesh_with_material(mesh, rig, material, name)?;
    let details = ImportedDetails {
        asset,
        vertices,
        triangles,
        rig: rig_details,
        material: material_details,
    };
    anyhow::ensure!(
        candidate.duration_ms == doc.duration_ms,
        "Импорт не должен менять длительность сцены"
    );
    candidate.validate()?;
    Ok((candidate, object, details))
}

fn scene_alpha_version(doc: &SceneDocument) -> Option<u32> {
    if doc.has_rigged_transparent_background() {
        Some(61)
    } else if doc.has_animated_transparent_background() {
        Some(60)
    } else {
        doc.transparent_background.then_some(59)
    }
}

fn render_viewport_pixels(
    doc: &SceneDocument,
    time: SceneTime,
    (width, height): (u32, u32),
    cancel: &AtomicBool,
) -> Result<ViewportPixels> {
    // Rigged alpha always goes through pose evaluation. Motion Amount 0 is an
    // evaluated bind pose, not the unskinned raw asset, even when it is static.
    if doc.has_animated_transparent_background() || doc.has_rigged_transparent_background() {
        Ok(ViewportPixels::TransparentRgba(render_scene_rgba_at(
            doc, time, width, height, cancel,
        )?))
    } else if doc.transparent_background {
        Ok(ViewportPixels::TransparentRgba(render_scene_rgba(
            doc, width, height, cancel,
        )?))
    } else {
        Ok(ViewportPixels::OpaqueRgb(render_scene_rgb_at(
            doc, time, width, height, cancel,
        )?))
    }
}

/// The same camera aspect as the current project, rounded to the closest
/// even raster that fits the worker's fixed 384×216 pixel budget.
fn viewport_size(width: u32, height: u32) -> (u32, u32) {
    let (width, height) = (u64::from(width.max(1)), u64::from(height.max(1)));
    let (cap_w, cap_h) = (u64::from(PREVIEW_SIZE.0), u64::from(PREVIEW_SIZE.1));
    let even = |num: u64, den: u64, max: u64| (((num + den) / (2 * den)) * 2).clamp(2, max) as u32;
    if width * cap_h >= height * cap_w {
        (cap_w as u32, even(height * cap_w, width, cap_h))
    } else {
        (even(width * cap_h, height, cap_w), cap_h as u32)
    }
}

fn viewport_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Построение кадра отменено");
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Общий рендерер недоступен"),
        }
    }
}

fn main_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(text).strong().color(design::MINT))
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)))
}
fn weak(ui: &mut egui::Ui, value: impl Into<String>) {
    ui.label(Rich::new(value.into()).small().color(design::MUTED));
}
fn primitive_name(shape: ScenePrimitive) -> &'static str {
    match shape {
        ScenePrimitive::Cube => "Куб",
        ScenePrimitive::Sphere => "Сфера",
        ScenePrimitive::Plane => "Плоскость",
        ScenePrimitive::Mesh(_) => "Сетка GLB",
    }
}

fn form(
    ui: &mut egui::Ui,
    edit: &mut Session,
    scenes: &[(SceneId, &str)],
    busy: bool,
    project_has_rigs: bool,
    project_has_offsets: bool,
    project_has_rotations: bool,
    other_rotations: bool,
    project_has_materials: bool,
    other_materials: bool,
    other_alpha_version: Option<u32>,
    importing: bool,
    import_cancelled: bool,
    height: f32,
    raster: (u32, u32),
) -> Option<Action> {
    let mut action = None;
    let dirty = edit.dirty();
    let alpha_version = other_alpha_version.max(scene_alpha_version(&edit.draft));
    let saves_rotations = other_rotations || !edit.draft.mesh_rig_rotations.is_empty();
    let saves_materials = other_materials || !edit.draft.mesh_materials.is_empty();
    let new_material = edit
        .draft
        .mesh_materials
        .keys()
        .any(|id| !edit.before.mesh_materials.contains_key(id));
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("3D-сцена проекта")
                .size(23.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(Rich::new("S1 / CPU").small().strong().color(TINT));
        if let Some(version) = alpha_version {
            ui.label(
                Rich::new(format!("Формат v{version}"))
                    .small()
                    .strong()
                    .color(design::MINT),
            );
        } else if saves_materials {
            ui.label(Rich::new("Формат v24").small().strong().color(design::MINT));
        }
        ui.separator();
        ui.label(
            Rich::new(format!(
                "#{} · ревизия {}",
                edit.before.id.0, edit.before.revision
            ))
            .small()
            .monospace()
            .color(design::MUTED),
        );
        if dirty {
            ui.label(Rich::new("Черновик").small().color(design::TITLE));
        }
    });
    weak(
        ui,
        "Это редактируемый ресурс текущего проекта. Все связанные клипы S1 используют одну сцену.",
    );
    ui.horizontal_wrapped(|ui| {
        ui.label("Ресурсы");
        ui.add_enabled_ui(!dirty && !busy, |ui| {
            egui::ComboBox::from_id_salt("scene22.resource")
                .selected_text(format!("#{} {}", edit.before.id.0, edit.before.name))
                .width(315.0)
                .show_ui(ui, |ui| {
                    for &(id, name) in scenes {
                        if ui
                            .selectable_label(id == edit.before.id, format!("#{} {name}", id.0))
                            .clicked()
                            && id != edit.before.id
                        {
                            action = Some(Action::Open(id));
                        }
                    }
                });
        });
        if ui.add_enabled(!importing && can_import_mesh(&edit.draft), egui::Button::new("Импорт GLB…"))
            .on_hover_text(format!("Ctrl+Shift+G · локальный GLB до 4 МиБ; для статической сетки {MAX_MESH_VERTICES} вершин и {MAX_MESH_TRIANGLES} треугольников. Скелет: одна сетка, один skin, до 16 костей. Текстура: встроенный RGB PNG до {MAX_MATERIAL_DIM}×{MAX_MATERIAL_DIM}, ближайший пиксель без повторения."))
            .on_disabled_hover_text(if importing {
                "Импорт уже идёт."
            } else {
                mesh_import_refusal(&edit.draft)
            })
            .clicked()
        {
            action = Some(Action::PickMesh);
        }
        if importing {
            ui.spinner();
            weak(ui, if import_cancelled { "Остановка импорта…" } else { "Читаем и проверяем GLB…" });
            if ui.add_enabled(!import_cancelled, egui::Button::new("Отменить импорт")).clicked() {
                action = Some(Action::CancelMesh);
            }
        } else if busy {
            ui.spinner();
            weak(ui, "Строим кадр на CPU…");
        }
    });
    if edit
        .draft
        .mesh_assets
        .keys()
        .any(|id| !edit.before.mesh_assets.contains_key(id))
    {
        let version = if let Some(version) = alpha_version {
            version
        } else if saves_materials {
            24
        } else if saves_rotations {
            23
        } else if project_has_offsets || !edit.draft.mesh_rig_offsets.is_empty() {
            22
        } else if project_has_rigs || !edit.draft.mesh_rigs.is_empty() {
            21
        } else {
            20
        };
        let resource = if new_material {
            "Встроенная цветовая карта GLB"
        } else if edit
            .draft
            .mesh_rigs
            .keys()
            .any(|id| !edit.before.mesh_rigs.contains_key(id))
        {
            "Скелет GLB"
        } else {
            "Сетка GLB"
        };
        ui.label(
            Rich::new(format!(
                "{resource} в черновике · сохранение проекта в формате v{version}"
            ))
            .small()
            .strong()
            .color(design::TITLE),
        );
        if new_material && !project_has_materials && alpha_version.is_none() {
            weak(ui, "Формат v24 сохраняет текстуру вместе с ключами костей. Старые Kadrs не откроют файл. После сохранения GLB и PNG не нужны.");
        } else {
            weak(ui, format!("Старые версии Kadrs не откроют файл v{version}. После применения и сохранения исходный GLB не требуется."));
        }
    }
    if !edit.draft.mesh_rig_rotations.is_empty() && edit.before.mesh_rig_rotations.is_empty() {
        let warning = if alpha_version.is_some() {
            "Ключи вращения в черновике. Формат проекта указан выше."
        } else if saves_materials {
            "Ключи вращения в черновике · формат v24 из-за встроенных текстур."
        } else if project_has_rotations {
            "Ключи вращения в черновике · проект остаётся в формате v23."
        } else {
            "Ключи вращения в черновике · сохранение в v23. Старые Kadrs не откроют этот файл."
        };
        ui.label(Rich::new(warning).small().strong().color(design::TITLE));
    } else if !edit.draft.mesh_rig_offsets.is_empty() && edit.before.mesh_rig_offsets.is_empty() {
        let warning = if alpha_version.is_some() {
            "Ключи смещения в черновике. Формат проекта указан выше."
        } else if saves_materials {
            "Ключи смещения в черновике · формат v24 из-за встроенных текстур."
        } else if saves_rotations {
            "Ключи смещения в черновике · проект сохраняется в формате v23."
        } else if project_has_offsets {
            "Ручные ключи костей в черновике · проект остаётся в формате v22."
        } else {
            "Ручные ключи костей в черновике · сохранение в v22. Старые Kadrs не откроют этот файл."
        };
        ui.label(Rich::new(warning).small().strong().color(design::TITLE));
    }
    if project_has_rotations && !saves_rotations {
        weak(
            ui,
            if alpha_version.is_some() {
                "Последний ключ вращения удалён в черновике. Формат проекта указан выше."
            } else if saves_materials {
                "Последний ключ вращения удалён в черновике. Формат v24 сохраняется из-за встроенных текстур."
            } else {
                "Последний ключ вращения удалён в черновике. После применения для сохранения больше не потребуется v23."
            },
        );
    }
    ui.separator();
    ui.add_enabled_ui(!importing, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("scene22.body")
            .max_height(height)
            .min_scrolled_height(height.min(306.0))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let width = ui.available_width();
                let image_height = if height < 470.0 { 182.0 } else { 264.0 };
                if width >= 681.0 {
                    ui.horizontal(|ui| {
                        let left = width * 0.56;
                        ui.vertical(|ui| {
                            ui.set_width(left);
                            viewer(ui, edit, image_height, raster);
                            if let Some(command) = transport(ui, edit) {
                                action = Some(command);
                            }
                        });
                        ui.vertical(|ui| {
                            ui.set_width(width - left - 12.0);
                            if let Some(change) = properties(ui, edit) {
                                action = Some(change);
                            }
                        });
                    });
                } else {
                    viewer(ui, edit, image_height, raster);
                    if let Some(command) = transport(ui, edit) {
                        action = Some(command);
                    }
                    ui.separator();
                    if let Some(change) = properties(ui, edit) {
                        action = Some(change);
                    }
                }

                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.label(Rich::new("Размещение на S1").strong().color(TINT));
                    if ui
                        .add_enabled(!busy && !edit.dirty(), main_button("На таймлайн"))
                        .clicked()
                    {
                        action = Some(Action::Place);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ms(ui, "Позиция S1, мс", &mut edit.position, PROJECT_LIMIT);
                    ms(
                        ui,
                        "Вход сцены, мс",
                        &mut edit.input,
                        edit.before.duration_ms,
                    );
                    ms(
                        ui,
                        "Выход сцены, мс",
                        &mut edit.output,
                        edit.before.duration_ms,
                    );
                });
                if edit.dirty() {
                    weak(ui, "Примените правки сцены перед размещением.");
                }
            });
    });
    if let Some((status, warning)) = &edit.mesh_status {
        ui.add(
            egui::Label::new(Rich::new(status).small().color(if *warning {
                C::LIGHT_RED
            } else {
                design::MINT
            }))
            .truncate(),
        )
        .on_hover_text(status);
    }
    if let Some((status, warning)) = &edit.status {
        ui.add(
            egui::Label::new(Rich::new(status).small().color(if *warning {
                C::LIGHT_RED
            } else {
                design::MINT
            }))
            .truncate(),
        )
        .on_hover_text(status);
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
        if ui
            .add_enabled(!busy, egui::Button::new("Обновить кадр"))
            .clicked()
        {
            action = Some(Action::Render);
        }
        if ui
            .add_enabled(edit.can_apply(busy, raster), main_button("Применить сцену"))
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if ui
            .add_enabled(
                !importing && edit.dirty(),
                egui::Button::new("Сбросить черновик"),
            )
            .clicked()
        {
            action = Some(Action::Reset);
        }
        weak(
            ui,
            "CPU · ключи костей и встроенная карта цвета; без IK, правки весов и PBR.",
        );
    });
    action
}

fn viewer(ui: &mut egui::Ui, edit: &Session, height: f32, raster: (u32, u32)) {
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Вид камеры").strong());
        weak(ui, format!("CPU {}×{}", raster.0, raster.1));
        if edit.image.as_ref().is_some_and(|painted| {
            painted.scene != edit.draft || painted.time != edit.time || painted.size != raster
        }) {
            ui.label(Rich::new("Кадр устарел").small().color(design::TITLE));
        } else if let Some(image) = &edit.image {
            if edit.panel == Panel::Bones {
                weak(
                    ui,
                    format!(
                        "Время кадра: {:.3} мс",
                        image.time.as_microseconds_f64() / 1000.0
                    ),
                );
            } else {
                weak(ui, format!("Кадр {} мс", image.time.rounded_ms()));
            }
        }
    });
    let dim = egui::vec2(ui.available_width(), height);
    let (rect, _) = ui.allocate_exact_size(dim, Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, design::MONITOR);
    if let Some(image) = edit.camera_image(raster) {
        let native = image.texture.size_vec2();
        let scale = (rect.width() / native.x).min(rect.height() / native.y);
        let view = Rect::from_center_size(rect.center(), native * scale);
        if image.scene.transparent_background {
            paint_scene_checker(&p, view);
        }
        p.image(
            image.texture.id(),
            view,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );
        if image.is_current(edit, raster) {
            if let (Some(target), Some(([u, v], endpoints))) = (image.joint, image.projected_joint)
            {
                let map =
                    |[x, y]: [f32; 2]| view.min + egui::vec2(x * view.width(), y * view.height());
                let center = map([u, v]);
                let marker = p.with_clip_rect(view);
                if edit.show_rig_axes {
                    for ((axis, color), end) in [
                        ("X", C::from_rgb(248, 116, 116)),
                        ("Y", C::from_rgb(90, 215, 147)),
                        ("Z", C::from_rgb(116, 184, 249)),
                    ]
                    .into_iter()
                    .zip(endpoints)
                    {
                        if let Some(end) = end {
                            let tip = map(end);
                            // The line may be clipped to the view edge by the
                            // projector. Do not inflate very short axes.
                            marker.line_segment(
                                [center, tip],
                                Stroke::new(4.0_f32, C::from_black_alpha(180)),
                            );
                            marker.line_segment([center, tip], Stroke::new(2.0_f32, color));
                            if tip.distance(center) > 15.0 && view.shrink(8.0).contains(tip) {
                                marker.text(
                                    tip,
                                    Align2::CENTER_CENTER,
                                    axis,
                                    FontId::monospace(11.0),
                                    color,
                                );
                            }
                        }
                    }
                }
                marker.circle_filled(center, 6.0, C::from_black_alpha(180));
                marker.circle_stroke(center, 5.0, Stroke::new(1.5_f32, design::MINT));
                marker.circle_filled(center, 1.3, design::MINT);
                let label_left = u > 0.79;
                marker.text(
                    center + egui::vec2(if label_left { -9.0 } else { 9.0 }, 0.0),
                    if label_left {
                        Align2::RIGHT_CENTER
                    } else {
                        Align2::LEFT_CENTER
                    },
                    format!("#{}", target.node),
                    FontId::monospace(11.0),
                    design::MINT,
                );
            }
        }
    } else {
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Кадр ещё не построен",
            FontId::proportional(14.0),
            design::MUTED,
        );
    }
}

// This painter is private to the camera viewport. The checkerboard neither
// touches the raytraced RGBA data nor enters Program, drafts or exported files.
fn paint_scene_checker(painter: &egui::Painter, view: Rect) {
    if !view.is_positive() || !view.is_finite() {
        return;
    }
    const TILE: f32 = 12.0;
    let painter = painter.with_clip_rect(view);
    painter.rect_filled(view, 0.0, C::from_rgb(39, 49, 64));
    let rows = (view.height() / TILE).ceil() as usize;
    let cols = (view.width() / TILE).ceil() as usize;
    let mut squares = egui::Mesh::default();
    for row in 0..rows {
        for col in ((row + 1) % 2..cols).step_by(2) {
            let min = view.min + egui::vec2(col as f32 * TILE, row as f32 * TILE);
            let rect = Rect::from_min_size(min, egui::vec2(TILE, TILE)).intersect(view);
            squares.add_colored_rect(rect, C::from_rgb(67, 82, 102));
        }
    }
    painter.add(egui::Shape::mesh(squares));
}

fn transport(ui: &mut egui::Ui, edit: &mut Session) -> Option<Action> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label("Время сцены, мс");
        ui.add(
            egui::DragValue::new(&mut edit.seek_ms)
                .range(0..=edit.draft.duration_ms)
                .speed(5.0),
        );
        if ui.button("Перейти").clicked() {
            action = Some(Action::Seek);
        }
        if ui.small_button("Назад 1 кадр").clicked() {
            action = Some(Action::Step(-1));
        }
        if ui.small_button("Вперёд 1 кадр").clicked() {
            action = Some(Action::Step(1));
        }
        if edit.playing.is_some() {
            if ui.button("Стоп").clicked() {
                action = Some(Action::Stop);
            }
        } else if ui
            .button("Пуск")
            .on_hover_text("Локальная выборка до 12 кадров/с, без звука.")
            .clicked()
        {
            action = Some(Action::Play);
        }
    });
    action
}

fn animation_end(doc: &SceneDocument) -> u64 {
    doc.animation
        .camera
        .iter()
        .map(|key| key.ms)
        .chain(
            doc.animation
                .objects
                .iter()
                .flat_map(|track| track.keys.iter().map(|key| key.ms)),
        )
        .chain(
            doc.mesh_rigs
                .values()
                .map(|rig| u64::from(rig.duration_us()).div_ceil(1000)),
        )
        .chain(doc.mesh_rig_offsets.values().flat_map(|offsets| {
            offsets.tracks.iter().flat_map(|track| {
                track
                    .keys
                    .iter()
                    .map(|key| u64::from(key.time_us).div_ceil(1000))
            })
        }))
        .chain(doc.mesh_rig_rotations.values().flat_map(|rotations| {
            rotations.tracks.iter().flat_map(|track| {
                track
                    .keys
                    .iter()
                    .map(|key| u64::from(key.time_us).div_ceil(1000))
            })
        }))
        .max()
        .unwrap_or(0)
}

fn keys_form(ui: &mut egui::Ui, edit: &mut Session) -> Option<Action> {
    let mut action = None;
    let before = edit.key_target;
    let target_name = match edit.key_target {
        KeyTarget::Camera => "Камера".to_owned(),
        KeyTarget::Object(id) => edit
            .draft
            .objects
            .iter()
            .find(|object| object.id == id)
            .map_or_else(
                || "Выберите объект".to_owned(),
                |object| format!("Объект #{} · {}", object.id, object.name),
            ),
    };
    egui::ComboBox::from_id_salt("scene23.key-target")
        .selected_text(target_name)
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut edit.key_target, KeyTarget::Camera, "Камера");
            for object in &edit.draft.objects {
                ui.selectable_value(
                    &mut edit.key_target,
                    KeyTarget::Object(object.id),
                    format!("Объект #{} · {}", object.id, object.name),
                );
            }
        });
    if before != edit.key_target {
        edit.key_draft = None;
    }
    let times: Vec<_> = match edit.key_target {
        KeyTarget::Camera => edit.draft.animation.camera.iter().map(|k| k.ms).collect(),
        KeyTarget::Object(id) => edit
            .draft
            .animation
            .objects
            .iter()
            .find(|t| t.object_id == id)
            .into_iter()
            .flat_map(|t| t.keys.iter().map(|k| k.ms))
            .collect(),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new(format!("Ключи: {}", times.len()))
                .small()
                .color(TINT),
        );
        if ui
            .button("Взять позу курсора")
            .on_hover_text("В отдельный черновик ключа, без изменения базовой позы.")
            .clicked()
        {
            action = Some(Action::SampleKey);
        }
    });
    if times.is_empty() {
        weak(ui, "Нет ключей. Показана базовая поза.");
    } else {
        egui::ScrollArea::vertical()
            .id_salt("scene23.keys")
            .max_height(90.0)
            .min_scrolled_height(76.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for ms in times {
                    let chosen = edit.key_draft.is_some_and(|key| key.old_ms == Some(ms));
                    if ui
                        .selectable_label(chosen, format!("{ms} мс · открыть и перейти"))
                        .clicked()
                    {
                        action = Some(Action::SelectKey(ms));
                    }
                }
            });
    }
    if let Some(key) = &mut edit.key_draft {
        ui.separator();
        ms(ui, "Время ключа, мс", &mut key.ms, edit.draft.duration_ms);
        match &mut key.pose {
            Pose::Object(value) => {
                vector(
                    ui,
                    "Позиция ключа XYZ",
                    &mut value.translation,
                    -100.0,
                    100.0,
                    0.08,
                );
                vector(
                    ui,
                    "Поворот ключа XYZ, градусы",
                    &mut value.rotation_deg,
                    -360.0,
                    360.0,
                    0.35,
                );
                vector(ui, "Масштаб ключа XYZ", &mut value.scale, 0.01, 50.0, 0.04);
            }
            Pose::Camera(value) => {
                vector(
                    ui,
                    "Позиция камеры в ключе",
                    &mut value.position,
                    -100.0,
                    100.0,
                    0.08,
                );
                vector(
                    ui,
                    "Цель камеры в ключе",
                    &mut value.target,
                    -100.0,
                    100.0,
                    0.08,
                );
                scalar(
                    ui,
                    "Угол камеры в ключе",
                    &mut value.fov_y_degrees,
                    15.0,
                    110.0,
                    0.25,
                );
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("Записать ключ").clicked() {
                action = Some(Action::WriteKey);
            }
            if ui
                .add_enabled(key.old_ms.is_some(), egui::Button::new("Удалить ключ"))
                .clicked()
            {
                action = Some(Action::DeleteKey);
            }
        });
    }
    weak(
        ui,
        "Между ключами — линейная интерполяция. Чтобы обновить S1, примените сцену.",
    );
    action
}

fn alpha_background_refusal(doc: &SceneDocument) -> &'static str {
    if doc.mesh_rigs.is_empty() {
        "Прозрачный фон недоступен в анимированной сцене с этими ресурсами GLB."
    } else {
        "Для прозрачного фона нужен один анимированный скелет GLB без ключей сцены и костей."
    }
}

fn scene_background_option(ui: &mut egui::Ui, edit: &mut Session) -> egui::Response {
    let mut transparent = edit.draft.transparent_background;
    let response = ui
        .add_enabled(
            transparent || edit.draft.supports_transparent_background(),
            egui::Checkbox::new(&mut transparent, "Прозрачный фон"),
        )
        .on_hover_text("Геометрия непрозрачна. Для скелета поддерживается одна импортированная анимация GLB (OPAQUE), без ключей сцены и костей. Импортируйте GLB до включения.")
        .on_disabled_hover_text(alpha_background_refusal(&edit.draft));
    if response.changed() {
        if let Err(error) = edit.set_transparent_background(transparent) {
            edit.note(format!("{error:#}"), true);
        }
    }
    response
}

fn properties(ui: &mut egui::Ui, edit: &mut Session) -> Option<Action> {
    let mut action = None;
    ui.label(Rich::new("Сцена").strong().color(TINT));
    ui.add(
        egui::TextEdit::singleline(&mut edit.draft.name)
            .hint_text("Имя сцены")
            .char_limit(64)
            .desired_width(ui.available_width()),
    );
    let min_duration = animation_end(&edit.draft).max(1);
    let old_duration = edit.draft.duration_ms;
    ui.horizontal_wrapped(|ui| {
        ui.label("Длительность, мс");
        ui.add(
            egui::DragValue::new(&mut edit.draft.duration_ms)
                .range(min_duration..=SCENE_LIMIT)
                .speed(5.0),
        );
        ui.label("Фон");
        if edit.draft.transparent_background {
            ui.add_enabled_ui(false, |ui| {
                ui.color_edit_button_srgb(&mut edit.draft.background)
                    .on_disabled_hover_text("Цвет сохраняется для непрозрачного фона.");
            });
        } else {
            ui.color_edit_button_srgb(&mut edit.draft.background);
        }
    });
    scene_background_option(ui, edit);
    if edit.draft.transparent_background {
        weak(ui, "Объекты остаются непрозрачными. Шахматка — только здесь; в Program видны нижние дорожки.");
        if edit.draft.has_rigged_transparent_background() {
            weak(
                ui,
                "Движение из GLB сохранено. Ручные ключи сцены и костей недоступны.",
            );
        } else if !edit.draft.supports_animated_transparent_background() {
            weak(
                ui,
                "С сеткой GLB без скелета прозрачность доступна только без ключей сцены.",
            );
        }
    } else if !edit.draft.supports_transparent_background() {
        weak(ui, alpha_background_refusal(&edit.draft));
    }
    if min_duration > 1 {
        weak(
            ui,
            format!("Не меньше {min_duration} мс: здесь последний ключ."),
        );
    }
    if edit.draft.duration_ms != old_duration && edit.time.rounded_ms() > edit.draft.duration_ms {
        edit.playing = None;
        edit.seek(SceneTime::at_ms(edit.draft.duration_ms));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut edit.panel, Panel::Objects, "Объекты");
        ui.selectable_value(&mut edit.panel, Panel::Camera, "Камера");
        ui.selectable_value(&mut edit.panel, Panel::Light, "Свет");
        ui.selectable_value(&mut edit.panel, Panel::Keys, "Ключи");
        if !edit.draft.mesh_rigs.is_empty() {
            ui.selectable_value(&mut edit.panel, Panel::Bones, "Кости");
        }
        if !edit.draft.mesh_assets.is_empty()
            && ui
                .selectable_value(&mut edit.panel, Panel::Material, "Материал")
                .clicked()
        {
            if let Some(mesh) = edit
                .selection
                .and_then(|id| edit.draft.objects.iter().find(|object| object.id == id))
                .and_then(|object| match object.primitive {
                    ScenePrimitive::Mesh(id) => Some(id),
                    _ => None,
                })
            {
                edit.material_mesh = Some(mesh);
                edit.material_status = None;
            }
        }
    });
    match edit.panel {
        Panel::Keys if edit.draft.has_rigged_transparent_background() => {
            weak(ui, "Чтобы добавить ключи камеры или объектов, выключите прозрачный фон сцены со скелетом.");
        }
        Panel::Keys
            if edit.draft.transparent_background
                && !edit.draft.supports_animated_transparent_background() =>
        {
            weak(
                ui,
                "Чтобы добавить ключи в сцену с GLB, выключите прозрачный фон.",
            );
        }
        Panel::Keys => return keys_form(ui, edit),
        Panel::Bones => bones_form(ui, edit),
        Panel::Material => material_form(ui, edit),
        Panel::Objects => {
            let held_name = edit
                .draft
                .objects
                .iter()
                .find(|object| Some(object.id) == edit.selection)
                .map_or_else(
                    || "Нет выбранного объекта".to_string(),
                    |object| format!("#{} {}", object.id, object.name),
                );
            egui::ComboBox::from_id_salt("scene22.object")
                .selected_text(held_name)
                .width(ui.available_width().min(315.0))
                .show_ui(ui, |ui| {
                    for object in &edit.draft.objects {
                        ui.selectable_value(
                            &mut edit.selection,
                            Some(object.id),
                            format!("#{} {}", object.id, object.name),
                        );
                    }
                });
            ui.horizontal_wrapped(|ui| {
                ui.menu_button("Добавить объект", |ui| {
                    for shape in [
                        ScenePrimitive::Cube,
                        ScenePrimitive::Sphere,
                        ScenePrimitive::Plane,
                    ] {
                        if ui
                            .add_enabled(
                                edit.draft.objects.len() < 16,
                                egui::Button::new(primitive_name(shape)),
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            action = Some(Action::Add(shape));
                        }
                    }
                });
                weak(ui, format!("{}/16", edit.draft.objects.len()));
            });
            if !edit.draft.mesh_assets.is_empty() {
                weak(
                    ui,
                    format!(
                        "Встроенные сетки: {}/{}",
                        edit.draft.mesh_assets.len(),
                        MAX_SCENE_MESHES
                    ),
                );
            }
            if !edit.draft.mesh_rigs.is_empty() {
                weak(
                    ui,
                    format!(
                        "Ресурсы скелета: {}/{}",
                        edit.draft.mesh_rigs.len(),
                        MAX_SCENE_RIGS
                    ),
                );
            }
            let mesh_summary = edit.selection.and_then(|selected| {
                let object = edit
                    .draft
                    .objects
                    .iter()
                    .find(|object| object.id == selected)?;
                let ScenePrimitive::Mesh(id) = object.primitive else {
                    return None;
                };
                edit.draft.mesh_assets.get(&id).map(|mesh| {
                    (
                        id,
                        mesh.positions.len(),
                        mesh.triangles.len(),
                        edit.draft
                            .mesh_rigs
                            .get(&id)
                            .map(|rig| RigDetails::from_rig(rig)),
                    )
                })
            });
            let mut rig_change = None;
            let rigged_alpha = edit.draft.has_rigged_transparent_background();
            if let Some(object) = edit
                .draft
                .objects
                .iter_mut()
                .find(|object| Some(object.id) == edit.selection)
            {
                ui.add(
                    egui::TextEdit::singleline(&mut object.name)
                        .hint_text("Имя объекта")
                        .char_limit(64)
                        .desired_width(ui.available_width()),
                );
                ui.horizontal_wrapped(|ui| {
                    if let ScenePrimitive::Mesh(id) = object.primitive {
                        ui.label(
                            Rich::new(format!("Сетка GLB #{}", id.0))
                                .strong()
                                .color(TINT),
                        );
                        ui.label("Тонировка");
                    } else {
                        egui::ComboBox::from_id_salt("scene22.shape")
                            .selected_text(primitive_name(object.primitive))
                            .show_ui(ui, |ui| {
                                for shape in [
                                    ScenePrimitive::Cube,
                                    ScenePrimitive::Sphere,
                                    ScenePrimitive::Plane,
                                ] {
                                    ui.selectable_value(
                                        &mut object.primitive,
                                        shape,
                                        primitive_name(shape),
                                    );
                                }
                            });
                        ui.label("Цвет");
                    }
                    ui.color_edit_button_srgb(&mut object.color);
                });
                if let Some((id, vertices, faces, rig)) = mesh_summary {
                    weak(ui, format!("Вершин: {vertices} · треугольников: {faces}. Топология сетки не редактируется."));
                    if let Some(rig) = rig {
                        rig_change =
                            rig_controls(ui, id, rig, rigged_alpha).map(|percent| (id, percent));
                    }
                }
                vector(
                    ui,
                    "Позиция XYZ",
                    &mut object.transform.translation,
                    -100.0,
                    100.0,
                    0.08,
                );
                vector(
                    ui,
                    "Поворот XYZ, градусы",
                    &mut object.transform.rotation_deg,
                    -360.0,
                    360.0,
                    0.35,
                );
                vector(
                    ui,
                    "Масштаб XYZ",
                    &mut object.transform.scale,
                    0.01,
                    50.0,
                    0.04,
                );
                if ui.small_button("Удалить объект")
                    .on_hover_text("Удаляется только объект. Встроенная сетка и скелет остаются в ресурсе сцены.")
                    .clicked()
                {
                    action = Some(Action::Remove(object.id));
                }
            }
            if let Some((id, percent)) = rig_change {
                if let Err(error) = edit.set_rig_percent(id, percent) {
                    edit.mesh_status =
                        Some((format!("Движение скелета не изменено: {error:#}"), true));
                }
            }
        }
        Panel::Camera => {
            vector(
                ui,
                "Позиция камеры",
                &mut edit.draft.camera.position,
                -100.0,
                100.0,
                0.08,
            );
            vector(
                ui,
                "Цель камеры",
                &mut edit.draft.camera.target,
                -100.0,
                100.0,
                0.08,
            );
            scalar(
                ui,
                "Вертикальный угол",
                &mut edit.draft.camera.fov_y_degrees,
                15.0,
                110.0,
                0.25,
            );
        }
        Panel::Light => {
            vector(
                ui,
                "Направление к свету",
                &mut edit.draft.light.direction,
                -100.0,
                100.0,
                0.08,
            );
            scalar(
                ui,
                "Интенсивность",
                &mut edit.draft.light.intensity,
                0.0,
                4.0,
                0.03,
            );
            scalar(
                ui,
                "Рассеянный свет",
                &mut edit.draft.light.ambient,
                0.0,
                1.0,
                0.02,
            );
        }
    }
    action
}

fn material_form(ui: &mut egui::Ui, edit: &mut Session) {
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Карта базового цвета").strong().color(TINT));
        weak(
            ui,
            format!(
                "{}/{} в сцене",
                edit.draft.mesh_materials.len(),
                MAX_SCENE_MATERIALS
            ),
        );
    });
    let assets: Vec<_> = edit
        .draft
        .mesh_assets
        .keys()
        .copied()
        .map(|mesh| {
            let object = edit
                .draft
                .objects
                .iter()
                .find(|object| object.primitive == ScenePrimitive::Mesh(mesh));
            let textured = edit.draft.mesh_materials.contains_key(&mesh);
            let name = object.map_or("Нет объекта", |object| object.name.as_str());
            (mesh, name, textured)
        })
        .collect();
    let mut selected = edit
        .material_mesh
        .filter(|id| edit.draft.mesh_assets.contains_key(id))
        .or_else(|| {
            assets
                .iter()
                .find(|(_, _, textured)| *textured)
                .map(|row| row.0)
        })
        .or_else(|| assets.first().map(|row| row.0));
    let asset_label = |mesh: SceneMeshId, name: &str, textured: bool| {
        format!(
            "#{} {name} · {}",
            mesh.0,
            if textured {
                "текстура"
            } else {
                "без текстуры"
            }
        )
    };
    let title = assets
        .iter()
        .find(|(mesh, ..)| Some(*mesh) == selected)
        .map_or_else(
            || "Нет сеток GLB".into(),
            |(mesh, name, textured)| asset_label(*mesh, name, *textured),
        );
    egui::ComboBox::from_id_salt("scene33.material.asset")
        .selected_text(title)
        .width(ui.available_width().min(315.0))
        .show_ui(ui, |ui| {
            for &(mesh, name, textured) in &assets {
                ui.selectable_value(&mut selected, Some(mesh), asset_label(mesh, name, textured));
            }
        });
    let Some(mesh) = selected else { return };
    if edit.material_mesh != Some(mesh) {
        edit.material_mesh = Some(mesh);
        edit.material_status = None;
    }
    drop(assets);
    let Some(material) = edit
        .draft
        .mesh_materials
        .get(&mesh)
        .map(|value| MaterialDetails::from_material(value))
    else {
        weak(
            ui,
            "В этой сетке нет встроенной карты. Цвет сетки можно тонировать на вкладке «Объекты».",
        );
        return;
    };
    let objects = edit
        .draft
        .objects
        .iter()
        .filter(|object| object.primitive == ScenePrimitive::Mesh(mesh))
        .count();
    let saved_gain = edit
        .before
        .mesh_materials
        .get(&mesh)
        .map(|value| value.gain_percent);
    let mut gain = material.gain;
    let mut change = false;
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(Rich::new(format!("{}×{} px", material.width, material.height)).strong().color(design::TEXT));
            ui.label(Rich::new("RGB / UV0").small().monospace().color(design::MINT));
        });
        weak(ui, format!("UV-развёртка: {} треугольников. Ближайший пиксель; края не повторяются.", material.faces));
        weak(ui, format!("Встроено в проект, без файловых ссылок. Предел {MAX_MATERIAL_DIM}×{MAX_MATERIAL_DIM} px."));
        ui.separator();
        ui.push_id(("scene33.material.gain", mesh.0), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Усиление цвета, %");
                if ui.add(egui::DragValue::new(&mut gain).range(0..=200).speed(1.0))
                    .on_hover_text("100% — исходный цвет карты, 0% — чёрный цвет. Усиление считается в линейном свете до тонировки и освещения.")
                    .changed()
                {
                    change = true;
                }
                if ui.add_enabled(gain != 100, egui::Button::new("Вернуть 100%")).clicked() {
                    gain = 100;
                    change = true;
                }
            });
        });
        if objects == 0 {
            weak(ui, "Ни один объект сейчас не использует эту сетку, поэтому в видоискателе её нет.");
        } else {
            weak(ui, format!("Усиление общее для всех объектов этой сетки ({objects})."));
        }
    });
    if change {
        edit.material_status = edit
            .set_material_gain(mesh, gain)
            .err()
            .map(|error| format!("Усиление не изменено: {error:#}"));
    }
    if saved_gain
        != edit
            .draft
            .mesh_materials
            .get(&mesh)
            .map(|value| value.gain_percent)
    {
        ui.label(
            Rich::new("Изменения в черновике. Для клипов S1 нажмите «Применить сцену».")
                .small()
                .color(design::TITLE),
        );
    }
    if let Some(message) = &edit.material_status {
        ui.label(Rich::new(message).small().color(C::LIGHT_RED));
    }
    weak(
        ui,
        "Это только карта цвета: без прозрачности, рельефа и PBR. UV и текстура не редактируются.",
    );
}

fn rig_controls(
    ui: &mut egui::Ui,
    id: SceneMeshId,
    rig: RigDetails,
    rigged_alpha: bool,
) -> Option<f32> {
    let mut change = None;
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(Rich::new("Скелет GLB").strong().color(TINT));
            weak(ui, rig.mode_label());
        });
        weak(ui, format!("Костей: {} · каналов: {} · ключей: {}", rig.bones, rig.channels, rig.keys));
        if let (Some(first), Some(last)) = (rig.first_us, rig.last_us) {
            let time = |us: u32| format!("{}.{:03}", us / 1000, us % 1000);
            weak(ui, format!("Ключи по времени сцены: {}..{} мс.", time(first), time(last)));
        }
        let mut percent = rig.amount * 100.0;
        ui.push_id(("scene30.rig.amount", id.0), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Движение скелета, %");
                if ui.add_enabled(rig.has_animation(), egui::Slider::new(&mut percent, 0.0..=100.0).step_by(1.0))
                    .on_hover_text(if rigged_alpha {
                        "0% показывает позу привязки, не выключая прозрачный фон. 100% включает исходное движение GLB полностью."
                    } else {
                        "0% убирает исходное движение GLB, но сохраняет ручные смещения и вращения; 100% оставляет исходное движение полностью."
                    })
                    .changed()
                {
                    change = Some(percent);
                }
            });
        });
        if rigged_alpha {
            weak(ui, RIGGED_ALPHA_MANUAL_KEYS_REFUSAL);
        } else {
            weak(ui, "Исходное движение применяется ко всем объектам этой сетки. Ручные смещения и вращения редактируются отдельно на вкладке «Кости».");
        }
    });
    change
}

fn bones_form(ui: &mut egui::Ui, edit: &mut Session) {
    let rigged_alpha = edit.draft.has_rigged_transparent_background();
    if rigged_alpha {
        ui.label(Rich::new("Кости GLB").strong().color(TINT));
        weak(ui, RIGGED_ALPHA_MANUAL_KEYS_REFUSAL);
    } else {
        ui.label(Rich::new("Смещение и вращение костей").strong().color(TINT));
        weak(ui, "Ручные ключи действуют и при 0% движения из GLB. Одна сетка — общие ключи для всех её объектов.");
    }
    let objects: Vec<_> = edit
        .draft
        .objects
        .iter()
        .filter_map(|object| {
            let ScenePrimitive::Mesh(mesh) = object.primitive else {
                return None;
            };
            edit.draft.mesh_rigs.contains_key(&mesh).then_some((
                object.id,
                mesh,
                object.name.as_str(),
            ))
        })
        .collect();
    let Some(&(first, _, _)) = objects.first() else {
        weak(
            ui,
            if rigged_alpha {
                "Скелет сохранён, но его объекта нет в сцене."
            } else {
                "Нет объектов со скелетом. Добавьте GLB со skin на вкладке «Объекты»."
            },
        );
        return;
    };
    let mut object_id = edit
        .selection
        .filter(|selected| objects.iter().any(|(id, ..)| id == selected))
        .unwrap_or(first);
    egui::ComboBox::from_id_salt("scene31.rig.object")
        .selected_text(
            objects
                .iter()
                .find(|(id, ..)| *id == object_id)
                .map_or_else(String::new, |(id, _, name)| format!("#{id} {name}")),
        )
        .width(ui.available_width().min(315.0))
        .show_ui(ui, |ui| {
            for &(id, _, name) in &objects {
                ui.selectable_value(&mut object_id, id, format!("#{id} {name}"));
            }
        });
    let mesh = objects
        .iter()
        .find(|(id, ..)| *id == object_id)
        .map(|(_, mesh, _)| *mesh)
        .expect("existing skinned object");
    edit.selection = Some(object_id);
    let Some(rig) = edit.draft.mesh_rigs.get(&mesh) else {
        return;
    };
    let Some(first) = rig.joints.first() else {
        weak(ui, "У выбранного скелета нет доступных узлов.");
        return;
    };
    let mut node = edit
        .rig_target
        .filter(|target| {
            target.object_id == object_id
                && target.mesh == mesh
                && rig.joints.iter().any(|joint| joint.node == target.node)
        })
        .map_or(first.node, |target| target.node);
    egui::ComboBox::from_id_salt(("scene31.rig.node", object_id))
        .selected_text(format!("Узел #{node}"))
        .width(135.0)
        .show_ui(ui, |ui| {
            for joint in &rig.joints {
                ui.selectable_value(&mut node, joint.node, format!("Узел #{}", joint.node));
            }
        });
    let target = RigTarget {
        object_id,
        mesh,
        node,
    };
    if edit.rig_target != Some(target) {
        edit.rig_target = Some(target);
        edit.refresh = true;
        edit.rig_key = None;
        edit.rig_status = None;
        edit.rotation_key = None;
        edit.rotation_status = None;
    }
    if rigged_alpha {
        ui.checkbox(&mut edit.show_rig_axes, "Показать оси узла");
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(
            &mut edit.bone_channel,
            BoneChannel::Translation,
            "Смещение XYZ",
        );
        ui.selectable_value(&mut edit.bone_channel, BoneChannel::Rotation, "Вращение");
    });
    ui.checkbox(&mut edit.show_rig_axes, "Показать оси узла")
        .on_hover_text("Реальные локальные оси в кадре редактора. Геометрия не закрывает метку; за пределами кадра оси скрываются или обрезаются.");
    ui.separator();
    match edit.bone_channel {
        BoneChannel::Translation => translation_form(ui, edit, target),
        BoneChannel::Rotation => rotation_form(ui, edit, target),
    }
}

fn translation_form(ui: &mut egui::Ui, edit: &mut Session, target: RigTarget) {
    weak(
        ui,
        "XYZ прибавляются к положению узла в системе его родителя.",
    );
    let RigTarget {
        object_id,
        mesh,
        node,
    } = target;
    let track_count = edit
        .draft
        .mesh_rig_offsets
        .get(&mesh)
        .map_or(0, |offsets| offsets.tracks.len());
    let keys = edit.rig_keys(target);
    let count = keys.len();
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        weak(ui, format!("{count}/{MAX_RIG_OFFSET_KEYS} ключей узла · {track_count}/{MAX_RIG_OFFSET_TRACKS} узлов с ключами"));
    });
    if !keys.is_empty() {
        egui::ScrollArea::vertical()
            .id_salt(("scene31.rig.keys", object_id, node))
            .max_height(122.0)
            .show(ui, |ui| {
                for key in keys {
                    let chosen = edit.rig_key.is_some_and(|value| {
                        value.target == target && value.old_us == Some(key.time_us)
                    });
                    let [x, y, z] = key.delta;
                    if ui
                        .selectable_label(
                            chosen,
                            format!("{} мкс   [{x:+.2}  {y:+.2}  {z:+.2}]", key.time_us),
                        )
                        .clicked()
                    {
                        picked = Some(key.time_us);
                    }
                }
            });
    }
    if let Some(us) = picked {
        edit.rig_pick_key(target, us);
        edit.rig_seek_key();
    }
    let allow_new = if count == 0 {
        track_count < MAX_RIG_OFFSET_TRACKS
    } else {
        count < MAX_RIG_OFFSET_KEYS
    };
    if ui
        .add_enabled(allow_new, egui::Button::new("Новый ключ в курсоре"))
        .on_disabled_hover_text(
            "Достигнут лимит ключей или узлов. Выберите или удалите существующий ключ.",
        )
        .clicked()
    {
        edit.rig_new_key(target);
    }
    if let Some(mut key) = edit.rig_key {
        ui.horizontal_wrapped(|ui| {
            ui.label("Время ключа, мкс");
            ui.add(
                egui::DragValue::new(&mut key.time_us)
                    .range(0..=edit.rig_time_limit())
                    .speed(100.0),
            );
        });
        vector(
            ui,
            "Смещение XYZ",
            &mut key.delta,
            -MAX_RIG_OFFSET_ABS,
            MAX_RIG_OFFSET_ABS,
            0.02,
        );
        edit.rig_key = Some(key);
        let mut note_error = None;
        ui.horizontal_wrapped(|ui| {
            let label = if key.old_us.is_some() { "Обновить ключ" } else { "Записать ключ" };
            if ui.add(main_button(label)).clicked() {
                note_error = edit.rig_store_key().err();
            }
            if ui.small_button("К кадру ключа")
                .on_hover_text("CPU-предпросмотр в точное время этого ключа. Показывает только записанные ключи.")
                .clicked() {
                edit.rig_seek_key();
            }
            if ui.add_enabled(key.old_us.is_some(), egui::Button::new("Удалить ключ")).clicked() {
                note_error = edit.rig_remove_key().err();
            }
        });
        if let Some(error) = note_error {
            edit.rig_status = Some((format!("Ключ не изменён: {error:#}"), true));
        }
    }
    weak(ui, "Время локально. От нуля до первого ключа и между ключами — линейно; после последнего удержание. Запишите ключи и примените сцену.");
    weak(
        ui,
        "Метка узла видна только в редакторе и может показываться поверх геометрии.",
    );
    if let Some((note, warning)) = &edit.rig_status {
        ui.label(
            Rich::new(note)
                .small()
                .color(if *warning { C::LIGHT_RED } else { design::MINT }),
        );
    }
}

fn rotation_form(ui: &mut egui::Ui, edit: &mut Session, target: RigTarget) {
    let RigTarget {
        object_id,
        mesh,
        node,
    } = target;
    if !edit.rotation_target_valid(target) {
        ui.label(
            Rich::new("Ручное вращение недоступно для этого узла")
                .strong()
                .color(design::TITLE),
        );
        weak(ui, "GLB задаёт узел матрицей, а не отдельными положением, поворотом и масштабом (TRS). Смещение XYZ по-прежнему доступно.");
        return;
    }
    weak(ui, "Угол добавляется вокруг локальной оси узла: исходный поворот остаётся, центр узла на месте. Это ось и угол, не три угла Эйлера.");
    let track_count = edit
        .draft
        .mesh_rig_rotations
        .get(&mesh)
        .map_or(0, |rotations| rotations.tracks.len());
    let keys = edit.rotation_keys(target);
    let count = keys.len();
    weak(ui, format!("{count}/{MAX_RIG_ROTATION_KEYS} ключей узла · {track_count}/{MAX_RIG_ROTATION_TRACKS} узлов с вращением"));
    let mut picked = None;
    if count > 0 {
        egui::ScrollArea::vertical()
            .id_salt(("scene32.rig.rotation", object_id, node))
            .max_height(122.0)
            .show(ui, |ui| {
                for key in keys {
                    let chosen = edit.rotation_key.is_some_and(|value| {
                        value.target == target && value.old_us == Some(key.time_us)
                    });
                    let label = match key.axis_angle_degrees() {
                        Ok(([x, y, z], degrees)) => format!(
                            "{} мкс · {degrees:.2}°  [{x:+.2} {y:+.2} {z:+.2}]",
                            key.time_us
                        ),
                        Err(_) => format!("{} мкс · неверное вращение", key.time_us),
                    };
                    if ui.selectable_label(chosen, label).clicked() {
                        picked = Some(key.time_us);
                    }
                }
            });
    }
    let mut error = None;
    if let Some(us) = picked {
        match edit.rotation_pick_key(target, us) {
            Ok(()) => edit.rotation_seek_key(),
            Err(problem) => error = Some(problem),
        }
    }
    let allow_new = if count == 0 {
        track_count < MAX_RIG_ROTATION_TRACKS
    } else {
        count < MAX_RIG_ROTATION_KEYS
    };
    if ui
        .add_enabled(allow_new, egui::Button::new("Новый ключ в курсоре"))
        .on_disabled_hover_text(
            "Достигнут лимит ключей или узлов. Выберите или удалите существующий ключ.",
        )
        .clicked()
    {
        error = edit.rotation_new_key(target).err();
    }
    if let Some(mut key) = edit.rotation_key {
        ui.horizontal_wrapped(|ui| {
            ui.label("Время ключа, мкс");
            ui.add(
                egui::DragValue::new(&mut key.time_us)
                    .range(0..=edit.rig_time_limit())
                    .speed(100.0),
            );
            ui.label("Угол, °");
            ui.add(
                egui::DragValue::new(&mut key.degrees)
                    .range(-180.0..=180.0)
                    .max_decimals(3)
                    .speed(0.5),
            );
        });
        weak(ui, "Ось вращения XYZ");
        ui.horizontal_wrapped(|ui| {
            for (axis, number) in ["X ", "Y ", "Z "].into_iter().zip(&mut key.axis) {
                ui.add(
                    egui::DragValue::new(number)
                        .prefix(axis)
                        .range(-1.0..=1.0)
                        .max_decimals(3)
                        .speed(0.015),
                );
            }
        });
        edit.rotation_key = Some(key);
        let nonzero_axis = key.axis.iter().all(|value| value.is_finite())
            && key.axis.iter().any(|value| value.abs() > f32::EPSILON);
        ui.horizontal_wrapped(|ui| {
            let label = if key.old_us.is_some() {
                "Обновить ключ"
            } else {
                "Записать ключ"
            };
            if ui
                .add_enabled(nonzero_axis, main_button(label))
                .on_disabled_hover_text("Укажите ненулевую ось. Например, Z = 1.")
                .clicked()
            {
                error = edit.rotation_store_key().err();
            }
            if ui
                .small_button("К кадру ключа")
                .on_hover_text("Точное время ключа; предпросмотр показывает записанные ключи.")
                .clicked()
            {
                edit.rotation_seek_key();
            }
            if ui
                .add_enabled(key.old_us.is_some(), egui::Button::new("Удалить ключ"))
                .clicked()
            {
                error = edit.rotation_remove_key().err();
            }
        });
    }
    if let Some(problem) = error {
        edit.rotation_status = Some((format!("Ключ вращения не изменён: {problem:#}"), true));
    }
    weak(ui, "Поворот идёт по кратчайшей дуге. До первого ключа начинается от исходной позы, после последнего удерживается. Запишите ключи и примените сцену.");
    if let Some((note, warning)) = &edit.rotation_status {
        ui.label(
            Rich::new(note)
                .small()
                .color(if *warning { C::LIGHT_RED } else { design::MINT }),
        );
    }
}

fn ms(ui: &mut egui::Ui, text: &str, value: &mut u64, max: u64) {
    ui.horizontal(|ui| {
        ui.label(text);
        ui.add(
            egui::DragValue::new(value)
                .range(0..=max)
                .speed(5.0)
                .clamp_existing_to_range(false),
        );
    });
}
fn vector(ui: &mut egui::Ui, label: &str, value: &mut [f32; 3], low: f32, high: f32, speed: f64) {
    weak(ui, label);
    ui.horizontal_wrapped(|ui| {
        for (axis, number) in ["X ", "Y ", "Z "].into_iter().zip(value) {
            ui.add(
                egui::DragValue::new(number)
                    .prefix(axis)
                    .range(low..=high)
                    .speed(speed)
                    .max_decimals(2),
            );
        }
    });
}
fn scalar(ui: &mut egui::Ui, label: &str, value: &mut f32, low: f32, high: f32, speed: f64) {
    ui.horizontal_wrapped(|ui| {
        weak(ui, label);
        ui.add(
            egui::DragValue::new(value)
                .range(low..=high)
                .speed(speed)
                .max_decimals(2),
        );
    });
}

pub(super) fn clip_form(
    ui: &mut egui::Ui,
    scene: &SceneDocument,
    clip: &mut SceneClip,
) -> (bool, bool) {
    ui.label(Rich::new(&scene.name).strong().color(TINT));
    weak(
        ui,
        format!(
            "Ресурс #{} · ревизия {} · длина клипа {} мс",
            scene.id.0,
            scene.revision,
            clip.duration_ms()
        ),
    );
    ms(ui, "Позиция S1, мс", &mut clip.start_ms, PROJECT_LIMIT);
    ms(ui, "Вход сцены, мс", &mut clip.in_ms, scene.duration_ms);
    ms(ui, "Выход сцены, мс", &mut clip.out_ms, scene.duration_ms);
    let mut result = (false, false);
    ui.horizontal_wrapped(|ui| {
        if ui.button("Применить размещение").clicked() {
            result.0 = true;
        }
        if ui.button("Редактировать сцену").clicked() {
            result.1 = true;
        }
    });
    weak(
        ui,
        "Двойной щелчок по клипу открывает сцену. Тело клипа перемещает его, края меняют обрезку.",
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn moving_key_preserves_sorted_keys_and_refuses_collision_before_mutation() {
        let mut keys = vec![100_u64, 250, 400];
        let key = KeyDraft {
            target: KeyTarget::Camera,
            old_ms: Some(100),
            ms: 250,
            pose: Pose::Camera(SceneCamera::default()),
        };
        assert!(put_key(&mut keys, key, key.ms, |value| *value).is_err());
        assert_eq!(keys, vec![100, 250, 400]);
        let moved = KeyDraft { ms: 300, ..key };
        put_key(&mut keys, moved, moved.ms, |value| *value).unwrap();
        assert_eq!(keys, vec![250, 300, 400]);
    }

    #[test]
    fn viewport_fits_wide_square_and_portrait_aspects_in_even_rasters() {
        assert_eq!(viewport_size(1920, 1080), (384, 216));
        assert_eq!(viewport_size(1080, 1920), (122, 216));
        assert_eq!(viewport_size(1080, 1080), (216, 216));
        assert_eq!(viewport_size(8192, 2), (384, 2));
    }

    #[test]
    fn glb_names_use_a_bounded_basename_and_closing_discards_the_queued_request() {
        assert_eq!(mesh_object_name(Path::new("/textures/Ship.glb")), "Ship");
        assert_eq!(mesh_object_name(Path::new("M\u{7}esh.glb")), "Mesh");
        let long = PathBuf::from(format!("{}.glb", "я".repeat(75)));
        assert_eq!(mesh_object_name(&long).chars().count(), 64);
        let mut scene = SceneUi::default();
        scene.pending_mesh = Some(MeshRequest {
            path: PathBuf::from("/model.glb"),
            name: "model".into(),
            project: None,
            rev: 42,
            scene: SceneDocument::default(),
            draft: SceneDocument::default(),
        });
        assert!(scene.mesh_busy());
        scene.cancel();
        assert!(!scene.mesh_busy());
    }

    fn imported_triangle(animated_end_us: u32) -> ImportedSceneGlb {
        use kadrs::{
            scene_mesh::{MeshTriangle, SceneMesh},
            scene_rig::{
                RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
                RigProperty,
            },
        };
        let identity = [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ];
        ImportedSceneGlb {
            mesh: SceneMesh {
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![MeshTriangle {
                    indices: [0, 1, 2],
                    color: [130, 170, 200],
                    double_sided: true,
                }],
            },
            material: None,
            rig: Some(SceneRig {
                nodes: vec![RigNode {
                    parent: None,
                    bind: RigLocal::Trs {
                        translation: [0.0; 3],
                        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        scale: [1.0; 3],
                    },
                }],
                joints: vec![RigJoint {
                    node: 0,
                    inverse_bind: identity,
                }],
                influences: vec![
                    RigInfluence {
                        joints: [0; 4],
                        weights: [1.0, 0.0, 0.0, 0.0]
                    };
                    3
                ],
                animation: vec![RigChannel {
                    node: 0,
                    target: RigProperty::Translation,
                    interpolation: RigInterpolation::Linear,
                    keys: vec![
                        RigKey {
                            time_us: 0,
                            value: [0.0; 4],
                        },
                        RigKey {
                            time_us: animated_end_us,
                            value: [1.0, 0.0, 0.0, 0.0],
                        },
                    ],
                }],
                motion_amount: 1.0,
            }),
        }
    }

    #[test]
    fn rigged_import_and_motion_are_detached_and_do_not_extend_the_scene() -> Result<()> {
        let baseline = SceneDocument::default();
        assert!(with_imported_glb(&baseline, imported_triangle(5_000_000), "Too long").is_err());
        assert!(baseline.mesh_rigs.is_empty());
        let (candidate, object, facts) =
            with_imported_glb(&baseline, imported_triangle(1_200_001), "Fixture")?;
        let rig_facts = facts.rig.expect("rigged asset");
        assert_eq!(
            (
                rig_facts.bones,
                rig_facts.channels,
                rig_facts.keys,
                rig_facts.last_us
            ),
            (1, 1, 2, Some(1_200_001))
        );
        assert_eq!(candidate.duration_ms, baseline.duration_ms);
        assert_eq!(animation_end(&candidate), 1201);
        assert_eq!(candidate.revision, baseline.revision);
        let ScenePrimitive::Mesh(mesh) = candidate
            .objects
            .iter()
            .find(|row| row.id == object)
            .unwrap()
            .primitive
        else {
            panic!("import did not create a mesh object");
        };
        let mut session = Session::new(candidate, 4_000, SceneTime::at_ms(600));
        session.set_rig_percent(mesh, 0.0)?;
        assert_eq!(session.draft.mesh_rigs[&mesh].motion_amount, 0.0);
        assert_eq!(session.before.mesh_rigs[&mesh].motion_amount, 1.0);
        assert_eq!(session.time, SceneTime::at_ms(600));
        assert!(session.refresh && session.dirty());
        assert!(session.set_rig_percent(mesh, f32::NAN).is_err());
        assert_eq!(session.draft.mesh_rigs[&mesh].motion_amount, 0.0);
        session.set_rig_percent(mesh, 100.0)?;
        assert_eq!(session.draft, session.before);
        assert!(baseline.mesh_assets.is_empty());
        assert!(baseline.mesh_rigs.is_empty());
        Ok(())
    }

    #[test]
    fn bone_keys_remain_detached_and_seek_to_fractional_milliseconds() -> Result<()> {
        let baseline = SceneDocument::default();
        let (source, object, _) =
            with_imported_glb(&baseline, imported_triangle(1_200_001), "Fixture")?;
        let mesh = source.mesh_rigs.keys().copied().next().unwrap();
        let target = RigTarget {
            object_id: object,
            mesh,
            node: source.mesh_rigs[&mesh].joints[0].node,
        };
        let mut edit = Session::new(source, 0, SceneTime::at_us(2_500_001));
        edit.panel = Panel::Bones;
        edit.rig_target = Some(target);
        edit.rig_new_key(target);
        assert_eq!(edit.rig_key.unwrap().time_us, 2_500_001);
        assert!(!edit.dirty());
        edit.rig_key.as_mut().unwrap().delta = [0.25, -0.5, 0.125];
        edit.rig_store_key()?;
        assert_eq!(edit.rig_keys(target)[0].delta, [0.25, -0.5, 0.125]);
        assert_eq!(edit.time, SceneTime::at_us(2_500_001));
        assert_eq!(edit.time.as_microseconds_f64(), 2_500_001.0);
        assert_eq!(animation_end(&edit.draft), 2501);
        assert!(edit.before.mesh_rig_offsets.is_empty());
        assert!(Arc::ptr_eq(
            &edit.before.mesh_rigs[&mesh],
            &edit.draft.mesh_rigs[&mesh]
        ));
        assert_eq!(edit.before.revision, edit.draft.revision);
        assert!(edit.refresh && edit.dirty());

        edit.seek(SceneTime::at_us(3_200_123));
        edit.rig_new_key(target);
        edit.rig_key.as_mut().unwrap().delta = [0.8, 0.0, 0.0];
        edit.rig_store_key()?;
        edit.rig_pick_key(target, 2_500_001);
        edit.rig_key.as_mut().unwrap().time_us = 3_200_123;
        let before_invalid = edit.draft.clone();
        assert!(edit.rig_store_key().is_err());
        assert_eq!(edit.draft, before_invalid);
        edit.rig_key.as_mut().unwrap().time_us = 2_900_007;
        edit.rig_store_key()?;
        assert_eq!(
            edit.rig_keys(target)
                .iter()
                .map(|key| key.time_us)
                .collect::<Vec<_>>(),
            [2_900_007, 3_200_123]
        );
        edit.rig_remove_key()?;
        edit.rig_pick_key(target, 3_200_123);
        edit.rig_remove_key()?;
        assert!(edit.draft.mesh_rig_offsets.is_empty());
        assert!(!edit.dirty());
        Ok(())
    }

    #[test]
    fn rotation_keys_preserve_translation_source_and_exact_stored_pose() -> Result<()> {
        let baseline = SceneDocument::default();
        let (mut source, object, _) =
            with_imported_glb(&baseline, imported_triangle(1_200_001), "Fixture")?;
        let mesh = source.mesh_rigs.keys().copied().next().unwrap();
        let node = source.mesh_rigs[&mesh].joints[0].node;
        source.set_rig_joint_offset_key(
            mesh,
            node,
            RigOffsetKey {
                time_us: 2_500_001,
                delta: [0.2, 0.3, 0.4],
            },
        )?;
        let target = RigTarget {
            object_id: object,
            mesh,
            node,
        };
        let mut edit = Session::new(source, 0, SceneTime::at_us(2_900_007));
        edit.panel = Panel::Bones;
        edit.rig_target = Some(target);
        edit.rotation_new_key(target)?;
        assert!(!edit.dirty());
        let key = edit.rotation_key.as_mut().unwrap();
        key.degrees = -70.0;
        key.axis = [0.0, 0.0, 0.0];
        assert!(edit.rotation_store_key().is_err());
        assert!(!edit.dirty());
        edit.rotation_key.as_mut().unwrap().axis = [0.0, 0.0, 1.0];
        edit.rotation_store_key()?;
        assert_eq!(edit.time, SceneTime::at_us(2_900_007));
        assert_eq!(animation_end(&edit.draft), 2901);
        assert!(edit.before.mesh_rig_rotations.is_empty());
        assert!(Arc::ptr_eq(
            &edit.before.mesh_rigs[&mesh],
            &edit.draft.mesh_rigs[&mesh]
        ));
        assert!(Arc::ptr_eq(
            &edit.before.mesh_rig_offsets[&mesh],
            &edit.draft.mesh_rig_offsets[&mesh]
        ));
        let rotation = edit.rotation_keys(target)[0].rotation_xyzw;

        edit.seek(SceneTime::at_us(3_200_001));
        edit.rotation_new_key(target)?;
        edit.rotation_store_key()?;
        edit.rotation_pick_key(target, 2_900_007)?;
        edit.rotation_key.as_mut().unwrap().time_us = 3_200_001;
        let prior = edit.draft.clone();
        assert!(edit.rotation_store_key().is_err());
        assert_eq!(edit.draft, prior);
        edit.rotation_key.as_mut().unwrap().time_us = 3_333_333;
        edit.rotation_store_key()?;
        assert_eq!(edit.time, SceneTime::at_us(3_333_333));
        let current = &edit.rotation_keys(target)[1];
        assert_eq!(current.rotation_xyzw, rotation);
        assert_eq!(animation_end(&edit.draft), 3334);
        edit.rotation_remove_key()?;
        edit.rotation_pick_key(target, 3_200_001)?;
        edit.rotation_remove_key()?;
        assert!(edit.draft.mesh_rig_rotations.is_empty());
        assert!(!edit.dirty());
        Ok(())
    }

    #[test]
    fn matrix_joint_fails_rotation_before_a_key_but_keeps_translation_available() -> Result<()> {
        use kadrs::scene_rig::RigLocal;
        let mut input = imported_triangle(1_200_001);
        let rig = input.rig.as_mut().unwrap();
        rig.animation.clear();
        rig.nodes[0].bind = RigLocal::Matrix(rig.joints[0].inverse_bind);
        let (source, object, _) = with_imported_glb(&SceneDocument::default(), input, "Matrix")?;
        let mesh = source.mesh_rigs.keys().copied().next().unwrap();
        let target = RigTarget {
            object_id: object,
            mesh,
            node: 0,
        };
        let mut edit = Session::new(source, 0, SceneTime::at_us(3));
        edit.rig_target = Some(target);
        assert!(edit.rig_target_valid(target));
        assert!(!edit.rotation_target_valid(target));
        assert!(edit.rotation_new_key(target).is_err());
        assert!(!edit.dirty());
        edit.rig_new_key(target);
        edit.rig_key.as_mut().unwrap().delta[2] = 0.3;
        edit.rig_store_key()?;
        assert_eq!(edit.rig_keys(target)[0].delta[2], 0.3);
        Ok(())
    }

    #[test]
    fn material_gain_and_bad_import_keep_detached_scene_and_original_pixels() -> Result<()> {
        use kadrs::scene_material::SceneBaseColor;
        let baseline = SceneDocument::default();
        let pixels = Arc::new(SceneBaseColor {
            width: 2,
            height: 1,
            rgb: vec![250, 40, 20, 10, 160, 224],
            triangle_uv: vec![[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]],
        });
        let mut bad = imported_triangle(900_000);
        let mut invalid = pixels.as_ref().clone();
        invalid.triangle_uv.clear();
        bad.material = Some(SceneMaterial {
            base_color: Arc::new(invalid),
            gain_percent: 100,
        });
        assert!(with_imported_glb(&baseline, bad, "Unsupported").is_err());
        assert!(baseline.mesh_assets.is_empty());
        assert!(baseline.mesh_materials.is_empty());

        let mut input = imported_triangle(1_200_001);
        input.material = Some(SceneMaterial {
            base_color: pixels.clone(),
            gain_percent: 100,
        });
        let (staged, object, facts) = with_imported_glb(&baseline, input, "Colour chart")?;
        assert_eq!(
            (
                facts.material.unwrap().width,
                facts.material.unwrap().height
            ),
            (2, 1)
        );
        assert_eq!(facts.material.unwrap().faces, 1);
        assert!(staged.mesh_rigs.contains_key(&facts.asset));
        assert!(staged.objects.iter().any(
            |value| value.id == object && value.primitive == ScenePrimitive::Mesh(facts.asset)
        ));
        assert_eq!(staged.duration_ms, baseline.duration_ms);
        let time = SceneTime::at_us(540_007);
        let mut edit = Session::new(staged, 0, time);
        assert!(!edit.set_material_gain(facts.asset, 100)?);
        assert!(!edit.refresh && !edit.dirty());
        assert!(edit.set_material_gain(facts.asset, 201).is_err());
        assert!(!edit.dirty());
        assert!(edit.set_material_gain(facts.asset, 0)?);
        assert_eq!(edit.before.mesh_materials[&facts.asset].gain_percent, 100);
        assert_eq!(edit.draft.mesh_materials[&facts.asset].gain_percent, 0);
        assert!(Arc::ptr_eq(
            &edit.draft.mesh_materials[&facts.asset].base_color,
            &pixels
        ));
        assert!(Arc::ptr_eq(
            &edit.before.mesh_rigs[&facts.asset],
            &edit.draft.mesh_rigs[&facts.asset]
        ));
        assert_eq!(edit.time, time);
        assert!(edit.refresh && edit.dirty());
        assert!(edit.set_material_gain(facts.asset, 200)?);
        assert!(edit.set_material_gain(facts.asset, 100)?);
        assert!(!edit.dirty());
        Ok(())
    }

    #[test]
    fn transparent_draft_preserves_rgb_and_keeps_animation_and_dormant_rigs_intact() -> Result<()> {
        let mut baseline = SceneDocument::default();
        baseline.background = [183, 28, 149];
        let mut edit = Session::new(baseline.clone(), 150, SceneTime::at_us(540_007));
        assert!(!edit.set_transparent_background(false)?);
        assert!(!edit.refresh && !edit.dirty());
        assert!(edit.set_transparent_background(true)?);
        assert!(edit.draft.transparent_background && edit.refresh && edit.dirty());
        assert_eq!(edit.before, baseline);
        assert_eq!(edit.draft.background, [183, 28, 149]);
        assert_eq!(edit.time, SceneTime::at_us(540_007));
        assert!(!edit.can_apply(false, PREVIEW_SIZE));
        assert!(edit.set_transparent_background(false)?);
        assert_eq!(edit.draft, baseline);

        let mut keyed = baseline.clone();
        keyed.animation.camera.push(SceneCameraKey {
            ms: 0,
            value: keyed.camera,
        });
        let mut edit = Session::new(keyed.clone(), 150, SceneTime::at_ms(0));
        assert!(edit.set_transparent_background(true)?);
        assert_eq!(scene_alpha_version(&edit.draft), Some(60));
        assert_eq!(edit.draft.animation, keyed.animation);
        assert_eq!(edit.before, keyed);
        assert!(edit.refresh);

        let mut asset = imported_triangle(900_000);
        asset.rig.as_mut().expect("rig").animation.clear();
        let (mut rigged, _, _) = with_imported_glb(&baseline, asset, "Dormant")?;
        rigged.objects.clear();
        assert!(!rigged.mesh_rigs.is_empty());
        let mut edit = Session::new(rigged.clone(), 150, SceneTime::at_ms(0));
        assert!(edit.set_transparent_background(true).is_err());
        assert_eq!(edit.draft, rigged);
        Ok(())
    }

    #[test]
    fn real_scene_checkbox_can_opt_out_after_key_attempt_without_committing_the_draft() -> Result<()>
    {
        let mut asset = imported_triangle(900_000);
        asset.rig = None;
        let (baseline, _, _) = with_imported_glb(&SceneDocument::default(), asset, "Static mesh")?;
        let mut edit = Session::new(baseline.clone(), 0, SceneTime::at_ms(0));
        edit.set_transparent_background(true)?;
        assert_eq!(scene_alpha_version(&edit.draft), Some(59));
        edit.key_draft = Some(KeyDraft {
            target: KeyTarget::Camera,
            old_ms: None,
            ms: 0,
            pose: Pose::Camera(baseline.camera),
        });
        assert!(edit.store_key().is_err());
        assert!(edit.draft.transparent_background && edit.draft.animation.is_empty());
        let ctx = egui::Context::default();
        let mut run = |events| {
            let mut observed = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(320.0, 144.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let r = scene_background_option(ui, &mut edit);
                        observed = Some((r.rect, r.enabled()));
                    });
                },
            );
            observed.expect("checkbox visible")
        };
        let (rect, enabled) = run(Vec::new());
        assert!(enabled);
        let pos = rect.center();
        for pressed in [true, false] {
            run(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert!(!edit.draft.transparent_background);
        assert_eq!(edit.before, baseline);
        assert_eq!(edit.draft, baseline);
        assert!(edit.refresh && !edit.dirty());
        edit.store_key()?;
        assert_eq!(edit.draft.animation.camera.len(), 1);
        assert!(!edit.draft.transparent_background);
        assert!(edit.set_transparent_background(true).is_err());
        assert!(!edit.draft.transparent_background);
        Ok(())
    }

    #[test]
    fn primitive_key_authoring_switches_v59_to_v60_and_samples_the_exact_cursor() -> Result<()> {
        let mut doc = SceneDocument::default();
        doc.objects
            .retain(|object| object.primitive == ScenePrimitive::Cube);
        doc.camera.position = [0.0, 0.0, 4.0];
        doc.camera.target = [0.0, 0.0, 0.0];
        doc.camera.fov_y_degrees = 60.0;
        let object = &mut doc.objects[0];
        object.transform = SceneTransform {
            translation: [-0.75, 0.0, 0.0],
            ..SceneTransform::default()
        };
        let id = object.id;
        let left = object.transform;
        let right = SceneTransform {
            translation: [0.75, 0.0, 0.0],
            ..left
        };
        doc.validate()?;
        let mut edit = Session::new(doc.clone(), 250, SceneTime::at_ms(0));
        edit.set_transparent_background(true)?;
        assert_eq!(scene_alpha_version(&edit.draft), Some(59));
        for (ms, pose) in [(0, left), (1000, right)] {
            edit.key_draft = Some(KeyDraft {
                target: KeyTarget::Object(id),
                old_ms: None,
                ms,
                pose: Pose::Object(pose),
            });
            edit.store_key()?;
            assert_eq!(edit.time, SceneTime::at_ms(ms));
            assert_eq!(scene_alpha_version(&edit.draft), Some(60));
        }
        assert_eq!(edit.before, doc);
        assert!(edit.draft.transparent_background && !can_import_mesh(&edit.draft));
        assert!(with_imported_glb(&edit.draft, imported_triangle(900_000), "Refused").is_err());
        let cancel = AtomicBool::new(false);
        let size = (64, 40);
        let start = render_viewport_pixels(&edit.draft, SceneTime::at_ms(0), size, &cancel)?;
        let end = render_viewport_pixels(&edit.draft, SceneTime::at_ms(1000), size, &cancel)?;
        let (ViewportPixels::TransparentRgba(start), ViewportPixels::TransparentRgba(end)) =
            (start, end)
        else {
            panic!("expected animated viewport RGBA")
        };
        assert_eq!(start.len(), 64 * 40 * 4);
        let coverage = |p: &[u8], x: usize, y: usize| p[(y * 64 + x) * 4 + 3];
        assert_eq!(
            [coverage(&start, 24, 20), coverage(&start, 39, 20)],
            [255, 0]
        );
        assert_eq!([coverage(&end, 24, 20), coverage(&end, 39, 20)], [0, 255]);
        edit.drop_key()?;
        edit.pick_key(0);
        edit.drop_key()?;
        assert!(edit.draft.animation.is_empty());
        assert_eq!(scene_alpha_version(&edit.draft), Some(59));
        Ok(())
    }

    #[test]
    fn rigged_alpha_viewport_preserves_imported_motion_and_refuses_manual_draft_keys() -> Result<()>
    {
        use kadrs::scene_rig::RigLocal;
        let mut base = SceneDocument::default();
        base.objects.clear();
        base.camera.position = [0.0, 0.0, 4.0];
        base.camera.target = [0.0; 3];
        base.camera.fov_y_degrees = 60.0;
        let mut asset = imported_triangle(900_000);
        let rig = asset.rig.as_mut().expect("existing animation");
        let RigLocal::Trs { translation, .. } = &mut rig.nodes[0].bind else {
            panic!("expected a TRS joint");
        };
        *translation = [0.25, 0.0, 0.0];
        rig.animation[0].keys[0].value[0] = 0.25;
        rig.animation[0].keys[1].value[0] = 1.25;
        let (original, object, facts) = with_imported_glb(&base, asset, "Moving rig")?;
        assert!(original.supports_imported_rig_transparent_background());
        assert!(!original.supports_animated_transparent_background());
        let mesh = facts.asset;
        let target = RigTarget {
            object_id: object,
            mesh,
            node: original.mesh_rigs[&mesh].joints[0].node,
        };
        let time = SceneTime::at_us(540_007);
        let mut edit = Session::new(original.clone(), 150, time);
        edit.rig_target = Some(target);
        edit.rig_new_key(target);
        edit.rotation_new_key(target)?;
        edit.key_draft = Some(KeyDraft {
            target: KeyTarget::Camera,
            old_ms: None,
            ms: 0,
            pose: Pose::Camera(original.camera),
        });
        assert!(edit.set_transparent_background(true)?);
        assert_eq!(edit.time, time);
        assert_eq!(scene_alpha_version(&edit.draft), Some(61));
        assert!(!edit.draft.has_animated_transparent_background());
        assert_eq!(edit.before, original);
        assert!(!can_import_mesh(&edit.draft));
        let mut additional = imported_triangle(900_000);
        additional.rig = None;
        assert!(with_imported_glb(&edit.draft, additional, "Unsupported new GLB").is_err());
        let prior = edit.draft.clone();
        assert!(edit.store_key().is_err());
        assert!(edit.rig_store_key().is_err());
        assert!(edit.rotation_store_key().is_err());
        assert_eq!(edit.draft, prior);
        assert!(edit.draft.mesh_rig_offsets.is_empty() && edit.draft.mesh_rig_rotations.is_empty());

        let cancel = AtomicBool::new(false);
        let frame = |doc: &SceneDocument, ms| -> Result<Vec<u8>> {
            let ViewportPixels::TransparentRgba(data) =
                render_viewport_pixels(doc, SceneTime::at_ms(ms), (80, 48), &cancel)?
            else {
                panic!("expected posed transparent viewport");
            };
            Ok(data)
        };
        let a = frame(&edit.draft, 0)?;
        let b = frame(&edit.draft, 900)?;
        assert_ne!(a, b);
        assert!(a.chunks_exact(4).any(|p| p[3] == 255));
        assert!(a.chunks_exact(4).any(|p| p == [0, 0, 0, 0]));
        edit.set_rig_percent(mesh, 0.0)?;
        assert_eq!(scene_alpha_version(&edit.draft), Some(61));
        assert_eq!(frame(&edit.draft, 900)?, a);
        assert!(edit.set_transparent_background(false)?);
        assert!(can_import_mesh(&edit.draft));
        edit.rig_store_key()?;
        assert!(!edit.draft.mesh_rig_offsets.is_empty());

        let mut dormant = prior;
        dormant.objects.clear();
        assert_eq!(scene_alpha_version(&dormant), Some(61));
        assert!(frame(&dormant, 900)?.iter().all(|&x| x == 0));
        Ok(())
    }

    #[test]
    fn transparent_texture_and_apply_require_the_current_raster_and_draft() -> Result<()> {
        let size = (2, 1);
        let mut edit = Session::new(SceneDocument::default(), 0, SceneTime::at_ms(0));
        let ctx = egui::Context::default();
        let rgb = ViewportPixels::OpaqueRgb(vec![31, 57, 89, 228, 111, 30]);
        let rgba = ViewportPixels::TransparentRgba(vec![0, 0, 0, 0, 228, 111, 30, 255]);
        assert!(ViewportPixels::OpaqueRgb(vec![0; 6])
            .into_image(size, true)
            .is_none());
        assert!(ViewportPixels::TransparentRgba(vec![0; 8])
            .into_image(size, false)
            .is_none());
        assert!(ViewportPixels::TransparentRgba(vec![0; 7])
            .into_image(size, true)
            .is_none());
        let rgb = rgb.into_image(size, false).expect("legacy RGB");
        let rgba = rgba.into_image(size, true).expect("new RGBA");
        assert_eq!(
            rgb.pixels,
            [C::from_rgb(31, 57, 89), C::from_rgb(228, 111, 30)]
        );
        assert_eq!(rgba.pixels, [C::TRANSPARENT, C::from_rgb(228, 111, 30)]);
        let make_frame = |edit: &Session, pixels| Painted {
            scene: edit.draft.clone(),
            time: edit.time,
            size,
            texture: ctx.load_texture("test-scene", pixels, egui::TextureOptions::LINEAR),
            joint: None,
            projected_joint: None,
        };
        edit.image = Some(make_frame(&edit, rgb.clone()));
        assert!(edit.camera_image(size).is_some());
        edit.set_transparent_background(true)?;
        assert!(edit.camera_image(size).is_none());
        assert!(!edit.can_apply(false, size));
        edit.image = Some(make_frame(&edit, rgba.clone()));
        assert!(edit.camera_image(size).is_some());
        assert!(edit.can_apply(false, size));
        assert!(!edit.can_apply(true, size));
        assert!(!edit.can_apply(false, (4, 2)));
        edit.seek(SceneTime::at_ms(17));
        assert!(edit.camera_image(size).is_none());
        assert!(!edit.can_apply(false, size));
        edit.image = Some(make_frame(&edit, rgba));
        edit.set_transparent_background(false)?;
        edit.draft.background = [5, 6, 7];
        assert!(edit.camera_image(size).is_none());
        assert!(!edit.can_apply(false, size));
        edit.image = Some(make_frame(&edit, rgb));
        assert!(edit.can_apply(false, size));
        // Ordinary opaque draft/apply route still never needs a live texture.
        edit.image = None;
        assert!(edit.can_apply(false, size));
        Ok(())
    }

    #[test]
    fn cancelled_viewport_never_waits_behind_held_gate() {
        let gate = Mutex::new(());
        let held = gate.lock().unwrap();
        let cancel = AtomicBool::new(true);
        assert!(viewport_gate(&gate, &cancel).is_err());
        drop(held);
        cancel.store(false, Ordering::Release);
        assert!(viewport_gate(&gate, &cancel).is_ok());
    }
}
