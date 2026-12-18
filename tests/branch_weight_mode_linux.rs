//! End-to-end Rust/FFmpeg oracle, independent of the editor and filter construction.
//! Flat original YUV patches provide quadrants with actual source identity;
//! the unrelated second seam and all packet/decoded clocks serve as invariants.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_weight_mode::WeightModeChoice,
    branches_weight_mode_source::verify_weight_mode_sources,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{GraphNodeKind, TransitionPreset, WeightCombineOp},
    media::{command, MediaTools},
    timeline::{Timeline, TransitionKind},
};
use serde_json::Value;
use std::{fs, path::Path, process::Command, sync::atomic::AtomicBool};

const W: usize = 160;
const H: usize = 96;
const FRAME: usize = W * H * 3 / 2;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}
fn ok(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("launch {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}
fn fixture(tools: &MediaTools, path: &Path, color: &str, left_tone: u32) -> Result<()> {
    ok(ffmpeg(tools)
        .args(["-f", "lavfi", "-i"])
        .arg(format!("color=c={color}:s=160x96:r=120:d=2"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!(
            "aevalsrc=0.21*sin(2*PI*{left_tone}*t)|0.16*cos(2*PI*{}*t):s=48000:d=2",
            left_tone + 211
        ))
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-bf",
            "0",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-c:a",
            "alac",
        ])
        .arg(path))?;
    Ok(())
}
fn render(tools: &MediaTools, timeline: &Timeline, p: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(timeline)
    };
    Ok(render_with_settings(tools, timeline, p, &settings, |_| {})?)
}
fn probe(tools: &MediaTools, path: &Path, a: &[&str]) -> Result<Value> {
    let bin = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if bin.is_file() {
        &bin
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&ok(c
        .args(["-v", "error"])
        .args(a)
        .args(["-of", "json"])
        .arg(path))?)?)
}
fn decoded(tools: &MediaTools, path: &Path, a: &[&str]) -> Result<Vec<u8>> {
    Ok(ok(ffmpeg(tools).arg("-i").arg(path).args(a).arg("pipe:1"))?)
}
fn histories(dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut rows = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let path = e.path();
        if path.extension().and_then(|n| n.to_str()) == Some("kbranch") {
            rows.push((e.file_name().into_string().unwrap(), fs::read(path)?));
        }
    }
    rows.sort();
    Ok(rows)
}
fn preset(mode: WeightCombineOp) -> TransitionPreset {
    let mut p = TransitionPreset::weight_combine(mode);
    for n in &mut p.graph.nodes {
        if let GraphNodeKind::Reveal { feather, .. } = &mut n.kind {
            *feather = 0.0;
        }
    }
    p
}
fn quad(frame: &[u8]) -> [bool; 4] {
    [(40, 24), (120, 24), (40, 72), (120, 72)].map(|(x, y)| frame[y * W + x] > 113)
}
fn assert_fields(a: &Timeline, b: &Timeline) {
    assert_eq!(a.audio, b.audio);
    assert_eq!(a.video_spans(), b.video_spans());
    assert_eq!(a.transitions, b.transitions);
    assert_eq!(a.duration_ms(), 3500);
    assert_eq!(b.duration_ms(), 3500);
}

#[test]
fn branch_weight_mode_committed_candidate_renders_only_the_bound_seam() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let d = tmp.path();
    let tools = MediaTools::discover()?;
    let a = d.join("A coal original.mp4");
    let b = d.join("B ivory original.mp4");
    let c = d.join("C teal original.mp4");
    fixture(&tools, &a, "0x101010", 311)?;
    fixture(&tools, &b, "0xebebeb", 613)?;
    fixture(&tools, &c, "0x359c72", 839)?;
    let cancel = AtomicBool::new(false);
    for fps in [24usize, 60, 120] {
        let files = d.join(fps.to_string());
        fs::create_dir(&files)?;
        let project = files.join("Oral edit.kadrs");
        let mut base = Timeline::default();
        (base.base.width, base.base.height, base.base.fps) = (W as u32, H as u32, fps as u32);
        let left = base.append_video(tools.probe(&a)?)?;
        let second = base.append_video(tools.probe(&b)?)?;
        base.append_video(tools.probe(&c)?)?;
        for index in 0..3 {
            base.base.trim(index, 250, 1750)?;
        }
        base.set_transition_graph(left, 500, preset(WeightCombineOp::Min))?;
        base.set_transition(second, Some((TransitionKind::Dissolve, 500)))?;
        base.save(&project)?;
        let bytes = fs::read(&project)?;
        let store = BranchStore::for_project(&project)?;
        let anchor = store.snapshot("BASE (both seams)", &base)?;
        let exact = store.snapshot_weight_mode_child("CURRENT min", &base, anchor.id, left)?;
        let mut incoming = base.clone();
        // Factory names differ: a wholly replaced Max preset must be refused.
        incoming.set_transition_graph(left, 500, preset(WeightCombineOp::Max))?;
        let n = histories(store.directory())?;
        assert!(store
            .snapshot_weight_mode_child("Mixed preset replacement", &incoming, anchor.id, left)
            .is_err());
        assert_eq!(histories(store.directory())?, n);
        // Author only the existing node switch, preserving its graph/name.
        let mut exactly_one = base
            .transition_graph(left)
            .context("selected graph")?
            .clone();
        let combine = exactly_one
            .graph
            .nodes
            .iter_mut()
            .find_map(|n| match &mut n.kind {
                GraphNodeKind::WeightCombine { op, .. } => Some(op),
                _ => None,
            })
            .context("one existing combine")?;
        *combine = WeightCombineOp::Max;
        incoming.set_transition_graph(left, 500, exactly_one)?;
        let other = store.snapshot_weight_mode_child("INCOMING max", &incoming, anchor.id, left)?;
        let dup = store.snapshot_weight_mode_child("ALREADY max", &incoming, anchor.id, left)?;
        let before = histories(store.directory())?;
        let no_delta = store.prepare_weight_mode_sibling(other.id, exact.id, &incoming, left)?;
        assert!(!no_delta.review().can_take());
        let duplicate = store.prepare_weight_mode_sibling(dup.id, other.id, &incoming, left)?;
        assert!(!duplicate.review().can_take());
        let ready = store.prepare_weight_mode_sibling(exact.id, other.id, &base, left)?;
        let source = verify_weight_mode_sources(ready.review(), &cancel)?;
        assert!(ready.review().can_take());
        assert!(store
            .commit_weight_mode_sibling(&ready, &base, WeightModeChoice::KeepCurrent, &source)?
            .is_none());
        assert_eq!(histories(store.directory())?, before);
        let merged = store
            .commit_weight_mode_sibling(&ready, &base, WeightModeChoice::TakeIncoming, &source)?
            .context("one genuine change")?;
        assert_fields(&base, &merged.timeline);
        assert_eq!(merged.timeline, incoming);
        assert!(store
            .commit_weight_mode_sibling(&ready, &base, WeightModeChoice::TakeIncoming, &source)
            .is_err());
        let after = histories(store.directory())?;
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(&after[..before.len()], before.as_slice());
        assert_eq!(fs::read(&project)?, bytes);
        let confirmed = files.join("applied.kadrs");
        merged.timeline.save(&confirmed)?;
        let expected = files.join("expected.kadrs");
        incoming.save(&expected)?;
        assert_eq!(fs::read(&confirmed)?, fs::read(&expected)?);
        let reopened = Timeline::load(&confirmed)?;
        assert_eq!(
            reopened.transition_graph(second),
            base.transition_graph(second)
        );
        assert_eq!(
            reopened.transition_graph(left),
            incoming.transition_graph(left)
        );

        let p0 = files.join("a.mp4");
        let p1 = files.join("b.mp4");
        render(&tools, &base, &p0)?;
        render(&tools, &reopened, &p1)?;
        let clocks = |p: &Path| {
            probe(
                &tools,
                p,
                &[
                    "-select_streams",
                    "v:0",
                    "-show_frames",
                    "-show_streams",
                    "-show_entries",
                    "stream=time_base,duration_ts:frame=pts,best_effort_timestamp",
                ],
            )
        };
        let vc = clocks(&p0)?;
        assert_eq!(vc, clocks(&p1)?);
        assert_eq!(vc["streams"][0]["time_base"], format!("1/{fps}"));
        let count = fps * 7 / 2;
        assert_eq!(vc["streams"][0]["duration_ts"], count);
        let frame_times = vc["frames"].as_array().context("physical video frames")?;
        assert_eq!(frame_times.len(), count);
        for (i, x) in frame_times.iter().enumerate() {
            assert_eq!(x["pts"], i);
            assert_eq!(x["best_effort_timestamp"], i);
        }
        let soundtrack = |p: &Path| {
            probe(&tools, p, &[
            "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256",
            "-show_entries", "stream=codec_name,time_base,channels,duration_ts:packet=pts,duration,data_hash",
        ])
        };
        let ac = soundtrack(&p0)?;
        assert_eq!(ac, soundtrack(&p1)?);
        assert_eq!(ac["streams"][0]["codec_name"], "aac");
        assert_eq!(ac["streams"][0]["time_base"], "1/48000");
        assert_eq!(ac["streams"][0]["duration_ts"], 168000);
        assert_eq!(ac["streams"][0]["channels"], 2);
        let pcm = |p: &Path| {
            decoded(
                &tools,
                p,
                &["-vn", "-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le"],
            )
        };
        let sample = pcm(&p0)?;
        assert!(sample.len() >= 168000 * 4 && sample.len() % 4 == 0);
        assert!(sample.iter().any(|&b| b != 0));
        assert_eq!(sample, pcm(&p1)?);

        let raw = |p: &Path| {
            decoded(
                &tools,
                p,
                &[
                    "-an",
                    "-map",
                    "0:v:0",
                    "-fps_mode",
                    "passthrough",
                    "-pix_fmt",
                    "yuv420p",
                    "-threads:v",
                    "1",
                    "-c:v",
                    "rawvideo",
                    "-f",
                    "rawvideo",
                ],
            )
        };
        let v0 = raw(&p0)?;
        let v1 = raw(&p1)?;
        assert_eq!(v0.len(), count * FRAME);
        assert_eq!(v1.len(), v0.len());
        let changed: Vec<_> = v0
            .chunks_exact(FRAME)
            .zip(v1.chunks_exact(FRAME))
            .enumerate()
            .filter_map(|(i, (before, after))| (before != after).then_some(i))
            .collect();
        assert!(!changed.is_empty());
        assert!(changed.iter().all(|&i| (fps + 1..fps * 3 / 2).contains(&i)));
        let center = (fps + fps / 4) * FRAME;
        assert_eq!(
            quad(&v0[center..center + FRAME]),
            [true, false, false, false]
        );
        assert_eq!(quad(&v1[center..center + FRAME]), [true, true, true, false]);
        eprintln!(
            "BRANCH {fps}p: {} physical PTS, {} changed frames only at first seam {:?}–{:?}; other seam exact, {} common AAC packets, 168000 logical 48k stereo pairs, {} decoded pairs exact incl. AAC tail, four Int/Union truth points, 1 extra snapshot",
            count,changed.len(),changed.first(),changed.last(),ac["packets"].as_array().unwrap().len(),sample.len()/4
        );
    }
    Ok(())
}
