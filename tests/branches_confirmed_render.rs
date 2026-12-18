//! Confirmed-sibling BranchStore and the real H.264/AAC export path.
//! Each local source labels its source ordinal and asset in the picture and
//! carries a different, phase-known stereo waveform. No fixture is downloaded.
use kadrs::{
    branches::{BranchStore, RevisionId},
    branches_compare::{MergeChoice, MergeKey, MergeStatus},
    catalog_assets::sha256_hex,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    grade::ColorGrade,
    media::{command, MediaTools},
    rhythm::BeatMarker,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

const W: usize = 112;
const H: usize = 64;
const AREA: usize = W * H;
const YUV_BYTES: usize = AREA * 3 / 2;
const RATE: usize = 48_000;
const LENGTH_MS: usize = 3_250;
const TOTAL_SAMPLES: usize = LENGTH_MS * RATE / 1000;
const IN_MS: [usize; 3] = [250, 500, 750];
const BEGIN_MS: [usize; 3] = [0, 1_000, 2_250];
const SOURCE_NAMES: [&str; 3] = ["A slate.mp4", "B amber (clip).mp4", "C жемчуг.mp4"];
const BASE: Look = Look::new([0.0; 3], [1.0; 3]);
const CURRENT: Look = Look::new([0.16, 0.12, 0.0], [0.52, 0.77, 1.0]);
const INCOMING: Look = Look::new([0.0, -0.13, 0.21], [1.0, 0.34, 0.66]);
const MERGED: Look = Look::new([0.16, 0.12, 0.21], [0.52, 0.34, 0.66]);
const LEGACY: Look = Look::new([0.16, 0.12, 0.21], [0.52, 0.77, 0.66]);

#[derive(Clone, Copy)]
struct Look {
    brightness: [f32; 3],
    gain: [f32; 3],
}

impl Look {
    const fn new(brightness: [f32; 3], gain: [f32; 3]) -> Self {
        Self { brightness, gain }
    }

    fn edit(self, base: &Timeline, ids: [u64; 3]) -> Timeline {
        let mut cut = base.clone();
        for (i, id) in ids.into_iter().enumerate() {
            assert_eq!(cut.base.clips[i].id, id);
            cut.set_color_grade(
                id,
                ColorGrade {
                    brightness: self.brightness[i],
                    ..ColorGrade::default()
                },
            )
            .unwrap();
            cut.base.clips[i].volume = self.gain[i];
        }
        cut.validate().unwrap();
        cut
    }
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = command(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn ffprobe(tools: &MediaTools, path: &Path, args: &[&str]) -> Value {
    let name = format!("ffprobe{}", std::env::consts::EXE_SUFFIX);
    let adjacent = tools.ffmpeg().with_file_name(&name);
    let mut cmd = if adjacent.is_file() {
        command(&adjacent)
    } else {
        command(Path::new(&name))
    };
    let out = run(cmd
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path));
    serde_json::from_slice(&out).unwrap()
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("not an integer: {v}"))
}

fn rational(v: &Value) -> (i64, i64) {
    let (n, d) = v.as_str().unwrap().split_once('/').unwrap();
    (n.parse().unwrap(), d.parse().unwrap())
}

fn tones(asset: usize, ch: usize) -> (usize, usize, usize) {
    (
        [503, 719, 1_013][asset] + ch * 138,
        [283, 431, 557][asset] + ch * 112,
        7 + asset * 3 + ch * 2,
    )
}

fn audio_expr(asset: usize, ch: usize) -> String {
    let (f, g, m) = tones(asset, ch);
    format!("0.18*(0.65+0.25*sin(2*PI*{m}*t))*sin(2*PI*{f}*t)+0.031*sin(2*PI*{g}*t)")
}

fn analytic_audio(asset: usize, ch: usize, source_sample: usize) -> f64 {
    let (f, g, m) = tones(asset, ch);
    let phase = TAU * source_sample as f64 / RATE as f64;
    0.18 * (0.65 + 0.25 * (m as f64 * phase).sin()) * (f as f64 * phase).sin()
        + 0.031 * (g as f64 * phase).sin()
}

fn make_source(tools: &MediaTools, path: &Path, asset: usize, fps: usize) {
    // 8 low bits: native source presentation ordinal; upper 2: source ID
    // (1/2/3). Y49/189 is intentionally far from the 119 decision boundary,
    // including under every tested brightness edit. Outside the banner,
    // flat neutral Y112 provides an independent absolute grade measurement.
    let label = (asset + 1) * 256;
    let video = format!(
        "nullsrc=s={W}x{H}:r={fps}:d=2,geq=lum='if(lt(Y,12),if(lt(X,100),if(mod(floor((N+{label})/pow(2,floor(X/10))),2),189,49),109),if(lt(Y,43),112,126+mod(floor(X/14)+{asset},5)*8))':cb=128:cr=128"
    );
    let stereo = format!(
        "aevalsrc={}|{}:s={RATE}:d=2:c=stereo",
        audio_expr(asset, 0),
        audio_expr(asset, 1),
    );
    run(ffmpeg(tools)
        .args(["-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &stereo])
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "alac",
            "-sample_fmt",
            "s16p",
            "-video_track_timescale",
            "120000",
        ])
        .arg(path));
}

fn fixture(tools: &MediaTools, bundle: &Path, fps: usize) -> (Timeline, [u64; 3], [PathBuf; 3]) {
    let paths = SOURCE_NAMES.map(|name| bundle.join(name));
    let mut base = Timeline::default();
    base.base.width = W as u32;
    base.base.height = H as u32;
    base.base.fps = fps as u32;
    let ids = std::array::from_fn(|i| {
        make_source(tools, &paths[i], i, fps);
        let media = tools.probe(&paths[i]).unwrap();
        assert!(media.has_audio);
        assert_eq!(media.duration_ms, 2_000);
        let id = base.append_video(media).unwrap();
        base.trim_video(i, IN_MS[i] as u64, (IN_MS[i] + 1000) as u64)
            .unwrap();
        id
    });
    base.set_gap_before(ids[2], 250).unwrap();
    base.set_beat_markers(vec![BeatMarker {
        id: 133,
        sample: 48_007,
    }])
    .unwrap();
    assert_eq!(base.duration_ms(), LENGTH_MS as u64);
    base.validate().unwrap();
    (base, ids, paths)
}

fn historical(store: &BranchStore, id: RevisionId) -> PathBuf {
    store
        .directory()
        .join(format!("revision-{:04}.kbranch", id.get()))
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

fn protect(store: &BranchStore, count: usize, immutable: &[(PathBuf, Vec<u8>)]) {
    assert_eq!(store.list().unwrap().len(), count);
    assert_eq!(fs::read_dir(store.directory()).unwrap().count(), count);
    for (path, before) in immutable {
        assert_eq!(read(path), *before, "unexpected write to {path:?}");
    }
}

#[derive(PartialEq)]
struct Movie {
    yuv: Vec<u8>,
    pcm: Vec<[i16; 2]>,
}

impl Movie {
    fn video_frames(&self, from: usize, to: usize, fps: usize) -> &[u8] {
        &self.yuv[from * fps / 1000 * YUV_BYTES..to * fps / 1000 * YUV_BYTES]
    }

    fn audio_frames(&self, from: usize, to: usize) -> &[[i16; 2]] {
        &self.pcm[from * RATE / 1000..to * RATE / 1000]
    }
}

fn export(tools: &MediaTools, cut: &Timeline, path: &Path, fps: usize) -> Movie {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 384,
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, path, &settings, |_| {})
        .unwrap_or_else(|e| panic!("export {path:?}: {e:#}"));
    let v = ffprobe(
        tools, path, &[
            "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
            "stream=codec_name,width,height,time_base,avg_frame_rate,start_pts,duration_ts:frame=best_effort_timestamp",
        ],
    );
    let stream = &v["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(
        (integer(&stream["width"]), integer(&stream["height"])),
        (W as i64, H as i64)
    );
    assert_eq!(rational(&stream["avg_frame_rate"]), (fps as i64, 1));
    assert_eq!(integer(&stream["start_pts"]), 0);
    let (n, d) = rational(&stream["time_base"]);
    let frames = LENGTH_MS * fps / 1000;
    assert_eq!(
        integer(&stream["duration_ts"]) * n * fps as i64,
        frames as i64 * d
    );
    let stamps = v["frames"].as_array().unwrap();
    assert_eq!(stamps.len(), frames);
    for (i, f) in stamps.iter().enumerate() {
        assert_eq!(
            integer(&f["best_effort_timestamp"]) * n * fps as i64,
            i as i64 * d
        );
    }

    let a = ffprobe(
        tools, path, &[
            "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_entries",
            "stream=codec_name,time_base,channels,sample_rate,start_pts,duration_ts:packet=pts,duration,side_data_list",
        ],
    );
    let stream = &a["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(integer(&stream["channels"]), 2);
    assert_eq!(integer(&stream["sample_rate"]), RATE as i64);
    assert_eq!(rational(&stream["time_base"]), (1, RATE as i64));
    assert_eq!(integer(&stream["start_pts"]), 0);
    assert_eq!(integer(&stream["duration_ts"]), TOTAL_SAMPLES as i64);
    let packets = a["packets"].as_array().unwrap();
    assert_eq!(integer(&packets[0]["pts"]), -1024);
    assert!(packets[0]["side_data_list"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["skip_samples"] == 1024));
    let mut next = 0;
    for packet in &packets[1..] {
        assert_eq!(integer(&packet["pts"]), next);
        let duration = integer(&packet["duration"]);
        assert!((1..=1024).contains(&duration));
        next += duration;
    }
    assert_eq!(next, TOTAL_SAMPLES as i64);

    let yuv = run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]));
    assert_eq!(yuv.len(), frames * YUV_BYTES);
    let bytes = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]));
    assert_eq!(bytes.len() % 4, 0);
    let samples = bytes.len() / 4;
    // AAC decoder padding is not part of the authored programme; packet
    // duration above separately requires the exact 156000 presented samples.
    assert!((TOTAL_SAMPLES..TOTAL_SAMPLES + 1024).contains(&samples));
    let pcm = bytes
        .chunks_exact(4)
        .take(TOTAL_SAMPLES)
        .map(|b| {
            [
                i16::from_le_bytes([b[0], b[1]]),
                i16::from_le_bytes([b[2], b[3]]),
            ]
        })
        .collect();
    Movie { yuv, pcm }
}

fn prove_picture(movie: &Movie, look: Look, fps: usize) {
    for (i, picture) in movie.yuv.chunks_exact(YUV_BYTES).enumerate() {
        let active = BEGIN_MS.into_iter().enumerate().find(|(_, start)| {
            let first = *start * fps / 1000;
            (first..first + fps).contains(&i)
        });
        let Some((asset, start)) = active else {
            assert!(
                picture[..AREA].iter().all(|y| *y == 16),
                "black gap frame {i}"
            );
            assert!(picture[AREA..].iter().all(|uv| *uv == 128));
            continue;
        };
        let label = (0..10).fold(0, |bits, b| {
            bits | (usize::from(picture[6 * W + 5 + b * 10] >= 119) << b)
        });
        let source_ordinal = IN_MS[asset] * fps / 1000 + i - start * fps / 1000;
        assert_eq!(
            label,
            (asset + 1) * 256 + source_ordinal,
            "decoded label at {fps}fps frame {i}"
        );
        let luma = f32::from(picture[28 * W + 55]);
        let want = 112.0 + 255.0 * look.brightness[asset];
        // FFmpeg eq quantizes fixed-point luma; no strict claim about
        // rounding individual ticks. CRF0 makes independent spatial/frame
        // comparisons outside a grade exact with no H.264 spill.
        assert!(
            (luma - want).abs() <= 5.0,
            "frame {i}: Y {luma}, predicted {want}"
        );
        assert!(picture[AREA..].iter().all(|uv| *uv == 128));
    }
}

fn relative_pcm(actual: &[[i16; 2]], expected: &[[i16; 2]]) -> f64 {
    assert_eq!(actual.len(), expected.len());
    let (diff2, reference2) = actual
        .iter()
        .zip(expected)
        .flat_map(|(a, b)| a.iter().zip(b))
        .fold((0.0, 0.0), |(diff, norm), (&a, &b)| {
            (
                diff + (f64::from(a) - f64::from(b)).powi(2),
                norm + f64::from(b).powi(2),
            )
        });
    (diff2 / reference2).sqrt()
}

fn prove_audio(movie: &Movie, look: Look) -> f64 {
    // Quantify real AAC residual. The sample-accurate waveform and offsets
    // are independently known; no alignment estimates can hide a slip.
    // Use multiple interior windows on both sides of source/clip boundaries;
    // codec transients in the first/last 85ms are not asserted lossless.
    let mut max_error: f64 = 0.0;
    for (asset, start) in BEGIN_MS.into_iter().enumerate() {
        for (a, b) in [(85, 205), (350, 650), (795, 915)] {
            let from = (start + a) * RATE / 1000;
            let to = (start + b) * RATE / 1000;
            let source = (IN_MS[asset] + a) * RATE / 1000;
            for ch in 0..2 {
                let (mut yy, mut xx, mut yx) = (0.0, 0.0, 0.0);
                for (j, stereo) in movie.pcm[from..to].iter().enumerate() {
                    let y = f64::from(stereo[ch]) / 32768.0;
                    let x = analytic_audio(asset, ch, source + j);
                    (yy, xx, yx) = (yy + y * y, xx + x * x, yx + y * x);
                }
                let gain = f64::from(look.gain[asset]);
                let ratio = yx / xx;
                let error = ((yy + gain * gain * xx - 2.0 * gain * yx) / (gain * gain * xx))
                    .max(0.0)
                    .sqrt();
                assert!(
                    (ratio - gain).abs() <= 0.015,
                    "source {asset}, ch {ch}: gain {ratio} vs {gain}"
                );
                assert!(
                    error < 0.028,
                    "source {asset}, ch {ch}: absolute phase/gain relative RMS {error}"
                );
                max_error = max_error.max(error);
            }
        }
    }
    assert!(movie
        .audio_frames(2_080, 2_170)
        .iter()
        .flatten()
        .all(|x| x.abs() <= 1));
    max_error
}

#[test]
fn confirmed_sibling_choices_survive_real_av_export_on_all_native_clocks() {
    let tools = MediaTools::discover().expect("real export tests require local FFmpeg and ffprobe");
    for fps in [24, 60, 120] {
        let scratch = tempfile::tempdir().unwrap();
        let raw_sources = scratch.path().join("raw sources");
        fs::create_dir(&raw_sources).unwrap();
        let (mut base, [a, b, c], originals) = fixture(&tools, &raw_sources, fps);
        let ids = [a, b, c];
        let bundle = scratch.path().join("edit bundle");
        let cancel = AtomicBool::new(false);
        // Start with the editor's actual project-only portable writer. An
        // ordinary save of an already canonical snapshot keeps absolute
        // paths, whereas this fresh bundle really has relative references.
        let seeded = write_portable_copy(&CURRENT.edit(&base, ids), &bundle, &cancel).unwrap();
        let main = seeded.project_file.clone();
        let current = Timeline::load(&main).unwrap();
        let assets: [PathBuf; 3] =
            std::array::from_fn(|i| current.base.clips[i].media.path.clone());
        let original_bytes = originals.each_ref().map(|path| read(path));
        for (i, copied) in assets.iter().enumerate() {
            assert_eq!(read(copied), original_bytes[i]);
            base.base.clips[i].media.path = copied.clone();
        }
        assert_eq!(current, CURRENT.edit(&base, ids));
        let incoming = INCOMING.edit(&base, ids);
        let expected = MERGED.edit(&base, ids);
        let store = BranchStore::for_project(&main).unwrap();
        let root = store.snapshot("Original", &base).unwrap();
        let mut forbidden = base.clone();
        forbidden.trim_video(0, 500, 1500).unwrap();
        assert!(store
            .snapshot_child("Timing was edited", &forbidden, root.id)
            .is_err());
        assert_eq!(store.list().unwrap().len(), 1);
        let left = store.snapshot_child("Current", &current, root.id).unwrap();
        let right = store
            .snapshot_child("Incoming", &incoming, root.id)
            .unwrap();
        let v1 = store
            .snapshot("Old unanchored incoming", &incoming)
            .unwrap();
        assert_eq!(
            (root.parent, left.parent, right.parent, v1.parent),
            (None, Some(root.id), Some(root.id), None)
        );
        let immutable: Vec<_> = assets
            .into_iter()
            .chain([main.clone(), seeded.manifest_file.clone()])
            .chain(
                [root.id, left.id, right.id, v1.id]
                    .into_iter()
                    .map(|id| historical(&store, id)),
            )
            .map(|p| {
                let bytes = read(&p);
                (p, bytes)
            })
            .collect();
        let root_sha = sha256_hex(&read(&historical(&store, root.id)));
        for id in [left.id, right.id] {
            let json: Value = serde_json::from_slice(&read(&historical(&store, id))).unwrap();
            assert_eq!(json["version"], 2);
            assert_eq!(json["parent"]["id"], root.id.get());
            assert_eq!(json["parent"]["sha256"], root_sha);
            assert_eq!(
                json["timeline"]["base"]["clips"][2]["media"]["path"],
                "media/input-003.mp4"
            );
        }
        assert!(store
            .prepare_sibling_merge(left.id, v1.id, &current)
            .is_err());
        let plan = store
            .prepare_sibling_merge(left.id, right.id, &current)
            .unwrap();
        assert_eq!(plan.base.as_ref(), Some(&root));
        assert_eq!(plan.confirmed_current(), Some(&left));
        assert_eq!(plan.incoming, right);
        assert_eq!(plan.plan.rows().len(), 6);
        for (id, status) in [
            (a, MergeStatus::Current),
            (b, MergeStatus::Conflict),
            (c, MergeStatus::Incoming),
        ] {
            for key in [MergeKey::ClipLook(id), MergeKey::ClipVolume(id)] {
                let row = plan.plan.rows().iter().find(|r| r.key == key).unwrap();
                assert_eq!(row.status, status);
                assert!(row.base.is_some());
            }
        }
        use MergeChoice::{KeepCurrent, TakeIncoming};
        let choices = [
            (MergeKey::ClipLook(b), KeepCurrent),
            (MergeKey::ClipVolume(b), TakeIncoming),
            (MergeKey::ClipLook(c), TakeIncoming),
            (MergeKey::ClipVolume(c), TakeIncoming),
        ];
        assert!(store
            .commit_sibling_merge(&plan, &current, &choices[1..])
            .is_err());
        let mut prohibited = choices.to_vec();
        prohibited.push((MergeKey::ClipVolume(a), TakeIncoming));
        assert!(store
            .commit_sibling_merge(&plan, &current, &prohibited)
            .is_err());
        let mut stale = current.clone();
        stale.base.clips[0].volume = 0.81;
        assert!(store.commit_sibling_merge(&plan, &stale, &choices).is_err());
        protect(&store, 4, &immutable);
        let merged = store
            .commit_sibling_merge(&plan, &current, &choices)
            .unwrap();
        assert_eq!(merged.timeline, expected);
        assert_eq!(merged.safety_revision.id.get(), 5);
        assert_eq!(merged.safety_revision.parent, None);
        assert_eq!(store.load(merged.safety_revision.id).unwrap().1, current);
        let safety_path = historical(&store, merged.safety_revision.id);
        let safety_bytes = read(&safety_path);
        let safety: Value = serde_json::from_slice(&safety_bytes).unwrap();
        assert_eq!(safety["version"], 1);
        assert!(safety.get("parent").is_none());
        assert!(store
            .commit_sibling_merge(&plan, &current, &choices)
            .is_err());
        protect(&store, 5, &immutable);

        // Legacy explicit-base comparison and application still behave as
        // before: unanchored v1 branch is valid; a conflict cannot be taken.
        let manual = store
            .prepare_selective_merge(Some(root.id), v1.id, &current)
            .unwrap();
        assert!(manual.confirmed_current().is_none());
        let keys = [MergeKey::ClipLook(c), MergeKey::ClipVolume(c)];
        assert!(store
            .commit_selective_merge(&manual, &current, &[MergeKey::ClipVolume(b)])
            .is_err());
        protect(&store, 5, &immutable);
        let legacy = store
            .commit_selective_merge(&manual, &current, &keys)
            .unwrap();
        assert_eq!(legacy.timeline, LEGACY.edit(&base, ids));
        assert_eq!(legacy.safety_revision.parent, None);
        protect(&store, 6, &immutable);
        assert_eq!(read(&safety_path), safety_bytes);

        let render = |name, cut| export(&tools, cut, &scratch.path().join(name), fps);
        let check = |name, cut, look| {
            let movie = render(name, cut);
            prove_picture(&movie, look, fps);
            let residual = prove_audio(&movie, look);
            (movie, residual)
        };
        let (base_movie, base_e) = check("base.mp4", &base, BASE);
        let (current_movie, current_e) = check("current.mp4", &current, CURRENT);
        let (incoming_movie, incoming_e) = check("incoming.mp4", &incoming, INCOMING);
        let (adopted, adopted_e) = check("confirmed.mp4", &merged.timeline, MERGED);
        let (old, old_e) = check("legacy.mp4", &legacy.timeline, LEGACY);
        let keep = adopted.video_frames(0, 2_000, fps);
        let take = adopted.video_frames(2_250, 3_250, fps);
        let gap = adopted.video_frames(2_000, 2_250, fps);
        assert!(keep == current_movie.video_frames(0, 2_000, fps));
        assert!(take == incoming_movie.video_frames(2_250, 3_250, fps));
        assert!(gap == base_movie.video_frames(2_000, 2_250, fps));
        assert!(keep != incoming_movie.video_frames(0, 2_000, fps));
        assert!(take != current_movie.video_frames(2_250, 3_250, fps));
        // Legacy selects identical picture changes, but can't choose the
        // conflicting B gain. The gain actually changes audio, not picture.
        assert!(adopted.yuv == old.yuv);
        let left_error = relative_pcm(
            adopted.audio_frames(85, 915),
            current_movie.audio_frames(85, 915),
        );
        let mid_error = relative_pcm(
            adopted.audio_frames(1_085, 1_915),
            incoming_movie.audio_frames(1_085, 1_915),
        );
        let right_error = relative_pcm(
            adopted.audio_frames(2_335, 3_165),
            incoming_movie.audio_frames(2_335, 3_165),
        );
        assert!(left_error < 0.02 && mid_error < 0.02 && right_error < 0.02);
        assert!(
            relative_pcm(
                adopted.audio_frames(1_085, 1_915),
                old.audio_frames(1_085, 1_915)
            ) > 0.5
        );

        // The product saves only the explicitly requested project. Moving the
        // complete companion directory is a scoped test, not a Pack feature.
        let saved = bundle.join("confirmed copy.kadrs");
        merged.timeline.save(&saved).unwrap();
        assert_eq!(Timeline::load(&saved).unwrap(), expected);
        if fps == 24 {
            let project_only = scratch.path().join("official project-only copy");
            let cancel = AtomicBool::new(false);
            let receipt = write_portable_copy(&merged.timeline, &project_only, &cancel).unwrap();
            assert_eq!(
                verify_portable_copy(&project_only, &cancel).unwrap(),
                receipt
            );
            assert_eq!(receipt.assets, 3);
            assert!(
                BranchStore::for_project(&receipt.project_file)
                    .unwrap()
                    .list()
                    .unwrap()
                    .is_empty(),
                "portable project-only copy never packs branch history"
            );
        }
        let moved = scratch.path().join("relocated package");
        fs::rename(&bundle, &moved).unwrap();
        let moved_main = moved.join(main.file_name().unwrap());
        let moved_store = BranchStore::for_project(&moved_main).unwrap();
        let moved_current = Timeline::load(&moved_main).unwrap();
        let relocated_base = moved_store.load(root.id).unwrap().1;
        let moved_expected = MERGED.edit(&relocated_base, ids);
        for (i, clip) in moved_expected.base.clips.iter().enumerate() {
            assert_eq!(
                clip.media.path,
                moved.join(format!("media/input-{:03}.mp4", i + 1))
            );
            assert!(clip.media.path.is_file());
        }
        let relocated_receipt = verify_portable_copy(&moved, &cancel).unwrap();
        assert_eq!(relocated_receipt.bytes, seeded.bytes);
        assert_eq!(relocated_receipt.assets, seeded.assets);
        let rebound = moved_store
            .prepare_sibling_merge(left.id, right.id, &moved_current)
            .unwrap();
        assert_eq!(rebound.confirmed_current(), Some(&left));
        let replayed = moved_store
            .commit_sibling_merge(&rebound, &moved_current, &choices)
            .unwrap();
        assert_eq!(replayed.timeline, moved_expected);
        assert_eq!(
            moved_store.load(replayed.safety_revision.id).unwrap().1,
            moved_current
        );
        assert_eq!(replayed.safety_revision.id.get(), 7);
        let moved_immutable: Vec<_> = immutable
            .into_iter()
            .map(|(p, bytes)| (moved.join(p.strip_prefix(&bundle).unwrap()), bytes))
            .collect();
        protect(&moved_store, 7, &moved_immutable);
        assert_eq!(originals.each_ref().map(|path| read(path)), original_bytes);
        let (relocated, relocated_e) = check("relocated.mp4", &replayed.timeline, MERGED);
        assert!(relocated.yuv == adopted.yuv);
        // Both exports are the same snapshot with rewritten source locations.
        // The exact decoded stereo should agree, including AAC boundary bleed.
        assert!(relocated.pcm == adopted.pcm);
        println!(
            "{fps}fps: {} labelled/black video frames × 6, {} exact AAC presentation samples × 6; untouched A/B YUV sha256 {}, C incoming YUV {}, gap {}; AAC rel RMS unaffected A {:.5}, chosen B {:.5}, chosen C {:.5}; max phase/gain PCM residual {:.5}",
            LENGTH_MS * fps / 1000,
            TOTAL_SAMPLES,
            sha256_hex(keep),
            sha256_hex(take),
            sha256_hex(gap),
            left_error,
            mid_error,
            right_error,
            [base_e, current_e, incoming_e, adopted_e, old_e, relocated_e].into_iter().fold(0.0_f64, f64::max),
        );
    }
}
