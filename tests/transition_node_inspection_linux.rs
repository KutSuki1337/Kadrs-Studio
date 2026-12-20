//! Independent system-level check of the public, read-only node inspection API.
//! No graph evaluator or review-render helper is used to calculate the picture oracle.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::ExportSettings,
    foundation::graph::{
        GraphEase, GraphNode, GraphNodeKind, NodeId, PortRef, PublishedField, PublishedParameter,
        TransitionGraph, TransitionPreset,
    },
    media::MediaTools,
    timeline::Timeline,
    track_locks::Lane,
    transition_graph_review::{
        prepare_graph_node_inspection, validate_graph_node_inspection_scope,
    },
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 96;
const LUMA: usize = WIDTH * HEIGHT;
const SOURCE_FRAMES: usize = 48;
const PROGRAM_FRAMES: usize = 84;
const FPS: u32 = 24;
const OVERLAP_MS: u64 = 500;
// 48 whole pictures each, 12 paired: S=36, k=round(12/3)=4.
const STILL: usize = 40;
const A: NodeId = NodeId(9);
const B: NodeId = NodeId(13);
const FRACTION: NodeId = NodeId(29);
const PROGRESS: NodeId = NodeId(3);
const INNER: NodeId = NodeId(17);
const ROOT: NodeId = NodeId(41);
const UNREACHABLE: NodeId = NodeId(83);
const ONLY_A: NodeId = NodeId(11);
const RAIL_ROWS: [usize; 2] = [12, 68];

fn node(id: NodeId, kind: GraphNodeKind) -> GraphNode {
    GraphNode { id, kind }
}

fn blend(id: NodeId, a: NodeId, b: NodeId, weighting: NodeId) -> GraphNode {
    node(
        id,
        GraphNodeKind::Crossfade {
            a: PortRef::rgba(a),
            b: PortRef::rgba(b),
            weight: PortRef::weight(weighting),
        },
    )
}

fn graph() -> TransitionPreset {
    TransitionPreset {
        version: 1,
        name: "Ordinal inspection lantern".to_owned(),
        graph: TransitionGraph {
            version: 1,
            // Deliberately neither ID-sorted nor dependency-ordered.
            nodes: vec![
                blend(ROOT, INNER, B, PROGRESS),
                node(FRACTION, GraphNodeKind::Constant { value: 0.25 }),
                blend(UNREACHABLE, B, A, FRACTION),
                node(A, GraphNodeKind::SourceA),
                blend(INNER, A, B, FRACTION),
                node(B, GraphNodeKind::SourceB),
                node(
                    PROGRESS,
                    GraphNodeKind::Progress {
                        ease: GraphEase::Linear,
                    },
                ),
            ],
            output: PortRef::rgba(ROOT),
        },
        published: vec![],
        animation: None,
        outgoing_hold: None,
    }
}

fn collect(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("launch {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn make_original(tools: &MediaTools, path: &Path, side: usize) -> Result<()> {
    let audio = if side == 0 {
        "aevalsrc=0.24*sin(2*PI*330*t)|0.1*sin(2*PI*650*t):s=48000:d=2:c=stereo"
    } else {
        "aevalsrc=0.15*sin(2*PI*550*t)|0.2*sin(2*PI*870*t):s=48000:d=2:c=stereo"
    };
    let mut ffmpeg = Command::new(tools.ffmpeg())
        .args([
            "-nostdin", "-v", "error", "-filter_threads", "1", "-f", "rawvideo", "-pixel_format",
            "yuv420p", "-video_size", "160x96", "-framerate", "24", "-colorspace", "bt709",
            "-color_range", "tv", "-i", "pipe:0", "-f", "lavfi", "-i", audio, "-map", "0:v:0",
            "-map", "1:a:0", "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-bf", "0", "-threads:v", "1",
            "-colorspace", "bt709", "-color_range", "tv", "-color_primaries", "bt709", "-color_trc",
            "bt709", "-video_track_timescale", "24000", "-movflags", "+write_colr", "-c:a", "pcm_s16le",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut input = ffmpeg.stdin.take().context("missing original video pipe")?;
        let mut frame = vec![128_u8; LUMA * 3 / 2];
        for ordinal in 0..SOURCE_FRAMES {
            frame[..LUMA].fill(if side == 0 { 40 } else { 200 });
            for (row, &y0) in RAIL_ROWS.iter().enumerate() {
                for bit in 0..14 {
                    let high = match bit {
                        0 => true,
                        1 => false,
                        2..=7 => (ordinal >> (bit - 2)) & 1 != 0,
                        _ => (ordinal >> (bit - 8)) & 1 == 0,
                    };
                    let value = if row != side {
                        112
                    } else if high {
                        208
                    } else {
                        32
                    };
                    let x = 24 + 8 * bit;
                    for y in y0..y0 + 16 {
                        frame[y * WIDTH + x..y * WIDTH + x + 8].fill(value);
                    }
                }
            }
            input.write_all(&frame)?;
        }
        Ok(())
    })();
    let output = ffmpeg.wait_with_output()?;
    ensure!(
        output.status.success(),
        "generate {path:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    written
}

fn integer(value: &Value) -> Result<i128> {
    if let Some(s) = value.as_str() {
        Ok(s.parse()?)
    } else {
        Ok(i128::from(
            value.as_i64().context("expected an integer clock value")?,
        ))
    }
}

fn verify_clock(path: &Path, tools: &MediaTools, count: usize, original: bool) -> Result<()> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let executable = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    let probe: Value = serde_json::from_slice(&collect(Command::new(executable)
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
               "stream=codec_name,pix_fmt,width,height,time_base,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio:frame=pts", "-of", "json"])
        .arg(path))?)?;
    let stream = &probe["streams"][0];
    assert_eq!(
        (integer(&stream["width"])?, integer(&stream["height"])?),
        (160, 96)
    );
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["pix_fmt"], "yuv420p");
    if original {
        for tag in ["color_primaries", "color_transfer", "color_space"] {
            assert_eq!(stream[tag], "bt709", "{path:?} {tag}");
        }
        assert_eq!(stream["color_range"], "tv");
        assert_eq!(stream["sample_aspect_ratio"], "1:1");
    }
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("video time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    assert!(a > 0 && b > 0);
    let frames = probe["frames"].as_array().context("decoded video clock")?;
    assert_eq!(frames.len(), count, "{path:?}");
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(
            integer(&frame["pts"])? * a * i128::from(FPS),
            n as i128 * b,
            "physical ordinal {n} in {path:?}"
        );
    }
    Ok(())
}

fn decode_picture(tools: &MediaTools, file: &Path) -> Result<Vec<u8>> {
    // Independently decode from origin and count actual frames. No Program
    // seek, Review extraction method or millisecond conversion in the oracle.
    let picture = collect(
        Command::new(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-i",
            ])
            .arg(file)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-vf",
                "trim=start_frame=40:end_frame=41,scale=160:96:flags=bilinear,setsar=1,format=rgba",
                "-frames:v",
                "1",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]),
    )?;
    assert_eq!(picture.len(), LUMA * 4);
    Ok(picture)
}

fn aperture(pixels: &[u8], x: usize, y: usize) -> f64 {
    let mut sum = 0_u32;
    for row in y - 1..=y + 1 {
        for col in x - 1..=x + 1 {
            let i = (row * WIDTH + col) * 4;
            assert_eq!(pixels[i + 3], 255);
            let [r, g, b] = [pixels[i], pixels[i + 1], pixels[i + 2]];
            assert!(
                r.abs_diff(g) <= 3 && r.abs_diff(b) <= 3,
                "neutral test chart changed colour"
            );
            sum += u32::from(r);
        }
    }
    f64::from(sum) / 9.0
}

fn physical_pair(pixels: &[u8]) -> [usize; 2] {
    RAIL_ROWS.map(|y0| {
        let get = |i| aperture(pixels, 28 + 8 * i, y0 + 8);
        let (high, low) = (get(0_usize), get(1));
        let midpoint = (high + low) / 2.0;
        assert!(
            high - low > 35.0,
            "lost physical rail at y={y0}: {high}/{low}"
        );
        (0..6).fold(0, |id, bit| {
            let (on, inverse) = (get(bit + 2), get(bit + 8));
            assert!((on - midpoint).abs() > 10.0 && (inverse - midpoint).abs() > 10.0);
            assert_ne!(on > midpoint, inverse > midpoint);
            id | (usize::from(on > midpoint) << bit)
        })
    })
}

#[test]
fn inspect_saved_inner_blend_from_real_sources_without_mutating_the_edit() -> Result<()> {
    let tools = MediaTools::discover()?;
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let paths = [base.join("Lantern A.mov"), base.join("Lantern B.mov")];
    for (side, path) in paths.iter().enumerate() {
        make_original(&tools, path, side)?;
        verify_clock(path, &tools, SOURCE_FRAMES, true)?;
    }
    let source_bytes = [fs::read(&paths[0])?, fs::read(&paths[1])?];
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (WIDTH as u32, HEIGHT as u32, FPS);
    let media = [tools.probe(&paths[0])?, tools.probe(&paths[1])?];
    for source in &media {
        assert_eq!(source.duration_ms, 2_000);
        assert!(source.has_audio);
    }
    let left = cut.append_video(media[0].clone())?;
    let right = cut.append_video(media[1].clone())?;
    let preset = graph();
    cut.set_transition_graph(left, OVERLAP_MS, preset.clone())?;
    let project_path = base.join("Original.kadrs");
    let preset_path = base.join("Original.ktransition");
    cut.save(&project_path)?;
    preset.save_new(&preset_path)?;
    let project_disk = fs::read(&project_path)?;
    let preset_disk = fs::read(&preset_path)?;
    let cut = Timeline::load(&project_path)?;
    let project_state = serde_json::to_vec(&cut)?;
    let settings = ExportSettings::from_timeline(&cut);
    let normal_before = base.join("Program before.mp4");
    render_with_settings(&tools, &cut, &normal_before, &settings, |_| {})?;
    verify_clock(&normal_before, &tools, PROGRAM_FRAMES, false)?;

    for unsupported in [
        ROOT,
        A,
        B,
        FRACTION,
        PROGRESS,
        UNREACHABLE,
        NodeId(0),
        NodeId(900),
    ] {
        assert!(
            validate_graph_node_inspection_scope(&cut, left, OVERLAP_MS, unsupported).is_err(),
            "accepted invalid selector {unsupported:?}"
        );
    }
    assert!(validate_graph_node_inspection_scope(&cut, right, OVERLAP_MS, INNER).is_err());
    assert!(validate_graph_node_inspection_scope(&cut, left, 501, INNER).is_err());
    let mut locked = cut.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    assert!(validate_graph_node_inspection_scope(&locked, left, OVERLAP_MS, INNER).is_err());
    let mut with_alias = cut.clone();
    let mut alias = preset.clone();
    alias.publish_parameter(PublishedParameter {
        node: FRACTION,
        field: PublishedField::ConstantValue,
        label: "Mixture".to_owned(),
    })?;
    with_alias.set_transition_graph(left, OVERLAP_MS, alias)?;
    assert!(validate_graph_node_inspection_scope(&with_alias, left, OVERLAP_MS, INNER).is_err());
    let mut with_only_a = cut.clone();
    let mut single_role = preset.clone();
    single_role.graph.nodes.retain(|n| n.id != ROOT);
    single_role.graph.nodes.extend([
        blend(ONLY_A, A, A, FRACTION),
        blend(ROOT, INNER, ONLY_A, PROGRESS),
    ]);
    with_only_a.set_transition_graph(left, OVERLAP_MS, single_role)?;
    assert!(validate_graph_node_inspection_scope(&with_only_a, left, OVERLAP_MS, ONLY_A).is_err());
    assert!(prepare_graph_node_inspection(
        &tools,
        &cut,
        left,
        OVERLAP_MS,
        UNREACHABLE,
        &AtomicBool::new(false)
    )
    .is_err());
    let canceled = prepare_graph_node_inspection(
        &tools,
        &cut,
        left,
        OVERLAP_MS,
        INNER,
        &AtomicBool::new(true),
    )
    .err()
    .context("pre-cancelled inspection returned an image")?;
    assert!(format!("{canceled:#}").contains("отмен"));

    validate_graph_node_inspection_scope(&cut, left, OVERLAP_MS, INNER)?;
    let receipt = prepare_graph_node_inspection(
        &tools,
        &cut,
        left,
        OVERLAP_MS,
        INNER,
        &AtomicBool::new(false),
    )?;
    receipt.revalidate_for(&cut, left, OVERLAP_MS, INNER)?;
    receipt.revalidate_sources()?;
    let frame = receipt.frame();
    assert_eq!(
        (frame.width, frame.height, frame.fps, frame.frame),
        (160, 96, 24, STILL as u64)
    );
    assert_eq!(physical_pair(&frame.before), [40, 4]);
    assert_eq!(physical_pair(&frame.after), [40, 4]);
    // Flat neutral Y=40/200. Inner is Y=80 at all k; current root is
    // 80+(200−80)*(4/12)=120. Compare actual displayed RGB code roundtrip
    // with an allowance for stock H.264 CRF17 (not a panel calibration).
    for (pixels, y) in [(&frame.before, 120.0), (&frame.after, 80.0)] {
        let actual = aperture(pixels, 80, 48);
        let expected = (y - 16.0) * 255.0 / 219.0;
        assert!(
            (actual - expected).abs() <= 7.0,
            "expected RGB≈{expected} from Y={y}; got {actual}"
        );
    }
    assert_ne!(frame.before, frame.after);
    assert_eq!(frame.before, decode_picture(&tools, &normal_before)?);

    let mut reference = cut.clone();
    let mut alternate_root = preset.clone();
    alternate_root.graph.output = PortRef::rgba(INNER);
    reference.set_transition_graph(left, OVERLAP_MS, alternate_root)?;
    let reference_export = base.join("Separately authored comparison.mp4");
    render_with_settings(&tools, &reference, &reference_export, &settings, |_| {})?;
    verify_clock(&reference_export, &tools, PROGRAM_FRAMES, false)?;
    assert_eq!(frame.after, decode_picture(&tools, &reference_export)?);

    // A held result cannot follow another graph, overlap, node, or seam.
    let mut changed = cut.clone();
    let mut edited = preset.clone();
    edited
        .graph
        .nodes
        .iter_mut()
        .find(|n| n.id == FRACTION)
        .unwrap()
        .kind = GraphNodeKind::Constant { value: 0.375 };
    changed.set_transition_graph(left, OVERLAP_MS, edited)?;
    assert!(receipt
        .revalidate_for(&changed, left, OVERLAP_MS, INNER)
        .is_err());
    assert!(receipt
        .revalidate_for(&cut, right, OVERLAP_MS, INNER)
        .is_err());
    assert!(receipt.revalidate_for(&cut, left, 501, INNER).is_err());
    assert!(receipt
        .revalidate_for(&cut, left, OVERLAP_MS, ROOT)
        .is_err());
    assert!(receipt
        .revalidate_for(&locked, left, OVERLAP_MS, INNER)
        .is_err());

    assert_eq!(serde_json::to_vec(&cut)?, project_state);
    assert_eq!(fs::read(&project_path)?, project_disk);
    assert_eq!(fs::read(&preset_path)?, preset_disk);
    assert_eq!([fs::read(&paths[0])?, fs::read(&paths[1])?], source_bytes);
    let normal_after = base.join("Program after.mp4");
    let loaded_again = Timeline::load(&project_path)?;
    render_with_settings(&tools, &loaded_again, &normal_after, &settings, |_| {})?;
    // Whole container comparison also protects the original AAC packet
    // timing and payload, not just the equal selected RGB picture.
    assert_eq!(fs::read(&normal_before)?, fs::read(&normal_after)?);
    let pcm = collect(
        Command::new(tools.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&normal_after)
            .args(["-map", "0:a:0", "-f", "s16le", "pipe:1"]),
    )?;
    assert!(
        pcm.len() >= 48_000 * 3 * 4
            && pcm
                .chunks_exact(2)
                .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1_000)
    );

    // Same path, exact bytes, file size and timestamp, different inode. A
    // held proof must not silently authorize or display the new endpoint.
    let old = fs::metadata(&paths[1])?;
    let replacement = base.join("Same bytes replacement.mov");
    fs::write(&replacement, &source_bytes[1])?;
    File::open(&replacement)?.set_modified(old.modified()?)?;
    fs::rename(&replacement, &paths[1])?;
    let now = fs::metadata(&paths[1])?;
    assert_ne!((old.dev(), old.ino()), (now.dev(), now.ino()));
    assert_eq!((old.len(), old.modified()?), (now.len(), now.modified()?));
    assert_eq!(fs::read(&paths[1])?, source_bytes[1]);
    assert!(receipt.revalidate_sources().is_err());
    assert!(receipt
        .revalidate_for(&cut, left, OVERLAP_MS, INNER)
        .is_err());
    assert_eq!(fs::read(&project_path)?, project_disk);
    assert_eq!(fs::read(&preset_path)?, preset_disk);
    Ok(())
}
