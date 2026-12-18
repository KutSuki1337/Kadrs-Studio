//! Real branch storage, selective adoption and the production H.264/AAC render.
//! Independent synthetic source pictures and a non-quiet multitone PCM mix
//! distinguish timeline metadata changes from actual exported content changes.
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergeStatus},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::TransitionPreset,
    grade::ColorGrade,
    impact::ImpactPulse,
    media::MediaTools,
    rhythm::BeatMarker,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const W: usize = 128;
const H: usize = 72;
const FPS: usize = 24;
const MS: usize = 2_500;
const PCM_HZ: usize = 48_000;

fn run(command: &mut Command) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("start {command:?}: {e}"));
    assert!(
        output.status.success(),
        "{command:?}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    command
}

fn ffprobe(tools: &MediaTools, media: &Path, args: &[&str]) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut command = if sibling.is_file() {
        Command::new(sibling)
    } else {
        Command::new("ffprobe")
    };
    serde_json::from_slice(
        &run(command
            .args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(media))
        .stdout,
    )
    .unwrap()
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("noninteger ffprobe field {v}"))
}

fn decimal(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("nonnumeric ffprobe field {v}"))
}

fn source(tools: &MediaTools, path: &Path, early: u8, late: u8, hz: u32) {
    // All color cells except the small ordinal banner are independent of
    // motion history; the C oscillator never freezes along with its image.
    let f = format!(
        "nullsrc=s=128x72:r=48:d=1,geq=lum='if(lt(Y,8),if(lt(X,96),if(mod(floor(N/pow(2,floor(X/12))),2),200,32),50),if(lt(N,24),{early},{late}))':cb=128:cr=128"
    );
    let l = format!(
        "aevalsrc=0.16*sin(2*PI*{hz}*t)|0.10*sin(2*PI*{}*t):s=48000:d=1",
        hz + 67
    );
    run(ffmpeg(tools)
        .args([
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            &f,
            "-f",
            "lavfi",
            "-i",
            &l,
        ])
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
            "-preset",
            "ultrafast",
            "-crf",
            "10",
            "-bf",
            "0",
            "-c:a",
            "alac",
        ])
        .arg(path));
}

fn fixture(tools: &MediaTools, dir: &Path) -> (Timeline, [u64; 4], Vec<PathBuf>) {
    let media: Vec<_> = ["A navy.mp4", "B copper.mp4", "C frost.mp4", "bed.wav"]
        .map(|name| dir.join(name))
        .into();
    for (i, (lo, hi, hz)) in [(56, 61, 511), (155, 151, 719), (136, 207, 997)]
        .into_iter()
        .enumerate()
    {
        source(tools, &media[i], lo, hi, hz);
    }
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.09*sin(2*PI*271*t)|0.05*sin(2*PI*337*t):s=48000:d=2.5",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&media[3]));
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = FPS as u32;
    let a = cut.append_video(tools.probe(&media[0]).unwrap()).unwrap();
    let b = cut.append_video(tools.probe(&media[1]).unwrap()).unwrap();
    let c = cut.append_video(tools.probe(&media[2]).unwrap()).unwrap();
    cut.set_transition_graph(a, 250, TransitionPreset::sweep())
        .unwrap();
    cut.set_transition_graph(b, 250, TransitionPreset::iris())
        .unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&media[3]).unwrap();
    let audio = cut.fresh_id().unwrap();
    cut.audio.push(AudioClip {
        id: audio,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: MS as u64,
        start_ms: 0,
        gain: 0.81,
        track: 0,
    });
    cut.set_impact_pulses(vec![ImpactPulse {
        id: 100,
        peak_sample: 60_000,
        attack_samples: 2_400,
        hold_samples: 2_400,
        decay_samples: 4_800,
        intensity: 0.8,
        flash: 0.0,
        duck: 0.27,
    }])
    .unwrap();
    cut.set_beat_markers(vec![BeatMarker {
        id: 101,
        sample: 50_001,
    }])
    .unwrap();
    cut.set_temporal_strokes(
        c,
        vec![TemporalStroke {
            id: 102,
            start_ms: 580,
            end_ms: 900,
            mode: TemporalMode::Freeze { anchor_ms: 200 },
            points: vec![
                BrushPoint { x: 0.61, y: 0.56 },
                BrushPoint { x: 0.66, y: 0.60 },
            ],
            radius: 0.17,
            feather: 0.4,
            strength: 1.0,
        }],
    )
    .unwrap();
    assert_eq!(cut.duration_ms(), MS as u64);
    cut.validate().unwrap();
    (cut, [a, b, c, audio], media)
}

fn files(paths: &[PathBuf]) -> Vec<Vec<u8>> {
    paths.iter().map(|p| fs::read(p).unwrap()).collect()
}

fn movie(tools: &MediaTools, cut: &Timeline, path: &Path) -> (Vec<i64>, Vec<u8>, Vec<u8>) {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(10),
        audio_kbps: 256,
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, path, &settings, |_| {})
        .unwrap_or_else(|e| panic!("production render {path:?}: {e:#}"));
    let stream = ffprobe(tools, path, &["-show_streams"]);
    let v = &stream["streams"][0];
    let a = &stream["streams"][1];
    let frames = FPS * MS / 1_000;
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(
        (integer(&v["width"]), integer(&v["height"])),
        (W as i64, H as i64)
    );
    assert_eq!(v["r_frame_rate"], format!("{FPS}/1"));
    assert_eq!(integer(&v["nb_frames"]), frames as i64);
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(integer(&a["sample_rate"]), PCM_HZ as i64);
    assert_eq!(integer(&a["channels"]), 2);
    for stream in [a, v] {
        assert_eq!(decimal(&stream["start_time"]), 0.0);
        assert_eq!(decimal(&stream["duration"]), MS as f64 / 1000.0);
    }
    let time_base = v["time_base"].as_str().unwrap();
    let (tn, td) = time_base.split_once('/').unwrap();
    let (tn, td): (i64, i64) = (tn.parse().unwrap(), td.parse().unwrap());
    let stamps = ffprobe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp",
        ],
    );
    let pts: Vec<_> = stamps["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| integer(&v["best_effort_timestamp"]))
        .collect();
    assert_eq!(pts.len(), frames);
    for (n, &stamp) in pts.iter().enumerate() {
        assert_eq!(stamp * tn * FPS as i64, n as i64 * td);
    }
    let pcm = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))
    .stdout;
    assert!(
        pcm.len() >= (MS * PCM_HZ / 1_000) * 4,
        "decoded stereo length"
    );
    let picture = run(ffmpeg(tools).args(["-threads", "2", "-i"]).arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "gray",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(picture.len(), frames * W * H);
    (pts, pcm, picture)
}

fn patch(bytes: &[u8], frame: usize, x: usize, y: usize) -> f64 {
    let mut sum = 0;
    for yy in y - 2..=y + 2 {
        for xx in x - 2..=x + 2 {
            sum += i32::from(bytes[(frame * H + yy) * W + xx]);
        }
    }
    f64::from(sum) / 25.0
}

fn band_rms(pcm: &[u8], start_ms: usize, end_ms: usize) -> f64 {
    let a = start_ms * PCM_HZ / 1000 * 4;
    let b = end_ms * PCM_HZ / 1000 * 4;
    let samples = pcm[a..b].chunks_exact(2);
    let len = samples.len();
    (samples
        .map(|x| f64::from(i16::from_le_bytes(x.try_into().unwrap())).powi(2))
        .sum::<f64>()
        / len as f64)
        .sqrt()
}

#[test]
fn selective_merge_keeps_unaccepted_sound_clock_and_other_effects_through_real_export() {
    let tools = MediaTools::discover().expect("these end-to-end tests require FFmpeg and ffprobe");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let (base, [a, b, c, audio], assets) = fixture(&tools, dir);
    let input_before = files(&assets);
    let main = dir.join("cut.kadrs");
    base.save(&main).unwrap();
    let canonical = fs::read(&main).unwrap();
    let store = BranchStore::for_project(&main).unwrap();
    let base_rev = store.snapshot("Explicit common base", &base).unwrap();

    let mut incoming = base.clone();
    let grade = ColorGrade {
        brightness: 0.17,
        ..ColorGrade::default()
    };
    incoming.set_color_grade(a, grade).unwrap();
    let incoming_graph = TransitionPreset::iris();
    incoming
        .set_transition_graph(a, 250, incoming_graph.clone())
        .unwrap();
    incoming.base.clips[1].volume = 0.25;
    incoming.audio[0].gain = 0.19;
    incoming
        .set_beat_markers(vec![BeatMarker {
            id: 101,
            sample: 51_003,
        }])
        .unwrap();
    let incoming_rev = store
        .snapshot("Alternate look and sound", &incoming)
        .unwrap();
    let historical = [1, 2].map(|i| store.directory().join(format!("revision-{i:04}.kbranch")));
    let branch_before = files(&historical);

    let mut current = base.clone();
    current.base.clips[1].volume = 0.65;
    let keys = [MergeKey::ClipLook(a), MergeKey::Transition(a)];
    let unbased = store
        .prepare_selective_merge(None, incoming_rev.id, &current)
        .unwrap();
    assert!(unbased
        .plan
        .rows()
        .iter()
        .any(|r| r.status == MergeStatus::Unbased));
    assert!(store
        .commit_selective_merge(&unbased, &current, &keys)
        .is_err());
    let prepared = store
        .prepare_selective_merge(Some(base_rev.id), incoming_rev.id, &current)
        .unwrap();
    let status = |key| {
        prepared
            .plan
            .rows()
            .iter()
            .find(|row| row.key == key)
            .unwrap()
            .status
    };
    for key in [keys[0].clone(), keys[1].clone(), MergeKey::AudioGain(audio)] {
        assert_eq!(status(key), MergeStatus::Incoming);
    }
    assert_eq!(status(MergeKey::ClipVolume(b)), MergeStatus::Conflict);
    assert_eq!(status(MergeKey::Other), MergeStatus::Unsupported);
    for rejected in [MergeKey::ClipVolume(b), MergeKey::Other] {
        assert!(store
            .commit_selective_merge(&prepared, &current, &[keys[0].clone(), rejected])
            .is_err());
    }
    let mut stale = current.clone();
    stale.audio[0].gain = 0.73;
    assert!(store
        .commit_selective_merge(&prepared, &stale, &keys)
        .is_err());
    assert_eq!(store.list().unwrap().len(), 2);
    assert_eq!(files(&historical), branch_before);
    assert_eq!(fs::read(&main).unwrap(), canonical);
    assert_eq!(files(&assets), input_before);

    let merged = store
        .commit_selective_merge(&prepared, &current, &keys)
        .unwrap();
    assert_eq!(merged.safety_revision.id.get(), 3);
    assert_eq!(merged.safety_revision.name, "Before merge #2");
    assert!(store
        .commit_selective_merge(&prepared, &current, &keys)
        .is_err());
    let (_, safety) = store.load(merged.safety_revision.id).unwrap();
    assert_eq!(safety, current);
    assert_eq!(store.list().unwrap().len(), 3);
    assert_eq!(files(&historical), branch_before);
    assert_eq!(fs::read(&main).unwrap(), canonical);
    assert_eq!(files(&assets), input_before);
    assert_eq!(store.load(base_rev.id).unwrap().1, base);
    assert_eq!(store.load(incoming_rev.id).unwrap().1, incoming);

    let mut expected = current.clone();
    expected.set_color_grade(a, grade).unwrap();
    expected
        .set_transition_graph(a, 250, incoming_graph)
        .unwrap();
    assert_eq!(merged.timeline, expected);
    assert_eq!(
        merged.timeline.transition_graph(b),
        current.transition_graph(b)
    );
    let saved = dir.join("accepted.kadrs");
    merged.timeline.save(&saved).unwrap();
    let reopened = Timeline::load(&saved).unwrap();
    assert_eq!(reopened, expected);
    // Inspect portable checkpoint media paths as serialized, independent
    // of load(), which necessarily resolves them for FFmpeg.
    let checkpoint: Value =
        serde_json::from_slice(&fs::read(store.directory().join("revision-0003.kbranch")).unwrap())
            .unwrap();
    assert_eq!(
        checkpoint["timeline"]["base"]["clips"][0]["media"]["path"],
        "A navy.mp4"
    );
    assert_eq!(checkpoint["timeline"]["audio"][0]["path"], "bed.wav");

    let dry = movie(&tools, &current, &dir.join("current.mp4"));
    let adopted = movie(&tools, &reopened, &dir.join("accepted.mp4"));
    let alternate = movie(&tools, &incoming, &dir.join("incoming.mp4"));
    assert_eq!(adopted.0, dry.0);
    assert_eq!(alternate.0, dry.0);
    assert_eq!(
        adopted.1, dry.1,
        "unaccepted gains cannot change one decoded PCM byte"
    );
    assert_ne!(
        alternate.1, dry.1,
        "incoming audio edits are audible, not a null fixture"
    );
    let original_db = band_rms(&dry.1, 100, 600);
    let incoming_db = band_rms(&alternate.1, 100, 600);
    assert!(original_db > 1800.0 && incoming_db < original_db * 0.98);
    let grade_before = patch(&dry.2, 6, 43, 35);
    let grade_after = patch(&adopted.2, 6, 43, 35);
    let graph_before = patch(&dry.2, 21, 12, 14);
    let graph_after = patch(&adopted.2, 21, 12, 14);
    let brush_before = patch(&dry.2, 54, 80, 42);
    let brush_after = patch(&adopted.2, 54, 80, 42);
    let outside = patch(&adopted.2, 54, 110, 50);
    assert!(
        grade_after - grade_before > 28.0,
        "{grade_before} → {grade_after}"
    );
    assert!(
        graph_before - graph_after > 24.0,
        "upper-left incoming under Sweep but outgoing under Iris: {graph_before} → {graph_after}"
    );
    assert!(
        (brush_after - brush_before).abs() < 3.0 && outside - brush_after > 50.0,
        "retained C freeze {brush_before} → {brush_after}; outside {outside} for source #{c}"
    );
    assert_eq!(files(&assets), input_before);
    assert_eq!(fs::read(&main).unwrap(), canonical);
    println!("confirmed {} exact PTS, {} identical PCM bytes, non-adopted audio RMS {original_db:.2} vs {incoming_db:.2}; real look {grade_before:.2} → {grade_after:.2}, selected Graph ROI {graph_before:.2} → {graph_after:.2}; preserved Brush {brush_before:.2}/{brush_after:.2} vs donor-independent outside {outside:.2}", dry.0.len(), dry.1.len());
}
