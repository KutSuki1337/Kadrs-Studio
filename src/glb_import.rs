//! Deliberately small, offline GLB v2 profile. We bake the selected scene's
//! transforms into right-handed, Y-up positions for static scenes; a supported
//! skinned scene keeps raw positions and a bounded typed linear-blend rig.
//! Kadrs shades geometric normals and opaque sRGB8 colors, optionally from
//! one embedded RGB8 PNG. This is not glTF's PBR lighting model.

use crate::scene_material::{
    SceneBaseColor, SceneMaterial, MAX_MATERIAL_DIM, MAX_MATERIAL_RGB_BYTES,
};
use crate::scene_mesh::{
    MeshTriangle, SceneMesh, MAX_MESH_POSITION_ABS, MAX_MESH_TRIANGLES, MAX_MESH_VERTICES,
};
use crate::scene_rig::{
    RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode, RigProperty,
    SceneRig, MAX_RIG_CHANNELS, MAX_RIG_JOINTS, MAX_RIG_KEYS, MAX_RIG_KEYS_PER_CHANNEL,
    MAX_RIG_NODES, MAX_RIG_TIME_US, MAX_RIG_TRIANGLES, MAX_RIG_VERTICES,
};
use anyhow::{bail, ensure, Context, Result};
use flate2::{Decompress, FlushDecompress, Status};
use same_file::Handle;
use serde::{de::IgnoredAny, Deserialize, Deserializer};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata, OpenOptions},
    io::{Cursor, Read},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub const MAX_GLB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_JSON_BYTES: usize = 512 * 1024;
const MAX_NODES: usize = 256;
const MAX_DEPTH: usize = 64;
const MAX_SCENES: usize = 16;
const MAX_MESHES: usize = 128;
const MAX_PRIMITIVES: usize = 256;
const MAX_ACCESSORS: usize = 512;
const MAX_MATERIALS: usize = 128;
const MAX_COMPONENTS: f64 = 1.0e9;
const MAX_INDICES: usize = MAX_MESH_TRIANGLES * 3;
const VERTEX_BUFFER: u32 = 34_962;
const INDEX_BUFFER: u32 = 34_963;
const MAX_PNG_BYTES: usize = 512 * 1024;
const PNG_DECODE_LIMIT: usize = 1024 * 1024;

fn canceled(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "GLB import canceled");
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    ctime: (i64, i64),
}

impl Stamp {
    fn from_metadata(metadata: &Metadata) -> Result<Self> {
        ensure!(
            metadata.is_file(),
            "GLB input must be an ordinary file, not a link or device"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "GLB reparse points are not supported"
            );
        }
        let len = metadata.len();
        ensure!(
            (28..=MAX_GLB_BYTES).contains(&len),
            "GLB file must be 28 bytes to 4 MiB"
        );
        #[cfg(unix)]
        let ctime = {
            use std::os::unix::fs::MetadataExt;
            (metadata.ctime(), metadata.ctime_nsec())
        };
        Ok(Self {
            len,
            modified: metadata
                .modified()
                .context("Cannot read GLB modification time")?,
            #[cfg(unix)]
            ctime,
        })
    }
}

fn local_absolute(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn local_open(path: &Path) -> Result<(File, Stamp)> {
    let preliminary = Stamp::from_metadata(&fs::symlink_metadata(path)?)?;
    let mut opts = OpenOptions::new();
    opts.read(true);
    // Keep a racing final symlink/FIFO from changing the operation on the
    // supported Linux target; Windows uses the corresponding no-follow flag.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_NONBLOCK: i32 = 0o4000;
        opts.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    let stamp = Stamp::from_metadata(&file.metadata()?)?;
    ensure!(stamp == preliminary, "GLB file changed while opening");
    Ok((file, stamp))
}

/// Import opaque flat static triangles from an absolute local ordinary .glb
/// file. Rigged/textured inputs require the complete scene import API.
/// The source is not edited, remembered by the mesh, or used to resolve
/// anything. No partial mesh is returned on a validation error or cancel.
pub fn import_glb(path: &Path, cancel: &AtomicBool) -> Result<SceneMesh> {
    Ok(read_glb(path, cancel, false)?.mesh)
}

/// A complete portable mesh payload from a GLB. Static models are already
/// baked; skinned models keep mesh-local positions and the rig is required
/// even for bind-only evaluation.
#[derive(Debug, Clone)]
pub struct ImportedSceneGlb {
    pub mesh: SceneMesh,
    pub rig: Option<SceneRig>,
    pub material: Option<SceneMaterial>,
}

/// Read a flat or embedded-texture GLB, optionally with a supported skin.
pub fn import_scene_glb(path: &Path, cancel: &AtomicBool) -> Result<ImportedSceneGlb> {
    read_glb(path, cancel, true)
}

fn read_glb(path: &Path, cancel: &AtomicBool, full_scene: bool) -> Result<ImportedSceneGlb> {
    canceled(cancel)?;
    ensure!(
        local_absolute(path)
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("glb")),
        "Choose an absolute local .glb file; .gltf and network paths are not supported"
    );
    Stamp::from_metadata(&fs::symlink_metadata(path).context("Cannot inspect local GLB input")?)?;
    let canonical = fs::canonicalize(path).context("Cannot resolve local GLB input")?;
    ensure!(
        local_absolute(&canonical),
        "GLB network paths are not supported"
    );
    let (mut file, original) = local_open(path).context("Cannot open local GLB input")?;
    let handle = Handle::from_file(file.try_clone()?)?;
    canceled(cancel)?;
    let mut bytes = vec![0; original.len as usize];
    for block in bytes.chunks_mut(32 * 1024) {
        canceled(cancel)?;
        file.read_exact(block).context("GLB file is truncated")?;
    }
    let scene = decode(&bytes, cancel, full_scene)?;
    let (named, stamp) = local_open(path).context("Cannot recheck GLB source")?;
    ensure!(
        Stamp::from_metadata(&file.metadata()?)? == original
            && stamp == original
            && Handle::from_file(named)? == handle
            && fs::canonicalize(path)? == canonical,
        "GLB file changed during import"
    );
    canceled(cancel)?;
    Ok(scene)
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let raw = bytes
        .get(offset..offset + 4)
        .context("Truncated GLB header")?;
    Ok(u32::from_le_bytes(raw.try_into()?))
}

fn chunk<'a>(bytes: &'a [u8], cursor: &mut usize, kind: u32, cap: usize) -> Result<&'a [u8]> {
    let len = u32_at(bytes, *cursor)? as usize;
    ensure!(
        u32_at(bytes, *cursor + 4)? == kind,
        "GLB must contain exactly a JSON chunk followed by one BIN chunk"
    );
    ensure!(
        len > 0 && len <= cap && len % 4 == 0,
        "Invalid GLB chunk length or alignment"
    );
    let start = *cursor + 8;
    let end = start.checked_add(len).context("GLB chunk size overflow")?;
    let data = bytes.get(start..end).context("Truncated GLB chunk")?;
    *cursor = end;
    Ok(data)
}

// Known structural keys are parsed as typed fields, preserving serde's
// duplicate-field rejection. An explicit JSON null is not an absent optional
// field. Names/extras are never copied into executable or filesystem data.
fn present<'de, D, T>(d: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

fn unique_attributes<'de, D>(d: D) -> std::result::Result<BTreeMap<String, usize>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::{Error, MapAccess, Visitor};
    struct Attributes;
    impl<'de> Visitor<'de> for Attributes {
        type Value = BTreeMap<String, usize>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded map of distinct glTF vertex attributes")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut a: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((key, value)) = a.next_entry()? {
                if out.len() >= 13 || out.insert(key, value).is_some() {
                    return Err(A::Error::custom(
                        "too many or duplicate glTF vertex attributes",
                    ));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(Attributes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Document {
    asset: Asset,
    #[serde(default, deserialize_with = "present")]
    scene: Option<usize>,
    scenes: Vec<Scene>,
    nodes: Vec<Node>,
    meshes: Vec<Mesh>,
    #[serde(default)]
    materials: Vec<Material>,
    #[serde(default, deserialize_with = "present")]
    textures: Option<[RawTexture; 1]>,
    #[serde(default, deserialize_with = "present")]
    samplers: Option<[RawTextureSampler; 1]>,
    #[serde(default, deserialize_with = "present")]
    images: Option<[RawImage; 1]>,
    buffers: Vec<Buffer>,
    buffer_views: Vec<BufferView>,
    accessors: Vec<Accessor>,
    #[serde(default, deserialize_with = "present")]
    skins: Option<Vec<RawSkin>>,
    #[serde(default, deserialize_with = "present")]
    animations: Option<Vec<RawAnimation>>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Asset {
    version: String,
    #[serde(default, deserialize_with = "present")]
    min_version: Option<String>,
    #[serde(rename = "copyright")]
    _copyright: Option<String>,
    #[serde(rename = "generator")]
    _generator: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scene {
    nodes: Vec<usize>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    #[serde(default)]
    children: Vec<usize>,
    #[serde(default, deserialize_with = "present")]
    mesh: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    skin: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    matrix: Option<[f64; 16]>,
    #[serde(default, deserialize_with = "present")]
    translation: Option<[f64; 3]>,
    #[serde(default, deserialize_with = "present")]
    rotation: Option<[f64; 4]>,
    #[serde(default, deserialize_with = "present")]
    scale: Option<[f64; 3]>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mesh {
    primitives: Vec<Primitive>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Primitive {
    #[serde(deserialize_with = "unique_attributes")]
    attributes: BTreeMap<String, usize>,
    #[serde(default, deserialize_with = "present")]
    indices: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    material: Option<usize>,
    #[serde(default = "triangles_mode")]
    mode: u32,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

fn triangles_mode() -> u32 {
    4
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawSkin {
    #[serde(default)]
    joints: Vec<usize>,
    #[serde(default, deserialize_with = "present")]
    inverse_bind_matrices: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    skeleton: Option<usize>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAnimation {
    #[serde(default)]
    channels: Vec<RawChannel>,
    #[serde(default)]
    samplers: Vec<RawSampler>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChannel {
    sampler: usize,
    target: RawTarget,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTarget {
    node: usize,
    path: RawPath,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawPath {
    Translation,
    Rotation,
    Scale,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSampler {
    input: usize,
    output: usize,
    #[serde(default)]
    interpolation: RawInterpolation,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum RawInterpolation {
    #[default]
    Linear,
    Step,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Buffer {
    byte_length: usize,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BufferView {
    buffer: usize,
    byte_length: usize,
    #[serde(default)]
    byte_offset: usize,
    #[serde(default, deserialize_with = "present")]
    byte_stride: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    target: Option<u32>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Element {
    Scalar,
    Vec2,
    Vec3,
    Vec4,
    Mat4,
}

impl Element {
    fn count(self) -> usize {
        match self {
            Self::Scalar => 1,
            Self::Vec2 => 2,
            Self::Vec3 => 3,
            Self::Vec4 => 4,
            Self::Mat4 => 16,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Accessor {
    buffer_view: usize,
    #[serde(default)]
    byte_offset: usize,
    component_type: u32,
    count: usize,
    #[serde(rename = "type")]
    kind: Element,
    #[serde(default)]
    normalized: bool,
    #[serde(default, deserialize_with = "present")]
    min: Option<Vec<f64>>,
    #[serde(default, deserialize_with = "present")]
    max: Option<Vec<f64>>,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Material {
    #[serde(default, deserialize_with = "present")]
    pbr_metallic_roughness: Option<Pbr>,
    #[serde(default, deserialize_with = "present")]
    alpha_mode: Option<String>,
    #[serde(default, deserialize_with = "present")]
    alpha_cutoff: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    emissive_factor: Option<[f64; 3]>,
    #[serde(default)]
    double_sided: bool,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Pbr {
    #[serde(default, deserialize_with = "present")]
    base_color_factor: Option<[f64; 4]>,
    #[serde(default, deserialize_with = "present")]
    base_color_texture: Option<RawTextureSlot>,
    #[serde(default, deserialize_with = "present")]
    metallic_factor: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    roughness_factor: Option<f64>,
    #[serde(rename = "extras")]
    _extras: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawTextureSlot {
    index: usize,
    #[serde(default)]
    tex_coord: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTexture {
    sampler: usize,
    source: usize,
    #[serde(rename = "name")]
    _name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawTextureSampler {
    mag_filter: u32,
    min_filter: u32,
    wrap_s: u32,
    wrap_t: u32,
    #[serde(rename = "name")]
    _name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawImage {
    // Absent may only occur on an unsupported GLB profile. URI is never parsed.
    #[serde(default, deserialize_with = "present")]
    buffer_view: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    mime_type: Option<String>,
    #[serde(rename = "name")]
    _name: Option<String>,
}

impl Document {
    fn has_material_data(&self) -> bool {
        self.images.is_some()
            || self.samplers.is_some()
            || self.textures.is_some()
            || self.materials.iter().any(|m| {
                m.pbr_metallic_roughness
                    .as_ref()
                    .is_some_and(|p| p.base_color_texture.is_some())
            })
    }

    // Only resolve the one slot in the GLB's own BIN bytes. A view with no
    // accessor of its own could still alias another view, so check both.
    fn texture_png<'a>(&self, bin: &'a [u8]) -> Result<&'a [u8]> {
        let [material] = self.materials.as_slice() else {
            bail!("Textured GLB requires exactly one material on all primitives");
        };
        let pbr = material
            .pbr_metallic_roughness
            .as_ref()
            .context("Textured GLB requires one baseColorTexture material")?;
        let slot = pbr
            .base_color_texture
            .as_ref()
            .context("Textured GLB requires one baseColorTexture material")?;
        ensure!(
            slot.index == 0 && slot.tex_coord == 0,
            "GLB baseColorTexture must reference texture 0 and TEXCOORD_0"
        );
        ensure!(
            pbr.base_color_factor.is_none_or(|rgba| rgba == [1.0; 4]),
            "Textured GLB baseColorFactor must be unity RGBA"
        );
        let [texture] = self.textures.as_ref().context("GLB texture 0 is missing")?;
        let [sampler] = self
            .samplers
            .as_ref()
            .context("GLB texture sampler 0 is missing")?;
        let [image] = self
            .images
            .as_ref()
            .context("GLB texture image 0 is missing")?;
        ensure!(
            texture.sampler == 0 && texture.source == 0,
            "GLB texture must reference sampler 0 and image 0"
        );
        ensure!(
            sampler.mag_filter == 9728
                && sampler.min_filter == 9728
                && sampler.wrap_s == 33071
                && sampler.wrap_t == 33071,
            "GLB texture requires NEAREST min/mag and CLAMP_TO_EDGE S/T"
        );
        ensure!(
            image.mime_type.as_deref() == Some("image/png"),
            "GLB texture image must declare image/png"
        );
        let id = image
            .buffer_view
            .context("GLB PNG needs an embedded bufferView")?;
        let view = self
            .buffer_views
            .get(id)
            .context("GLB PNG bufferView is missing")?;
        ensure!(
            view.target.is_none() && view.byte_stride.is_none(),
            "GLB PNG bufferView cannot declare a target or byteStride"
        );
        ensure!(
            !self.accessors.iter().any(|a| a.buffer_view == id),
            "GLB PNG bufferView must not be used by any accessor"
        );
        let lo = view.byte_offset;
        // All buffer views have already been checked against the BIN length.
        let hi = lo + view.byte_length;
        ensure!(
            !self.buffer_views.iter().enumerate().any(|(i, v)| {
                i != id && v.byte_offset < hi && lo < v.byte_offset + v.byte_length
            }),
            "GLB PNG bufferView overlaps another bufferView"
        );
        Ok(&bin[lo..hi])
    }
}

struct TexturePixels {
    width: u16,
    height: u16,
    rgb: Vec<u8>,
}

// Preflight the container and the exact filtered zlib length. png itself
// intentionally tolerates extra compressed data / some extra filtered rows.
// The +1 output sentinel distinguishes exact output from any expansion
// without decompressing past the authored RGB budget.
fn preflight_png(bytes: &[u8], cancel: &AtomicBool) -> Result<(u16, u16)> {
    canceled(cancel)?;
    ensure!(
        bytes.len() <= MAX_PNG_BYTES && bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "Embedded GLB image is not a PNG within the 512 KiB limit"
    );
    let mut compressed = Vec::new();
    let mut cursor = 8;
    let mut size = None;
    loop {
        canceled(cancel)?;
        let header = bytes
            .get(cursor..cursor + 8)
            .context("Truncated embedded PNG chunk")?;
        let len = u32::from_be_bytes(header[..4].try_into()?) as usize;
        let offset = cursor + 8;
        let end = offset
            .checked_add(len)
            .context("Embedded PNG chunk length overflow")?;
        cursor = end
            .checked_add(4)
            .context("Embedded PNG CRC offset overflow")?;
        ensure!(
            cursor <= bytes.len(),
            "Truncated embedded PNG chunk payload or CRC"
        );
        let data = &bytes[offset..end];
        match &header[4..] {
            b"IHDR" if offset == 16 && len == 13 => {
                let width = u32::from_be_bytes(data[..4].try_into()?);
                let height = u32::from_be_bytes(data[4..8].try_into()?);
                let max = u32::from(MAX_MATERIAL_DIM);
                ensure!(
                    (1..=max).contains(&width) && (1..=max).contains(&height),
                    "Embedded PNG dimensions must be 1..={MAX_MATERIAL_DIM}"
                );
                ensure!(
                    data[8..] == [8, 2, 0, 0, 0],
                    "Embedded PNG must be noninterlaced RGB8 with standard compression and filters"
                );
                size = Some((width as u16, height as u16));
            }
            b"IDAT" if size.is_some() => compressed.extend_from_slice(data),
            b"IEND" if size.is_some() && len == 0 => {
                ensure!(cursor == bytes.len(), "Embedded PNG has bytes after IEND");
                break;
            }
            _ => bail!("Embedded PNG must contain only IHDR, IDAT and IEND in order"),
        }
    }
    let (width, height) = size.context("Embedded PNG lacks IHDR")?;
    let filtered_len = (usize::from(width) * 3 + 1) * usize::from(height);
    ensure!(
        !compressed.is_empty(),
        "Embedded PNG requires IDAT image data"
    );
    let mut expanded = vec![0; filtered_len + 1];
    let mut decoder = Decompress::new(true);
    let status = decoder
        .decompress(&compressed, &mut expanded, FlushDecompress::Finish)
        .context("Invalid embedded PNG zlib stream")?;
    ensure!(
        status == Status::StreamEnd
            && decoder.total_in() == compressed.len() as u64
            && decoder.total_out() == filtered_len as u64,
        "Embedded PNG zlib stream does not match the exact filtered row size"
    );
    canceled(cancel)?;
    Ok((width, height))
}

fn decode_texture(bytes: &[u8], cancel: &AtomicBool) -> Result<TexturePixels> {
    let (width, height) = preflight_png(bytes, cancel)?;
    let row_len = usize::from(width) * 3;
    let rgb_len = row_len * usize::from(height);
    ensure!(
        rgb_len <= MAX_MATERIAL_RGB_BYTES,
        "Embedded PNG RGB budget exceeded"
    );
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: PNG_DECODE_LIMIT,
        },
    );
    decoder.ignore_checksums(false);
    let mut reader = decoder.read_info().context("Invalid embedded PNG")?;
    let info = reader.info();
    ensure!(
        info.width == u32::from(width)
            && info.height == u32::from(height)
            && info.color_type == png::ColorType::Rgb
            && info.bit_depth == png::BitDepth::Eight
            && !info.interlaced
            && reader.output_buffer_size() == Some(rgb_len),
        "Embedded PNG decoded layout differs from its RGB8 header"
    );
    let mut rgb = Vec::with_capacity(rgb_len);
    for _ in 0..height {
        canceled(cancel)?;
        let row = reader.next_row()?.context("Truncated embedded PNG rows")?;
        ensure!(
            row.data().len() == row_len,
            "Embedded PNG RGB row size mismatch"
        );
        rgb.extend_from_slice(row.data());
    }
    ensure!(
        reader.next_row()?.is_none(),
        "Embedded PNG has unexpected additional rows"
    );
    reader
        .finish()
        .context("Invalid embedded PNG final data or CRC")?;
    canceled(cancel)?;
    Ok(TexturePixels { width, height, rgb })
}

fn color(material: &Material) -> Result<([u8; 3], bool)> {
    ensure!(
        material.alpha_mode.as_deref().is_none_or(|m| m == "OPAQUE"),
        "GLB material must be OPAQUE; MASK and BLEND are not supported"
    );
    ensure!(
        material
            .alpha_cutoff
            .is_none_or(|v| v.is_finite() && v >= 0.0),
        "Invalid GLB material alphaCutoff"
    );
    ensure!(
        material.emissive_factor.is_none_or(|f| f == [0.0; 3]),
        "GLB emissive materials are not supported"
    );
    let mut rgba = [1.0; 4];
    if let Some(pbr) = &material.pbr_metallic_roughness {
        for v in [pbr.metallic_factor, pbr.roughness_factor]
            .into_iter()
            .flatten()
        {
            ensure!((0.0..=1.0).contains(&v), "GLB PBR factors must be in [0,1]");
        }
        rgba = pbr.base_color_factor.unwrap_or(rgba);
        ensure!(
            rgba.iter().all(|v| (0.0..=1.0).contains(v)),
            "GLB baseColorFactor must have RGBA values in [0,1]"
        );
    }
    // OPAQUE ignores the alpha value in glTF. Encode linear RGB as sRGB8.
    let srgb = |v: f64| {
        let c = if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (c * 255.0).round() as u8
    };
    Ok((
        [srgb(rgba[0]), srgb(rgba[1]), srgb(rgba[2])],
        material.double_sided,
    ))
}

// Row-major internal 3x4 affine matrix; glTF's external matrix is column-major.
#[derive(Clone, Copy)]
struct Affine([[f64; 4]; 3]);

impl Affine {
    const ID: Self = Self([
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ]);

    fn checked(self) -> Result<Self> {
        ensure!(
            self.0
                .iter()
                .flatten()
                .all(|v| v.is_finite() && v.abs() <= MAX_COMPONENTS),
            "GLB transform component exceeds the supported magnitude"
        );
        ensure!(self.det() != 0.0, "GLB transform is singular");
        Ok(self)
    }

    fn from_node(node: &Node) -> Result<Self> {
        if let Some(m) = node.matrix {
            ensure!(
                node.translation.is_none() && node.rotation.is_none() && node.scale.is_none(),
                "GLB node cannot contain both matrix and TRS"
            );
            ensure!(
                [m[3], m[7], m[11], m[15]] == [0.0, 0.0, 0.0, 1.0],
                "GLB node matrix must be affine"
            );
            let affine = Self(std::array::from_fn(|r| {
                std::array::from_fn(|c| m[c * 4 + r])
            }))
            .checked()?;
            // A glTF local matrix is decomposable to TRS (no skew). Composed
            // parent and child TRS may shear and are baked without loss.
            for i in 0..3 {
                for j in i + 1..3 {
                    let dot: f64 = affine.0.iter().map(|r| r[i] * r[j]).sum();
                    let a2: f64 = affine.0.iter().map(|r| r[i] * r[i]).sum();
                    let b2: f64 = affine.0.iter().map(|r| r[j] * r[j]).sum();
                    ensure!(
                        dot.abs() <= a2.sqrt() * b2.sqrt() * 1.0e-5,
                        "Skewed GLB node matrices are not supported"
                    );
                }
            }
            return Ok(affine);
        }
        let t = node.translation.unwrap_or([0.0; 3]);
        let s = node.scale.unwrap_or([1.0; 3]);
        let mut q = node.rotation.unwrap_or([0.0, 0.0, 0.0, 1.0]);
        let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
        ensure!(
            norm.is_finite() && (norm - 1.0).abs() <= 1.0e-4,
            "GLB rotation quaternion must have unit length"
        );
        q.iter_mut().for_each(|v| *v /= norm);
        let [x, y, z, w] = q;
        let r = [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y - z * w),
                2.0 * (x * z + y * w),
            ],
            [
                2.0 * (x * y + z * w),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z - x * w),
            ],
            [
                2.0 * (x * z - y * w),
                2.0 * (y * z + x * w),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ];
        Self(std::array::from_fn(|i| {
            [r[i][0] * s[0], r[i][1] * s[1], r[i][2] * s[2], t[i]]
        }))
        .checked()
    }

    fn then(self, local: Self) -> Result<Self> {
        // Column-vector convention: world = parent * local.
        Self(std::array::from_fn(|i| {
            std::array::from_fn(|j| {
                (0..3).map(|k| self.0[i][k] * local.0[k][j]).sum::<f64>()
                    + if j == 3 { self.0[i][3] } else { 0.0 }
            })
        }))
        .checked()
    }

    fn det(self) -> f64 {
        let [[a, b, c, _], [d, e, f, _], [g, h, i, _]] = self.0;
        a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g)
    }

    fn position(self, p: [f64; 3]) -> Result<[f32; 3]> {
        let point = self
            .0
            .map(|r| r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3]);
        ensure!(
            point
                .iter()
                .all(|v| v.is_finite() && v.abs() <= f64::from(MAX_MESH_POSITION_ABS)),
            "Transformed GLB position must lie within ±100 units on every axis"
        );
        Ok(point.map(|v| v as f32))
    }
}

impl BufferView {
    fn check(&self, bin_len: usize) -> Result<()> {
        ensure!(
            self.buffer == 0,
            "GLB buffer view must use the single internal BIN buffer"
        );
        ensure!(
            self.byte_length > 0
                && self
                    .byte_offset
                    .checked_add(self.byte_length)
                    .is_some_and(|e| e <= bin_len),
            "GLB buffer view lies outside the declared BIN buffer"
        );
        ensure!(
            self.byte_stride
                .is_none_or(|s| (4..=252).contains(&s) && s % 4 == 0),
            "Invalid GLB byteStride (4..=252 and divisible by 4 required)"
        );
        ensure!(
            self.target
                .is_none_or(|t| t == INDEX_BUFFER || t == VERTEX_BUFFER),
            "Invalid GLB buffer view target"
        );
        ensure!(
            self.target != Some(INDEX_BUFFER) || self.byte_stride.is_none(),
            "GLB index buffer views must be tightly packed"
        );
        Ok(())
    }
}

struct Layout<'a> {
    accessor: &'a Accessor,
    view: &'a BufferView,
    bytes: &'a [u8],
    stride: usize,
    component_bytes: usize,
}

impl<'a> Layout<'a> {
    fn new(a: &'a Accessor, view: &'a BufferView, bin: &'a [u8]) -> Result<Self> {
        let component_bytes = match a.component_type {
            5120 | 5121 => 1,
            5122 | 5123 => 2,
            5125 | 5126 => 4,
            _ => bail!("Unsupported GLB accessor componentType"),
        };
        ensure!(
            !a.normalized || matches!(a.component_type, 5120..=5123),
            "Invalid GLB accessor normalized flag"
        );
        ensure!(
            (1..=MAX_INDICES).contains(&a.count),
            "GLB accessor count is outside supported bounds"
        );
        ensure!(
            a.kind != Element::Mat4 || a.component_type == 5126,
            "GLB MAT4 accessors must use f32"
        );
        let element_bytes = component_bytes * a.kind.count();
        let stride = view.byte_stride.unwrap_or(element_bytes);
        let start = view
            .byte_offset
            .checked_add(a.byte_offset)
            .context("GLB accessor offset overflow")?;
        ensure!(
            a.byte_offset % component_bytes == 0
                && start % component_bytes == 0
                && stride % component_bytes == 0
                && stride >= element_bytes,
            "GLB accessor has invalid alignment or stride"
        );
        let span = (a.count - 1)
            .checked_mul(stride)
            .and_then(|n| n.checked_add(element_bytes))
            .context("GLB accessor span overflow")?;
        ensure!(
            a.byte_offset
                .checked_add(span)
                .is_some_and(|e| e <= view.byte_length),
            "GLB accessor is outside its buffer view"
        );
        let end = start
            .checked_add(span)
            .context("GLB accessor end overflow")?;
        let bytes = bin
            .get(start..end)
            .context("GLB accessor is outside the BIN buffer")?;
        for bounds in [&a.min, &a.max].into_iter().flatten() {
            ensure!(
                bounds.len() == a.kind.count() && bounds.iter().all(|v| v.is_finite()),
                "Invalid GLB accessor min/max metadata"
            );
        }
        Ok(Self {
            accessor: a,
            view,
            bytes,
            stride,
            component_bytes,
        })
    }

    fn scalar(&self, row: usize, column: usize) -> Result<f64> {
        let from = row * self.stride + column * self.component_bytes;
        let raw = &self.bytes[from..from + self.component_bytes];
        let value = match self.accessor.component_type {
            5120 => f64::from(i8::from_le_bytes([raw[0]])),
            5121 => f64::from(raw[0]),
            5122 => f64::from(i16::from_le_bytes(raw.try_into()?)),
            5123 => f64::from(u16::from_le_bytes(raw.try_into()?)),
            5125 => f64::from(u32::from_le_bytes(raw.try_into()?)),
            5126 => f64::from(f32::from_le_bytes(raw.try_into()?)),
            _ => unreachable!("checked accessor layout"),
        };
        ensure!(value.is_finite(), "GLB accessor contains NaN or infinity");
        Ok(value)
    }

    fn extrema(&self, cancel: &AtomicBool, unit_uv: bool) -> Result<()> {
        let mut min = [f64::INFINITY; 16];
        let mut max = [f64::NEG_INFINITY; 16];
        for row in 0..self.accessor.count {
            if row % 128 == 0 {
                canceled(cancel)?;
            }
            for c in 0..self.accessor.kind.count() {
                let v = self.scalar(row, c)?;
                ensure!(
                    !unit_uv || (0.0..=1.0).contains(&v),
                    "Textured GLB TEXCOORD_0 must be within [0,1]"
                );
                min[c] = min[c].min(v);
                max[c] = max[c].max(v);
            }
        }
        for (declared, actual) in [(&self.accessor.min, min), (&self.accessor.max, max)] {
            if let Some(declared) = declared {
                ensure!(
                    declared.iter().zip(actual).all(|(&d, a)| {
                        if self.accessor.component_type == 5126 {
                            f64::from(d as f32) == a
                        } else {
                            d == a
                        }
                    }),
                    "GLB accessor min/max does not match the binary data"
                );
            }
        }
        Ok(())
    }

    fn vertex(&self) -> Result<()> {
        ensure!(
            self.view.target != Some(INDEX_BUFFER)
                && self.accessor.byte_offset % 4 == 0
                && self.stride % 4 == 0,
            "Invalid GLB vertex buffer target or four-byte accessor alignment"
        );
        Ok(())
    }
}

fn vertex_semantic(key: &str, a: &Accessor, rigged: bool) -> Result<()> {
    let valid = match key {
        "POSITION" => {
            a.kind == Element::Vec3
                && a.component_type == 5126
                && !a.normalized
                && a.min.is_some()
                && a.max.is_some()
        }
        "NORMAL" => a.kind == Element::Vec3 && a.component_type == 5126 && !a.normalized,
        "TANGENT" => a.kind == Element::Vec4 && a.component_type == 5126 && !a.normalized,
        "JOINTS_0" if rigged => {
            a.kind == Element::Vec4 && matches!(a.component_type, 5121 | 5123) && !a.normalized
        }
        "WEIGHTS_0" if rigged => {
            a.kind == Element::Vec4
                && match a.component_type {
                    5126 => !a.normalized,
                    5121 | 5123 => a.normalized,
                    _ => false,
                }
        }
        _ if rigged && (key.starts_with("JOINTS_") || key.starts_with("WEIGHTS_")) => {
            bail!("GLB skin supports only JOINTS_0 and WEIGHTS_0")
        }
        _ if key
            .strip_prefix("TEXCOORD_")
            .is_some_and(|suffix| matches!(suffix.as_bytes(), [b'0'..=b'7'])) =>
        {
            a.kind == Element::Vec2
                && match a.component_type {
                    5126 => !a.normalized,
                    5121 | 5123 => a.normalized,
                    _ => false,
                }
        }
        _ => {
            bail!("GLB vertex colors, skin weights and custom vertex attributes are not supported")
        }
    };
    ensure!(
        valid,
        "Invalid GLB {key} accessor (POSITION must have exact VEC3 f32 min/max)"
    );
    Ok(())
}

struct Model<'a> {
    doc: &'a Document,
    layouts: Vec<Layout<'a>>,
    colors: Vec<([u8; 3], bool)>,
    transforms: Vec<Affine>,
    textured: bool,
}

// A selected node is traversed exactly once; a repeated mesh node is a
// separate world-space instance. Within one node, primitives sharing a
// POSITION accessor keep one vertex copy and separate triangle materials.
fn bake_node(
    model: &Model<'_>,
    id: usize,
    parent: Affine,
    out: &mut SceneMesh,
    triangle_uv: &mut Vec<[[f32; 2]; 3]>,
    cancel: &AtomicBool,
) -> Result<()> {
    canceled(cancel)?;
    let node = &model.doc.nodes[id];
    let world = parent.then(model.transforms[id])?;
    if let Some(source_mesh) = node.mesh {
        let mut position_blocks = BTreeMap::new();
        for p in &model.doc.meshes[source_mesh].primitives {
            canceled(cancel)?;
            let pos_id = p.attributes["POSITION"];
            let positions = &model.layouts[pos_id];
            let base = if let Some(&base) = position_blocks.get(&pos_id) {
                base
            } else {
                let base = out.positions.len();
                ensure!(
                    base + positions.accessor.count <= MAX_MESH_VERTICES,
                    "GLB selected scene exceeds 4096 vertices after flattening"
                );
                for row in 0..positions.accessor.count {
                    if row % 128 == 0 {
                        canceled(cancel)?;
                    }
                    out.positions.push(world.position([
                        positions.scalar(row, 0)?,
                        positions.scalar(row, 1)?,
                        positions.scalar(row, 2)?,
                    ])?);
                }
                position_blocks.insert(pos_id, base);
                base
            };
            append_triangles(
                model,
                p,
                base,
                positions.accessor.count,
                world.det() < 0.0,
                out,
                triangle_uv,
                MAX_MESH_TRIANGLES,
                cancel,
            )?;
        }
    }
    for &child in &node.children {
        bake_node(model, child, world, out, triangle_uv, cancel)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn append_triangles(
    model: &Model<'_>,
    p: &Primitive,
    base: usize,
    vertex_count: usize,
    mirrored: bool,
    out: &mut SceneMesh,
    triangle_uv: &mut Vec<[[f32; 2]; 3]>,
    triangle_limit: usize,
    cancel: &AtomicBool,
) -> Result<()> {
    let index = p.indices.map(|i| &model.layouts[i]);
    let count = index.map_or(vertex_count, |x| x.accessor.count);
    ensure!(
        count > 0 && count % 3 == 0 && out.triangles.len() + count / 3 <= triangle_limit,
        "GLB mesh has incomplete triangles or exceeds {triangle_limit} triangles after flattening"
    );
    let (color, double_sided) = p.material.map_or(([255; 3], false), |m| model.colors[m]);
    let uv = model
        .textured
        .then(|| &model.layouts[p.attributes["TEXCOORD_0"]]);
    for i in (0..count).step_by(3) {
        if i % 96 == 0 {
            canceled(cancel)?;
        }
        let mut tri = [0; 3];
        for (j, point) in tri.iter_mut().enumerate() {
            let k = if let Some(indices) = index {
                let k = indices.scalar(i + j, 0)? as usize;
                ensure!(
                    k < vertex_count,
                    "GLB triangle index is outside the POSITION accessor"
                );
                match indices.accessor.component_type {
                    5121 => ensure!(
                        k < u8::MAX as usize,
                        "GLB index uses reserved restart marker"
                    ),
                    5123 => ensure!(
                        k < u16::MAX as usize,
                        "GLB index uses reserved restart marker"
                    ),
                    5125 => ensure!(
                        k < u32::MAX as usize,
                        "GLB index uses reserved restart marker"
                    ),
                    _ => unreachable!("checked unsigned index accessor"),
                }
                k
            } else {
                i + j
            };
            *point = (base + k) as u32;
        }
        if mirrored {
            tri.swap(1, 2);
        }
        if let Some(uv) = uv {
            let mut corners = [[0.0; 2]; 3];
            // Read in the final triangle winding, including any reflection
            // permutation. Indexing the local primitive preserves UV seams
            // when different primitives share the same POSITION accessor.
            for (coord, vertex) in corners.iter_mut().zip(tri) {
                let k = vertex as usize - base;
                *coord = [uv.scalar(k, 0)? as f32, uv.scalar(k, 1)? as f32];
            }
            triangle_uv.push(corners);
        }
        out.triangles.push(MeshTriangle {
            indices: tri,
            color,
            double_sided,
        });
    }
    Ok(())
}

fn validate_forest(doc: &Document) -> Result<Vec<Affine>> {
    let mut parents = vec![None; doc.nodes.len()];
    let mut transforms = Vec::with_capacity(doc.nodes.len());
    for (i, n) in doc.nodes.iter().enumerate() {
        ensure!(
            n.mesh.is_none_or(|m| m < doc.meshes.len()),
            "GLB node {i} references a missing mesh"
        );
        ensure!(
            n.children.len() <= doc.nodes.len(),
            "GLB node {i} has too many children"
        );
        for &idx in &n.children {
            let parent = parents
                .get_mut(idx)
                .context("GLB node references a missing child")?;
            ensure!(
                parent.replace(i).is_none(),
                "GLB node has duplicate or multiple parents"
            );
        }
        transforms.push(Affine::from_node(n).with_context(|| format!("GLB node {i} transform"))?);
    }
    let mut stack: Vec<_> = parents
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.is_none().then_some((i, 1)))
        .collect();
    let mut visited = 0;
    while let Some((i, depth)) = stack.pop() {
        ensure!(depth <= MAX_DEPTH, "GLB node hierarchy exceeds 64 levels");
        visited += 1;
        stack.extend(doc.nodes[i].children.iter().map(|&ch| (ch, depth + 1)));
    }
    ensure!(
        visited == doc.nodes.len(),
        "GLB node hierarchy contains a cycle"
    );
    for scene in &doc.scenes {
        ensure!(
            scene.nodes.len() <= doc.nodes.len(),
            "GLB scene has too many root nodes"
        );
        let mut seen = vec![false; doc.nodes.len()];
        for &i in &scene.nodes {
            let used = seen
                .get_mut(i)
                .context("GLB scene references a missing root node")?;
            ensure!(
                parents[i].is_none() && !*used,
                "GLB scene lists a non-root or duplicate node"
            );
            *used = true;
        }
    }
    Ok(transforms)
}

#[derive(Clone, Copy)]
enum ViewRole {
    Vertex,
    Index,
}

fn register_view(
    roles: &mut [Option<ViewRole>],
    first_accessor: &mut [Option<usize>],
    index: usize,
    layout: &Layout<'_>,
    role: ViewRole,
) -> Result<()> {
    let i = layout.accessor.buffer_view;
    let previous = roles[i].replace(role);
    ensure!(
        !matches!(
            (previous, role),
            (Some(ViewRole::Vertex), ViewRole::Index) | (Some(ViewRole::Index), ViewRole::Vertex)
        ),
        "GLB buffer view mixes index and vertex accessors"
    );
    if let (ViewRole::Vertex, Some(prev)) = (role, first_accessor[i].replace(index)) {
        ensure!(
            prev == index || layout.view.byte_stride.is_some(),
            "GLB shared vertex buffer view must declare byteStride"
        );
    }
    Ok(())
}

fn validate_primitives(
    doc: &Document,
    layouts: &[Layout<'_>],
    rigged: bool,
    textured: bool,
) -> Result<Vec<Option<ViewRole>>> {
    let mut roles = vec![None; doc.buffer_views.len()];
    let mut first_accessor = vec![None; roles.len()];
    for mesh in &doc.meshes {
        ensure!(!mesh.primitives.is_empty(), "GLB mesh has no primitives");
        for p in &mesh.primitives {
            ensure!(p.mode == 4, "GLB supports triangle lists (mode 4) only");
            ensure!(
                p.material.is_none_or(|m| m < doc.materials.len()),
                "GLB primitive references a missing material"
            );
            if textured {
                ensure!(
                    p.material == Some(0),
                    "Every textured GLB primitive must use material 0"
                );
                ensure!(
                    p.attributes.contains_key("TEXCOORD_0"),
                    "Textured GLB primitive is missing TEXCOORD_0"
                );
            }
            if rigged {
                ensure!(
                    p.attributes.contains_key("JOINTS_0") && p.attributes.contains_key("WEIGHTS_0"),
                    "GLB skin needs JOINTS_0 and WEIGHTS_0 on every primitive"
                );
            }
            let pos_id = *p
                .attributes
                .get("POSITION")
                .context("GLB triangle primitive is missing POSITION")?;
            let n = layouts
                .get(pos_id)
                .context("Missing GLB POSITION accessor")?
                .accessor
                .count;
            for (semantic, &id) in &p.attributes {
                let a = layouts.get(id).context("Missing GLB vertex accessor")?;
                if textured && semantic.starts_with("TEXCOORD_") {
                    ensure!(
                        semantic == "TEXCOORD_0"
                            && a.accessor.kind == Element::Vec2
                            && a.accessor.component_type == 5126
                            && !a.accessor.normalized,
                        "Textured GLB supports only unnormalized FLOAT VEC2 TEXCOORD_0"
                    );
                }
                vertex_semantic(semantic, a.accessor, rigged)?;
                a.vertex()?;
                ensure!(
                    a.accessor.count == n,
                    "GLB vertex attributes have inconsistent counts"
                );
                register_view(&mut roles, &mut first_accessor, id, a, ViewRole::Vertex)?;
            }
            // Core numbered attribute sets must start at zero without holes.
            let uv_count = p
                .attributes
                .keys()
                .filter(|k| k.starts_with("TEXCOORD_"))
                .count();
            for i in 0..uv_count {
                ensure!(
                    p.attributes.contains_key(&format!("TEXCOORD_{i}")),
                    "GLB TEXCOORD sets must start at zero and be consecutive"
                );
            }
            let count = if let Some(id) = p.indices {
                let a = layouts.get(id).context("Missing GLB indices accessor")?;
                ensure!(
                    a.accessor.kind == Element::Scalar
                        && !a.accessor.normalized
                        && matches!(a.accessor.component_type, 5121 | 5123 | 5125)
                        && a.view.byte_stride.is_none()
                        && a.view.target != Some(VERTEX_BUFFER),
                    "GLB indices require a packed unsigned SCALAR index accessor"
                );
                register_view(&mut roles, &mut first_accessor, id, a, ViewRole::Index)?;
                a.accessor.count
            } else {
                n
            };
            ensure!(
                count > 0 && count % 3 == 0,
                "GLB primitive has incomplete triangles"
            );
        }
    }
    Ok(roles)
}

fn decode(bytes: &[u8], cancel: &AtomicBool, full_scene: bool) -> Result<ImportedSceneGlb> {
    canceled(cancel)?;
    ensure!(
        bytes.get(..4) == Some(b"glTF") && u32_at(bytes, 4)? == 2,
        "Expected GLB v2 header"
    );
    ensure!(
        u32_at(bytes, 8)? as usize == bytes.len(),
        "GLB header byte length does not match the file"
    );
    let mut cursor = 12;
    let json = chunk(bytes, &mut cursor, 0x4E4F534A, MAX_JSON_BYTES)?;
    let bin = chunk(bytes, &mut cursor, 0x004E4942, MAX_GLB_BYTES as usize)?;
    ensure!(cursor == bytes.len(), "Unexpected extra GLB chunk");
    // Parse the single JSON object using serde's default depth limit. The
    // small chunk cap bounds allocation before the array count checks below.
    let doc: Document = serde_json::from_slice(json).context(
        "Malformed or unsupported GLB JSON (external files, extensions and morph targets are not supported)"
    )?;
    canceled(cancel)?;
    let rigged = doc.skins.is_some()
        || doc.animations.is_some()
        || doc.nodes.iter().any(|n| n.skin.is_some());
    ensure!(
        full_scene || !rigged,
        "GLB static importer: unknown field skin or animations; use scene GLB import for rigged assets"
    );
    let textured = doc.has_material_data();
    ensure!(
        full_scene || !textured,
        "GLB static importer: unknown field textures, images, samplers or baseColorTexture; use scene GLB import for embedded textures"
    );
    ensure!(
        rigged || doc.accessors.iter().all(|a| a.kind != Element::Mat4),
        "GLB MAT4 accessors are supported only for rigs"
    );
    ensure!(
        doc.asset.version == "2.0"
            && doc
                .asset
                .min_version
                .as_deref()
                .is_none_or(|v| matches!(v, "2.0" | "1.0")),
        "GLB asset version must be supported glTF 2.0"
    );
    ensure!(
        doc.buffers.len() == 1,
        "GLB must declare exactly one internal buffer"
    );
    let len = doc.buffers[0].byte_length;
    ensure!(
        len > 0 && len <= bin.len() && bin.len() - len <= 3 && bin[len..].iter().all(|&b| b == 0),
        "GLB declared buffer length or zero padding is invalid"
    );
    ensure!(
        !doc.scenes.is_empty() && doc.scenes.len() <= MAX_SCENES
            && !doc.nodes.is_empty() && doc.nodes.len() <= MAX_NODES
            && !doc.meshes.is_empty() && doc.meshes.len() <= MAX_MESHES
            && !doc.accessors.is_empty() && doc.accessors.len() <= MAX_ACCESSORS
            && !doc.buffer_views.is_empty() && doc.buffer_views.len() <= MAX_ACCESSORS
            && doc.materials.len() <= MAX_MATERIALS
            && doc.meshes.iter().map(|m| m.primitives.len()).sum::<usize>() <= MAX_PRIMITIVES,
        "GLB scene, node, primitive, material, accessor or buffer view counts exceed the supported profile"
    );
    let scene = match doc.scene {
        Some(i) => i,
        None if doc.scenes.len() == 1 => 0,
        None => bail!("GLB with multiple scenes must specify which scene to import"),
    };
    ensure!(
        scene < doc.scenes.len(),
        "GLB references a missing default scene"
    );
    let transforms = validate_forest(&doc)?;
    let colors = doc
        .materials
        .iter()
        .map(color)
        .collect::<Result<Vec<_>>>()?;
    let bin = &bin[..len];
    for v in &doc.buffer_views {
        v.check(len)?;
    }
    let layouts = doc
        .accessors
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let v = doc
                .buffer_views
                .get(a.buffer_view)
                .context("GLB accessor refers to a missing buffer view")?;
            Layout::new(a, v, bin).with_context(|| format!("GLB accessor {i}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let roles = validate_primitives(&doc, &layouts, rigged, textured)?;
    let mut uv_ids = BTreeSet::new();
    if textured {
        uv_ids.extend(
            doc.meshes
                .iter()
                .flat_map(|m| &m.primitives)
                .map(|p| p.attributes["TEXCOORD_0"]),
        );
    }
    for (i, a) in layouts.iter().enumerate() {
        a.extrema(cancel, uv_ids.contains(&i))
            .with_context(|| format!("GLB accessor {i}"))?;
    }
    let pixels = if textured {
        Some(decode_texture(doc.texture_png(bin)?, cancel)?)
    } else {
        None
    };
    // The local layouts borrow the parsed document, so bake through a small
    // reference view rather than introducing a self-referential owner.
    let model = Model {
        doc: &doc,
        layouts,
        colors,
        transforms,
        textured,
    };
    let mut triangle_uv = Vec::new();
    let (mesh, rig) = if rigged {
        let (mesh, rig) = bake_skin(&model, scene, &roles, &mut triangle_uv, cancel)?;
        (mesh, Some(rig))
    } else {
        let mut mesh = SceneMesh {
            positions: Vec::new(),
            triangles: Vec::new(),
        };
        for &root in &model.doc.scenes[scene].nodes {
            bake_node(
                &model,
                root,
                Affine::ID,
                &mut mesh,
                &mut triangle_uv,
                cancel,
            )?;
        }
        mesh.validate().context("Invalid flattened GLB mesh")?;
        (mesh, None)
    };
    let material = pixels.map(|p| SceneMaterial {
        base_color: Arc::new(SceneBaseColor {
            width: p.width,
            height: p.height,
            rgb: p.rgb,
            triangle_uv,
        }),
        gain_percent: 100,
    });
    if let Some(material) = &material {
        material
            .validate_for(&mesh)
            .context("Invalid imported GLB material")?;
    }
    canceled(cancel)?;
    Ok(ImportedSceneGlb {
        mesh,
        rig,
        material,
    })
}

const ID_MATRIX: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn unit_quaternion(mut xyzw: [f64; 4]) -> Result<[f32; 4]> {
    let len = xyzw.iter().map(|q| q * q).sum::<f64>().sqrt();
    ensure!(
        len.is_finite() && (len - 1.0).abs() <= 1.0e-4,
        "GLB rotation quaternion must have unit length"
    );
    xyzw.iter_mut().for_each(|q| *q /= len);
    Ok(xyzw.map(|q| q as f32))
}

// Read every selected node in authored preorder, with a direct original-id
// mapping. The old loader has already verified that scene roots are distinct
// and child edges form a bounded forest.
fn rig_nodes(
    model: &Model<'_>,
    scene: usize,
    cancel: &AtomicBool,
) -> Result<(Vec<RigNode>, Vec<Option<u16>>)> {
    let doc = model.doc;
    let mut nodes = Vec::new();
    let mut map = vec![None; doc.nodes.len()];
    let mut stack: Vec<_> = doc.scenes[scene]
        .nodes
        .iter()
        .rev()
        .map(|&i| (i, None))
        .collect();
    while let Some((id, parent)) = stack.pop() {
        canceled(cancel)?;
        ensure!(
            nodes.len() < MAX_RIG_NODES,
            "A rigged GLB supports at most 32 selected nodes"
        );
        let source = &doc.nodes[id];
        ensure!(
            model.transforms[id].det() > 0.0,
            "Reflected GLB rig nodes are not supported"
        );
        let bind = if let Some(matrix) = source.matrix {
            RigLocal::Matrix(matrix.map(|v| v as f32))
        } else {
            let translation = source.translation.unwrap_or([0.0; 3]).map(|v| v as f32);
            let scale = source.scale.unwrap_or([1.0; 3]).map(|v| v as f32);
            ensure!(
                scale.iter().all(|&v| v > 0.0),
                "GLB rig node scale must be positive"
            );
            let rotation_xyzw = unit_quaternion(source.rotation.unwrap_or([0.0, 0.0, 0.0, 1.0]))?;
            RigLocal::Trs {
                translation,
                rotation_xyzw,
                scale,
            }
        };
        let idx = nodes.len() as u16;
        nodes.push(RigNode { parent, bind });
        map[id] = Some(idx);
        stack.extend(source.children.iter().rev().map(|&i| (i, Some(idx))));
    }
    Ok((nodes, map))
}

fn descends_from(nodes: &[RigNode], mut node: u16, ancestor: u16) -> bool {
    loop {
        if node == ancestor {
            return true;
        }
        let Some(parent) = nodes[node as usize].parent else {
            return false;
        };
        node = parent;
    }
}

fn packed_rig_accessor<'a>(
    model: &'a Model<'_>,
    roles: &[Option<ViewRole>],
    id: usize,
    kind: Element,
) -> Result<&'a Layout<'a>> {
    let layout = model
        .layouts
        .get(id)
        .context("GLB rig references a missing accessor")?;
    let a = layout.accessor;
    ensure!(
        a.kind == kind && a.component_type == 5126 && !a.normalized
            && layout.view.byte_stride.is_none() && layout.view.target.is_none()
            && roles[a.buffer_view].is_none(),
        "GLB rig keys and inverse binds require tightly packed f32 accessors outside vertex/index views"
    );
    Ok(layout)
}

fn rig_joints(
    model: &Model<'_>,
    skin: &RawSkin,
    nodes: &[RigNode],
    node_map: &[Option<u16>],
    roles: &[Option<ViewRole>],
) -> Result<Vec<RigJoint>> {
    ensure!(
        (1..=MAX_RIG_JOINTS).contains(&skin.joints.len()),
        "GLB skin must select 1–16 distinct joints"
    );
    let mut joint_ids = Vec::with_capacity(skin.joints.len());
    for &source in &skin.joints {
        let id = node_map
            .get(source)
            .copied()
            .flatten()
            .context("GLB skin joint is not in the selected scene")?;
        ensure!(!joint_ids.contains(&id), "GLB skin has duplicate joints");
        joint_ids.push(id);
    }
    let root = match skin.skeleton {
        Some(id) => node_map
            .get(id)
            .copied()
            .flatten()
            .context("GLB skeleton root is not in the selected scene")?,
        None => {
            let mut cursor = joint_ids[0];
            while let Some(parent) = nodes[cursor as usize].parent {
                cursor = parent;
            }
            cursor
        }
    };
    ensure!(
        joint_ids.iter().all(|&j| descends_from(nodes, j, root)),
        "GLB joints do not share the selected skeleton root"
    );
    let inverse = skin
        .inverse_bind_matrices
        .map(|id| packed_rig_accessor(model, roles, id, Element::Mat4))
        .transpose()?;
    if let Some(layout) = inverse {
        ensure!(
            layout.accessor.count == joint_ids.len(),
            "GLB inverse-bind matrix count must equal the skin joint count"
        );
    }
    let mut joints = Vec::with_capacity(joint_ids.len());
    for (row, node) in joint_ids.into_iter().enumerate() {
        let mut inverse_bind = ID_MATRIX;
        if let Some(layout) = inverse {
            for (column, item) in inverse_bind.iter_mut().enumerate() {
                *item = layout.scalar(row, column)? as f32;
            }
            ensure!(
                [
                    inverse_bind[3],
                    inverse_bind[7],
                    inverse_bind[11],
                    inverse_bind[15]
                ] == [0.0, 0.0, 0.0, 1.0],
                "GLB inverse-bind matrix must be affine"
            );
            let m = Affine(std::array::from_fn(|r| {
                std::array::from_fn(|c| f64::from(inverse_bind[c * 4 + r]))
            }))
            .checked()?;
            ensure!(
                m.det() > 0.0,
                "Reflected GLB inverse-bind matrices are not supported"
            );
        }
        joints.push(RigJoint { node, inverse_bind });
    }
    Ok(joints)
}

fn rig_animation(
    model: &Model<'_>,
    animation: &RawAnimation,
    node_map: &[Option<u16>],
    joints: &[RigJoint],
    roles: &[Option<ViewRole>],
    cancel: &AtomicBool,
) -> Result<Vec<RigChannel>> {
    ensure!(
        (1..=MAX_RIG_CHANNELS).contains(&animation.channels.len())
            && (1..=MAX_RIG_CHANNELS).contains(&animation.samplers.len()),
        "GLB rig animation permits 1–48 channels and samplers"
    );
    let mut used = vec![false; animation.samplers.len()];
    let mut channels: Vec<RigChannel> = Vec::with_capacity(animation.channels.len());
    let mut total_keys = 0;
    for channel in &animation.channels {
        canceled(cancel)?;
        let node = node_map
            .get(channel.target.node)
            .copied()
            .flatten()
            .context("GLB animation target is not in the selected scene")?;
        ensure!(
            joints.iter().any(|j| j.node == node),
            "GLB animation can target only actual skin joints"
        );
        ensure!(
            model.doc.nodes[channel.target.node].matrix.is_none(),
            "GLB animation cannot target a matrix-authored joint; use TRS"
        );
        let (target, kind) = match channel.target.path {
            RawPath::Translation => (RigProperty::Translation, Element::Vec3),
            RawPath::Rotation => (RigProperty::Rotation, Element::Vec4),
            RawPath::Scale => (RigProperty::Scale, Element::Vec3),
        };
        ensure!(
            !channels
                .iter()
                .any(|ch| ch.node == node && ch.target == target),
            "GLB animation targets the same joint property twice"
        );
        let sampler = animation
            .samplers
            .get(channel.sampler)
            .context("GLB animation references a missing sampler")?;
        used[channel.sampler] = true;
        let interpolation = match sampler.interpolation {
            RawInterpolation::Linear => RigInterpolation::Linear,
            RawInterpolation::Step => RigInterpolation::Step,
        };
        let time = packed_rig_accessor(model, roles, sampler.input, Element::Scalar)?;
        let values = packed_rig_accessor(model, roles, sampler.output, kind)?;
        let count = time.accessor.count;
        ensure!(
            (1..=MAX_RIG_KEYS_PER_CHANNEL).contains(&count) && count == values.accessor.count,
            "GLB animation channel needs 1–96 timestamps and equally many values"
        );
        ensure!(
            time.accessor.min.is_some() && time.accessor.max.is_some(),
            "GLB animation timestamp accessor requires exact min/max"
        );
        total_keys += count;
        ensure!(
            total_keys <= MAX_RIG_KEYS,
            "GLB animation exceeds 1536 total keys"
        );
        let mut keys: Vec<RigKey> = Vec::with_capacity(count);
        for row in 0..count {
            let seconds = time.scalar(row, 0)?;
            ensure!(
                (0.0..=(f64::from(MAX_RIG_TIME_US) / 1_000_000.0)).contains(&seconds),
                "GLB animation timestamp is outside 0–60 seconds"
            );
            let time_us = (seconds * 1_000_000.0).round() as u32;
            ensure!(
                keys.last().is_none_or(|k| k.time_us < time_us),
                "GLB animation timestamps must increase in microseconds (no duplicate or coalescing keys)"
            );
            let xyz = [
                values.scalar(row, 0)?,
                values.scalar(row, 1)?,
                values.scalar(row, 2)?,
            ];
            let value = match channel.target.path {
                RawPath::Rotation => {
                    unit_quaternion([xyz[0], xyz[1], xyz[2], values.scalar(row, 3)?])?
                }
                RawPath::Scale | RawPath::Translation => {
                    let xyz = xyz.map(|v| v as f32);
                    ensure!(
                        !matches!(channel.target.path, RawPath::Scale)
                            || xyz.iter().all(|&v| v > 0.0),
                        "GLB animation scale must be positive"
                    );
                    [xyz[0], xyz[1], xyz[2], 0.0]
                }
            };
            keys.push(RigKey { time_us, value });
        }
        channels.push(RigChannel {
            node,
            target,
            interpolation,
            keys,
        });
    }
    ensure!(
        used.into_iter().all(|u| u),
        "GLB animation has an unused sampler"
    );
    Ok(channels)
}

fn skin_weights(
    joints: &Layout<'_>,
    weights: &Layout<'_>,
    row: usize,
    joint_count: usize,
) -> Result<RigInfluence> {
    let mut indices = [0u16; 4];
    let mut amounts = [0.0; 4];
    for i in 0..4 {
        let id = joints.scalar(row, i)? as usize;
        ensure!(
            id < joint_count,
            "GLB JOINTS_0 index is outside the skin joint array"
        );
        let weight = weights.scalar(row, i)?;
        ensure!(weight >= 0.0, "GLB skin has a negative weight");
        if weight > 0.0 {
            ensure!(
                !(0..i).any(|j| indices[j] == id as u16 && amounts[j] > 0.0),
                "GLB skin repeats a positive-weight joint slot"
            );
        }
        indices[i] = id as u16;
        amounts[i] = weight;
    }
    let sum: f64 = amounts.iter().sum();
    let normalized = match weights.accessor.component_type {
        5121 => sum == f64::from(u8::MAX),
        5123 => sum == f64::from(u16::MAX),
        5126 => amounts.iter().all(|&w| w <= 1.0) && (sum - 1.0).abs() <= 1.0e-5,
        _ => false,
    };
    ensure!(
        normalized,
        "GLB skin weights must sum to one (or exactly 255/65535 before normalization)"
    );
    Ok(RigInfluence {
        joints: indices,
        weights: amounts.map(|w| (w / sum) as f32),
    })
}

fn bake_skin(
    model: &Model<'_>,
    scene: usize,
    roles: &[Option<ViewRole>],
    triangle_uv: &mut Vec<[[f32; 2]; 3]>,
    cancel: &AtomicBool,
) -> Result<(SceneMesh, SceneRig)> {
    let doc = model.doc;
    let skins = doc.skins.as_deref().unwrap_or(&[]);
    let animations = doc.animations.as_deref().unwrap_or(&[]);
    ensure!(
        skins.len() == 1 && doc.meshes.len() == 1,
        "Rigged GLB requires exactly one skin and one mesh"
    );
    ensure!(
        animations.len() <= 1 && (doc.animations.is_none() || !animations.is_empty()),
        "Rigged GLB supports at most one nonempty animation"
    );
    let (nodes, node_map) = rig_nodes(model, scene, cancel)?;
    let mut selected_mesh = false;
    for (id, node) in doc.nodes.iter().enumerate() {
        match (node.mesh, node.skin) {
            (None, None) => {}
            (Some(0), Some(0)) if node_map[id].is_some() && !selected_mesh => selected_mesh = true,
            _ => bail!("Rigged GLB needs one selected mesh node with skin 0 and no additional mesh/skin nodes"),
        }
    }
    ensure!(selected_mesh, "No selected rigged GLB mesh node");
    let joints = rig_joints(model, &skins[0], &nodes, &node_map, roles)?;
    let animation = animations
        .first()
        .map(|a| rig_animation(model, a, &node_map, &joints, roles, cancel))
        .transpose()?
        .unwrap_or_default();
    let mut mesh = SceneMesh {
        positions: Vec::new(),
        triangles: Vec::new(),
    };
    let mut influences = Vec::new();
    let mut blocks = BTreeMap::new();
    for primitive in &doc.meshes[0].primitives {
        canceled(cancel)?;
        let key = (
            primitive.attributes["POSITION"],
            primitive.attributes["JOINTS_0"],
            primitive.attributes["WEIGHTS_0"],
        );
        let positions = &model.layouts[key.0];
        let count = positions.accessor.count;
        let base = if let Some(&base) = blocks.get(&key) {
            base
        } else {
            let base = mesh.positions.len();
            ensure!(
                base + count <= MAX_RIG_VERTICES,
                "Rigged GLB exceeds 1024 vertices"
            );
            let joint_layout = &model.layouts[key.1];
            let weight_layout = &model.layouts[key.2];
            for i in 0..count {
                if i % 64 == 0 {
                    canceled(cancel)?;
                }
                let p = [
                    positions.scalar(i, 0)?,
                    positions.scalar(i, 1)?,
                    positions.scalar(i, 2)?,
                ];
                // glTF omits the mesh node's transform from this formula.
                // Keep raw local coordinates. Ancestors are used by joints.
                mesh.positions.push(Affine::ID.position(p)?);
                influences.push(
                    skin_weights(joint_layout, weight_layout, i, joints.len())
                        .with_context(|| format!("GLB skin vertex {}", base + i))?,
                );
            }
            blocks.insert(key, base);
            base
        };
        append_triangles(
            model,
            primitive,
            base,
            count,
            false,
            &mut mesh,
            triangle_uv,
            MAX_RIG_TRIANGLES,
            cancel,
        )?;
    }
    let rig = SceneRig {
        nodes,
        joints,
        influences,
        animation,
        motion_amount: 1.0,
    };
    rig.validate(&mesh).context("Invalid imported GLB skin")?;
    canceled(cancel)?;
    Ok((mesh, rig))
}
