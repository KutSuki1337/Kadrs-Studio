//! Independent phase/alpha oracle with real lossless source frames and FFmpeg.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    timeline::{Overlay, Timeline, TrackKind, TrackMatte, TrackMatteMode},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

const W: usize = 192;
const H: usize = 120;
const Y: usize = W * H;
const BYTES: usize = Y * 3 / 2;
const X0: usize = 48;
const Y0: usize = 24;
const TW: usize = 96;
const TH: usize = 64;
const DW: usize = 48;
const DH: usize = 72;
const BACKGROUND: u8 = 46;
const TARGET_ID: u64 = 20;
const DONOR_ID: u64 = 21;
const WITNESS_ID: u64 = 22;
const HALF: u64 = 500;
const QUARTER: u64 = 250;

fn ff(tools: &MediaTools) -> Command {
    let mut ff = command(tools.ffmpeg());
    ff.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-threads",
        "1",
    ]);
    ff
}

fn output(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("{cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn run_source(mut cmd: Command, n: usize, mut frame: impl FnMut(usize) -> Vec<u8>) -> Result<()> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = (|| -> Result<()> {
        let mut pipe = child.stdin.take().context("missing raw input pipe")?;
        for i in 0..n {
            pipe.write_all(&frame(i))?;
        }
        Ok(())
    })();
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "Source encode: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    result
}

fn base_source(tools: &MediaTools, p: &Path, fps: usize) -> Result<()> {
    let mut c = ff(tools);
    c.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv420p",
        "-video_size",
        "192x120",
        "-framerate",
        &fps.to_string(),
        "-i",
        "pipe:0",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.17*sin(2*PI*457*t)|0.10*sin(2*PI*691*t):s=48000:d=1.5",
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "0",
        "-bf",
        "0",
        "-threads:v",
        "1",
        "-video_track_timescale",
        "120000",
        "-c:a",
        "alac",
    ])
    .arg(p);
    run_source(c, fps * 3 / 2, |n| {
        let mut f = vec![128; BYTES];
        f[..Y].fill(BACKGROUND);
        // Full programme original-index barcode over untouched top left.
        for y in 0..8 {
            for x in 0..40 {
                f[y * W + x] = if n & (1 << (x / 4)) != 0 { 215 } else { 23 };
            }
        }
        f
    })
}

fn target_value(ordinal: usize) -> u8 {
    // Every visible original has a different luma in a local span of 47.
    (224 - (ordinal % 47) * 2) as u8
}

fn donor_rgba(ordinal: usize, x: usize, y: usize) -> [u8; 4] {
    let mid = (20 + (ordinal % 97) * 2) as u8;
    let hsv = match (x / 8, y < DH / 2) {
        (0, _) => [0, 0, 0],
        (1, _) => [128, 128, 128],
        (2, _) => [255, 255, 255],
        (3, true) => [238, 58, 20], // colored luma, not any RGB component
        (3, false) => [37, 199, 101],
        (4, true) => [mid, mid, mid], // time-varying mask identifying source trim
        (4, false) => [255 - mid, 255 - mid, 255 - mid],
        _ => [250, 250, 250],
    };
    // Two full columns are transparent in donor's own stored RGBA,
    // including the white witness. They still provide luma when linked.
    let a = if (16..32).contains(&x) { 0 } else { 255 };
    [hsv[0], hsv[1], hsv[2], a]
}

fn rgba_source(tools: &MediaTools, p: &Path, fps: usize, donor: bool) -> Result<()> {
    let (w, h) = if donor { (DW, DH) } else { (TW, TH) };
    let mut c = ff(tools);
    c.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "rgba",
        "-video_size",
        &format!("{w}x{h}"),
        "-framerate",
        &fps.to_string(),
        "-i",
        "pipe:0",
        "-an",
        "-c:v",
        "qtrle",
        "-pix_fmt",
        "argb",
        "-threads:v",
        "1",
        "-video_track_timescale",
        "120000",
    ])
    .arg(p);
    run_source(c, fps * 3 / 2, |n| {
        let mut f = vec![0; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let rgba = if donor {
                    donor_rgba(n, x, y)
                } else {
                    let t = target_value(n);
                    [t, t, t, [0, 64, 128, 255][y / 16]]
                };
                f[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&rgba);
            }
        }
        f
    })
}

fn decode(tools: &MediaTools, p: &Path, format: &str) -> Result<Vec<u8>> {
    output(ff(tools).arg("-i").arg(p).args([
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        format,
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

fn probe(tools: &MediaTools, p: &Path, select: &str, entries: &str, frames: bool) -> Result<Value> {
    let ffprobe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut c = command(&ffprobe);
    c.args([
        "-v",
        "error",
        "-select_streams",
        select,
        "-show_streams",
        "-show_entries",
        entries,
    ]);
    if frames {
        c.arg("-show_frames");
    } else {
        c.args(["-show_packets", "-show_data_hash", "sha256"]);
    }
    let bytes = output(c.args(["-of", "json"]).arg(p))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn video_clock(tools: &MediaTools, p: &Path, fps: usize, count: usize) -> Result<Vec<i64>> {
    let j = probe(tools, p, "v:0", "stream=time_base:frame=pts", true)?;
    let v = j["streams"][0]["time_base"]
        .as_str()
        .context("missing video time base")?;
    let (a, b) = v.split_once('/').context("rational video time base")?;
    let (a, b): (i64, i64) = (a.parse()?, b.parse()?);
    let fs = j["frames"].as_array().context("video frames")?;
    assert_eq!(fs.len(), count);
    fs.iter()
        .enumerate()
        .map(|(i, f)| {
            let pts = f["pts"].as_i64().context("frame PTS")?;
            assert_eq!(
                pts * a * fps as i64,
                i as i64 * b,
                "frame {i} has wrong exact PTS"
            );
            Ok(pts)
        })
        .collect()
}

fn audio(tools: &MediaTools, p: &Path) -> Result<(Value, Vec<u8>)> {
    let mut j=probe(tools,p,"a:0",
        "stream=codec_name,time_base,start_pts,sample_rate,channels,duration_ts:packet=pts,dts,duration,size,flags,data_hash",false)?;
    // Some supported ffprobe versions inject the muxer's byte offset
    // even with show_entries. A different video payload can shift packet
    // positions without changing AAC bytes, clock, skip or duration.
    for packet in j["packets"]
        .as_array_mut()
        .context("missing AAC packet rows")?
    {
        packet
            .as_object_mut()
            .context("AAC packet object")?
            .remove("pos");
    }
    let s = &j["streams"][0];
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(s["sample_rate"], "48000");
    assert_eq!(s["channels"], 2);
    assert_eq!(s["start_pts"], 0);
    assert!(j["packets"].as_array().is_some_and(|p| p.len() >= 40
        && p.iter().all(|q| q["data_hash"]
            .as_str()
            .is_some_and(|x| x.starts_with("SHA256:")))));
    let pcm = output(ff(tools).arg("-i").arg(p).args([
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(pcm.len() >= 48_000 * 4);
    let nonzero = pcm
        .chunks_exact(2)
        .map(|w| i16::from_le_bytes([w[0], w[1]]).unsigned_abs() as u64)
        .sum::<u64>();
    assert!(nonzero > 70_000_000, "expected audible stored stereo tones");
    Ok((j, pcm))
}

fn classic(tools: &MediaTools, b: &Path, t: &Path, d: &Path, fps: usize) -> Result<(Timeline, u8)> {
    let mut edit = Timeline::default();
    edit.base.width = W as u32;
    edit.base.height = H as u32;
    edit.base.fps = fps as u32;
    edit.base.append(tools.probe(b)?)?;
    edit.base.trim(0, QUARTER, QUARTER + 1000)?;
    let lane = edit.add_track(TrackKind::Video, "Independent mask source".into())?;
    let upper = edit.add_track(TrackKind::Video, "Unrelated layer".into())?;
    edit.overlays = vec![
        Overlay {
            id: TARGET_ID,
            media: tools.probe(t)?,
            in_ms: HALF,
            out_ms: HALF + HALF,
            start_ms: QUARTER,
            x: 0.25,
            y: 0.20,
            width: 0.5,
            opacity: 0.75,
        },
        Overlay {
            id: DONOR_ID,
            media: tools.probe(d)?,
            in_ms: QUARTER,
            out_ms: QUARTER + HALF,
            start_ms: QUARTER,
            x: 0.75,
            y: 0.,
            width: 0.25,
            opacity: 0.24,
        },
        Overlay {
            id: WITNESS_ID,
            media: tools.probe(t)?,
            in_ms: 0,
            out_ms: 1000,
            start_ms: 0,
            x: 0.0,
            y: 0.59,
            width: 0.20,
            opacity: 0.63,
        },
    ];
    edit.set_overlay_track(DONOR_ID, lane)?;
    edit.set_overlay_track(WITNESS_ID, upper)?;
    edit.validate()?;
    Ok((edit, lane))
}

fn matte(mode: TrackMatteMode, strength: u16) -> TrackMatte {
    TrackMatte {
        target_id: TARGET_ID,
        donor_id: DONOR_ID,
        mode,
        strength_per_mille: strength,
    }
}

fn reframe_positive_donor(t: &Timeline) -> Result<Timeline> {
    let mut relocated = t.clone();
    let donor = relocated
        .overlays
        .iter_mut()
        .find(|o| o.id == DONOR_ID)
        .context("donor layer")?;
    donor.x = 0.07;
    donor.y = 0.70;
    donor.width = 0.70;
    donor.opacity = 0.8125;
    relocated.validate()?;
    Ok(relocated)
}

fn index_marker(luma: &[u8]) -> usize {
    (0..10)
        .filter(|i| luma[3 * W + 2 + 4 * i] > 125)
        .map(|i| 1 << i)
        .sum()
}

fn pixel(frame: &[u8], x: usize, y: usize) -> u8 {
    frame[y * W + x]
}

fn limited(t: u8) -> u8 {
    (16 + (219u16 * u16::from(t) + 127) / 255) as u8
}

fn reference_alpha(original: u8, s: u16, gray: u8, inverse: bool) -> u8 {
    // Derived independently as floating 8-bit alpha followed by rounding.
    let amount = f64::from(s) / 1000.0;
    let g = f64::from(gray) / 255.0;
    let m = if inverse { 1. - g } else { g };
    (f64::from(original) * 0.75)
        .round()
        .mul_add((1. - amount) + amount * m, 0.)
        .round() as u8
}

fn blend(a: u8, yg: u8, fg: u8) -> u8 {
    let v = (1.0 - f64::from(a) / 255.0) * f64::from(yg) + f64::from(a) / 255.0 * f64::from(fg);
    v.round() as u8
}

fn inside(x: usize, y: usize) -> bool {
    (X0..X0 + TW).contains(&x) && (Y0..Y0 + TH).contains(&y)
}

#[test]
fn matte_independent_alpha_source_clock_outside_area_and_aac() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    for fps in [24usize, 60, 120] {
        let path = temp.path().join(format!("{fps}p"));
        fs::create_dir(&path)?;
        let base = path.join("Physical source Á.mov");
        let target = path.join("Intrinsic alpha.mov");
        let donor = path.join("Tall colored donor.mov");
        base_source(&tools, &base, fps)?;
        rgba_source(&tools, &target, fps, false)?;
        rgba_source(&tools, &donor, fps, true)?;
        for p in [&base, &target, &donor] {
            video_clock(&tools, p, fps, fps * 3 / 2)?;
        }
        let direct_target = decode(&tools, &target, "rgba")?;
        let direct_rgba = decode(&tools, &donor, "rgba")?;
        let direct_gray = decode(&tools, &donor, "gray")?;
        ensure!(direct_gray.len() == fps * 3 / 2 * DW * DH);
        let (original, _) = classic(&tools, &base, &target, &donor, fps)?;
        let mut settings = ExportSettings::from_timeline(&original);
        settings.video_rate = VideoRate::Crf(0); // actual lossless h264, ordinary public export route
        let mut reference = original.clone();
        reference.overlays[1].opacity = 0.0; // same target classic alpha, no visible donor
        let control = path.join("original unmasked target.mp4");
        let control_time = Instant::now();
        render_with_settings(&tools, &reference, &control, &settings, |_| {})?;
        eprintln!(
            "{fps}p unmasked control: render {:.3}ms",
            control_time.elapsed().as_secs_f64() * 1000.
        );
        let controls = decode(&tools, &control, "yuv420p")?;
        assert_eq!(controls.len(), fps * BYTES);
        let p_clock = video_clock(&tools, &control, fps, fps)?;
        let pcm = audio(&tools, &control)?;
        let mut reset_snapshot = None;

        for (name, mode, strength, inverted) in [
            ("normal", TrackMatteMode::Luma, 1000, false),
            ("inverse", TrackMatteMode::LumaInverted, 1000, true),
            ("partial", TrackMatteMode::Luma, 425, false),
        ] {
            let mut active = original.clone();
            active.set_track_matte(Some(matte(mode, strength)))?;
            if name == "normal" {
                let p = path.join("reviewed clone.kadrs");
                active.save(&p)?;
                let saved: Value = serde_json::from_slice(&fs::read(&p)?)?;
                assert_eq!(saved["version"], 33);
                active = Timeline::load(&p)?;
                assert_eq!(active.track_matte, Some(matte(mode, strength)));
                reset_snapshot = Some(active.clone());
            }
            let exported = path.join(format!("{name}.mp4"));
            let began = Instant::now();
            let mut progress = vec![];
            render_with_settings(&tools, &active, &exported, &settings, |p| progress.push(p))?;
            let elapsed = began.elapsed();
            assert!(progress.iter().all(|p| (0.0..=1.0).contains(p)));
            assert_eq!(progress.last(), Some(&1.0));
            let out = decode(&tools, &exported, "yuv420p")?;
            assert_eq!(out.len(), controls.len());
            assert_eq!(video_clock(&tools, &exported, fps, fps)?, p_clock);
            let actual_pcm = audio(&tools, &exported)?;
            if name == "normal" {
                // Authored opacity must stay positive, but the magnitude
                // of that opacity and framing never affect linked pixels.
                // Donor's decoded intrinsic alpha can still be zero.
                let relocated = reframe_positive_donor(&active)?;
                let altered = path.join("linked reshaped donor.mp4");
                render_with_settings(&tools, &relocated, &altered, &settings, |_| {})?;
                assert!(
                    fs::read(&exported)? == fs::read(&altered)?,
                    "{fps}: linked output changed after donor geometry/opacity edits"
                );
            }
            assert_eq!(actual_pcm.0, pcm.0, "AAC packet payload and clocks changed");
            assert!(actual_pcm.1 == pcm.1, "Decoded stereo PCM changed");
            let mut error = 0_u8;
            let mut checked = 0;
            let mut different = 0;
            let mut outside = 0;
            let first = fps / 4;
            let end = first + fps / 2;
            for (i, (f, u)) in out
                .chunks_exact(BYTES)
                .zip(controls.chunks_exact(BYTES))
                .enumerate()
            {
                assert_eq!(index_marker(f), first + i);
                assert_eq!(index_marker(u), first + i);
                if !(first..end).contains(&i) {
                    assert!(
                        f == u,
                        "{fps}/{name}: changed whole frame at off-window ordinal {i}"
                    );
                    continue;
                }
                let index = i - first;
                let physical_d = fps / 4 + index;
                let physical_t = fps / 2 + index;
                for y in 0..H {
                    for x in 0..W {
                        if !inside(x, y) {
                            assert_eq!(
                                pixel(f, x, y),
                                pixel(u, x, y),
                                "{fps}/{name}/#{i}: outside ({x},{y})"
                            );
                            outside += 1;
                        } else {
                            different += usize::from(pixel(f, x, y) != pixel(u, x, y));
                        }
                    }
                }
                for plane in 0..2 {
                    let off = Y + plane * Y / 4;
                    for y in 0..H / 2 {
                        for x in 0..W / 2 {
                            if !inside(x * 2, y * 2) {
                                let key = off + y * (W / 2) + x;
                                assert_eq!(
                                    f[key], u[key],
                                    "{fps}/{name}/#{i}: outside chroma {plane}"
                                );
                            }
                        }
                    }
                }
                for (j, &dy) in [8, 24, 40, 56].iter().enumerate() {
                    let a = [0, 64, 128, 255][j];
                    for dx in [8, 24, 40, 56, 72, 88] {
                        let donor_x = dx / 2;
                        let donor_y = (dy * DH / TH).min(DH - 1);
                        let di = physical_d * DW * DH + donor_y * DW + donor_x;
                        let ti = (physical_t * TW * TH + dy * TW + dx) * 4;
                        let donor_bytes = &direct_rgba[di * 4..di * 4 + 4];
                        assert_eq!(donor_bytes, &donor_rgba(physical_d, donor_x, donor_y));
                        assert_eq!(
                            &direct_target[ti..ti + 4],
                            &[
                                target_value(physical_t),
                                target_value(physical_t),
                                target_value(physical_t),
                                a
                            ]
                        );
                        let x = X0 + dx;
                        let y = Y0 + dy;
                        let gray = direct_gray[di];
                        let act = pixel(f, x, y);
                        let unmasked = pixel(u, x, y);
                        let auth_y = limited(target_value(physical_t));
                        assert!(
                            unmasked.abs_diff(blend(
                                reference_alpha(a, 0, gray, false),
                                BACKGROUND,
                                auth_y
                            )) <= 2,
                            "{fps}/{name} classic reference alpha T{physical_t}, A{a}: {unmasked}"
                        );
                        let expected = blend(
                            reference_alpha(a, strength, gray, inverted),
                            BACKGROUND,
                            auth_y,
                        );
                        error = error.max(act.abs_diff(expected));
                        assert!(act.abs_diff(expected)<=2,
                            "{fps}/{name}/#{i} T{physical_t} D{physical_d} ({x},{y}) alpha {a} gray {gray}: video Y {act}, expected {expected}");
                        checked += 1;
                    }
                }
            }
            assert!(different > fps * 500);
            eprintln!("{fps}p {name} S{strength}: {checked} analytic plateau samples (max abs Y={error}), {different} changed ROI lumas, {outside} exact outside lumas, exact frames/PTS/AAC hashes/{} PCM bytes; render {:.3}ms",
                pcm.1.len(),elapsed.as_secs_f64()*1000.);
        }
        let mut reset = reset_snapshot.unwrap();
        reset.set_track_matte(None)?;
        assert_eq!(reset, original);
        let restored = path.join("reset donor visible.mp4");
        render_with_settings(&tools, &reset, &restored, &settings, |_| {})?;
        let rr = decode(&tools, &restored, "yuv420p")?;
        assert_ne!(rr, controls);
        let key = (fps / 2) * BYTES + 8 * W + W - 4;
        assert!(
            rr[key].abs_diff(controls[key]) > 20,
            "{fps}: Reset did not make donor visible at its authored pos/width; reset={} clean={}",
            rr[key],
            controls[key]
        );
        assert_eq!(video_clock(&tools, &restored, fps, fps)?, p_clock);
        let after = audio(&tools, &restored)?;
        assert_eq!(after.0, pcm.0);
        assert!(after.1 == pcm.1);
    }
    #[cfg(target_os = "linux")]
    if let Some(line) = fs::read_to_string("/proc/self/status").ok().and_then(|s| {
        s.lines()
            .find(|l| l.starts_with("VmHWM:"))
            .map(str::to_owned)
    }) {
        eprintln!("Entire oracle test Rust harness {line} (includes complete RGBA/YUV/PCM verification buffers, not app cache).");
    }
    Ok(())
}

#[test]
fn lock_and_invalid_preflight_fail_transactionally() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let b = temp.path().join("base.mov");
    let t = temp.path().join("target.mov");
    let d = temp.path().join("donor.mov");
    base_source(&tools, &b, 24)?;
    rgba_source(&tools, &t, 24, false)?;
    rgba_source(&tools, &d, 24, true)?;
    let (clean, donor_lane) = classic(&tools, &b, &t, &d, 24)?;
    let p = matte(TrackMatteMode::Luma, 1000);
    let mut bad = clean.clone();
    bad.overlays[1].start_ms += 1;
    let snapshot = bad.clone();
    assert!(bad.set_track_matte(Some(p)).is_err());
    assert_eq!(bad, snapshot);
    let mut bad = clean.clone();
    bad.set_track_enabled(TrackKind::Video, donor_lane, false)?;
    let snapshot = bad.clone();
    assert!(bad.set_track_matte(Some(p)).is_err());
    assert_eq!(bad, snapshot);
    let mut bad = clean.clone();
    bad.set_overlay_track(DONOR_ID, clean.overlay_track(WITNESS_ID))?;
    let snapshot = bad.clone();
    assert!(bad.set_track_matte(Some(p)).is_err());
    assert_eq!(bad, snapshot);
    for lane in [
        Lane::Video(clean.overlay_track(TARGET_ID)),
        Lane::Video(donor_lane),
    ] {
        let mut locked = clean.clone();
        locked.set_edit_lock(lane, true)?;
        let snapshot = locked.clone();
        assert!(locked.set_track_matte(Some(p)).is_err());
        assert_eq!(locked, snapshot);
        let mut committed = clean.clone();
        committed.set_track_matte(Some(p))?;
        committed.set_edit_lock(lane, true)?;
        let snapshot = committed.clone();
        assert!(committed.set_track_matte(None).is_err());
        assert!(committed
            .set_track_matte(Some(matte(TrackMatteMode::LumaInverted, 500)))
            .is_err());
        assert_eq!(committed, snapshot);
    }
    for (role, id) in [("target", TARGET_ID), ("donor", DONOR_ID)] {
        let opacity = |t: &mut Timeline| {
            t.overlays.iter_mut().find(|o| o.id == id).unwrap().opacity = 0.0;
        };
        let mut unlinked = clean.clone();
        opacity(&mut unlinked);
        unlinked.validate()?; // zero is still valid for an ordinary overlay
        let stored = unlinked.clone();
        assert!(
            unlinked.set_track_matte(Some(p)).is_err(),
            "zero authored {role} opacity must block attachment"
        );
        assert_eq!(unlinked, stored, "refusal changed the original pair");

        let mut linked = clean.clone();
        linked.set_track_matte(Some(p))?;
        let running = linked.clone();
        opacity(&mut linked); // emulate externally changed or forged active pair
        assert!(
            linked.validate().is_err(),
            "zero authored {role} opacity in active pair"
        );
        let project = temp.path().join(format!("unpublishable zero {role}.kadrs"));
        assert!(linked.save(&project).is_err());
        assert!(!project.exists());
        let forbidden = temp.path().join(format!("unpublishable zero {role}.mp4"));
        let settings = ExportSettings::from_timeline(&running);
        assert!(render_with_settings(&tools, &linked, &forbidden, &settings, |_| {}).is_err());
        assert!(!forbidden.exists());
        assert_eq!(running.overlays, clean.overlays);
    }
    let mut stale = clean.clone();
    stale.set_track_matte(Some(p))?;
    let malformed = temp.path().join("must not publish.mp4");
    let settings = ExportSettings::from_timeline(&stale);
    stale.overlays[1].out_ms += 1; // malformed external/direct mutation not silently repaired
    assert!(render_with_settings(&tools, &stale, &malformed, &settings, |_| {}).is_err());
    assert!(!malformed.exists());
    let mut missing = clean;
    missing.set_track_matte(Some(p))?;
    fs::rename(&d, temp.path().join("moved donor.mov"))?;
    let silent_fallback = temp.path().join("must not silently render unmasked.mp4");
    assert!(render_with_settings(&tools, &missing, &silent_fallback, &settings, |_| {}).is_err());
    assert!(!silent_fallback.exists());
    Ok(())
}

fn explicitly_ranged_donor(tools: &MediaTools, p: &Path, full: bool) -> Result<()> {
    let (pix, filter, tag) = if full {
        ("gray", "scale=out_range=full,setsar=1", "pc")
    } else {
        ("yuv420p", "setrange=limited,setsar=1", "tv")
    };
    let mut ffmpeg = ff(tools);
    ffmpeg.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        pix,
        "-video_size",
        "48x72",
        "-framerate",
        "24",
        "-i",
        "pipe:0",
        "-an",
        "-vf",
        filter,
        "-c:v",
        "libx264",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-preset",
        "ultrafast",
        "-crf",
        "0",
        "-bf",
        "0",
        "-color_range",
        tag,
        "-video_track_timescale",
        "120000",
    ]);
    if !full {
        ffmpeg.args([
            "-colorspace",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_primaries",
            "bt709",
        ]);
    }
    ffmpeg.arg(p);
    run_source(ffmpeg, 36, |ordinal| {
        let levels = [0, 128, 255, 58, 12 + ordinal as u8 * 5, 245];
        let mut bytes: Vec<_> = (0..DW * DH)
            .map(|p| {
                let g = levels[(p % DW) / 8];
                if full {
                    g
                } else {
                    limited(g)
                }
            })
            .collect();
        if !full {
            bytes.resize(DW * DH * 3 / 2, 128);
        }
        bytes
    })
}

fn chromatic_target(tools: &MediaTools, p: &Path) -> Result<()> {
    let mut ffmpeg = ff(tools);
    ffmpeg
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgba",
            "-video_size",
            "96x64",
            "-framerate",
            "24",
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "qtrle",
            "-pix_fmt",
            "argb",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
        ])
        .arg(p);
    run_source(ffmpeg, 36, |ordinal| {
        (0..TW * TH)
            .flat_map(|i| {
                let y = i / TW;
                let x = i % TW;
                let v = (9 * ordinal % 28) as u8;
                let color = if y < 32 {
                    [225 - v, 62 + v, 45]
                } else {
                    [69, 154 + v, 227 - v]
                };
                [
                    color[0],
                    color[1],
                    color[2],
                    [48, 105, 182, 255][y / 16] - (x % 2) as u8,
                ]
            })
            .collect()
    })
}

fn stream_color(tools: &MediaTools, p: &Path) -> Result<Value> {
    let a = probe(
        tools,
        p,
        "v:0",
        "stream=pix_fmt,color_range,color_space,color_primaries,color_transfer",
        true,
    )?;
    let s = &a["streams"][0];
    Ok(serde_json::json!({
        "pix_fmt":s["pix_fmt"],"range":s["color_range"],"space":s["color_space"],
        "primaries":s["color_primaries"],"transfer":s["color_transfer"],
    }))
}

fn decode_native_yuv(tools: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    // No -pix_fmt: converting yuvj420p to yuv420p in a “raw” decode
    // would rescale samples and hide an actual encoded range regression.
    output(ff(tools).arg("-i").arg(p).args([
        "-an",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

fn donor_rect(x: usize, y: usize) -> bool {
    (144..192).contains(&x) && y < 72
}

#[derive(Default, Debug)]
struct Delta {
    n: usize,
    peak: u8,
}
impl Delta {
    fn observe(&mut self, a: u8, b: u8) {
        self.n += usize::from(a != b);
        self.peak = self.peak.max(a.abs_diff(b));
    }
}

#[test]
fn explicit_pc_donor_does_not_change_legacy_mixed_range_outside_its_matte() -> Result<()> {
    verify_mixed_range_matte(true, false)
}

#[test]
fn explicit_tv_donor_is_not_promoted_to_full_range_by_matte() -> Result<()> {
    verify_mixed_range_matte(false, false)
}

#[test]
fn fully_tagged_bt709_v1_and_overlays_preserve_visible_and_native_color() -> Result<()> {
    verify_mixed_range_matte(false, true)
}

fn tagged_709_panel(
    tools: &MediaTools,
    source: &Path,
    destination: &Path,
    alpha: bool,
    sound: bool,
    tint_base: bool,
) -> Result<()> {
    let pix = if alpha { "yuva444p" } else { "yuv420p" };
    let start = if alpha {
        "scale=out_color_matrix=bt709:out_range=tv,"
    } else {
        ""
    };
    // Nonneutral base UV makes a wrong output matrix independently visible.
    // Luma and the V1 barcode are not changed.
    let tint = if tint_base { "lutyuv=u=154:v=104," } else { "" };
    let filter=format!("{start}format={pix},{tint}setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709");
    let mut ffmpeg = ff(tools);
    ffmpeg.arg("-i").arg(source).args([
        "-map",
        "0:v:0",
        "-vf",
        &filter,
        "-c:v",
        "ffv1",
        "-level",
        "3",
        "-pix_fmt",
        pix,
        "-threads:v",
        "1",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_primaries",
        "bt709",
    ]);
    if sound {
        ffmpeg.args(["-map", "0:a:0", "-c:a", "pcm_s16le"]);
    } else {
        ffmpeg.arg("-an");
    }
    output(ffmpeg.arg(destination))?;
    let tags = stream_color(tools, destination)?;
    assert_eq!(tags["range"], "tv", "tagged source {destination:?}: {tags}");
    for name in ["space", "primaries", "transfer"] {
        assert_eq!(tags[name], "bt709", "tagged source {destination:?}: {tags}");
    }
    Ok(())
}

fn verify_mixed_range_matte(full: bool, all_tagged: bool) -> Result<()> {
    let tools = MediaTools::discover()?;
    let temporary = tempfile::tempdir()?;
    let path = temporary.path();
    let base = path.join("Limited physical bed.mov");
    let target = path.join("Chromatic target plate.mov");
    let donor = path.join("Independently ranged donor.mp4");
    let witness = path.join("Independent limited witness.mp4");
    base_source(&tools, &base, 24)?;
    chromatic_target(&tools, &target)?;
    explicitly_ranged_donor(&tools, &donor, full)?;
    output(
        ff(&tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=c=0x118bb4:s=56x20:r=24:d=1.5",
                "-an",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-color_range",
                "tv",
                "-colorspace",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_primaries",
                "bt709",
                "-crf",
                "0",
                "-bf",
                "0",
            ])
            .arg(&witness),
    )?;
    let (base, target, donor, witness) = if all_tagged {
        let bb = path.join("Genuine TV709 V1 with nonneutral UV.mkv");
        let tt = path.join("Genuine TV709 colored intrinsic alpha target.mkv");
        let dd = path.join("Genuine TV709 matte donor.mkv");
        let ww = path.join("Genuine TV709 unrelated witness.mkv");
        tagged_709_panel(&tools, &base, &bb, false, true, true)?;
        tagged_709_panel(&tools, &target, &tt, true, false, false)?;
        tagged_709_panel(&tools, &donor, &dd, false, false, false)?;
        tagged_709_panel(&tools, &witness, &ww, false, false, false)?;
        let raw = decode_native_yuv(&tools, &bb)?;
        assert_eq!((raw[Y], raw[Y + Y / 4]), (154, 104));
        (bb, tt, dd, ww)
    } else {
        (base, target, donor, witness)
    };
    let admitted = stream_color(&tools, &donor)?;
    assert_eq!(
        admitted["range"],
        if full { "pc" } else { "tv" },
        "independently authored source must have genuinely explicit source range"
    );
    assert_eq!(stream_color(&tools, &witness)?["range"], "tv");
    // Matroska stores this tagged fixture on a 1 ms native packet grid.
    // Output PTS are still exact; compare V1 physical IDs with legacy below.
    if !all_tagged {
        video_clock(&tools, &donor, 24, 36)?;
    }
    let gray = decode(&tools, &donor, "gray")?;
    let native_donor = decode_native_yuv(&tools, &donor)?;
    assert_eq!(native_donor.len(), 36 * DW * DH * 3 / 2);
    let mut time_codes = Vec::new();
    for id in 0..36 {
        for (x, wanted) in [(4, 0), (12, 128), (20, 255), (36, 12 + id as u8 * 5)] {
            let n = 36 * DW + x;
            let stored = native_donor[id * DH * DW * 3 / 2 + n];
            let decoded = gray[id * DH * DW + n];
            if full {
                assert_eq!(
                    (stored, decoded),
                    (wanted, wanted),
                    "physical PC donor id={id}"
                );
            } else if wanted == 0 || wanted == 255 {
                assert_eq!(
                    (stored, decoded),
                    (limited(wanted), wanted),
                    "physical TV endpoints id={id}"
                );
            } else {
                // Use actually decoded TV codes, not a pre-encoder RGB
                // coefficient. Independent source probes verify rails and
                // changing temporal phase; all output invariance is exact.
                assert!((16..235).contains(&stored) && (0..255).contains(&decoded));
            }
            if x == 36 {
                time_codes.push((stored, decoded));
            }
        }
    }
    assert!(time_codes
        .windows(2)
        .all(|p| p[0].0 < p[1].0 && p[0].1 < p[1].1));
    eprintln!(
        "Physical donor {full}: first/last changing plateaus {:?}/{:?}",
        time_codes[0], time_codes[35]
    );

    let (mut original, donor_lane) = classic(&tools, &base, &target, &donor, 24)?;
    original.overlays[2].media = tools.probe(&witness)?;
    original.overlays[2].x = 0.02;
    original.overlays[2].y = 0.74;
    original.overlays[2].width = 0.2;
    let mut nonparticipant = original.overlays[1].clone();
    nonparticipant.id = 23;
    nonparticipant.start_ms = 0;
    nonparticipant.in_ms = 0;
    nonparticipant.out_ms = 250;
    nonparticipant.opacity = 0.51;
    original.overlays.push(nonparticipant);
    original.set_overlay_track(23, donor_lane)?;
    original.validate()?;
    let mut clean = original.clone();
    clean.overlays.retain(|o| o.id != DONOR_ID);
    clean.overlay_tracks.remove(&DONOR_ID);
    let mut no_pc = clean.clone();
    no_pc.overlays.retain(|o| o.id != 23);
    no_pc.overlay_tracks.remove(&23);
    let mut settings = ExportSettings::from_timeline(&original);
    settings.video_rate = VideoRate::Crf(0);

    let legacy = path.join("legacy two visible PC donors.mp4");
    let unpaired = path.join("legacy nonparticipant PC only.mp4");
    let isolated = path.join("legacy target and TV witness only.mp4");
    for (t, p) in [
        (&original, &legacy),
        (&clean, &unpaired),
        (&no_pc, &isolated),
    ] {
        render_with_settings(&tools, t, p, &settings, |_| {})?;
    }
    let old_range = stream_color(&tools, &legacy)?;
    let clean_range = stream_color(&tools, &unpaired)?;
    let isolated_range = stream_color(&tools, &isolated)?;
    eprintln!(
        "Mixed-range independent metadata: source {admitted}, legacy visible {old_range}, only unrelated sibling {clean_range}, no donor {isolated_range}"
    );
    assert_eq!(
        old_range["range"] == "pc",
        full,
        "ordinary legacy reference lost its original negotiated range"
    );
    assert_ne!(isolated_range["range"], "pc");
    if all_tagged {
        assert_eq!(old_range["range"], "tv", "{old_range}");
        assert_eq!(old_range["space"], "bt709", "{old_range}");
    }
    assert_eq!(
        clean_range, old_range,
        "independent ordinary control must retain the exact range used in the visible donor render"
    );
    let old_yuv = decode_native_yuv(&tools, &legacy)?;
    let clean_yuv = decode_native_yuv(&tools, &unpaired)?;
    let old_rgb = decode(&tools, &legacy, "rgb24")?;
    let clean_rgb = decode(&tools, &unpaired, "rgb24")?;
    let off = (24 / 2) * Y * 3 + 3 * (8 * W + W - 4);
    assert_ne!(
        &old_rgb[off..off + 3],
        &clean_rgb[off..off + 3],
        "the linked donor must have been truly visible in reference"
    );
    let old_pts = video_clock(&tools, &legacy, 24, 24)?;
    let old_audio = audio(&tools, &legacy)?;

    for (name, mode, s) in [
        ("Luma", TrackMatteMode::Luma, 1000),
        ("Inverse", TrackMatteMode::LumaInverted, 1000),
    ] {
        let armed = path.join(format!("linked PC {name}.mp4"));
        let mut candidate = original.clone();
        candidate.set_track_matte(Some(matte(mode, s)))?;
        render_with_settings(&tools, &candidate, &armed, &settings, |_| {})?;
        if name == "Luma" {
            let new = path.join("linked PC or TV donor framing shapes ignored.mp4");
            render_with_settings(
                &tools,
                &reframe_positive_donor(&candidate)?,
                &new,
                &settings,
                |_| {},
            )?;
            assert!(
                fs::read(&armed)? == fs::read(&new)?,
                "source full={full} linked donor positive opacity/framing changed whole MP4"
            );
        }
        let tags = stream_color(&tools, &armed)?;
        let img = decode_native_yuv(&tools, &armed)?;
        let rgb = decode(&tools, &armed, "rgb24")?;
        assert_eq!(img.len(), 24 * BYTES);
        assert_eq!(rgb.len(), 24 * Y * 3);
        assert_eq!(video_clock(&tools, &armed, 24, 24)?, old_pts);
        let check_audio = audio(&tools, &armed)?;
        assert_eq!(check_audio.0, old_audio.0);
        assert!(check_audio.1 == old_audio.1);

        let mut unaffected_native = Delta::default();
        let mut unaffected_rgb = Delta::default();
        let mut donor_removed_rgb = Delta::default();
        let mut donor_removed_native = Delta::default();
        let mut genuinely_changed = 0;
        for i in 0..24 {
            let active = (6..18).contains(&i);
            let f = i * BYTES;
            let r = i * Y * 3;
            let n = index_marker(&img[f..f + BYTES]);
            assert_eq!(
                n,
                index_marker(&old_yuv[f..f + BYTES]),
                "V1 physical frame changed"
            );
            if !all_tagged {
                assert_eq!(n, 6 + i);
            }
            for plane in 0..3 {
                let (pw, ph, scale, off) = match plane {
                    0 => (W, H, 1, 0),
                    1 => (W / 2, H / 2, 2, Y),
                    _ => (W / 2, H / 2, 2, Y + Y / 4),
                };
                for y in 0..ph {
                    for x in 0..pw {
                        let j = f + off + y * pw + x;
                        let k = (x * scale, y * scale);
                        if !active || (!inside(k.0, k.1) && !donor_rect(k.0, k.1)) {
                            unaffected_native.observe(img[j], old_yuv[j]);
                        } else if donor_rect(k.0, k.1) {
                            donor_removed_native.observe(img[j], clean_yuv[j]);
                        } else {
                            genuinely_changed += usize::from(img[j] != old_yuv[j]);
                        }
                    }
                }
            }
            for y in 0..H {
                for x in 0..W {
                    let k = r + 3 * (y * W + x);
                    if !active || (!inside(x, y) && !donor_rect(x, y)) {
                        for c in 0..3 {
                            unaffected_rgb.observe(rgb[k + c], old_rgb[k + c]);
                        }
                    } else if donor_rect(x, y) {
                        for c in 0..3 {
                            donor_removed_rgb.observe(rgb[k + c], clean_rgb[k + c]);
                        }
                    }
                }
            }
        }
        eprintln!(
            "Mixed full={full} {name}: tags {tags}; native unchanged ROI {unaffected_native:?}, canonical RGB {unaffected_rgb:?}; omitted donor native/RGB {donor_removed_native:?}/{donor_removed_rgb:?}; target changed samples={genuinely_changed}"
        );
        assert_eq!(
            tags, old_range,
            "linked matte changed legacy stream range/pixel semantics"
        );
        assert_eq!(
            unaffected_native.n, 0,
            "native luma/chroma changed outside allowed layers/times"
        );
        assert_eq!(
            unaffected_rgb.n, 0,
            "canonical RGB changed outside allowed layers/times"
        );
        assert!(genuinely_changed > 10_000);
        // The independent early donor gives this ordinary reference
        // the same range, so no tolerance is needed in the removed ROI.
        assert_eq!(
            donor_removed_native.n, 0,
            "suppressed donor native reference"
        );
        assert_eq!(donor_removed_rgb.n, 0, "suppressed donor RGB reference");

        // Check full-coverage and zero-coverage luma masks against real hot
        // colored target RGB and the exact nearby unoccluded background.
        for i in 6..18 {
            let v = i * Y * 3;
            let y = Y0 + 57;
            let reveal = if name == "Luma" { 40 } else { 8 };
            let hide = if name == "Luma" { 8 } else { 40 };
            let pixel3 = |x: usize| v + 3 * (y * W + x);
            let a = pixel3(X0 + reveal);
            let b = pixel3(X0 + hide);
            let bg = pixel3(44); // collinear and outside all four authored layers
            assert_eq!(
                &rgb[a..a + 3],
                &old_rgb[a..a + 3],
                "{name} fully revealed colored target"
            );
            assert_eq!(
                &rgb[b..b + 3],
                &old_rgb[bg..bg + 3],
                "{name} fully omitted colored target"
            );
        }
    }
    Ok(())
}

fn actual_depth_or_pq_source(tools: &MediaTools, p: &Path, pq: bool) -> Result<()> {
    // Genuine quantized sample generation. The 8-bit PQ specimen
    // exercises transfer-tag admission independently of depth; it is
    // explicitly not claimed to be a conforming HDR10 media profile.
    let pix = if pq { "yuv420p" } else { "yuv420p10le" };
    let mut ffmpeg = ff(tools);
    ffmpeg.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        pix,
        "-video_size",
        "48x72",
        "-framerate",
        "24",
        "-i",
        "pipe:0",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.17*sin(2*PI*457*t)|0.10*sin(2*PI*691*t):s=48000:d=1.5",
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-c:a",
        "pcm_s16le",
        "-c:v",
        "ffv1",
        "-level",
        "3",
        "-pix_fmt",
        pix,
        "-threads:v",
        "1",
        "-color_range",
        "tv",
    ]);
    if pq {
        ffmpeg.args([
            "-vf","setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-colorspace","bt2020nc","-color_primaries","bt2020","-color_trc","smpte2084",
        ]);
    } else {
        ffmpeg.args(["-vf", "setparams=range=limited"]);
    }
    ffmpeg.arg(p);
    run_source(ffmpeg, 36, |n| {
        if pq {
            let code = |nits: f64| {
                let v = (nits / 10_000.0).powf(2610.0 / 16384.0);
                let e = ((3424.0 / 4096.0 + (2413.0 / 128.0) * v) / (1.0 + (2392.0 / 128.0) * v))
                    .powf(2523.0 / 32.0);
                (16.0 + 219.0 * e).round() as u8
            };
            let levels = [1.0, 45.0, 100.0 + n as f64, 203.0, 500.0, 1000.0].map(code);
            let mut plane: Vec<_> = (0..DW * DH).map(|p| levels[(p % DW) / 8]).collect();
            plane.resize(DW * DH * 3 / 2, 128);
            plane
        } else {
            // Use genuinely occupied 10-bit precision, including odd
            // interior codes that are not simple multiples of 8-bit Y.
            let words = (0..DW * DH)
                .map(|p| 65 + ((p + 7 * n) % 810) as u16)
                .chain(std::iter::repeat(512).take(DW * DH / 2));
            words.flat_map(|word| word.to_le_bytes()).collect()
        }
    })
}
#[test]
fn actual_ten_bit_depth_and_pq_v1_refuse_matte_and_leave_ordinary_exact() -> Result<()> {
    let tools = MediaTools::discover()?;
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let temporary = tempfile::tempdir()?;
    let target = temporary.path().join("Ordinary SDR target.mov");
    let donor = temporary.path().join("Ordinary SDR donor.mov");
    rgba_source(&tools, &target, 24, false)?;
    rgba_source(&tools, &donor, 24, true)?;

    for (name, pq, reason) in [
        ("SDR10bit", false, "поддерживаемый 8-битный формат видео"),
        ("PQ8bit", true, "SDR-теги, без HDR"),
    ] {
        let v1 = temporary.path().join(format!("{name} actual V1.mkv"));
        actual_depth_or_pq_source(&tools, &v1, pq)?;
        let tags = stream_color(&tools, &v1)?;
        let native = decode_native_yuv(&tools, &v1)?;
        if pq {
            assert_eq!(tags["pix_fmt"], "yuv420p");
            assert_eq!(tags["transfer"], "smpte2084");
            assert_eq!(tags["space"], "bt2020nc");
            assert_eq!(native.len(), 36 * DW * DH * 3 / 2);
            assert!(native[4] < native[44], "authored PQ luminance patches");
        } else {
            assert_eq!(tags["pix_fmt"], "yuv420p10le");
            assert_eq!(native.len(), 36 * DW * DH * 3);
            // FFV1 pixels really carry odd 10-bit data, not mislabeled bytes.
            assert_eq!(u16::from_le_bytes([native[0], native[1]]), 65);
            assert!(native[..DW * DH * 2]
                .chunks_exact(2)
                .any(|p| u16::from_le_bytes([p[0], p[1]]) > 255));
        }

        let (ordinary, _) = classic(&tools, &v1, &target, &donor, 24)?;
        let snapshot = ordinary.clone();
        let mut settings = ExportSettings::from_timeline(&ordinary);
        settings.video_rate = VideoRate::Crf(0);
        let before = temporary.path().join(format!("{name} ordinary before.mp4"));
        // The metadata rule is scoped to the matte. This checks only
        // bit-exact noninterference with legacy, not HDR tone mapping.
        render_with_settings(&tools, &ordinary, &before, &settings, |_| {})?;
        let ordinary_bytes = fs::read(&before)?;
        let ordinary_tags = stream_color(&tools, &before)?;
        let pts = video_clock(&tools, &before, 24, 24)?;
        let pcm = audio(&tools, &before)?;

        let mut link = ordinary.clone();
        link.track_matte = Some(matte(TrackMatteMode::Luma, 1000)); // force invalid media context
        link.validate()?; // structurally valid project and explicit V1 sample
        let pre = kadrs::compose::verify_track_matte_sources(&tools, &link, &cancel)
            .expect_err("real original selected V1 outside admitted SDR envelope");
        assert!(format!("{pre:#}").contains(reason), "{name}: {pre:#}");
        assert_eq!(
            ordinary, snapshot,
            "preflight changed the live ordinary timeline"
        );

        // A crafted saved project bypassing the UI cannot bypass rendering.
        let crafted = temporary
            .path()
            .join(format!("{name} forced candidate.kadrs"));
        link.save(&crafted)?;
        let from_disk = Timeline::load(&crafted)?;
        assert_eq!(from_disk.track_matte, link.track_matte);
        let no_file = temporary.path().join(format!("{name} cannot publish.mp4"));
        let err = render_with_settings(&tools, &from_disk, &no_file, &settings, |_| {})
            .expect_err("render must independently validate signal envelope");
        assert!(format!("{err:#}").contains(reason), "{name}: {err:#}");
        assert!(!no_file.exists());
        assert!(render_with_settings(&tools, &from_disk, &before, &settings, |_| {}).is_err());
        assert!(
            fs::read(&before)? == ordinary_bytes,
            "attempt overwrote protected ordinary result"
        );

        let after = temporary.path().join(format!("{name} ordinary after.mp4"));
        render_with_settings(&tools, &ordinary, &after, &settings, |_| {})?;
        assert_eq!(stream_color(&tools, &after)?, ordinary_tags);
        assert_eq!(video_clock(&tools, &after, 24, 24)?, pts);
        assert_eq!(audio(&tools, &after)?, pcm);
        assert!(
            fs::read(&after)? == ordinary_bytes,
            "legacy MP4 changed after refused matte"
        );
        eprintln!("{name} V1 {tags} rejected before publish: {err:#}; protected and repeated legacy MP4 exact ({} bytes)",ordinary_bytes.len());
    }
    Ok(())
}
