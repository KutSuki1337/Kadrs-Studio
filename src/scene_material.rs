//! Embedded, path-free base-color payloads for existing SceneMesh assets.
//! RGB is tightly packed top-down sRGB8, with per-face corner UVs. Rendering
//! and import use the same validated immutable payload, without external URIs.

use crate::scene_mesh::{SceneMesh, SceneMeshId, MAX_MESH_TRIANGLES};
use anyhow::{ensure, Context, Result};
use serde::de::{Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

pub const MAX_MATERIAL_DIM: u16 = 256;
pub const MAX_MATERIAL_RGB_BYTES: usize = MAX_MATERIAL_DIM as usize * MAX_MATERIAL_DIM as usize * 3;
pub const MAX_SCENE_MATERIALS: usize = 2;
pub const MAX_SCENE_MATERIAL_RGB_BYTES: usize = MAX_SCENE_MATERIALS * MAX_MATERIAL_RGB_BYTES;
pub const MAX_PROJECT_MATERIALS: usize = 4;
pub const MAX_PROJECT_MATERIAL_RGB_BYTES: usize = MAX_PROJECT_MATERIALS * MAX_MATERIAL_RGB_BYTES;
pub const MAX_MATERIAL_GAIN_PERCENT: u16 = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct SceneMaterial {
    pub base_color: Arc<SceneBaseColor>,
    pub gain_percent: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SceneBaseColor {
    pub width: u16,
    pub height: u16,
    /// Top-down packed sRGB bytes, exactly width*height*3.
    pub rgb: Vec<u8>,
    /// One ordered UV triplet for each mesh triangle's three corners.
    pub triangle_uv: Vec<[[f32; 2]; 3]>,
}

impl SceneMaterial {
    fn validate_storage(&self) -> Result<()> {
        ensure!(
            self.gain_percent <= MAX_MATERIAL_GAIN_PERCENT,
            "Material gain must be 0–{MAX_MATERIAL_GAIN_PERCENT}%"
        );
        self.base_color.validate_storage()
    }

    pub fn validate_for(&self, mesh: &SceneMesh) -> Result<()> {
        self.validate_storage()?;
        ensure!(
            self.base_color.triangle_uv.len() == mesh.triangles.len(),
            "Material needs exactly one UV triplet per mesh triangle"
        );
        Ok(())
    }
}

impl SceneBaseColor {
    fn validate_storage(&self) -> Result<()> {
        ensure!(
            (1..=MAX_MATERIAL_DIM).contains(&self.width)
                && (1..=MAX_MATERIAL_DIM).contains(&self.height),
            "Scene material dimensions must each be 1–{MAX_MATERIAL_DIM}"
        );
        let expected = usize::from(self.width) * usize::from(self.height) * 3;
        ensure!(
            self.rgb.len() == expected,
            "Scene material RGB must contain exactly {expected} bytes"
        );
        ensure!(
            (1..=MAX_MESH_TRIANGLES).contains(&self.triangle_uv.len()),
            "Scene material needs 1–{MAX_MESH_TRIANGLES} UV triplets"
        );
        ensure!(
            self.triangle_uv
                .iter()
                .flatten()
                .flatten()
                .all(|v| (0.0..=1.0).contains(v)),
            "Scene material UVs must be finite and in [0,1]"
        );
        Ok(())
    }
}

impl Serialize for SceneMaterial {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error as _, SerializeStruct};
        // The base color's Serialize also validates the immutable payload.
        if self.gain_percent > MAX_MATERIAL_GAIN_PERCENT {
            return Err(S::Error::custom("Material gain must be 0–200%"));
        }
        let mut s = serializer.serialize_struct("SceneMaterial", 2)?;
        s.serialize_field("base_color", &self.base_color)?;
        s.serialize_field("gain_percent", &self.gain_percent)?;
        s.end()
    }
}

impl Serialize for SceneBaseColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error as _, SerializeStruct};
        self.validate_storage().map_err(S::Error::custom)?;
        let mut s = serializer.serialize_struct("SceneBaseColor", 4)?;
        s.serialize_field("width", &self.width)?;
        s.serialize_field("height", &self.height)?;
        s.serialize_field("rgb", &RgbText(&self.rgb))?;
        s.serialize_field("triangle_uv", &self.triangle_uv)?;
        s.end()
    }
}

struct RgbText<'a>(&'a [u8]);

impl Serialize for RgbText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut hex = String::with_capacity(self.0.len() * 2);
        for &byte in self.0 {
            hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
            hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
        }
        serializer.serialize_str(&hex)
    }
}

impl<'de> Deserialize<'de> for SceneMaterial {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Read {
            base_color: Arc<SceneBaseColor>,
            gain_percent: u16,
        }
        let Read {
            base_color,
            gain_percent,
        } = Read::deserialize(d)?;
        if gain_percent > MAX_MATERIAL_GAIN_PERCENT {
            return Err(D::Error::custom("Material gain must be 0–200%"));
        }
        Ok(Self {
            base_color,
            gain_percent,
        })
    }
}

impl<'de> Deserialize<'de> for SceneBaseColor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Read {
            width: u16,
            height: u16,
            #[serde(deserialize_with = "read_rgb")]
            rgb: Vec<u8>,
            #[serde(deserialize_with = "read_uv")]
            triangle_uv: Vec<[[f32; 2]; 3]>,
        }
        let Read {
            width,
            height,
            rgb,
            triangle_uv,
        } = Read::deserialize(d)?;
        let result = Self {
            width,
            height,
            rgb,
            triangle_uv,
        };
        result.validate_storage().map_err(D::Error::custom)?;
        Ok(result)
    }
}

fn read_rgb<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    struct Hex;
    impl<'de> Visitor<'de> for Hex {
        type Value = Vec<u8>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a lowercase hexadecimal RGB string of at most {} characters",
                MAX_MATERIAL_RGB_BYTES * 2
            )
        }
        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
            if text.is_empty() || text.len() % 2 != 0 || text.len() > MAX_MATERIAL_RGB_BYTES * 2 {
                return Err(E::invalid_length(text.len(), &self));
            }
            fn nibble(c: u8) -> Option<u8> {
                match c {
                    b'0'..=b'9' => Some(c - b'0'),
                    b'a'..=b'f' => Some(c - b'a' + 10),
                    _ => None,
                }
            }
            let mut result = Vec::with_capacity(text.len() / 2);
            for pair in text.as_bytes().chunks_exact(2) {
                let hi = nibble(pair[0]).ok_or_else(|| E::custom("Invalid lowercase RGB hex"))?;
                let lo = nibble(pair[1]).ok_or_else(|| E::custom("Invalid lowercase RGB hex"))?;
                result.push((hi << 4) | lo);
            }
            Ok(result)
        }
    }
    d.deserialize_str(Hex)
}

fn read_uv<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<[[f32; 2]; 3]>, D::Error> {
    struct Uv;
    impl<'de> Visitor<'de> for Uv {
        type Value = Vec<[[f32; 2]; 3]>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {MAX_MESH_TRIANGLES} triangle UV triplets")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            let hinted = a.size_hint().unwrap_or(0);
            if hinted > MAX_MESH_TRIANGLES {
                return Err(A::Error::invalid_length(hinted, &self));
            }
            let mut uv = Vec::with_capacity(hinted);
            for _ in 0..MAX_MESH_TRIANGLES {
                match a.next_element::<[[f64; 2]; 3]>()? {
                    Some(face) => {
                        // Reject out-of-range authored numbers before a
                        // narrowing cast can round them back onto an edge.
                        if !face.iter().flatten().all(|v| (0.0..=1.0).contains(v)) {
                            return Err(A::Error::custom(
                                "Scene material UVs must be finite and in [0,1]",
                            ));
                        }
                        uv.push(face.map(|corner| corner.map(|v| v as f32)));
                    }
                    None => return Ok(uv),
                }
            }
            if a.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::invalid_length(MAX_MESH_TRIANGLES + 1, &self));
            }
            Ok(uv)
        }
    }
    d.deserialize_seq(Uv)
}

pub(crate) fn deserialize_materials<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<SceneMeshId, Arc<SceneMaterial>>, D::Error> {
    struct Materials;
    impl<'de> Visitor<'de> for Materials {
        type Value = BTreeMap<SceneMeshId, Arc<SceneMaterial>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "up to {MAX_SCENE_MATERIALS} distinct scene mesh materials"
            )
        }
        fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            if a.size_hint()
                .is_some_and(|count| count > MAX_SCENE_MATERIALS)
            {
                return Err(A::Error::custom("Too many scene materials"));
            }
            let mut result = BTreeMap::new();
            let mut bytes = 0;
            while let Some(id) = a.next_key::<SceneMeshId>()? {
                if result.len() >= MAX_SCENE_MATERIALS {
                    return Err(A::Error::custom("Too many scene materials"));
                }
                if id.0 == 0 || result.contains_key(&id) {
                    return Err(A::Error::custom("Duplicate or zero scene mesh material ID"));
                }
                let material: Arc<SceneMaterial> = a.next_value()?;
                bytes += material.base_color.rgb.len();
                if bytes > MAX_SCENE_MATERIAL_RGB_BYTES {
                    return Err(A::Error::custom("Scene material RGB byte budget exceeded"));
                }
                result.insert(id, material);
            }
            Ok(result)
        }
    }
    d.deserialize_map(Materials)
}

pub(crate) fn serialize_materials<S: Serializer>(
    materials: &MaterialMap,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    check_scene_material_budget(materials, None).map_err(S::Error::custom)?;
    materials.serialize(serializer)
}

pub(crate) type MaterialMap = BTreeMap<SceneMeshId, Arc<SceneMaterial>>;

pub(crate) fn check_scene_material_budget(
    materials: &MaterialMap,
    extra: Option<&SceneMaterial>,
) -> Result<usize> {
    ensure!(
        materials.len() <= MAX_SCENE_MATERIALS - usize::from(extra.is_some()),
        "At most {MAX_SCENE_MATERIALS} mesh materials are supported per scene"
    );
    let mut bytes = 0usize;
    for material in materials.values().map(Arc::as_ref).chain(extra) {
        bytes = bytes
            .checked_add(material.base_color.rgb.len())
            .context("Scene material RGB size overflow")?;
        ensure!(
            bytes <= MAX_SCENE_MATERIAL_RGB_BYTES,
            "Scene material RGB byte budget exceeded ({MAX_SCENE_MATERIAL_RGB_BYTES})"
        );
    }
    Ok(bytes)
}

#[derive(Default)]
pub(crate) struct ProjectMaterialBudget {
    count: usize,
    bytes: usize,
}

impl ProjectMaterialBudget {
    pub(crate) fn account(&mut self, materials: &MaterialMap) -> Result<()> {
        let bytes = check_scene_material_budget(materials, None)?;
        let count = self.count + materials.len();
        let bytes = self.bytes + bytes;
        ensure!(
            count <= MAX_PROJECT_MATERIALS && bytes <= MAX_PROJECT_MATERIAL_RGB_BYTES,
            "Project exceeds the mesh material budget ({MAX_PROJECT_MATERIALS} assets / {MAX_PROJECT_MATERIAL_RGB_BYTES} RGB bytes)"
        );
        self.count = count;
        self.bytes = bytes;
        Ok(())
    }
}
