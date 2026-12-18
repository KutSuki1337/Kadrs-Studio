//! Motion DNA background output through actual persistence and public rendering.
//! Fixtures are generated locally; the reference is never a programme source.
use anyhow::{Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    motion_dna::{self, MotionBinding, MotionProfile, MotionQuality},
    timeline::{Overlay, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 128;
const H: usize = 72;
const FRAME: usize = W * H * 3 / 2;
const REF_W: usize = 320;
const REF_H: usize = 180;
const STRENGTH: f32 = 1.75;
const RATE: usize = 48_000;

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

fn ffprobe(tools: &MediaTools, media: &Path, args: &[&str]) -> Value {
    let name = format!("ffprobe{}", std::env::consts::EXE_SUFFIX);
    let adjacent = tools.ffmpeg().with_file_name(&name);
    let mut cmd = if adjacent.is_file() {
        command(&adjacent)
    } else {
        command(Path::new(&name))
    };
    serde_json::from_slice(&run(cmd
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(media)))
    .unwrap()
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .expect("integer ffprobe field")
}

fn field(x: i32, y: i32, seed: u64) -> f64 {
    let mut z = seed
        ^ (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (y as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 30;
    z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 27;
    z = z.wrapping_mul(0x94D0_49BB_1331_11EB);
    f64::from(((z ^ (z >> 31)) & 255) as u8)
}

fn texture(x: f64, y: f64, cell: f64, seed: u64) -> f64 {
    let (x, y) = (x / cell, y / cell);
    let (i, j) = (x.floor() as i32, y.floor() as i32);
    let (u, v) = (x - f64::from(i), y - f64::from(j));
    let top = field(i, j, seed) * (1.0 - u) + field(i + 1, j, seed) * u;
    let bottom = field(i, j + 1, seed) * (1.0 - u) + field(i + 1, j + 1, seed) * u;
    top * (1.0 - v) + bottom * v
}

fn make_reference(tools: &MediaTools, path: &Path) -> Result<()> {
    let mut cmd = ffmpeg(tools);
    let mut child = cmd
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "gray",
            "-video_size",
            "320x180",
            "-framerate",
            "24",
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-video_track_timescale",
            "120000",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .context("missing reference encode pipe")?;
    let mut pixels = vec![0_u8; REF_W * REF_H];
    for frame in 0..42 {
        let time = f64::from(frame) / 24.0;
        // An original camera-relative plane with known right/up drift,
        // zoom and clockwise roll. The separate center patch moves left.
        let (sin, cos) = (4.8 * time).to_radians().sin_cos();
        let scale = (0.068 * time).exp2();
        let (dx, dy) = (16.0 * time, -7.0 * time);
        let patch = 119.0 - 20.0 * time;
        for y in 0..REF_H {
            for x in 0..REF_W {
                let (px, py) = (x as f64 - 159.5 - dx, y as f64 - 89.5 - dy);
                let (u, v) = ((cos * px + sin * py) / scale, (cos * py - sin * px) / scale);
                let lum = if (patch..patch + 88.0).contains(&(x as f64)) && (59..121).contains(&y) {
                    24.0 + 0.82 * texture(x as f64 - patch + 50.0, y as f64, 3.35, 91)
                } else {
                    24.0 + 0.48 * texture(u, v, 3.35, 17)
                        + 0.29 * texture(u + v * 0.31, v - u * 0.14, 8.7, 37)
                        + 0.14 * texture(u, v, 16.3, 83)
                };
                pixels[y * REF_W + x] = lum.round().clamp(0.0, 255.0) as u8;
            }
        }
        stdin.write_all(&pixels)?;
    }
    drop(stdin);
    let out = child.wait_with_output()?;
    anyhow::ensure!(
        out.status.success(),
        "encode reference: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn movies(tools: &MediaTools, root: &Path, fps: u32) -> (Timeline, [PathBuf; 2]) {
    let base = root.join(format!("Labelled programme {fps}.mp4"));
    let target = root.join(format!("Overlay target {fps}.mp4"));
    let source = format!(
        "nullsrc=s=128x72:r={fps}:d=2.25,geq=lum='if(lt(Y,8),if(lt(X,108),if(mod(floor(N/pow(2,floor(X/12))),2),160,48),72),60+mod(floor(X/12)+floor(Y/8),41))':cb=116:cr=145"
    );
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            &source,
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.135*sin(2*PI*503*t)|0.1*sin(2*PI*719*t):s=48000:d=2.25",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-bf",
            "0",
            "-c:a",
            "alac",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&base));
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=64x36:r=24:d=1.5,geq=lum=213:cb=98:cr=109",
            "-an",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
        ])
        .arg(&target));

    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = fps;
    cut.append_video(tools.probe(&base).unwrap()).unwrap();
    cut.trim_video(0, 250, 2250).unwrap();
    cut.overlays.push(Overlay {
        id: 2,
        media: tools.probe(&target).unwrap(),
        in_ms: 125,
        out_ms: 1125,
        start_ms: 250,
        x: 0.25,
        y: 0.30,
        width: 0.375,
        opacity: 1.0,
    });
    cut.validate().unwrap();
    (cut, [base, target])
}

fn channels(
    base: &Timeline,
    profile: &MotionProfile,
    (xy, zoom, roll): (bool, bool, bool),
) -> Timeline {
    let mut profile = profile.clone();
    let sim = profile.similarity.as_mut().unwrap();
    sim.translation_enabled = xy;
    sim.zoom_enabled = zoom;
    sim.roll_enabled = roll;
    let mut cut = base.clone();
    cut.set_motion_binding(
        2,
        Some(MotionBinding {
            profile,
            strength: STRENGTH,
        }),
    )
    .unwrap();
    cut
}

fn render(tools: &MediaTools, cut: &Timeline, out: &Path) {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 384,
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, out, &settings, |_| {})
        .unwrap_or_else(|e| panic!("production render {out:?}: {e:#}"));
}

struct Audio {
    hash: Vec<String>,
    pcm: Vec<u8>,
}

fn prove_clocks_and_read_audio(tools: &MediaTools, path: &Path, fps: u32) -> Audio {
    let video = ffprobe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=codec_name,time_base,start_pts,duration_ts:frame=best_effort_timestamp",
        ],
    );
    let v = &video["streams"][0];
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["time_base"], format!("1/{fps}"));
    assert_eq!(integer(&v["start_pts"]), 0);
    assert_eq!(integer(&v["duration_ts"]), i64::from(2 * fps));
    let stamped = video["frames"].as_array().unwrap();
    assert_eq!(stamped.len(), 2 * fps as usize);
    for (i, entry) in stamped.iter().enumerate() {
        assert_eq!(integer(&entry["best_effort_timestamp"]), i as i64);
    }

    let audio = ffprobe(tools, path, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,time_base,start_pts,duration_ts,channels:packet=pts,duration,data_hash",
    ]);
    let a = &audio["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(integer(&a["start_pts"]), 0);
    assert_eq!(integer(&a["duration_ts"]), 2 * RATE as i64);
    assert_eq!(integer(&a["channels"]), 2);
    let packets = audio["packets"].as_array().unwrap();
    let mut cursor = -1024;
    let mut hashes = Vec::new();
    for packet in packets {
        assert_eq!(integer(&packet["pts"]), cursor);
        cursor += integer(&packet["duration"]);
        hashes.push(packet["data_hash"].as_str().unwrap().to_owned());
    }
    assert_eq!(cursor, 2 * RATE as i64);
    let pcm = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]));
    assert!(pcm.len() >= 2 * RATE * 4);
    assert!(pcm
        .chunks_exact(2)
        .any(|p| i16::from_le_bytes([p[0], p[1]]).unsigned_abs() > 2000));
    Audio { hash: hashes, pcm }
}

fn yuv(tools: &MediaTools, path: &Path, fps: u32) -> Vec<u8> {
    let decoded = run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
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
    assert_eq!(decoded.len(), 2 * fps as usize * FRAME);
    for (i, frame) in decoded.chunks_exact(FRAME).enumerate() {
        let label = (0..9).fold(0, |id, b| {
            id | (usize::from(frame[4 * W + 6 + b * 12] >= 104) << b)
        });
        assert_eq!(
            label,
            fps as usize / 4 + i,
            "source ordinal at {fps} fps programme frame {i}"
        );
    }
    decoded
}

fn footprint(frame: &[u8]) -> (f64, f64, usize, f64) {
    let points: Vec<_> = frame[..W * H]
        .iter()
        .enumerate()
        .filter_map(|(i, &y)| (y >= 188).then_some(((i % W) as f64, (i / W) as f64)))
        .collect();
    assert!(
        points.len() > 500,
        "bright V2 footprint with unambiguous threshold"
    );
    let n = points.len() as f64;
    let cx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let cy = points.iter().map(|p| p.1).sum::<f64>() / n;
    let mut cross = 0.0;
    let mut axis = 0.0;
    for (x, y) in points {
        cross += (x - cx) * (y - cy);
        axis += (x - cx).powi(2) - (y - cy).powi(2);
    }
    (
        cx,
        cy,
        n as usize,
        0.5 * (2.0 * cross).atan2(axis).to_degrees(),
    )
}

#[test]
fn genuine_background_profile_survives_apply_channel_edits_saved_programme_and_relocation(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let tools = MediaTools::discover()
        .context("native FFmpeg and ffprobe are required for this integration test")?;
    let cancel = AtomicBool::new(false);
    let reference = root.join("Motion source (never in programme).mp4");
    make_reference(&tools, &reference)?;
    let measured = motion_dna::analyze_similarity_background_pts(
        &tools,
        &tools.probe(&reference)?,
        250,
        1084,
        &cancel,
    )
    .context("background mode must measure the honest textured geometric edges")?;
    let measured_count = measured
        .samples
        .iter()
        .filter(|s| s.quality == MotionQuality::Measured)
        .count();
    assert!(measured_count >= 6, "real usable points: {measured_count}");
    let clock = measured.source_clock().unwrap().clone();
    assert!(clock.ticks.len() >= 12);
    let endpoint = measured.samples.last().unwrap();
    let endpoint_affine = measured
        .similarity
        .as_ref()
        .unwrap()
        .samples
        .last()
        .unwrap();
    assert!(endpoint.x > 0.015 && endpoint.y < -0.015, "{endpoint:?}");
    assert!(
        endpoint_affine.log2_zoom > 0.025 && endpoint_affine.roll_deg > 2.0,
        "{endpoint_affine:?}"
    );

    let preset = root.join("Measured.kmotion");
    motion_dna::write_new(&preset, &measured)?;
    let body = fs::read(&preset)?;
    let json: Value = serde_json::from_slice(&body)?;
    assert_eq!(json["version"], 3);
    let wire = String::from_utf8(body.clone())?;
    assert!(!wire.contains("never in programme") && !wire.contains("background"));
    let saved_profile = motion_dna::read(&preset)?;
    assert_eq!(saved_profile, measured);
    assert!(motion_dna::write_new(&preset, &saved_profile).is_err());
    assert_eq!(fs::read(&preset)?, body);

    // Nothing after Apply may depend on the analysis/reference input.
    let hidden_reference = root.join("Quarantined reference.mp4");
    fs::rename(&reference, &hidden_reference)?;
    assert!(!reference.exists());
    for fps in [24, 60, 120] {
        let (clean, originals) = movies(&tools, root, fps);
        let names =
            ["dry", "full", "xy", "similarity"].map(|v| root.join(format!("{fps}-{v}.mp4")));
        let active = channels(&clean, &saved_profile, (true, true, true));
        let xy = channels(&clean, &saved_profile, (true, false, false));
        let sim = channels(&clean, &saved_profile, (false, true, true));
        let project = root.join(format!("Edited {fps}.kadrs"));
        active.save(&project)?;
        let authored = fs::read(&project)?;
        assert_eq!(serde_json::from_slice::<Value>(&authored)?["version"], 27);
        let restored = Timeline::load(&project)?;
        assert_eq!(restored, active);
        for edited in [&restored, &xy, &sim] {
            assert_eq!(edited.base, clean.base);
            assert_eq!(edited.overlays, clean.overlays);
            assert_eq!(edited.duration_ms(), 2_000);
            let binding = edited.motion_binding(2).unwrap();
            assert_eq!(binding.profile.source_clock(), Some(&clock));
            assert_eq!(binding.profile.samples, saved_profile.samples);
            assert_eq!(
                binding.profile.similarity.as_ref().unwrap().samples,
                saved_profile.similarity.as_ref().unwrap().samples
            );
        }
        for (timeline, output) in [&clean, &restored, &xy, &sim].into_iter().zip(&names) {
            render(&tools, timeline, output);
        }

        let dry_audio = prove_clocks_and_read_audio(&tools, &names[0], fps);
        let dry = yuv(&tools, &names[0], fps);
        let first = fps as usize / 4;
        let end = first + fps as usize;
        let end_at = (end - 1) * FRAME;
        let end_frame = end_at..end_at + FRAME;
        let dry_end = footprint(&dry[end_frame.clone()]);
        let predicted_xy = [
            f64::from(endpoint.x) * f64::from(STRENGTH) * W as f64,
            f64::from(endpoint.y) * f64::from(STRENGTH) * H as f64,
        ];
        let expected_area_ratio =
            (2.0 * f64::from(endpoint_affine.log2_zoom) * f64::from(STRENGTH)).exp2();
        let expected_angle = f64::from(endpoint_affine.roll_deg) * f64::from(STRENGTH);
        let mut active_pixels = None;
        for (i, p) in names.iter().enumerate().skip(1) {
            let audio = prove_clocks_and_read_audio(&tools, p, fps);
            assert_eq!(
                audio.hash, dry_audio.hash,
                "AAC packet payloads changed for mode {i}"
            );
            assert!(audio.pcm == dry_audio.pcm, "PCM changed for mode {i}");
            let data = yuv(&tools, p, fps);
            assert!(data[..first * FRAME] == dry[..first * FRAME]);
            assert!(data[end * FRAME..] == dry[end * FRAME..]);
            assert!(
                data[end_frame.clone()] != dry[end_frame.clone()],
                "real mode {i} must affect picture"
            );
            let geom = footprint(&data[end_frame.clone()]);
            let shift = [geom.0 - dry_end.0, geom.1 - dry_end.1];
            let area = geom.2 as f64 / dry_end.2 as f64;
            match i {
                1 => active_pixels = Some(data),
                2 => {
                    assert!(
                        (shift[0] - predicted_xy[0]).abs() <= 2.0
                            && (shift[1] - predicted_xy[1]).abs() <= 2.0,
                        "observed XY {shift:?}, predicted {predicted_xy:?}"
                    );
                    assert_eq!(geom.2, dry_end.2, "XY alone cannot change bright area");
                    assert!(geom.3.abs() < 0.01, "XY alone cannot roll");
                }
                3 => {
                    assert!(
                        shift[0].abs() <= 2.2 && shift[1].abs() <= 2.2,
                        "similarity rotates around overlay center: {shift:?}"
                    );
                    assert!(
                        (area - expected_area_ratio).abs() <= 0.10 && area > 1.08,
                        "area {area}, expected {expected_area_ratio}"
                    );
                    assert!(
                        (geom.3 - expected_angle).abs() <= 2.7 && geom.3 > 2.0,
                        "roll {}, expected {expected_angle}",
                        geom.3
                    );
                }
                _ => unreachable!(),
            }
        }
        let all_channels = active_pixels.unwrap();
        assert!(all_channels[end_frame.clone()] != dry[end_frame]);
        let dry_program = tools.probe_baked_program(&names[0], fps)?;
        let full_program = tools.probe_baked_program(&names[1], fps)?;
        assert_eq!(dry_program.1, full_program.1);
        assert_eq!(full_program.1.frames(), 2 * u64::from(fps));
        let a = tools.preview_baked_program_frame(
            &dry_program.0,
            dry_program.1,
            (end - 1) as u64,
            W as u32,
            H as u32,
        )?;
        let b = tools.preview_baked_program_frame(
            &full_program.0,
            full_program.1,
            (end - 1) as u64,
            W as u32,
            H as u32,
        )?;
        assert_eq!(a.len(), W * H * 4);
        assert_eq!(a.len(), b.len());
        assert!(
            a != b,
            "the public Program decoder shows the actual applied effect"
        );
        assert_eq!(fs::read(&project)?, authored, "renders are non-destructive");

        if fps == 60 {
            let edited_path = root.join("XY-only edited.kadrs");
            xy.save(&edited_path)?;
            assert_eq!(Timeline::load(&edited_path)?, xy);
            let packed = root.join("Portable original directory");
            let receipt = write_portable_copy(&restored, &packed, &cancel)?;
            assert_eq!(
                receipt.assets, 2,
                "only true V1 and target overlay, never the Motion reference"
            );
            assert_eq!(verify_portable_copy(&packed, &cancel)?, receipt);
            for path in originals {
                fs::rename(
                    &path,
                    root.join(format!(
                        "Quarantined {}",
                        path.file_name().unwrap().to_string_lossy()
                    )),
                )?;
                assert!(!path.exists());
            }
            let relocated = root.join("Moved portable copy");
            fs::rename(&packed, &relocated)?;
            let checked = verify_portable_copy(&relocated, &cancel)?;
            let opened = Timeline::load(&checked.project_file)?;
            assert_eq!(opened.motion_binding(2), restored.motion_binding(2));
            assert!(opened.base.clips[0].media.path.starts_with(&relocated));
            assert!(opened.overlays[0].media.path.starts_with(&relocated));
            let output = root.join("Moved render.mp4");
            render(&tools, &opened, &output);
            assert!(yuv(&tools, &output, fps) == all_channels);
            let relocated_audio = prove_clocks_and_read_audio(&tools, &output, fps);
            assert_eq!(relocated_audio.hash, dry_audio.hash);
            assert!(relocated_audio.pcm == dry_audio.pcm);
        }
        println!("{fps} fps: {} coded PTS, {} byte-identical AAC packets & whole PCM across real channel edits; expected final XY {predicted_xy:?}, zoom ratio {expected_area_ratio:.3}, clockwise {expected_angle:.2}°", fps * 2, dry_audio.hash.len());
    }
    assert_eq!(motion_dna::read(&preset)?, saved_profile);
    assert!(hidden_reference.is_file() && !reference.exists());
    Ok(())
}
