//! Independent boundary checks for on-canvas Transition Lab links. This
//! target does not own the wide physical/audio matrix or native UI tests.
use anyhow::{Context, Result};
use kadrs::{
    foundation::graph::{
        GraphEase, GraphNode, GraphNodeKind, HoldRect, NodeId, OutgoingHold, OutputPort, PortRef,
        PublishedAnimation, PublishedCurveKey, PublishedField, PublishedParameter, RevealShape,
        TransitionGraph, TransitionPreset, WeightCombineOp,
    },
    model::Media,
    timeline::Timeline,
    transition_graph_wire::{connect_wire, reachable_topology_differs, WireTarget},
};
use serde::Serialize;
use serde_json::Value;
use std::{fs, path::Path};

const ROOT: NodeId = NodeId(4);
const A: NodeId = NodeId(1);
const B: NodeId = NodeId(2);
const P: NodeId = NodeId(3);

fn plain() -> TransitionPreset {
    TransitionPreset {
        version: 1,
        name: "Original A/B".into(),
        graph: TransitionGraph::crossfade(GraphEase::Linear),
        published: vec![],
        animation: None,
        outgoing_hold: None,
    }
}

fn keys(last: f32) -> Vec<PublishedCurveKey> {
    vec![
        PublishedCurveKey {
            at_permille: 0,
            value: 0.0,
        },
        PublishedCurveKey {
            at_permille: 1000,
            value: last,
        },
    ]
}

fn historic_presets() -> Result<[TransitionPreset; 6]> {
    let v1 = plain();
    let v2 = TransitionPreset::keyframed_mix();
    let mut v3 = TransitionPreset::iris();
    v3.publish_parameter(PublishedParameter {
        node: NodeId(5),
        field: PublishedField::RevealFeather,
        label: "Feather".into(),
    })?;
    v3.set_published_animation(NodeId(5), PublishedField::RevealFeather, Some(keys(0.25)))?;
    let v4 = TransitionPreset::weight_combine(WeightCombineOp::Min);
    let mut v5 = v2.clone();
    v5.set_published_animation(P, PublishedField::ConstantValue, Some(keys(1.0)))?;
    let mut v6 = v2.clone();
    v6.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
        rect: HoldRect {
            x0: 1000,
            y0: 1100,
            x1: 9000,
            y1: 9100,
        },
    }))?;
    Ok([v1, v2, v3, v4, v5, v6])
}

fn body(p: &TransitionPreset) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(p)?)
}

fn add_reveal(preset: &mut TransitionPreset) -> NodeId {
    let node = NodeId(78);
    preset.graph.nodes.push(GraphNode {
        id: node,
        kind: GraphNodeKind::Reveal {
            progress: PortRef::weight(P),
            shape: RevealShape::LeftToRight,
            feather: 0.0,
        },
    });
    node
}

#[test]
fn unchanged_serialization_and_project_envelopes_for_presets_v1_to_v6() -> Result<()> {
    // Independent projection of the old six envelopes (canonical order
    // and omission), without querying the new wire editor to construct it.
    #[derive(Serialize)]
    struct HistoricEnvelope<'a> {
        version: u32,
        name: &'a str,
        graph: &'a TransitionGraph,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        published: &'a Vec<PublishedParameter>,
        #[serde(skip_serializing_if = "Option::is_none")]
        animation: &'a Option<PublishedAnimation>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outgoing_hold: &'a Option<OutgoingHold>,
    }

    let dir = tempfile::tempdir()?;
    for (i, preset) in historic_presets()?.into_iter().enumerate() {
        let version = i as u32 + 1;
        assert_eq!(preset.version, version);
        let reference = format!(
            "{}\n",
            serde_json::to_string_pretty(&HistoricEnvelope {
                version,
                name: &preset.name,
                graph: &preset.graph,
                published: &preset.published,
                animation: &preset.animation,
                outgoing_hold: &preset.outgoing_hold,
            })?
        );
        let path = dir.path().join(format!("legacy-v{version}.ktransition"));
        preset.save_new(&path)?;
        assert_eq!(fs::read(&path)?, reference.as_bytes());
        let loaded = TransitionPreset::load(&path)?;
        assert_eq!(loaded, preset);

        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, 24);
        let left = cut.append_video(Media {
            path: dir.path().join("a.mp4"),
            duration_ms: 2000,
            has_audio: false,
        })?;
        cut.append_video(Media {
            path: dir.path().join("b.mp4"),
            duration_ms: 2000,
            has_audio: false,
        })?;
        // A v6 hold is an enhancement to the *already installed* static
        // graph, not a way to create a seam and a hold in one edit.
        if version == 6 {
            let mut plain = loaded.clone();
            plain.set_outgoing_hold(None)?;
            cut.set_transition_graph(left, 500, plain)?;
        }
        cut.set_transition_graph(left, 500, loaded)?;
        let project = dir.path().join(format!("legacy-{version}.kadrs"));
        cut.save(&project)?;
        let old_project = fs::read(&project)?;
        let wire: Value = serde_json::from_slice(&old_project)?;
        assert_eq!(wire["version"], [14, 31, 32, 48, 53, 56][i]);
        // Compare two parsed wire representations. Project serialization writes
        // the shortest f32 decimal; to_value would widen the binary f32 first.
        let expected_wire: Value = serde_json::from_str(&reference)?;
        assert_eq!(
            wire["timeline"]["transition_graphs"][left.to_string()],
            expected_wire
        );
        let restored = Timeline::load(&project)?;
        assert_eq!(restored, cut);
        let mut detached = restored.transition_graph(left).unwrap().clone();
        assert!(connect_wire(
            &mut detached,
            WireTarget::BlendWeight(ROOT),
            PortRef::weight(A)
        )
        .is_err());
        assert_eq!(body(&detached)?, body(&preset)?);
        restored.save(&project)?;
        assert_eq!(fs::read(&project)?, old_project);
    }
    Ok(())
}

#[test]
fn wrong_kind_forged_port_cycle_and_cost_are_atomic() -> Result<()> {
    let mut draft = plain();
    for index in 5..=11 {
        let prev = NodeId(index - 1);
        // Share the previous compute twice at every layer. The pure DAG
        // admits this while disconnected; reachable expression cost does not.
        draft.graph.nodes.push(GraphNode {
            id: NodeId(index),
            kind: GraphNodeKind::Crossfade {
                a: PortRef::rgba(prev),
                b: PortRef::rgba(prev),
                weight: PortRef::weight(P),
            },
        });
    }
    draft.validate()?;
    assert_eq!(WireTarget::Output.port(), OutputPort::Rgba);
    assert_eq!(WireTarget::BlendWeight(ROOT).port(), OutputPort::Weight);
    assert_eq!(
        WireTarget::BlendA(ROOT).current(&draft.graph),
        Some(PortRef::rgba(A))
    );
    assert_eq!(WireTarget::RevealProgress(ROOT).current(&draft.graph), None);
    let original = body(&draft)?;

    // Independently identify the cost case rather than passing if it also
    // lacked A/B or was rejected for an invalid output port.
    let mut expensive = draft.clone();
    expensive.graph.output = PortRef::rgba(NodeId(11));
    assert!(expensive.graph.compile().is_ok());
    assert!(expensive
        .render_complexity()
        .unwrap_err()
        .to_string()
        .contains("cost"));

    for (target, source) in [
        (WireTarget::RevealProgress(ROOT), PortRef::weight(P)), // right type, wrong node kind
        (WireTarget::BlendA(NodeId(999)), PortRef::rgba(A)),    // stale sink
        (WireTarget::BlendA(ROOT), PortRef::rgba(NodeId(999))), // stale source
        (WireTarget::BlendWeight(ROOT), PortRef::rgba(A)),      // visible mismatch
        (WireTarget::BlendWeight(ROOT), PortRef::weight(A)),    // forged source port
        (WireTarget::BlendA(ROOT), PortRef::rgba(ROOT)),        // self edge
        (WireTarget::BlendA(ROOT), PortRef::rgba(NodeId(5))),   // dependency cycle
        (WireTarget::BlendA(ROOT), PortRef::rgba(B)),           // A disappears
        (WireTarget::Output, PortRef::rgba(A)),                 // B disappears
        (WireTarget::Output, PortRef::rgba(B)),                 // A disappears
        (WireTarget::Output, PortRef::rgba(NodeId(11))),        // cost, not type
    ] {
        assert!(
            connect_wire(&mut draft, target, source).is_err(),
            "{target:?}, {source:?}"
        );
        assert_eq!(body(&draft)?, original);
    }
    assert!(!connect_wire(
        &mut draft,
        WireTarget::BlendA(ROOT),
        PortRef::rgba(A)
    )?);
    assert_eq!(body(&draft)?, original);
    Ok(())
}

#[test]
fn new_wiring_mode_does_not_consume_curve_or_hold_presets() -> Result<()> {
    for mut draft in historic_presets()?
        .into_iter()
        .filter(|p| matches!(p.version, 3 | 5 | 6))
    {
        let a2 = NodeId(87);
        draft.graph.nodes.push(GraphNode {
            id: a2,
            kind: GraphNodeKind::SourceA,
        });
        draft.validate()?;
        let old = body(&draft)?;
        let mut manually = draft.clone();
        let root = manually
            .graph
            .nodes
            .iter_mut()
            .find(|node| node.id == ROOT)
            .unwrap();
        let GraphNodeKind::Crossfade { a, .. } = &mut root.kind else {
            panic!("blend expected")
        };
        *a = PortRef::rgba(a2);
        // This would be otherwise structurally a legal link in the old
        // graph; the refusal is for the new restricted authoring route.
        manually.validate()?;
        assert!(connect_wire(&mut draft, WireTarget::BlendA(ROOT), PortRef::rgba(a2)).is_err());
        assert_eq!(body(&draft)?, old);
    }
    Ok(())
}

#[test]
fn reachable_topology_distinguishes_links_from_presentational_or_unused_nodes() -> Result<()> {
    let before = plain();
    let mut draft = before.clone();
    let reveal = add_reveal(&mut draft);
    draft.graph.nodes.reverse();
    let n = draft.graph.nodes.iter_mut().find(|n| n.id == P).unwrap();
    n.kind = GraphNodeKind::Progress {
        ease: GraphEase::Smooth,
    };
    draft.name = "Only change label and scalar policy".into();
    draft.validate()?;
    assert!(!reachable_topology_differs(&before.graph, &draft.graph));
    assert!(connect_wire(
        &mut draft,
        WireTarget::BlendWeight(ROOT),
        PortRef::weight(reveal)
    )?);
    assert!(reachable_topology_differs(&before.graph, &draft.graph));
    assert_eq!(
        WireTarget::BlendWeight(ROOT).current(&draft.graph),
        Some(PortRef::weight(reveal))
    );
    Ok(())
}

#[cfg(target_os = "linux")]
mod actual_review {
    use super::*;
    use anyhow::ensure;
    use kadrs::{
        media::{command, MediaTools},
        rhythm::BeatMarker,
        track_locks::Lane,
        transition_graph_review::prepare_graph_topology_review,
    };
    use std::{fs::FileTimes, os::unix::fs::MetadataExt, sync::atomic::AtomicBool};

    fn video(tools: &MediaTools, path: &Path, color: &str, frequency: u32) -> Result<()> {
        let image = format!("color=c={color}:size=160x96:rate=24:duration=2");
        let tone = format!("sine=frequency={frequency}:sample_rate=48000:duration=2");
        let job=command(tools.ffmpeg())
            .args([
                "-hide_banner","-loglevel","error","-nostdin","-n","-f","lavfi","-i",&image,
                "-f","lavfi","-i",&tone,"-map","0:v:0","-map","1:a:0",
                "-filter_threads","1","-threads:v","1","-vf",
                "setsar=1,format=yuv420p,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v","libx264","-preset","fast","-crf","15","-bf","0","-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off:threads=1",
                "-color_range","tv","-colorspace","bt709","-color_primaries","bt709","-color_trc","bt709",
                "-pix_fmt","yuv420p","-video_track_timescale","120000","-c:a","aac","-ac","2","-b:a","192k",
            ])
            .arg(path).output()?;
        ensure!(
            job.status.success(),
            "real source encoding failed: {}",
            String::from_utf8_lossy(&job.stderr)
        );
        Ok(())
    }

    #[test]
    fn exact_live_draft_and_same_file_aba_refused_after_a_real_ab() -> Result<()> {
        let tools = MediaTools::discover().context("real FFmpeg/FFprobe required")?;
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        video(&tools, &a, "red", 337)?;
        video(&tools, &b, "blue", 521)?;
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, 24);
        let left = cut.append_video(tools.probe(&a)?)?;
        let right = cut.append_video(tools.probe(&b)?)?;
        assert!(cut
            .base
            .clips
            .iter()
            .all(|clip| clip.out_ms == 2000 && clip.media.has_audio));
        let baseline = plain();
        cut.set_transition_graph(left, 500, baseline.clone())?;
        let project = dir.path().join("saved.kadrs");
        cut.save(&project)?;
        let saved = fs::read(&project)?;
        let timeline = serde_json::to_vec(&cut)?;
        let mut candidate = baseline.clone();
        let node = add_reveal(&mut candidate);
        let stop = AtomicBool::new(false);
        // An inert node alone is not a reviewed topology difference.
        assert!(prepare_graph_topology_review(&tools, &cut, left, 500, &candidate, &stop).is_err());
        assert!(connect_wire(
            &mut candidate,
            WireTarget::BlendWeight(ROOT),
            PortRef::weight(node)
        )?);
        let mut locked = cut.clone();
        locked.set_edit_lock(Lane::V1, true)?;
        assert!(
            prepare_graph_topology_review(&tools, &locked, left, 500, &candidate, &stop).is_err()
        );
        assert!(prepare_graph_topology_review(&tools, &cut, left, 550, &candidate, &stop).is_err());
        assert!(prepare_graph_topology_review(
            &tools,
            &cut,
            left,
            500,
            &candidate,
            &AtomicBool::new(true)
        )
        .is_err());
        let reviewed = prepare_graph_topology_review(&tools, &cut, left, 500, &candidate, &stop)?;
        assert_eq!(
            (
                reviewed.frame.frame,
                reviewed.frame.width,
                reviewed.frame.height,
                reviewed.frame.fps
            ),
            (40, 160, 96, 24)
        );
        assert_eq!(reviewed.frame.before.len(), 160 * 96 * 4);
        assert_eq!(reviewed.frame.after.len(), 160 * 96 * 4);
        assert!(
            reviewed
                .frame
                .before
                .iter()
                .copied()
                .zip(reviewed.frame.after.iter().copied())
                .filter(|&(a, b)| a.abs_diff(b) > 16)
                .count()
                > 2000
        );
        reviewed.revalidate_for(&cut, left, 500, &candidate)?;
        assert!(reviewed
            .revalidate_for(&locked, left, 500, &candidate)
            .is_err());
        assert!(reviewed
            .revalidate_for(&cut, right, 500, &candidate)
            .is_err());
        assert!(reviewed
            .revalidate_for(&cut, left, 550, &candidate)
            .is_err());
        let mut changed_project = cut.clone();
        changed_project.set_beat_markers(vec![BeatMarker {
            id: 41,
            sample: 24000,
        }])?;
        assert!(reviewed
            .revalidate_for(&changed_project, left, 500, &candidate)
            .is_err());
        let mut changed_name = candidate.clone();
        changed_name.name.push('!');
        assert!(reviewed
            .revalidate_for(&cut, left, 500, &changed_name)
            .is_err());
        let mut changed_wire = candidate.clone();
        assert!(connect_wire(
            &mut changed_wire,
            WireTarget::BlendWeight(ROOT),
            PortRef::weight(P)
        )?);
        assert!(reviewed
            .revalidate_for(&cut, left, 500, &changed_wire)
            .is_err());
        assert_eq!(serde_json::to_vec(&cut)?, timeline);
        assert_eq!(fs::read(&project)?, saved);

        // A new physical inode with the original name, bytes, size and
        // timestamp is still not the exact held file. No model mutation.
        let named = &cut.base.clips[1].media.path;
        let old = fs::metadata(named)?;
        let original = fs::read(named)?;
        let replacement = dir.path().join("replacement.mp4");
        fs::write(&replacement, &original)?;
        fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_times(FileTimes::new().set_modified(old.modified()?))?;
        fs::rename(&replacement, named)?;
        let new = fs::metadata(named)?;
        assert_ne!((old.dev(), old.ino()), (new.dev(), new.ino()));
        assert_eq!((old.len(), old.modified()?), (new.len(), new.modified()?));
        assert_eq!(fs::read(named)?, original);
        assert!(reviewed
            .revalidate_for(&cut, left, 500, &candidate)
            .is_err());
        assert_eq!(serde_json::to_vec(&cut)?, timeline);
        assert_eq!(fs::read(&project)?, saved);
        Ok(())
    }
}
