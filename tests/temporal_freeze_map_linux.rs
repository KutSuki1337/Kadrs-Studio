//! Independent byte/picture oracle for the read-only, real saved Freeze map.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_freeze_map::prepare_temporal_freeze_coverage,
    timeline::Timeline,
    track_locks::Lane,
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

const W: usize = 128;
const H: usize = 96;
const Y: usize = W * H;
const PAYLOAD: usize = Y * 3 / 2;
const FPS: u32 = 24;
const SOURCE: usize = 48;
const CUT: usize = 36;
const IN: usize = 6;
const STROKE: u64 = 11;
const FIRST: usize = 6;
const OUT: usize = 23;
const ANCHOR: usize = 8;

fn make_stroke() -> TemporalStroke {
    TemporalStroke {
        id: STROKE,
        // Clip starts at 250ms. Ceil(249ms×24)=6; ceil(942ms×24)=23.
        start_ms: 499,
        end_ms: 1192,
        // Local 359ms floors to 8, not the nearest frame 9.
        mode: TemporalMode::Freeze { anchor_ms: 609 },
        // Exactly x=3..91, y=46 at the displayed pixel centers, including a
        // repeated, reversed segment and a partially clipped left end cap.
        points: [3.5, 91.5, 3.5]
            .into_iter()
            .map(|x| BrushPoint {
                x: x / 128.0,
                y: 31.0 / 64.0,
            })
            .collect(),
        radius: 0.125,
        feather: 0.5,
        strength: 0.75,
    }
}

fn authored_alpha(x: usize, y: usize) -> u8 {
    // Independent analytic distance to a horizontal capsule with a round
    // cap at x=3 and x=91. Retracing has no effect; do not call production
    // plan/raster helpers or read pixels back from the returned map here.
    let dx = x.abs_diff(x.clamp(3, 91)) as f64;
    let d = dx.hypot(y.abs_diff(46) as f64);
    let a = ((12.0 - d) / 6.0).clamp(0.0, 1.0);
    (191.25 * a * a * (3.0 - 2.0 * a)).round() as u8
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let out = command
        .output()
        .with_context(|| format!("launch {command:?}"))?;
    ensure!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn make_original(tools: &MediaTools, dst: &Path) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "128x96", "-framerate", "24",
            "-colorspace", "bt709", "-color_range", "tv", "-i", "pipe:0", "-f", "lavfi", "-i",
            "aevalsrc=0.25*sin(2*PI*420*t)|0.1*sin(2*PI*730*t):s=48000:d=2:c=stereo",
            "-map", "0:v:0", "-map", "1:a:0", "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-bf", "0", "-threads:v", "1",
            "-colorspace", "bt709", "-color_range", "tv", "-color_primaries", "bt709", "-color_trc", "bt709",
            "-video_track_timescale", "24000", "-movflags", "+write_colr", "-c:a", "pcm_s16le",
        ])
        .arg(dst)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("missing video pipe")?;
        let mut frame = vec![128_u8; PAYLOAD];
        for k in 0_usize..SOURCE {
            // Every frame has its own known code under the brush; adjacent
            // even/odd pictures are far apart to discriminate donor rounding.
            let plateau = if k % 2 == 0 { 44 } else { 173 } + (k / 2) as u8;
            frame[..Y].fill(plateau);
            for (row, y0) in [5, 79].into_iter().enumerate() {
                let code = if row == 0 { k } else { 63 - k };
                for bit in 0..14 {
                    let high = match bit {
                        0 => true,
                        1 => false,
                        2..=7 => (code >> (bit - 2)) & 1 != 0,
                        _ => (code >> (bit - 8)) & 1 == 0,
                    };
                    let x = 22 + 6 * bit;
                    for y in y0..y0 + 8 {
                        frame[y * W + x..y * W + x + 6].fill(if high { 206 } else { 34 });
                    }
                }
            }
            writer.write_all(&frame)?;
        }
        Ok(())
    })();
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "make original: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    written
}

fn number(x: &Value) -> Result<i128> {
    if let Some(s) = x.as_str() {
        Ok(s.parse()?)
    } else {
        Ok(i128::from(x.as_i64().context("integer PTS expected")?))
    }
}

fn assert_clock(tools: &MediaTools, video: &Path, count: usize, source: bool) -> Result<()> {
    let other = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if other.is_file() {
        other.as_path()
    } else {
        Path::new("ffprobe")
    };
    let json: Value = serde_json::from_slice(&run(Command::new(bin)
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
               "stream=time_base,width,height,codec_name,pix_fmt,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio:frame=pts", "-of", "json"])
        .arg(video))?)?;
    let v = &json["streams"][0];
    assert_eq!((number(&v["width"])?, number(&v["height"])?), (128, 96));
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["pix_fmt"], "yuv420p");
    if source {
        assert_eq!(v["sample_aspect_ratio"], "1:1");
        assert_eq!(v["color_range"], "tv");
        for tag in ["color_primaries", "color_transfer", "color_space"] {
            assert_eq!(v[tag], "bt709");
        }
    }
    let (a, b) = v["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    assert!(a > 0 && b > 0);
    let frames = json["frames"]
        .as_array()
        .context("list of actual decoded frames")?;
    assert_eq!(frames.len(), count);
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(
            number(&frame["pts"])? * a * i128::from(FPS),
            n as i128 * b,
            "physical ordinal {n} in {video:?}"
        );
    }
    Ok(())
}

fn decode(tools: &MediaTools, file: &Path, count: usize) -> Result<Vec<u8>> {
    let raw = run(ffmpeg(tools).arg("-i").arg(file).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(raw.len(), count * PAYLOAD);
    Ok(raw)
}

fn rails(luma: &[u8]) -> [usize; 2] {
    [9, 83].map(|y| {
        let get = |b: usize| luma[y * W + 22 + 6 * b + 3];
        assert_eq!((get(0), get(1)), (206, 34));
        (0..6).fold(0, |id, b| {
            let (on, inverse) = (get(b + 2), get(b + 8));
            assert!(matches!((on, inverse), (34, 206) | (206, 34)));
            id | (usize::from(on == 206) << b)
        })
    })
}

fn export(tools: &MediaTools, t: &Timeline, dst: &Path) -> Result<()> {
    let mut settings = ExportSettings::from_timeline(t);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, t, dst, &settings, |_| {})
}

fn audio(tools: &MediaTools, file: &Path, payload: bool) -> Result<Vec<u8>> {
    let mut c = ffmpeg(tools);
    c.arg("-i").arg(file).args(["-map", "0:a:0"]);
    c.args(if payload {
        ["-c:a", "copy", "-f", "adts"]
    } else {
        ["-c:a", "pcm_s16le", "-f", "s16le"]
    });
    run(c.arg("pipe:1"))
}

fn stock_oracle(raw: &[u8], source: &[u8], donor: usize, mask: &[u8]) {
    // Use independent true source samples, not the returned map/ordinal or
    // either Kadrs mask/donor routine to predict the production output.
    let donor = &source[(donor + IN) * PAYLOAD..];
    for (k, frame) in raw.chunks_exact(PAYLOAD).enumerate() {
        let origin = &source[(k + IN) * PAYLOAD..];
        assert_eq!(rails(frame), [k + IN, 63 - k - IN]);
        for (i, &weight) in mask.iter().enumerate() {
            let expected = if (FIRST..OUT).contains(&k) {
                let a = u32::from(weight);
                ((u32::from(origin[i]) * (255 - a) + u32::from(donor[i]) * a + 127) / 255) as u8
            } else {
                origin[i]
            };
            assert_eq!(
                frame[i],
                expected,
                "stock luma k={k} x={} y={} a={weight}",
                i % W,
                i / W
            );
        }
        if !(FIRST..OUT).contains(&k) {
            assert_eq!(frame, &origin[..PAYLOAD]);
        }
    }
}

#[test]
fn saved_freeze_inspection_exposes_true_alpha_and_physical_donor_without_edit() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let original = root.join("Trellis 24p.mov");
    make_original(&tools, &original)?;
    assert_clock(&tools, &original, SOURCE, true)?;
    let encoded_original = fs::read(&original)?;
    let source = decode(&tools, &original, SOURCE)?;
    for (k, frame) in source.chunks_exact(PAYLOAD).enumerate() {
        assert_eq!(rails(frame), [k, 63 - k]);
    }
    let media = tools.probe(&original)?;
    assert_eq!(media.duration_ms, 2_000);
    assert!(media.has_audio);
    let mut dry = Timeline::default();
    (dry.base.width, dry.base.height, dry.base.fps) = (W as u32, H as u32, FPS);
    let clip = dry.append_video(media)?;
    dry.trim_video(0, 250, 1_750)?;
    let stroke = make_stroke();
    let mut saved = dry.clone();
    saved.set_temporal_strokes(clip, vec![stroke.clone()])?;
    let project = root.join("Freeze saved marks.kadrs");
    saved.save(&project)?;
    let saved_file = fs::read(&project)?;
    let saved = Timeline::load(&project)?;
    let saved_state = serde_json::to_vec(&saved)?;
    let stop = AtomicBool::new(false);
    let mask: Vec<u8> = (0..H)
        .flat_map(|y| (0..W).map(move |x| authored_alpha(x, y)))
        .collect();
    let count = mask.iter().filter(|&&a| a != 0).count() as u32;
    for (x, y, a) in [
        (50, 46, 191),
        (50, 55, 96),
        (50, 58, 0),
        (0, 46, 191),
        (100, 46, 96),
        (104, 46, 0),
    ] {
        assert_eq!(mask[y * W + x], a, "analytic witness at ({x},{y})");
    }
    let dry_mp4 = root.join("Dry stock.mp4");
    let before_mp4 = root.join("Saved before viewer.mp4");
    export(&tools, &dry, &dry_mp4)?;
    export(&tools, &saved, &before_mp4)?;
    assert_clock(&tools, &dry_mp4, CUT, false)?;
    assert_clock(&tools, &before_mp4, CUT, false)?;
    let dry_raw = decode(&tools, &dry_mp4, CUT)?;
    assert_eq!(dry_raw, source[IN * PAYLOAD..(IN + CUT) * PAYLOAD]);
    let stock = decode(&tools, &before_mp4, CUT)?;
    stock_oracle(&stock, &source, ANCHOR, &mask);
    assert_eq!(
        audio(&tools, &dry_mp4, true)?,
        audio(&tools, &before_mp4, true)?
    );
    let pcm = audio(&tools, &before_mp4, false)?;
    assert_eq!(audio(&tools, &dry_mp4, false)?, pcm);
    assert!(
        pcm.len() >= 48 * 1_500 * 4
            && pcm
                .chunks_exact(2)
                .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1_000)
    );

    let receipt = prepare_temporal_freeze_coverage(&tools, &saved, clip, STROKE, 7, &stop)?;
    receipt.revalidate_source()?;
    for k in [0, 5, FIRST, 7, ANCHOR, OUT - 1, OUT, CUT - 1] {
        let coverage =
            prepare_temporal_freeze_coverage(&tools, &saved, clip, STROKE, k as u64, &stop)?;
        let view = coverage.frame();
        assert_eq!((view.width, view.height, view.fps), (128, 96, FPS));
        assert_eq!(
            (
                view.clip_id,
                view.stroke_id,
                view.program_frame,
                view.current_local,
                view.program_frames
            ),
            (clip, STROKE, k as u64, k as u64, CUT as u64)
        );
        assert_eq!(view.active_local, Some((FIRST as u64, OUT as u64)));
        if (FIRST..OUT).contains(&k) {
            assert_eq!(view.alpha, mask);
            assert_eq!(view.weighted_pixels, count);
            assert_eq!(view.donor_local, Some(ANCHOR as u64));
            if k == ANCHOR {
                assert_eq!(
                    &stock[k * PAYLOAD..(k + 1) * PAYLOAD],
                    &dry_raw[k * PAYLOAD..(k + 1) * PAYLOAD]
                );
                assert_eq!(view.donor_local, Some(view.current_local));
            }
        } else {
            assert_eq!(view.alpha, vec![0_u8; Y]);
            assert_eq!((view.donor_local, view.weighted_pixels), (None, 0));
        }
    }
    assert_ne!(
        &stock[7 * PAYLOAD..8 * PAYLOAD],
        &dry_raw[7 * PAYLOAD..8 * PAYLOAD]
    );
    for (anchor_ms, expected) in [(25, 0_u64), (1999, 35_u64)] {
        let mut clamped = saved.clone();
        let mut mark = stroke.clone();
        mark.mode = TemporalMode::Freeze { anchor_ms };
        clamped.set_temporal_strokes(clip, vec![mark])?;
        let held = prepare_temporal_freeze_coverage(&tools, &clamped, clip, STROKE, 7, &stop)?;
        assert_eq!(held.frame().donor_local, Some(expected));
        assert_eq!(held.frame().alpha, mask);
        let dst = root.join(format!("Clamp-{anchor_ms}.mp4"));
        export(&tools, &clamped, &dst)?;
        stock_oracle(
            &decode(&tools, &dst, CUT)?,
            &source,
            expected as usize,
            &mask,
        );
    }

    for (mark, active) in [
        (
            TemporalStroke {
                strength: 0.0,
                ..stroke.clone()
            },
            None,
        ),
        (
            TemporalStroke {
                strength: 0.001,
                ..stroke.clone()
            },
            Some((FIRST as u64, OUT as u64)),
        ),
        (
            TemporalStroke {
                start_ms: 1800,
                end_ms: 1900,
                ..stroke.clone()
            },
            None,
        ),
    ] {
        let mut dormant = saved.clone();
        dormant.set_temporal_strokes(clip, vec![mark])?;
        let result = prepare_temporal_freeze_coverage(&tools, &dormant, clip, STROKE, 7, &stop)?;
        let f = result.frame();
        assert_eq!(
            (f.active_local, f.donor_local, f.weighted_pixels),
            (active, None, 0)
        );
        assert_eq!(f.alpha, vec![0_u8; Y]);
    }
    for (c, s, k) in [
        (clip + 1, STROKE, 7),
        (clip, STROKE + 1, 7),
        (clip, STROKE, CUT as u64),
        (clip, STROKE, u64::MAX),
    ] {
        assert!(prepare_temporal_freeze_coverage(&tools, &saved, c, s, k, &stop).is_err());
    }
    assert!(prepare_temporal_freeze_coverage(
        &tools,
        &saved,
        clip,
        STROKE,
        7,
        &AtomicBool::new(true)
    )
    .is_err());
    let mut wrong_mode = saved.clone();
    wrong_mode.set_temporal_strokes(
        clip,
        vec![TemporalStroke {
            mode: TemporalMode::Delay { delay_ms: 125 },
            ..stroke.clone()
        }],
    )?;
    let mut multi = saved.clone();
    multi.set_temporal_strokes(
        clip,
        vec![
            stroke.clone(),
            TemporalStroke {
                id: STROKE + 1,
                ..stroke.clone()
            },
        ],
    )?;
    let mut locked = saved.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let mut wrong_fps = saved.clone();
    wrong_fps.base.fps = 60;
    let mut wrong_raster = saved.clone();
    wrong_raster.base.width = 130;
    for invalid in [
        &dry,
        &wrong_mode,
        &multi,
        &locked,
        &wrong_fps,
        &wrong_raster,
    ] {
        assert!(prepare_temporal_freeze_coverage(&tools, invalid, clip, STROKE, 7, &stop).is_err());
    }

    assert_eq!(serde_json::to_vec(&saved)?, saved_state);
    assert_eq!(fs::read(&project)?, saved_file);
    assert_eq!(fs::read(&original)?, encoded_original);
    let after_mp4 = root.join("Saved after viewer.mp4");
    export(&tools, &Timeline::load(&project)?, &after_mp4)?;
    assert_eq!(fs::read(&before_mp4)?, fs::read(after_mp4)?);

    // Replace the exact named original with equal bytes and mtime, but no
    // longer the same held filesystem object. Keep a ready pre-swap receipt.
    let meta = fs::metadata(&original)?;
    let replacement = root.join("Replacement with identical bytes.mov");
    fs::write(&replacement, &encoded_original)?;
    File::open(&replacement)?.set_modified(meta.modified()?)?;
    fs::rename(&replacement, &original)?;
    let new = fs::metadata(&original)?;
    assert_ne!((meta.dev(), meta.ino()), (new.dev(), new.ino()));
    assert_eq!((meta.len(), meta.modified()?), (new.len(), new.modified()?));
    assert!(receipt.revalidate_source().is_err());
    let absent = root.join("Temporarily absent.mov");
    fs::rename(&original, &absent)?;
    let missing = prepare_temporal_freeze_coverage(&tools, &saved, clip, STROKE, 7, &stop);
    fs::rename(absent, &original)?;
    assert!(missing.is_err());
    assert_eq!(fs::read(&original)?, encoded_original);
    assert_eq!(fs::read(&project)?, saved_file);
    Ok(())
}
