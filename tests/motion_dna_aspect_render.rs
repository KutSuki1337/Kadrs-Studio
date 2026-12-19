//! Independent physical Motion DNA XY aspect oracle. Coefficients and
//! clock are controlled analytic inputs, not inferred from the video scorer.
//! Renders, PTS, AAC and the pixel positions are from genuine FFmpeg media.
#![cfg(target_os = "linux")]

use anyhow::{Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::{render_original_draft_cancelable, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    motion_dna::{
        self, MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        MotionSourceClock, SimilaritySample,
    },
    motion_dna_aspect::fit_xy_to_canvas,
    timeline::{Overlay, Timeline},
};
use serde_json::Value;
use std::{fs, path::Path, process::Command, sync::atomic::AtomicBool};

const LANDSCAPE: [u32; 2] = [320, 180];
const PORTRAIT: [u32; 2] = [180, 320];
// Nearest whole pixel fit for a square-pixel 9:16 reference, not 9:16
// itself (101.25 rounds to 101 on the 320×180 analysis grid).
const REFERENCE_PORTRAIT: [u32; 2] = [101, 180];
const TICKS: [u64; 3] = [0, 33033, 90000];
const XY: [[f32; 2]; 3] = [[0.0, 0.0], [0.1875, -0.15625], [-0.09375, 0.15625]];
const STRENGTH: f32 = 1.25;

fn coefficients() -> MotionProfile {
    let rows = [0, 367, 1_000];
    MotionProfile {
        samples: XY
            .into_iter()
            .zip(rows)
            .enumerate()
            .map(|(i, ([x, y], at_ms))| MotionSample {
                at_ms,
                x,
                y,
                confidence: [1.0, 0.82, 0.91][i],
                quality: if i == 0 {
                    MotionQuality::Anchor
                } else {
                    MotionQuality::Measured
                },
            })
            .collect(),
        similarity: Some(MotionSimilarity {
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 90000,
                first_pts: 713,
                ticks: TICKS.to_vec(),
            }),
            samples: [(0., 0.), (0.10, -7.), (-0.07, 8.)]
                .into_iter()
                .map(|(log2_zoom, roll_deg)| SimilaritySample {
                    log2_zoom,
                    roll_deg,
                })
                .collect(),
            translation_enabled: true,
            zoom_enabled: false,
            roll_enabled: false,
        }),
    }
}

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let o = cmd.output().with_context(|| format!("start {cmd:?}"))?;
    anyhow::ensure!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o.stdout)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args(["-nostdin", "-v", "error", "-filter_threads", "1"]);
    c
}

fn ffprobe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let beside = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if beside.is_file() {
        beside.as_path()
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&run(c
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path))?)?)
}

fn encode_base(tools: &MediaTools, path: &Path, [w, h]: [u32; 2], fps: u32) -> Result<()> {
    // At y=4, x=4+8*b contains bit b of the actual physical source
    // ordinal. The image below is patterned but never as light as PiP.
    let plate = format!("nullsrc=s={w}x{h}:r={fps}:d=1,format=yuv420p,geq=lum='if(lt(Y,8),if(mod(floor(N/pow(2,floor(X/8))),2),128,48),68+mod(floor(X/8)+floor(Y/8),23))':cb=116:cr=139");
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            &plate,
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=exprs='0.16*sin(2*PI*503*t)|0.22*sin(2*PI*719*t)':c=stereo:s=48000:d=1",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-crf",
            "0",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "alac",
        ])
        .arg(path))?;
    Ok(())
}

fn encode_overlay(tools: &MediaTools, path: &Path) -> Result<()> {
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=64x32:r=120:d=1,format=yuv420p,geq=lum=218:cb=83:cr=104",
            "-an",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-crf",
            "0",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-video_track_timescale",
            "120000",
        ])
        .arg(path))?;
    Ok(())
}

fn timeline(
    tools: &MediaTools,
    base: &Path,
    layer: &Path,
    [w, h]: [u32; 2],
    fps: u32,
) -> Result<(Timeline, u64)> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (w, h, fps);
    cut.append_video(tools.probe(base)?)?;
    let id = cut.fresh_id()?;
    cut.overlays.push(Overlay {
        id,
        media: tools.probe(layer)?,
        in_ms: 125,
        out_ms: 625,
        start_ms: 250,
        x: 0.375,
        y: 0.375,
        width: 0.20,
        opacity: 1.0,
    });
    Ok((cut, id))
}

fn with_profile(cut: &Timeline, id: u64, profile: MotionProfile) -> Result<Timeline> {
    let mut after = cut.clone();
    after.set_motion_binding(
        id,
        Some(MotionBinding {
            profile,
            strength: STRENGTH,
        }),
    )?;
    Ok(after)
}

fn render(tools: &MediaTools, cut: &Timeline, path: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, path, &settings, |_| {})
        .with_context(|| format!("compose {path:?}"))
}

fn decode_yuv(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .expect("integer probe field")
}

fn clocks_and_sound(
    tools: &MediaTools,
    path: &Path,
    [w, h]: [u32; 2],
    fps: u32,
) -> Result<(Value, Vec<u8>)> {
    let video = ffprobe(tools, path, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=codec_name,width,height,time_base,start_pts,duration_ts:frame=best_effort_timestamp",
    ])?;
    let stream = &video["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["time_base"], format!("1/{fps}"));
    assert_eq!(
        [integer(&stream["width"]), integer(&stream["height"])],
        [i64::from(w), i64::from(h)]
    );
    assert_eq!(integer(&stream["start_pts"]), 0);
    assert_eq!(integer(&stream["duration_ts"]), i64::from(fps));
    let samples = video["frames"]
        .as_array()
        .context("missing physical video frames")?;
    assert_eq!(samples.len(), fps as usize);
    for (n, item) in samples.iter().enumerate() {
        assert_eq!(integer(&item["best_effort_timestamp"]), n as i64);
    }

    let audio = ffprobe(tools, path, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,channels,time_base,start_pts,duration_ts:packet=pts,duration,data_hash,side_data_list",
    ])?;
    let stream = &audio["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(
        [
            integer(&stream["start_pts"]),
            integer(&stream["duration_ts"]),
            integer(&stream["channels"])
        ],
        [0, 48000, 2]
    );
    let packets = audio["packets"].as_array().context("missing AAC packets")?;
    let mut end = -1024;
    for p in packets {
        assert_eq!(integer(&p["pts"]), end);
        assert!(p["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:")));
        end += integer(&p["duration"]);
    }
    assert_eq!(end, 48_000);
    let pcm = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(pcm.len() >= 48_000 * 4);
    let mut maxima = [0; 2];
    let mut different = 0;
    for pair in pcm.chunks_exact(4).take(48_000) {
        let l = i16::from_le_bytes([pair[0], pair[1]]);
        let r = i16::from_le_bytes([pair[2], pair[3]]);
        maxima[0] = maxima[0].max(l.unsigned_abs());
        maxima[1] = maxima[1].max(r.unsigned_abs());
        different += usize::from(l != r);
    }
    assert!(
        maxima.into_iter().all(|v| v > 2000) && different > 40_000,
        "nontrivial stereo must really play"
    );
    Ok((audio, pcm))
}

// First interpolation compares observed PTS using cross-products. No
// calls to the fitted profile, renderer's sampled mapping or model time.
fn expected(k: usize, last: usize) -> [f64; 2] {
    let p = k as u64 * TICKS[2];
    let scale = last as u64;
    let upper = if p <= TICKS[1] * scale { 1 } else { 2 };
    let start = TICKS[upper - 1] * scale;
    let end = TICKS[upper] * scale;
    std::array::from_fn(|a| {
        (f64::from(XY[upper - 1][a]) * (end - p) as f64
            + f64::from(XY[upper][a]) * (p - start) as f64)
            / (end - start) as f64
            * f64::from(STRENGTH)
    })
}

type Box2 = [usize; 4];

fn bright_box(y: &[u8], w: usize) -> Option<Box2> {
    let mut rect = [w, y.len() / w, 0, 0];
    let mut count = 0;
    for (n, _) in y.iter().enumerate().filter(|(_, v)| **v > 170) {
        let (x, row) = (n % w, n / w);
        rect[0] = rect[0].min(x);
        rect[1] = rect[1].min(row);
        rect[2] = rect[2].max(x + 1);
        rect[3] = rect[3].max(row + 1);
        count += 1;
    }
    (count != 0).then(|| {
        assert_eq!(
            count,
            (rect[2] - rect[0]) * (rect[3] - rect[1]),
            "nonrectangular light plate {rect:?}"
        );
        rect
    })
}

fn marker_ordinal(y: &[u8], w: usize) -> usize {
    (0..7)
        .map(|b| usize::from(y[4 * w + 4 + 8 * b] > 88) << b)
        .sum()
}

fn exterior(a: &[u8], b: &[u8], w: usize, h: usize, old: Box2, new: Box2) {
    for (off, pw, ph, scale) in [
        (0, w, h, 1),
        (w * h, w / 2, h / 2, 2),
        (w * h * 5 / 4, w / 2, h / 2, 2),
    ] {
        let contains = |r: Box2, x, y| {
            (r[0] / scale..r[2] / scale).contains(&x) && (r[1] / scale..r[3] / scale).contains(&y)
        };
        for n in 0..pw * ph {
            let (x, y) = (n % pw, n / pw);
            if !contains(old, x, y) && !contains(new, x, y) {
                assert_eq!(
                    a[off + n],
                    b[off + n],
                    "changed exterior plane byte {off}+{n}"
                );
            }
        }
    }
}

#[test]
fn different_aspects_only_change_physical_pip_translation_and_survive_portable() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let profile = coefficients();
    profile.validate()?;
    for fps in [24, 60, 120] {
        for (case, canvas, reference, factors, anchor, size) in [
            (
                "portrait",
                PORTRAIT,
                LANDSCAPE,
                [1.0, 81.0 / 256.0],
                [68, 120],
                [36, 18],
            ),
            (
                "landscape",
                LANDSCAPE,
                REFERENCE_PORTRAIT,
                [101.0 / 320.0, 1.0],
                [120, 68],
                [64, 32],
            ),
        ] {
            let root = dir.path().join(format!("{case}-{fps}"));
            fs::create_dir(&root)?;
            let base = root.join("Moving physical ordinals.mov");
            let layer = root.join("Compact bright PiP.mp4");
            encode_base(&tools, &base, canvas, fps)?;
            encode_overlay(&tools, &layer)?;
            let (cut, id) = timeline(&tools, &base, &layer, canvas, fps)?;
            let fitted = fit_xy_to_canvas(&profile, reference, canvas)?;
            assert_eq!(fitted.samples[0], profile.samples[0]);
            assert_eq!(fitted.similarity, profile.similarity);
            let ordinary = with_profile(&cut, id, profile.clone())?;
            let adapted = with_profile(&cut, id, fitted.clone())?;
            let old = root.join("Per-axis baseline.mp4");
            let changed = root.join("Contain XY.mp4");
            render(&tools, &ordinary, &old)?;
            render(&tools, &adapted, &changed)?;
            let audio = clocks_and_sound(&tools, &old, canvas, fps)?;
            let new_audio = clocks_and_sound(&tools, &changed, canvas, fps)?;
            assert_eq!(audio.0, new_audio.0, "AAC packets and timings changed");
            assert!(audio.1 == new_audio.1, "decoded stereo PCM changed");

            let w = canvas[0] as usize;
            let h = canvas[1] as usize;
            let frame = w * h * 3 / 2;
            let (start, end) = (fps as usize / 4, 3 * fps as usize / 4);
            let a = decode_yuv(&tools, &old)?;
            let b = decode_yuv(&tools, &changed)?;
            assert_eq!(a.len(), frame * fps as usize);
            assert_eq!(a.len(), b.len());
            let mut max_change = [0; 2];
            for (n, (a, b)) in a.chunks_exact(frame).zip(b.chunks_exact(frame)).enumerate() {
                assert_eq!(
                    marker_ordinal(a, w),
                    n,
                    "{case} {fps}: physical source ordinal A/B"
                );
                assert_eq!(
                    marker_ordinal(b, w),
                    n,
                    "{case} {fps}: physical source ordinal after Fit"
                );
                if !(start..end).contains(&n) {
                    assert!(a == b, "{case} {fps} Program {n} changed outside PiP time");
                    assert!(bright_box(&b[..w * h], w).is_none());
                    continue;
                }
                let delta = expected(n - start, end - start - 1);
                let a_box = bright_box(&a[..w * h], w).context("unfitted PiP not displayed")?;
                let b_box = bright_box(&b[..w * h], w).context("fitted PiP not displayed")?;
                for (rect, scale) in [(a_box, [1.0, 1.0]), (b_box, factors)] {
                    assert_eq!(
                        [rect[2] - rect[0], rect[3] - rect[1]],
                        size,
                        "aspect fit moved but must not resize PiP"
                    );
                    for ax in 0..2 {
                        let physical =
                            (anchor[ax] as f64) + delta[ax] * f64::from(canvas[ax]) * scale[ax];
                        // Renderer snaps destination to its 2x2 chroma
                        // grid; tolerate at most 2 pixels from the analytic centre path.
                        assert!((rect[ax] as f64-physical).abs() <= 2.0,"{case} {fps} n={n} axis={ax} scale={scale:?} got {rect:?} expected {physical}");
                    }
                }
                exterior(a, b, w, h, a_box, b_box);
                for ax in 0..2 {
                    max_change[ax] = max_change[ax].max(a_box[ax].abs_diff(b_box[ax]));
                }
                if n == start {
                    assert_eq!([a_box[0], a_box[1]], anchor);
                    assert!(a == b, "fixed first anchor changed");
                }
            }
            let affected = if case == "portrait" { 1 } else { 0 };
            assert!(
                max_change[affected] >= 22 && max_change[1 - affected] == 0,
                "{case} {fps}: unexpected axis change {max_change:?}"
            );

            if case == "landscape" && fps == 24 {
                let same = fit_xy_to_canvas(&profile, LANDSCAPE, canvas)?;
                assert_eq!(serde_json::to_vec(&same)?, serde_json::to_vec(&profile)?);
                let output = root.join("Matching aspect.mp4");
                render(&tools, &with_profile(&cut, id, same)?, &output)?;
                assert!(
                    fs::read(&output)? == fs::read(&old)?,
                    "same aspect changes old MP4 bytes"
                );
            }

            if case == "portrait" && fps == 60 {
                // Feed the ordinary unproxied Draft backend an exact 1/2
                // raster of this portrait project. This tests that on the
                // render side the already-fitted curve stays in normalized
                // authored-canvas units (not the chooser's resize cutoff).
                let mut draft = adapted.clone();
                (draft.base.width, draft.base.height) = (90, 160);
                let draft_mp4 = root.join("Reduced draft raster.mp4");
                let cancel = AtomicBool::new(false);
                render_original_draft_cancelable(
                    &tools,
                    &draft,
                    &draft_mp4,
                    (canvas[0], canvas[1]),
                    &cancel,
                    |_| {},
                )?;
                assert_eq!(draft.motion_binding(id), adapted.motion_binding(id));
                let bytes = decode_yuv(&tools, &draft_mp4)?;
                let draft_frame = 90 * 160 * 3 / 2;
                assert_eq!(bytes.len(), fps as usize * draft_frame);
                for n in [start, start + (end - start) / 3, end - 1] {
                    let rect = bright_box(&bytes[n * draft_frame..n * draft_frame + 90 * 160], 90)
                        .context("reduced Draft did not paint PiP")?;
                    for ax in 0..2 {
                        let physical = [34.0, 60.0][ax]
                            + expected(n - start, end - start - 1)[ax]
                                * [90.0, 160.0][ax]
                                * factors[ax];
                        assert!(
                            (rect[ax] as f64 - physical).abs() <= 2.0,
                            "reduced Draft fitted path diverged at {n} axis {ax}"
                        );
                    }
                }

                let project = root.join("Fitted editable.kadrs");
                adapted.save(&project)?;
                assert_eq!(
                    serde_json::from_slice::<Value>(&fs::read(&project)?)?["version"],
                    27
                );
                let reopened = Timeline::load(&project)?;
                assert_eq!(reopened, adapted);
                let preset = root.join("Fitted coefficients.kmotion");
                motion_dna::write_new(&preset, &fitted)?;
                assert_eq!(
                    serde_json::from_slice::<Value>(&fs::read(&preset)?)?["version"],
                    3
                );
                assert_eq!(motion_dna::read(&preset)?, fitted);

                let packed = root.join("Initial portable");
                let receipt = write_portable_copy(&reopened, &packed, &cancel)?;
                assert_eq!(receipt.assets, 2);
                assert_eq!(receipt, verify_portable_copy(&packed, &cancel)?);
                let relocated = root.join("Moved portable");
                fs::rename(&packed, &relocated)?;
                fs::rename(&base, root.join("Held original A.mov"))?;
                fs::rename(&layer, root.join("Held original PiP.mp4"))?;
                assert!(!base.exists() && !layer.exists());
                let moved =
                    Timeline::load(&verify_portable_copy(&relocated, &cancel)?.project_file)?;
                assert_eq!(moved.motion_binding(id), adapted.motion_binding(id));
                let output = root.join("Copied portable export.mp4");
                render(&tools, &moved, &output)?;
                assert!(
                    fs::read(&output)? == fs::read(&changed)?,
                    "portable must not adapt twice or depend on original media paths"
                );
            }
            eprintln!("{case} {fps} FPS: max physical ΔXY={max_change:?}, exact {fps} video PTS, {} identical stereo AAC packets and whole PCM",audio.0["packets"].as_array().unwrap().len());
        }
    }
    Ok(())
}
