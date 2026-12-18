//! Independent signal oracle. RGB targets are authored into actual BT.709
//! limited YUV420, not supplied by the production pixel converter or filter.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::{render_with_settings, verify_pip_chroma_source},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    pip_chroma::PipChromaKey,
    timeline::{Overlay, Timeline, TrackKind},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 192;
const H: usize = 112;
const OW: usize = W / 2;
const OH: usize = H / 2;
const OX: usize = W / 4;
const OY: usize = H / 4;
const TAG: [u8; 3] = [37, 181, 61];
const PARTIAL: [u8; 3] = [37, 135, 61];
const SUBJECT: [u8; 3] = [220, 53, 56];
const BASE: [u8; 3] = [31, 53, 186];
const YSZ: usize = W * H;
const SCENE: usize = YSZ * 3 / 2;
const ID: u64 = 9;

fn step(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}
fn good(c: &mut Command) -> Result<Vec<u8>> {
    let x = c
        .output()
        .with_context(|| format!("unable to launch {c:?}"))?;
    ensure!(
        x.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&x.stderr)
    );
    Ok(x.stdout)
}
fn coded([r, g, b]: [u8; 3]) -> [u8; 3] {
    let [r, g, b] = [r, g, b].map(|v| f64::from(v) / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        (16.0 + 219.0 * y).round() as u8,
        (128.0 + 224.0 * (b - y) / 1.8556).round() as u8,
        (128.0 + 224.0 * (r - y) / 1.5748).round() as u8,
    ]
}
fn rgb_oracle([y, u, v]: [u8; 3]) -> [f64; 3] {
    let y = (f64::from(y) - 16.0) / 219.0;
    let u = (f64::from(u) - 128.0) / 224.0;
    let v = (f64::from(v) - 128.0) / 224.0;
    let r = y + 1.5748 * v;
    let b = y + 1.8556 * u;
    [r, (y - 0.2126 * r - 0.0722 * b) / 0.7152, b].map(|x| x.clamp(0.0, 1.0) * 255.0)
}
fn distance(c: [u8; 3]) -> f64 {
    rgb_oracle(coded(c))
        .into_iter()
        .zip(TAG)
        .map(|(x, y)| (x - f64::from(y)).powi(2))
        .sum::<f64>()
        .sqrt()
        / (255.0 * 3.0f64.sqrt())
}

fn build_original(
    tools: &MediaTools,
    path: &Path,
    fps: usize,
    layer: bool,
    tagged: bool,
) -> Result<()> {
    let (w, h) = if layer { (OW, OH) } else { (W, H) };
    let pitch = w * h;
    let mut cmd = step(tools);
    cmd.args(["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size"])
        .arg(format!("{w}x{h}"))
        .args(["-framerate"])
        .arg(fps.to_string())
        .args(["-i", "pipe:0"]);
    if !layer {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.20*sin(2*PI*307*t)|0.12*cos(2*PI*811*t):s=48000:d=2",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:a",
            "alac",
        ]);
    }
    let tags = if tagged {
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    } else {
        "setsar=1"
    };
    cmd.args([
        "-vf",
        tags,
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
        "-pix_fmt",
        "yuv420p",
        "-video_track_timescale",
        "120000",
    ]);
    if tagged {
        cmd.args([
            "-color_range",
            "tv",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-movflags",
            "+write_colr",
        ]);
    }
    let mut p = cmd
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let mut write = p.stdin.take().context("physical input pipe")?;
    let mut f = vec![0; pitch * 3 / 2];
    let background = coded(BASE);
    let palette = [TAG, PARTIAL, SUBJECT].map(coded);
    for frame in 0..2 * fps {
        // Two narrow independent controls, outside the three sampling interiors.
        // Primary left row stamps its physical ordinals; the matte target's
        // three-color boundary moves by even pixels every 1/8 second.
        let offset = 2 * ((frame * 8 / fps) % 3);
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let c = if layer {
                    if x < 24 + offset {
                        palette[0]
                    } else if x < 54 + offset {
                        palette[1]
                    } else {
                        palette[2]
                    }
                } else if y < 4 && x < 40 {
                    [
                        (if frame & (1 << (x / 4)) != 0 { 224 } else { 24 }),
                        128,
                        128,
                    ]
                } else {
                    background
                };
                for dy in 0..2 {
                    for dx in 0..2 {
                        f[(y + dy) * w + x + dx] = c[0];
                    }
                }
                let k = y / 2 * (w / 2) + x / 2;
                f[pitch + k] = c[1];
                f[pitch + pitch / 4 + k] = c[2];
            }
        }
        write.write_all(&f)?;
    }
    drop(write);
    let out = p.wait_with_output()?;
    ensure!(
        out.status.success(),
        "FFmpeg original {:?}: {}",
        path,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let f = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if f.is_file() {
        &f
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&good(
        c.args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(p),
    )?)?)
}
fn decode(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Vec<u8>> {
    good(step(tools).arg("-i").arg(p).args(args).arg("pipe:1"))
}
fn clocks(tools: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Vec<u8>)> {
    let v = probe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "stream=time_base,duration_ts:frame=pts,best_effort_timestamp",
        ],
    )?;
    assert_eq!(v["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(v["streams"][0]["duration_ts"], 2 * fps);
    let rows = v["frames"].as_array().context("real video frame PTS")?;
    assert_eq!(rows.len(), 2 * fps);
    for (i, x) in rows.iter().enumerate() {
        assert_eq!(x["pts"], i);
        assert_eq!(x["best_effort_timestamp"], i);
    }
    let mut a = probe(
        tools,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "stream=codec_name,time_base,duration_ts,channels:packet=pts,dts,duration,data_hash",
        ],
    )?;
    let a0 = &a["streams"][0];
    assert_eq!(a0["codec_name"], "aac");
    assert_eq!(a0["time_base"], "1/48000");
    assert_eq!(a0["duration_ts"], 96_000);
    assert_eq!(a0["channels"], 2);
    for row in a["packets"].as_array_mut().context("AAC packets")? {
        row.as_object_mut().context("AAC packet")?.remove("pos");
        assert!(row["data_hash"]
            .as_str()
            .is_some_and(|p| p.starts_with("SHA256:")));
    }
    let pcm = decode(
        tools,
        p,
        &["-vn", "-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le"],
    )?;
    assert!(pcm.len() >= 96_000 * 4 && pcm.len() % 4 == 0);
    Ok((a, pcm))
}
fn raw(tools: &MediaTools, p: &Path, fps: usize) -> Result<Vec<u8>> {
    let b = decode(
        tools,
        p,
        &[
            "-map",
            "0:v:0",
            "-an",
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
    )?;
    assert_eq!(b.len(), 2 * fps * SCENE);
    Ok(b)
}
fn cut(tools: &MediaTools, fps: usize, base: &Path, pip: &Path) -> Result<Timeline> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, fps as u32);
    t.append_video(tools.probe(base)?)?;
    t.overlays.push(Overlay {
        id: ID,
        media: tools.probe(pip)?,
        in_ms: 250,
        out_ms: 1250,
        start_ms: 500,
        x: 0.25,
        y: 0.25,
        width: 0.5,
        opacity: 0.8,
    });
    t.validate()?;
    Ok(t)
}
fn export(tools: &MediaTools, t: &Timeline, p: &Path) -> Result<()> {
    let options = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(t)
    };
    Ok(render_with_settings(tools, t, p, &options, |_| {})?)
}
fn key(s: u16) -> PipChromaKey {
    PipChromaKey {
        clip_id: ID,
        rgb: TAG,
        threshold_milli: 40,
        softness_milli: s,
    }
}
fn decode_tag(b: &[u8]) -> usize {
    (0..10)
        .filter(|&x| b[W + 4 * x + 2] > 125)
        .map(|x| 1 << x)
        .sum()
}
fn rgba_neutral_interpolant(typed: u8, base: u8, alpha: f64) -> u8 {
    (f64::from(base) + f64::from(i16::from(typed) - i16::from(base)) * alpha).round() as u8
}

#[test]
fn physical_pi_p_key_identical_bypass_clock_and_controlled_alpha() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let tools = MediaTools::discover()?;
    let cancel = AtomicBool::new(false);
    let d = [TAG, PARTIAL, SUBJECT].map(distance);
    assert!(
        d[0] < 0.015 && (0.08..0.14).contains(&d[1]) && d[2] > 0.3,
        "d={d:?}"
    );
    for fps in [24usize, 60, 120] {
        let dir = root.join(fps.to_string());
        fs::create_dir(&dir)?;
        let base = dir.join("Independent base Blue.mov");
        let media = dir.join("Independently tagged Key source.mov");
        build_original(&tools, &base, fps, false, true)?;
        build_original(&tools, &media, fps, true, true)?;
        let bare = cut(&tools, fps, &base, &media)?;
        let mut b = bare.clone();
        b.overlays.clear();
        b.validate()?;
        let bg = dir.join("bare-background.mp4");
        export(&tools, &b, &bg)?;
        let old = dir.join("legacy.mp4");
        export(&tools, &bare, &old)?;
        let legacy = raw(&tools, &old, fps)?;
        let physical = raw(&tools, &bg, fps)?;
        let time = clocks(&tools, &old, fps)?;
        assert_eq!(time, clocks(&tools, &bg, fps)?);
        for soft in [0, 160] {
            let mut edit = bare.clone();
            edit.set_pip_chroma(Some(key(soft)))?;
            verify_pip_chroma_source(&tools, &edit, ID, &cancel)?;
            let project = dir.join(format!("keyed-{soft}.kadrs"));
            edit.save(&project)?;
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(&project)?)?["version"],
                49
            );
            let edit = Timeline::load(&project)?;
            assert_eq!(edit.pip_chroma, Some(key(soft)));
            assert_eq!(edit.video_spans(), bare.video_spans());
            let m = dir.join(format!("enabled-{soft}.mp4"));
            export(&tools, &edit, &m)?;
            assert_eq!(clocks(&tools, &m, fps)?, time);
            let now = raw(&tools, &m, fps)?;
            let mut ex = 0usize;
            let mut max_y = 0u8;
            for (i, ((raw, bg), old)) in now
                .chunks_exact(SCENE)
                .zip(physical.chunks_exact(SCENE))
                .zip(legacy.chunks_exact(SCENE))
                .enumerate()
            {
                assert_eq!(decode_tag(raw), i);
                if !(fps / 2..3 * fps / 2).contains(&i) {
                    assert_eq!(raw, old, "unchanged temporal exterior {fps}/{i}");
                    continue;
                }
                for (k, (row, col)) in [(YSZ, W), (YSZ / 4, W / 2), (YSZ / 4, W / 2)]
                    .into_iter()
                    .enumerate()
                {
                    let off = if k == 0 { 0 } else { YSZ + (k - 1) * YSZ / 4 };
                    let div = if k == 0 { 1 } else { 2 };
                    for n in 0..row {
                        let (x, y) = ((n % col) * div, (n / col) * div);
                        if !(OX..OX + OW).contains(&x) || !(OY..OY + OH).contains(&y) {
                            assert_eq!(
                                raw[off + n],
                                old[off + n],
                                "outside {fps}/{i} plane {k} ({x},{y})"
                            );
                            ex += 1;
                        }
                    }
                }
                // For uniform plateaus, compare all three planes against
                // the old source color basis and the independent distance.
                for (j, ox) in [10, 42, 74].into_iter().enumerate() {
                    let a = if soft == 0 {
                        if d[j] > 0.04 {
                            1.
                        } else {
                            0.
                        }
                    } else {
                        ((d[j] - 0.04) / 0.16).clamp(0.0, 1.0)
                    };
                    let x = OX + ox;
                    let y = OY + 20;
                    let y_at = y * W + x;
                    let c_at = YSZ + (y / 2) * (W / 2) + x / 2;
                    for at in [y_at, c_at, c_at + YSZ / 4] {
                        let old_px = old[at];
                        let bg_px = bg[at];
                        let want = rgba_neutral_interpolant(old_px, bg_px, a);
                        let e = raw[at].abs_diff(want);
                        if a == 0.0 || a == 1.0 {
                            assert!(
                                e <= 1,
                                "opaque/match {fps}/{i} {j} {at}: {} {want} alpha {a}",
                                raw[at]
                            );
                        } else {
                            assert!(
                                e <= 4,
                                "soft {fps}/{i} {j} {at}: {} {want} alpha {a}",
                                raw[at]
                            );
                        }
                        if at == y_at {
                            max_y = max_y.max(e);
                        }
                    }
                    if j == 0 {
                        assert_eq!(raw[y_at], bg[y_at], "key reveals actual Program");
                    }
                    if j == 1 && soft != 0 {
                        assert!(
                            raw[y_at].abs_diff(bg[y_at]) >= 5 && raw[y_at].abs_diff(old[y_at]) >= 8
                        );
                    }
                }
            }
            let mut cleared = edit;
            cleared.set_pip_chroma(None)?;
            let restored = dir.join(format!("bypass-{soft}.mp4"));
            export(&tools, &cleared, &restored)?;
            assert_eq!(fs::read(&old)?, fs::read(&restored)?);
            eprintln!("{fps}p S={soft}: {} exact PTS/ordinal rails, {ex} exterior pixel-plane samples exact, 96000 stereo pairs/AAC invariant, expected alpha max center Y {max_y}, Clear literal MP4 bypass",fps*2);
        }
        if fps == 24 {
            let bad = dir.join("untagged.mp4");
            build_original(&tools, &bad, fps, true, false)?;
            let mut bad_cut = cut(&tools, fps, &base, &bad)?;
            let old = dir.join("legacy-untagged.mp4");
            export(&tools, &bad_cut, &old)?;
            bad_cut.set_pip_chroma(Some(key(160)))?;
            assert!(verify_pip_chroma_source(&tools, &bad_cut, ID, &cancel).is_err());
            let out = dir.join("requested-unsupported-output.mp4");
            assert!(export(&tools, &bad_cut, &out).is_err() && !out.exists());
            assert!(fs::metadata(old)?.len() > 1000);
            let mut off = bare.clone();
            off.set_pip_chroma(Some(key(160)))?;
            let lane = off.overlay_track(ID);
            off.set_track_enabled(TrackKind::Video, lane, false)?;
            let dormant = dir.join("dormant.mp4");
            export(&tools, &off, &dormant)?;
            let mut no_config = off;
            no_config.set_pip_chroma(None)?;
            let compare = dir.join("ordinary-hidden.mp4");
            export(&tools, &no_config, &compare)?;
            assert_eq!(fs::read(dormant)?, fs::read(compare)?);
        }
    }
    Ok(())
}
