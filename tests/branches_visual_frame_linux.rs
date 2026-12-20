//! Real stock-Program oracle for a read-only pair of saved sibling branches.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    branches::{BranchStore, RevisionId},
    branches_visual_frame::prepare_branch_visual_frame,
    compose::render_with_settings,
    export_settings::ExportSettings,
    grade::ColorGrade,
    media::MediaTools,
    native_v1::NativeV1,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const FPS: u32 = 24;
const FRAMES: u64 = 36;
const STILL: u64 = 25; // independently expected Source#31 after exact IN#6
const RAILS: [usize; 2] = [12, 68];

fn run(command: &mut Command) -> Result<Vec<u8>> {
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

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    command
}

fn make_original(tools: &MediaTools, target: &Path) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "160x96", "-framerate", "24",
            "-colorspace", "bt709", "-color_range", "tv", "-i", "pipe:0", "-f", "lavfi", "-i",
            "aevalsrc=0.24*sin(2*PI*440*t)|0.1*sin(2*PI*685*t):s=48000:d=2:c=stereo",
            "-map", "0:v:0", "-map", "1:a:0", "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-bf", "0", "-threads:v", "1",
            "-colorspace", "bt709", "-color_range", "tv", "-color_primaries", "bt709", "-color_trc", "bt709",
            "-video_track_timescale", "24000", "-movflags", "+write_colr", "-c:a", "pcm_s16le",
        ])
        .arg(target)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("missing original video pipe")?;
        let mut image = vec![128_u8; Y * 3 / 2];
        for k in 0_usize..48 {
            image[..Y].fill(120);
            // Fixed neutral central plateau, luminance rails kept away from it.
            // Rail zero encodes k, rail one encodes 63-k, both with complements.
            for (row, &y0) in RAILS.iter().enumerate() {
                let code = if row == 0 { k } else { 63 - k };
                for bit in 0..14 {
                    let high = match bit {
                        0 => true,
                        1 => false,
                        2..=7 => (code >> (bit - 2)) & 1 != 0,
                        _ => (code >> (bit - 8)) & 1 == 0,
                    };
                    let x = 24 + 8 * bit;
                    for y in y0..y0 + 16 {
                        image[y * WIDTH + x..y * WIDTH + x + 8].fill(if high { 204 } else { 46 });
                    }
                }
            }
            // Entire Cb/Cr image remains neutral. Compression cannot turn
            // our redundant spatial luminance signatures into timestamps.
            writer.write_all(&image)?;
        }
        Ok(())
    })();
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "make original: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    write
}

fn int(value: &Value) -> Result<i128> {
    if let Some(s) = value.as_str() {
        Ok(s.parse()?)
    } else {
        Ok(i128::from(value.as_i64().context("integer PTS expected")?))
    }
}

fn clock(tools: &MediaTools, file: &Path, frames: u64, original: bool) -> Result<()> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    let json: Value = serde_json::from_slice(&run(Command::new(bin)
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
               "stream=time_base,width,height,codec_name,pix_fmt,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio:frame=pts", "-of", "json"])
        .arg(file))?)?;
    let stream = &json["streams"][0];
    assert_eq!((int(&stream["width"])?, int(&stream["height"])?), (160, 96));
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["pix_fmt"], "yuv420p");
    if original {
        assert_eq!(stream["sample_aspect_ratio"], "1:1");
        assert_eq!(stream["color_range"], "tv");
        for key in ["color_primaries", "color_transfer", "color_space"] {
            assert_eq!(stream[key], "bt709");
        }
    }
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("decoded video time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    assert!(a > 0 && b > 0);
    let observed = json["frames"].as_array().context("frame list missing")?;
    assert_eq!(observed.len(), frames as usize);
    for (n, frame) in observed.iter().enumerate() {
        assert_eq!(
            int(&frame["pts"])? * a * i128::from(FPS),
            n as i128 * b,
            "physical PTS in {file:?} at {n}"
        );
    }
    Ok(())
}

fn picture(tools: &MediaTools, path: &Path, frame: u64) -> Result<Vec<u8>> {
    // Decode from physical frame zero, not via the production whole-second seek.
    let filter = format!(
        "trim=start_frame={frame}:end_frame={},scale=160:96:flags=bilinear,setsar=1,format=rgba",
        frame + 1
    );
    let out = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-vf",
        &filter,
        "-frames:v",
        "1",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(out.len(), Y * 4);
    Ok(out)
}

fn aperture(pixels: &[u8], x: usize, y: usize) -> f64 {
    let mut value = 0;
    for row in y - 1..=y + 1 {
        for col in x - 1..=x + 1 {
            let i = (row * WIDTH + col) * 4;
            assert_eq!(pixels[i + 3], 255);
            value += u32::from(pixels[i]);
        }
    }
    f64::from(value) / 9.0
}

fn rail_ids(pixels: &[u8]) -> [usize; 2] {
    RAILS.map(|y0| {
        let get = |i: usize| aperture(pixels, 28 + 8 * i, y0 + 8);
        let (hi, lo) = (get(0), get(1));
        assert!(hi - lo > 100.0);
        let mid = (hi + lo) / 2.0;
        (0..6).fold(0, |id, bit| {
            let (on, inverse) = (get(bit + 2), get(bit + 8));
            assert!((on - mid).abs() > 25.0 && (inverse - mid).abs() > 25.0);
            assert_ne!(on > mid, inverse > mid);
            id | (usize::from(on > mid) << bit)
        })
    })
}

fn render(tools: &MediaTools, cut: &Timeline, output: &Path) -> Result<()> {
    render_with_settings(
        tools,
        cut,
        output,
        &ExportSettings::from_timeline(cut),
        |_| {},
    )
}

fn audio(tools: &MediaTools, file: &Path, encoded: bool) -> Result<Vec<u8>> {
    let mut command = ffmpeg(tools);
    command.arg("-i").arg(file).args(["-map", "0:a:0"]);
    if encoded {
        command.args(["-c:a", "copy", "-f", "adts"]);
    } else {
        command.args(["-c:a", "pcm_s16le", "-f", "s16le"]);
    }
    run(command.arg("pipe:1"))
}

fn revisions(store: &BranchStore) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fs::read_dir(store.directory())?
        .map(|entry| {
            let path = entry?.path();
            ensure!(path.is_file(), "unexpected storage entry {path:?}");
            Ok((path.clone(), fs::read(path)?))
        })
        .collect()
}

fn replace_same_bytes(path: &Path, scratch: &Path) -> Result<()> {
    let old = fs::metadata(path)?;
    fs::copy(path, scratch)?;
    File::open(scratch)?.set_modified(old.modified()?)?;
    fs::rename(scratch, path)?;
    let new = fs::metadata(path)?;
    assert_ne!((old.dev(), old.ino()), (new.dev(), new.ino()));
    assert_eq!((old.len(), old.modified()?), (new.len(), new.modified()?));
    Ok(())
}

fn anchored_pair(store: &BranchStore, parent: &Timeline, label: &str) -> Result<[RevisionId; 2]> {
    let base = store.snapshot(&format!("{label} parent"), parent)?;
    Ok([
        store
            .snapshot_child(&format!("{label} left"), parent, base.id)?
            .id,
        store
            .snapshot_child(&format!("{label} right"), parent, base.id)?
            .id,
    ])
}

#[test]
fn two_saved_siblings_decode_exact_program_ordinal_and_write_nothing() -> Result<()> {
    let tools = MediaTools::discover()?;
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().canonicalize()?;
    let original = root.join("Spectral register.mov");
    make_original(&tools, &original)?;
    clock(&tools, &original, 48, true)?;
    let original_bytes = fs::read(&original)?;
    let mut base = Timeline::default();
    (base.base.width, base.base.height, base.base.fps) = (WIDTH as u32, HEIGHT as u32, FPS);
    let media = tools.probe(&original)?;
    assert_eq!(media.duration_ms, 2_000);
    assert!(media.has_audio);
    let clip = base.append_video(media)?;
    base.trim_video(0, 250, 1_750)?;
    let mut bright = base.clone();
    bright.set_color_grade(
        clip,
        ColorGrade {
            brightness: 0.10,
            ..Default::default()
        },
    )?;
    let mut dark = base.clone();
    dark.set_color_grade(
        clip,
        ColorGrade {
            brightness: -0.10,
            ..Default::default()
        },
    )?;
    let mut live = base.clone();
    live.set_color_grade(
        clip,
        ColorGrade {
            brightness: 0.22,
            ..Default::default()
        },
    )?;

    let project = root.join("Saved live third grade.kadrs");
    live.save(&project)?;
    let live_bytes = fs::read(&project)?;
    let store = BranchStore::for_project(&project)?;
    let parent = store.snapshot("Neutral parent", &base)?;
    let dark_saved = store.snapshot_child("Low plate", &dark, parent.id)?;
    let bright_saved = store.snapshot_child("High plate", &bright, parent.id)?;
    let unanchored = store.snapshot("Look without ancestry", &bright)?;
    let unrelated_parent = store.snapshot("Other parent, equal timeline", &base)?;
    let unrelated_child = store.snapshot_child("Other branch", &bright, unrelated_parent.id)?;
    let mut softer_audio = dark.clone();
    softer_audio.base.clips[0].volume = 0.5;
    let volume_child = store.snapshot_child(
        "Audio differs, not a pure look pair",
        &softer_audio,
        parent.id,
    )?;

    let mut native = base.clone();
    native.native_v1 = Some(NativeV1::from_legacy(&base)?);
    let native_pair = anchored_pair(&store, &native, "Native")?;
    let mut wrong_grid = base.clone();
    wrong_grid.trim_video(0, 251, 1_751)?;
    let grid_pair = anchored_pair(&store, &wrong_grid, "Off-grid")?;
    let mut wrong_raster = base.clone();
    wrong_raster.base.width = 162;
    let raster_pair = anchored_pair(&store, &wrong_raster, "Wrong original raster")?;
    let mut wrong_rate = base.clone();
    wrong_rate.base.fps = 60;
    let rate_pair = anchored_pair(&store, &wrong_rate, "Wrong original CFR")?;

    let prior = revisions(&store)?;
    let stop = AtomicBool::new(false);
    for (left, right, ordinal) in [
        (bright_saved.id, bright_saved.id, STILL),
        (bright_saved.id, unanchored.id, STILL),
        (bright_saved.id, unrelated_child.id, STILL),
        (bright_saved.id, volume_child.id, STILL),
        (bright_saved.id, dark_saved.id, FRAMES),
        (bright_saved.id, dark_saved.id, u64::MAX),
        (native_pair[0], native_pair[1], STILL),
        (grid_pair[0], grid_pair[1], STILL),
        (raster_pair[0], raster_pair[1], STILL),
        (rate_pair[0], rate_pair[1], STILL),
    ] {
        assert!(
            prepare_branch_visual_frame(&tools, &store, left, right, ordinal, &stop).is_err(),
            "accepted invalid request #{}/{}, ordinal {ordinal}",
            left.get(),
            right.get()
        );
    }
    assert!(prepare_branch_visual_frame(
        &tools,
        &store,
        bright_saved.id,
        dark_saved.id,
        STILL,
        &AtomicBool::new(true)
    )
    .is_err());
    assert_eq!(revisions(&store)?, prior);

    let reference_high = root.join("Standalone bright export.mp4");
    let reference_low = root.join("Standalone dark export.mp4");
    let reference_live = root.join("Standalone live export.mp4");
    render(&tools, &bright, &reference_high)?;
    render(&tools, &dark, &reference_low)?;
    render(&tools, &live, &reference_live)?;
    for path in [&reference_high, &reference_low, &reference_live] {
        clock(&tools, path, FRAMES, false)?;
    }
    let held =
        prepare_branch_visual_frame(&tools, &store, bright_saved.id, dark_saved.id, STILL, &stop)?;
    held.revalidate_identity(&store)?;
    assert_eq!(
        held.revisions().map(|r| r.id),
        [bright_saved.id, dark_saved.id]
    );
    assert_eq!(
        held.revisions().map(|r| r.name.as_str()),
        ["High plate", "Low plate"]
    );
    let pic = held.frame();
    assert_eq!(
        (pic.width, pic.height, pic.fps, pic.frame),
        (160, 96, FPS, STILL)
    );
    for pixels in [&pic.before, &pic.after] {
        assert_eq!(
            rail_ids(pixels),
            [31, 32],
            "Program#25 must be physical Source#31"
        );
    }
    assert_eq!(pic.before, picture(&tools, &reference_high, STILL)?);
    assert_eq!(pic.after, picture(&tools, &reference_low, STILL)?);
    let later = picture(&tools, &reference_high, STILL + 1)?;
    assert_eq!(rail_ids(&later), [32, 31]);
    assert_ne!(pic.before, later);
    let (light, dark_px) = (aperture(&pic.before, 80, 48), aperture(&pic.after, 80, 48));
    let live_px = aperture(&picture(&tools, &reference_live, STILL)?, 80, 48);
    assert!(
        light - dark_px > 35.0 && live_px - light > 20.0,
        "A={light}, B={dark_px}, third saved live={live_px}"
    );
    let encoded = audio(&tools, &reference_high, true)?;
    assert!(!encoded.is_empty());
    assert_eq!(encoded, audio(&tools, &reference_low, true)?);
    let pcm = audio(&tools, &reference_high, false)?;
    assert_eq!(pcm, audio(&tools, &reference_low, false)?);
    assert!(
        pcm.len() >= 1_500 * 48 * 4
            && pcm
                .chunks_exact(2)
                .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1_000)
    );
    assert_eq!(revisions(&store)?, prior);
    assert_eq!(fs::read(&project)?, live_bytes);
    assert_eq!(fs::read(&original)?, original_bytes);
    let stock_again = root.join("After comparison stock live.mp4");
    render(&tools, &Timeline::load(&project)?, &stock_again)?;
    assert_eq!(fs::read(&reference_live)?, fs::read(&stock_again)?);

    // An unrelated append retains the old exact IDs, but distinct sibling
    // IDs may carry bit-equal content and still be valid at exact Program#0.
    let copied = store.snapshot_child("Second saved high plate", &bright, parent.id)?;
    held.revalidate_identity(&store)?;
    let equal = prepare_branch_visual_frame(&tools, &store, copied.id, bright_saved.id, 0, &stop)?;
    assert_eq!(
        equal.revisions().map(|r| r.id),
        [copied.id, bright_saved.id]
    );
    assert_eq!(equal.frame().frame, 0);
    assert_eq!(rail_ids(&equal.frame().before), [6, 57]);
    assert_eq!(equal.frame().before, equal.frame().after);
    assert_eq!(equal.frame().before, picture(&tools, &reference_high, 0)?);

    let other_project = root.join("Different store.kadrs");
    live.save(&other_project)?;
    let other_store = BranchStore::for_project(&other_project)?;
    let _ = anchored_pair(&other_store, &base, "Foreign with equal IDs")?;
    assert!(held.revalidate_identity(&other_store).is_err());
    let saved = revisions(&store)?;
    let right_branch = store
        .directory()
        .join(format!("revision-{:04}.kbranch", dark_saved.id.get()));
    replace_same_bytes(&right_branch, &root.join("New revision inode"))?;
    assert_eq!(revisions(&store)?, saved);
    assert!(held.revalidate_identity(&store).is_err());
    equal.revalidate_identity(&store)?; // Only the other, unselected revision was replaced.
    replace_same_bytes(&original, &root.join("New original inode"))?;
    assert_eq!(fs::read(&original)?, original_bytes);
    assert!(equal.revalidate_identity(&store).is_err());
    let absent = root.join("Temporarily absent.mov");
    fs::rename(&original, &absent)?;
    let refused = prepare_branch_visual_frame(&tools, &store, copied.id, bright_saved.id, 0, &stop);
    fs::rename(&absent, &original)?;
    assert!(refused.is_err());
    assert_eq!(revisions(&store)?, saved);
    assert_eq!(fs::read(&project)?, live_bytes);
    assert_eq!(fs::read(&original)?, original_bytes);
    Ok(())
}
