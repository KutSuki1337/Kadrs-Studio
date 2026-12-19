//! Original, editable offline Transition Lab starting points.
//! This registry builds the same bounded typed graph the editor saves/renders;
//! it supplies no media, shader code, new node kinds or project wire fields.
//! Provenance: docs/requirements/TRANSITION_ORIGINAL_CATALOG_PROVENANCE.ru.md.

use crate::foundation::graph::{
    GraphEase, GraphNode, GraphNodeKind, NodeId, PortRef, PublishedField, PublishedParameter,
    RevealShape, TransitionGraph, TransitionPreset, GRAPH_VERSION, PARAMETRIC_PRESET_VERSION,
};
use anyhow::Result;

const SOURCE_A: NodeId = NodeId(1);
const SOURCE_B: NodeId = NodeId(2);
const PROGRESS: NodeId = NodeId(3);
const CROSSFADE: NodeId = NodeId(4);
pub const FEATHER_NODE: NodeId = NodeId(5);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransitionCatalogEntry {
    pub id: &'static str,
    pub title_ru: &'static str,
    pub title_en: &'static str,
    pub detail_ru: &'static str,
    pub detail_en: &'static str,
    shape: RevealShape,
    ease: GraphEase,
    feather: f32,
}

impl TransitionCatalogEntry {
    /// Instantiate a fresh graph with one published editable scalar.
    /// The saved name is stable regardless of the application's language.
    pub fn preset(&self) -> Result<TransitionPreset> {
        let result = TransitionPreset {
            version: PARAMETRIC_PRESET_VERSION,
            name: self.title_en.to_owned(),
            graph: TransitionGraph {
                version: GRAPH_VERSION,
                nodes: vec![
                    GraphNode {
                        id: SOURCE_A,
                        kind: GraphNodeKind::SourceA,
                    },
                    GraphNode {
                        id: SOURCE_B,
                        kind: GraphNodeKind::SourceB,
                    },
                    GraphNode {
                        id: PROGRESS,
                        kind: GraphNodeKind::Progress { ease: self.ease },
                    },
                    GraphNode {
                        id: CROSSFADE,
                        kind: GraphNodeKind::Crossfade {
                            a: PortRef::rgba(SOURCE_A),
                            b: PortRef::rgba(SOURCE_B),
                            weight: PortRef::weight(FEATHER_NODE),
                        },
                    },
                    GraphNode {
                        id: FEATHER_NODE,
                        kind: GraphNodeKind::Reveal {
                            progress: PortRef::weight(PROGRESS),
                            shape: self.shape,
                            feather: self.feather,
                        },
                    },
                ],
                output: PortRef::rgba(CROSSFADE),
            },
            published: vec![PublishedParameter {
                node: FEATHER_NODE,
                field: PublishedField::RevealFeather,
                label: "Feather".to_owned(),
            }],
            animation: None,
            outgoing_hold: None,
        };
        result.validate()?;
        Ok(result)
    }

    /// Edit only the stable published Feather on a copy. The existing graph
    /// setter validates its finite range and the actual updated graph budget.
    pub fn edited(&self, feather: f32) -> Result<TransitionPreset> {
        let mut result = self.preset()?;
        result.set_published_value(FEATHER_NODE, PublishedField::RevealFeather, feather)?;
        Ok(result)
    }
}

/// Stable UI order. These IDs are lookup keys, not serialized effects: an
/// applied transition contains a full typed graph and its authored scalar.
pub const CATALOG: &[TransitionCatalogEntry] = &[
    TransitionCatalogEntry {
        id: "ember-rise",
        title_ru: "Подъём жара",
        title_en: "Ember Rise",
        detail_ru: "Следующий клип раскрывается снизу вверх, с плавным разгоном и замедлением.",
        detail_en: "Reveals the next clip from bottom to top, easing into and out of the sweep.",
        shape: RevealShape::BottomToTop,
        ease: GraphEase::Smooth,
        feather: 0.095,
    },
    TransitionCatalogEntry {
        id: "edge-return",
        title_ru: "Обратный край",
        title_en: "Edge Return",
        detail_ru: "Следующий клип входит справа налево с постоянной скоростью и мягким краем.",
        detail_en: "Brings in the next clip from right to left at a steady pace with a soft edge.",
        shape: RevealShape::RightToLeft,
        ease: GraphEase::Linear,
        feather: 0.140,
    },
    TransitionCatalogEntry {
        id: "facet-cross",
        title_ru: "Диагональная грань",
        title_en: "Facet Cross",
        detail_ru: "Плавный переход из верхнего левого угла в нижний правый; узкая мягкая граница.",
        detail_en: "Eases from the upper-left to the lower-right corner with a narrow soft boundary.",
        shape: RevealShape::Diagonal,
        ease: GraphEase::Smooth,
        feather: 0.055,
    },
    TransitionCatalogEntry {
        id: "pulse-aperture",
        title_ru: "Импульс диафрагмы",
        title_en: "Pulse Aperture",
        detail_ru: "Следующий клип раскрывается из центра с постоянной скоростью и широкой мягкой границей.",
        detail_en: "Opens outward from the center at a steady pace with a broad soft boundary.",
        shape: RevealShape::Radial,
        ease: GraphEase::Linear,
        feather: 0.195,
    },
];

pub fn get(id: &str) -> Option<&'static TransitionCatalogEntry> {
    CATALOG.iter().find(|entry| entry.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog_assets::Sha256,
        foundation::graph::{OutputPort, PublishedCurveKey},
    };
    use std::{collections::BTreeSet, fs};

    fn update_port(hash: &mut Sha256, port: PortRef) {
        hash.update(&port.node.0.to_le_bytes());
        hash.update(&[match port.port {
            OutputPort::Rgba => 0,
            OutputPort::Weight => 1,
        }]);
    }

    fn recipe_sha(preset: &TransitionPreset) -> String {
        assert!(preset.animation.is_none());
        let mut hash = Sha256::new();
        hash.update(b"kadrs.transition.catalog.recipe.v1\0");
        hash.update(&preset.version.to_le_bytes());
        hash.update(&preset.graph.version.to_le_bytes());
        hash.update(&(preset.graph.nodes.len() as u16).to_le_bytes());
        let mut nodes: Vec<_> = preset.graph.nodes.iter().collect();
        nodes.sort_unstable_by_key(|node| node.id);
        for node in nodes {
            hash.update(&node.id.0.to_le_bytes());
            match node.kind {
                GraphNodeKind::SourceA => hash.update(&[0]),
                GraphNodeKind::SourceB => hash.update(&[1]),
                GraphNodeKind::Progress { ease } => {
                    hash.update(&[2, if ease == GraphEase::Linear { 0 } else { 1 }])
                }
                GraphNodeKind::Crossfade { a, b, weight } => {
                    hash.update(&[3]);
                    for port in [a, b, weight] {
                        update_port(&mut hash, port);
                    }
                }
                GraphNodeKind::Reveal {
                    progress,
                    shape,
                    feather,
                } => {
                    hash.update(&[4]);
                    update_port(&mut hash, progress);
                    hash.update(&[match shape {
                        RevealShape::LeftToRight => 0,
                        RevealShape::RightToLeft => 1,
                        RevealShape::TopToBottom => 2,
                        RevealShape::BottomToTop => 3,
                        RevealShape::Diagonal => 4,
                        RevealShape::Radial => 5,
                    }]);
                    hash.update(&feather.to_bits().to_le_bytes());
                }
                GraphNodeKind::Constant { .. } | GraphNodeKind::WeightCombine { .. } => {
                    panic!("not an original catalog node")
                }
            }
        }
        update_port(&mut hash, preset.graph.output);
        hash.update(&(preset.published.len() as u16).to_le_bytes());
        for alias in &preset.published {
            assert_eq!(alias.field, PublishedField::RevealFeather);
            hash.update(&alias.node.0.to_le_bytes());
            hash.update(&[0, u8::try_from(alias.label.len()).unwrap()]);
            hash.update(alias.label.as_bytes());
        }
        hash.finish_hex()
    }

    #[test]
    fn real_typed_roots_and_defaults_match_documented_original_recipe_hashes() -> Result<()> {
        let provenance =
            include_str!("../docs/requirements/TRANSITION_ORIGINAL_CATALOG_PROVENANCE.ru.md");
        let expected = [
            (
                "ember-rise",
                RevealShape::BottomToTop,
                GraphEase::Smooth,
                0.095,
            ),
            (
                "edge-return",
                RevealShape::RightToLeft,
                GraphEase::Linear,
                0.140,
            ),
            (
                "facet-cross",
                RevealShape::Diagonal,
                GraphEase::Smooth,
                0.055,
            ),
            (
                "pulse-aperture",
                RevealShape::Radial,
                GraphEase::Linear,
                0.195,
            ),
        ];
        assert_eq!(CATALOG.len(), expected.len());
        let mut unique = BTreeSet::new();
        for (entry, (id, shape, ease, feather)) in CATALOG.iter().zip(expected) {
            assert_eq!(entry.id, id);
            assert_eq!(get(id), Some(entry));
            for name in [
                entry.title_ru,
                entry.title_en,
                entry.detail_ru,
                entry.detail_en,
            ] {
                assert!(!name.trim().is_empty());
            }
            let preset = entry.preset()?;
            assert_eq!(preset.name, entry.title_en);
            assert_eq!(preset.version, 2);
            assert_eq!(preset.graph.version, 2);
            assert!(preset.animation.is_none());
            assert_eq!(preset.graph.output, PortRef::rgba(NodeId(4)));
            let kinds = preset
                .graph
                .nodes
                .iter()
                .map(|n| (n.id, n.kind))
                .collect::<Vec<_>>();
            assert_eq!(
                kinds,
                [
                    (NodeId(1), GraphNodeKind::SourceA),
                    (NodeId(2), GraphNodeKind::SourceB),
                    (NodeId(3), GraphNodeKind::Progress { ease }),
                    (
                        NodeId(4),
                        GraphNodeKind::Crossfade {
                            a: PortRef::rgba(NodeId(1)),
                            b: PortRef::rgba(NodeId(2)),
                            weight: PortRef::weight(NodeId(5)),
                        }
                    ),
                    (
                        NodeId(5),
                        GraphNodeKind::Reveal {
                            progress: PortRef::weight(NodeId(3)),
                            shape,
                            feather,
                        }
                    ),
                ]
            );
            assert_eq!(
                preset.published.as_slice(),
                &[PublishedParameter {
                    node: FEATHER_NODE,
                    field: PublishedField::RevealFeather,
                    label: "Feather".into(),
                }]
            );
            assert_eq!(
                preset.published_value(FEATHER_NODE, PublishedField::RevealFeather),
                Some(feather)
            );
            assert_ne!(preset.graph, TransitionPreset::sweep().graph);
            assert_ne!(preset.graph, TransitionPreset::iris().graph);
            let sha = recipe_sha(&preset);
            let header = format!("| `{id}` |");
            let documented = provenance
                .lines()
                .find(|line| line.starts_with(&header))
                .and_then(|line| line.split('|').nth(2))
                .map(str::trim)
                .expect("every original has one documented hash");
            assert_eq!(documented, format!("`{sha}`"));
            assert!(unique.insert(sha));
        }
        for unknown in ["", "Ember Rise", "ember_rise", "ember-rise ", "iris"] {
            assert!(get(unknown).is_none(), "{unknown}");
        }
        Ok(())
    }

    #[test]
    fn edits_change_one_real_node_and_reject_invalid_scalars_without_mutating_catalog() -> Result<()>
    {
        for entry in CATALOG {
            let baseline = entry.preset()?;
            for value in [0.0, 0.02, 0.24, 0.25] {
                let edited = entry.edited(value)?;
                let mut expected = baseline.clone();
                let GraphNodeKind::Reveal { feather, .. } = &mut expected.graph.nodes[4].kind
                else {
                    panic!("catalog Reveal missing");
                };
                *feather = value;
                assert_eq!(edited, expected);
                assert_ne!(recipe_sha(&edited), recipe_sha(&baseline));
            }
            for value in [
                f32::NAN,
                f32::INFINITY,
                f32::NEG_INFINITY,
                -0.001,
                f32::from_bits(0.25_f32.to_bits() + 1),
                1.0,
            ] {
                assert!(entry.edited(value).is_err(), "{} / {value}", entry.id);
            }
            assert_eq!(entry.preset()?, baseline);
        }
        Ok(())
    }

    // Algebraically independent oracle. It computes a pixel-center
    // distance, then maps that distance through the soft front's two
    // endpoints instead of calling graph or renderer helpers.
    fn expected(id: &str, x: u32, y: u32, raw: f64, feather: f32) -> f64 {
        if raw == 0.0 || raw == 1.0 {
            return raw;
        }
        let u = f64::from(2 * x + 1) / 26.0;
        let v = f64::from(2 * y + 1) / 22.0;
        let (distance, smooth_clock) = match id {
            "ember-rise" => (1.0 - v, true),
            "edge-return" => (1.0 - u, false),
            "facet-cross" => ((u + v) / 2.0, true),
            "pulse-aperture" => (
                (2.0 * ((u - 0.5).powi(2) + (v - 0.5).powi(2))).sqrt(),
                false,
            ),
            _ => panic!("unknown oracle recipe"),
        };
        let p = if smooth_clock {
            raw * raw + 2.0 * (1.0 - raw) * raw * raw
        } else {
            raw
        };
        let feather = f64::from(feather);
        if feather == 0.0 {
            return f64::from(u8::from(distance <= p));
        }
        let fully_b = p - 2.0 * (1.0 - p) * feather;
        let fully_a = p + 2.0 * p * feather;
        let t = ((fully_a - distance) / (fully_a - fully_b)).clamp(0.0, 1.0);
        t * t + 2.0 * (1.0 - t) * t * t
    }

    #[test]
    fn independent_geometry_oracle_on_24_60_120_sampled_seams() -> Result<()> {
        let mut shapes_at_half = Vec::new();
        for entry in CATALOG {
            let raw = entry.preset()?;
            let base = raw.graph.compile()?;
            let hard = entry.edited(0.0)?.graph.compile()?;
            let broad = entry.edited(0.25)?.graph.compile()?;
            let default = raw
                .published_value(FEATHER_NODE, PublishedField::RevealFeather)
                .unwrap();
            let mut changed = 0;
            let mut half = Vec::new();
            for y in 0..11 {
                for x in 0..13 {
                    half.push(base.weight_at(13, 11, x, y, 0.5)?.to_bits());
                }
            }
            assert!(!shapes_at_half.contains(&half));
            shapes_at_half.push(half);
            for fps in [24, 60, 120] {
                let frames = fps / 2; // One fixed 500 ms seam.
                for frame in [0, 1, frames / 3, frames / 2, frames - 1, frames] {
                    let p = f64::from(frame) / f64::from(frames);
                    for y in 0..11 {
                        for x in 0..13 {
                            let base_value = base.weight_at(13, 11, x, y, p)?;
                            for (graph, actual_f) in [(&base, default), (&broad, 0.25)] {
                                let measured = graph.weight_at(13, 11, x, y, p)?;
                                let want = expected(entry.id, x, y, p, actual_f);
                                assert!(
                                    (measured - want).abs() < 2e-13,
                                    "{} {fps} {frame}/{frames} {x}/{y}: {measured} vs {want}",
                                    entry.id
                                );
                            }
                            changed += u32::from(
                                (base_value - broad.weight_at(13, 11, x, y, p)?).abs() > 0.02,
                            );
                        }
                    }
                }
            }
            assert!(
                changed >= 8,
                "published control should change a real interior band"
            );

            // Whole RGBA evaluator through its real frame entry point with a
            // genuinely sharp edge. The prime fraction avoids threshold ties.
            let a: Vec<_> = (0..(13 * 11 * 4)).map(|i| (i * 31 % 251) as u8).collect();
            let b: Vec<_> = (0..(13 * 11 * 4)).map(|i| (i * 17 % 251) as u8).collect();
            let progress = 7.0 / 17.0;
            let picture = hard.render_frame(13, 11, progress, &a, &b)?;
            for (i, pixel) in picture.chunks_exact(4).enumerate() {
                let wants_b =
                    expected(entry.id, i as u32 % 13, i as u32 / 13, progress, 0.0) == 1.0;
                let input = if wants_b { &b } else { &a };
                assert_eq!(pixel, &input[i * 4..i * 4 + 4]);
            }
        }
        Ok(())
    }

    #[test]
    fn actual_ktransition_writer_preserves_existing_envelopes_and_full_catalog_graph() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let legacy = dir.path().join("existing-iris.ktransition");
        let iris = TransitionPreset::iris();
        iris.save_new(&legacy)?;
        assert_eq!(TransitionPreset::load(&legacy)?, iris);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&legacy)?)?["version"],
            1
        );

        for entry in CATALOG {
            let track = entry.edited(0.213)?;
            let path = dir.path().join(format!("{}.ktransition", entry.id));
            track.save_new(&path)?;
            let bytes = fs::read(&path)?;
            let wire: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(wire.as_object().unwrap().len(), 4);
            assert_eq!(wire["version"], 2);
            assert_eq!(wire["published"][0]["node"], 5);
            assert_eq!(wire["published"][0]["field"], "reveal_feather");
            assert!(wire.get("animation").is_none());
            assert!(wire.get("recipe_id").is_none());
            assert_eq!(TransitionPreset::load(&path)?, track);
            assert!(entry.preset()?.save_new(&path).is_err());
            assert_eq!(bytes, fs::read(path)?);
        }
        // Published Curve v3 remains readable/exportable, but is not a
        // property of the original static recipe used by the Catalog.
        let mut animated = CATALOG[0].preset()?;
        animated.set_published_animation(
            FEATHER_NODE,
            PublishedField::RevealFeather,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.05,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 0.2,
                },
            ]),
        )?;
        let path = dir.path().join("existing-curve.ktransition");
        animated.save_new(&path)?;
        assert_eq!(TransitionPreset::load(&path)?, animated);
        let wire: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(wire["version"], 3);
        assert!(CATALOG[0].preset()?.animation.is_none());
        Ok(())
    }
}
