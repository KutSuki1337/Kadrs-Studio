#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    media_relink_source::measure_relink_source,
    motion_stabilize::StabilizeBinding,
    timeline::Timeline,
};
use std::{fs, path::Path, process::Output, sync::atomic::AtomicBool};

const W: usize = 96;
const H: usize = 80;
const N: usize = 12;
const FPS: u32 = 24;
const OFFSETS: [[i16; 2]; N] = [
    [0, 0],
    [2, -2],
    [2, 0],
    [0, 2],
    [-2, 2],
    [-2, 0],
    [0, -2],
    [2, 2],
    [-2, -2],
    [0, 2],
    [0, 0],
    [2, -2],
];

fn checked(o: Output) -> Result<Output> {
    ensure!(
        o.status.success(),
        "FFmpeg: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o)
}

fn original(tools: &MediaTools, scratch: &Path) -> Result<std::path::PathBuf> {
    let source = scratch.join("own-source.mov");
    let raw = scratch.join("physical-pictures.yuv");
    let mut bytes = Vec::with_capacity(W * H * 3 / 2 * N);
    for (n, [dx, dy]) in OFFSETS.into_iter().enumerate() {
        for y in 0..H {
            for x in 0..W {
                let x = x as i32 + 13 - i32::from(dx);
                let y = y as i32 + 17 - i32::from(dy);
                bytes.push((24 + (x * 19 + y * 31 + (x / 8) * (y / 5) * 13) % 192) as u8);
            }
        }
        bytes.extend(std::iter::repeat_n(104, W * H / 4));
        // A physically different chroma label even on perfectly corrected frames.
        bytes.extend(std::iter::repeat_n(45 + 13 * n as u8, W * H / 4));
    }
    fs::write(&raw, bytes)?;
    checked(command(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-f", "rawvideo", "-pixel_format", "yuv420p",
               "-video_size", "96x80", "-framerate", "24", "-i"])
        .arg(&raw)
        .args(["-f", "lavfi", "-i", "aevalsrc=0.11*sin(2*PI*413*t)|0.07*sin(2*PI*631*t):s=48000:d=0.5",
               "-map", "0:v:0", "-map", "1:a:0", "-t", "0.5", "-vf",
               "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
               "-c:v", "libx264", "-threads:v", "1", "-qp", "0", "-bf", "0",
               "-video_track_timescale", "120000", "-c:a", "pcm_s16le", "-movflags", "+write_colr"])
        .arg(&source).output()?)?;
    Ok(source)
}

fn planes(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    let out = checked(
        command(tools.ffmpeg())
            .args(["-nostdin", "-v", "info", "-threads", "1", "-i"])
            .arg(path)
            .args([
                "-map",
                "0:v:0",
                "-vf",
                "showinfo",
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
                "-",
            ])
            .output()?,
    )?;
    let trace = std::str::from_utf8(&out.stderr)?;
    let value = trace
        .lines()
        .find_map(|s| s.split_once("config in time_base: "))
        .context("missing physical video time base")?
        .1
        .split(',')
        .next()
        .unwrap();
    let (a, b) = value
        .split_once('/')
        .context("non-rational physical video time base")?;
    let (a, b): (i64, i64) = (a.trim().parse()?, b.trim().parse()?);
    let ticks = trace
        .lines()
        .filter(|s| s.contains("showinfo") && s.contains(" n:") && s.contains(" pts_time:"))
        .map(|s| {
            s.split_once("pts:")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<i64>()
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(ticks.len(), N);
    for (i, tick) in ticks.into_iter().enumerate() {
        assert_eq!(
            tick * a * i64::from(FPS),
            i as i64 * b,
            "physical Program clock #{i}"
        );
    }
    ensure!(out.stdout.len() == W * H * 3 / 2 * N);
    Ok(out.stdout)
}

fn audio(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    Ok(checked(
        command(tools.ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le", "-"])
            .output()?,
    )?
    .stdout)
}

#[test]
fn stabilization_keeps_physical_ordinals_stereo_and_legacy_clear() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let source = original(&tools, temp.path())?;
    let mut before = Timeline::default();
    (before.base.width, before.base.height, before.base.fps) = (W as u32, H as u32, FPS);
    let id = before.append_video(tools.probe(&source)?)?;
    // Independent known physical motion. This integration exercises the native
    // renderer with a valid persisted plan, not the estimator's confidence model.
    let proof = measure_relink_source(&source, &AtomicBool::new(false))?;
    let mut after = before.clone();
    after.set_motion_stabilize(Some(StabilizeBinding::new(
        id,
        FPS,
        W as u32,
        H as u32,
        proof.fingerprint().clone(),
        OFFSETS.iter().map(|[x, y]| [4 * x, 4 * y]).collect(),
        800,
        1000,
        120,
    )?))?;
    let mut clear = after.clone();
    clear.set_motion_stabilize(None)?;
    assert_eq!(clear, before);

    let a = temp.path().join("before.mp4");
    let b = temp.path().join("active.mp4");
    let c = temp.path().join("cleared.mp4");
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(&before)
    };
    for (timeline, output) in [(&before, &a), (&after, &b), (&clear, &c)] {
        render_with_settings(&tools, timeline, output, &settings, |_| {})?;
    }
    assert_eq!(fs::read(&a)?, fs::read(&c)?);
    let pcm = audio(&tools, &a)?;
    assert_eq!(pcm, audio(&tools, &b)?);
    assert!(pcm.len() >= 24_000 * 4 && pcm.iter().any(|b| *b != 0));
    let before = planes(&tools, &a)?;
    let after = planes(&tools, &b)?;
    let stride = W * H * 3 / 2;
    assert_ne!(&before[..W * H], &before[stride..stride + W * H]);
    for (n, frame) in after.chunks_exact(stride).enumerate() {
        assert_eq!(
            &frame[..W * H],
            &after[..W * H],
            "crop must cancel true background motion frame {n}"
        );
        assert_eq!(
            frame[W * H * 5 / 4 + W * H / 8],
            45 + n as u8 * 13,
            "physical chroma frame label"
        );
    }
    Ok(())
}
