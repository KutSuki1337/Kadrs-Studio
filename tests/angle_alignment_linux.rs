//! Independent physical re-alignment oracle for a previously switched cut.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    angle_alignment::{clear, source_for_anchor, AlignPlan},
    catalog_assets::sha256_hex,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::{NativeClip, NativeV1},
    timeline::{AudioClip, Timeline},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    ops::Range,
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 128;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const FRAME: usize = Y * 3 / 2;
const RATE: usize = 48_000;
const LEFT: u64 = 10;
const MIDDLE: u64 = 20;
const RIGHT: u64 = 30;
const BED: u64 = 81;
const BED_IN_MS: u64 = 147;
const BED_OUT_MS: u64 = 1_447;
const BED_PROGRAM_MS: u64 = 83;
const BED_GAIN: f32 = 0.75;
const B_BANK: usize = 256;

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let output = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        output.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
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

fn json_probe(tools: &MediaTools, media: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let probe = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(command(probe)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(media))?)?)
}

fn number(value: &Value) -> Result<i128> {
    if let Some(value) = value.as_i64() {
        return Ok(i128::from(value));
    }
    Ok(value
        .as_str()
        .context("missing physical integer clock")?
        .parse()?)
}

fn wave(n: usize, period: usize, peak: i32) -> i16 {
    let offset = n % period;
    (4 * peak * offset.min(period - offset) as i32 / period as i32 - peak) as i16
}

fn sample_truth(b: bool, n: usize) -> [i16; 2] {
    if b {
        [wave(n + 11, 47, 14_000), wave(n + 7, 71, 11_000)]
    } else {
        [wave(n, 149, 9_800), wave(n + 41, 187, 8_800)]
    }
}

fn original(tools: &MediaTools, path: &Path, scratch: &Path, fps: u32, b: bool) -> Result<()> {
    let yuv = scratch.join("source.raw420");
    let pcm = scratch.join("source.stereo");
    {
        let mut file = BufWriter::new(File::create(&yuv)?);
        let mut frame = vec![128; FRAME];
        let bank = if b { B_BANK } else { 0 };
        for n in 0..2 * fps as usize {
            frame[..Y].fill((if b { 164 } else { 38 } + n % 51) as u8);
            let spot = 21 + (7 * n + bank) % 70;
            for y in 38..52 {
                frame[y * WIDTH + spot..y * WIDTH + spot + 12].fill(122);
            }
            for (top, code) in [(7, bank + n), (80, 511 - bank - n)] {
                for j in 0..11 {
                    let bright = match j {
                        0 => true,
                        1 => false,
                        _ => (code >> (j - 2)) & 1 == 1,
                    };
                    let x = 8 + 10 * j;
                    for y in top..top + 8 {
                        frame[y * WIDTH + x..y * WIDTH + x + 8].fill(if bright { 219 } else { 25 });
                    }
                }
            }
            file.write_all(&frame)?;
        }
        file.flush()?;
    }
    {
        let mut file = BufWriter::new(File::create(&pcm)?);
        for n in 0..2 * RATE {
            for lane in sample_truth(b, n) {
                file.write_all(&lane.to_le_bytes())?;
            }
        }
        file.flush()?;
    }
    run(ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "128x96",
            "-framerate",
        ])
        .arg(fps.to_string())
        .arg("-i")
        .arg(&yuv)
        .args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
        .arg(&pcm)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-vf",
            "setsar=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-qp",
            "0",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            "120000",
            "-movie_timescale",
            "48000",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path))?;
    fs::remove_file(yuv)?;
    fs::remove_file(pcm)?;
    Ok(())
}

fn rail(mut read: impl FnMut(usize) -> u8, y: usize) -> usize {
    let mut get = |b: usize| {
        let pix = read(y * WIDTH + 12 + 10 * b);
        assert!(
            pix < 80 || pix > 175,
            "ambiguous physical ordinal pixel: {pix}"
        );
        pix > 175
    };
    assert!(get(0));
    assert!(!get(1));
    (0..9).fold(0, |n, b| n | (usize::from(get(b + 2)) << b))
}

fn code(frame: &[u8]) -> usize {
    let ordinal = rail(|p| frame[p], 10);
    assert_eq!(rail(|p| frame[p], 83), 511 - ordinal);
    ordinal
}

fn pixels(tools: &MediaTools, path: &Path, count: usize) -> Result<Vec<u8>> {
    let data = run(ffmpeg(tools).arg("-i").arg(path).args([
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
    assert_eq!(data.len(), count * FRAME);
    Ok(data)
}

fn pcm(tools: &MediaTools, path: &Path, program: bool) -> Result<Vec<u8>> {
    let (codec, format) = if program {
        ("pcm_f32le", "f32le")
    } else {
        ("pcm_s16le", "s16le")
    };
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-c:a", codec, "-f", format, "pipe:1",
    ]))
}

fn pts(tools: &MediaTools, path: &Path, fps: u32, count: usize) -> Result<Vec<(i128, i128)>> {
    let data = json_probe(tools, path, &[
        "-select_streams", "v:0", "-show_frames", "-show_streams", "-show_entries",
        "stream=time_base,start_pts,duration_ts:frame=pts,best_effort_timestamp,duration,pkt_duration",
    ])?;
    let stream = &data["streams"][0];
    let (num, den) = stream["time_base"]
        .as_str()
        .and_then(|x| x.split_once('/'))
        .context("no video time base")?;
    let (num, den): (i128, i128) = (num.parse()?, den.parse()?);
    assert!(num > 0 && den > 0);
    let step = i128::from(fps) * num;
    assert_eq!(number(&stream["start_pts"])?, 0);
    assert_eq!(number(&stream["duration_ts"])? * step, count as i128 * den);
    let frames = data["frames"].as_array().context("physical frames")?;
    assert_eq!(frames.len(), count);
    frames
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let p = number(&f["pts"])?;
            let d = number(f.get("duration").unwrap_or(&f["pkt_duration"]))?;
            assert_eq!(p, number(&f["best_effort_timestamp"])?);
            assert_eq!(p * step, i as i128 * den, "{path:?} frame {i}");
            assert_eq!(d * step, den);
            Ok((p, d))
        })
        .collect()
}

fn aac(tools: &MediaTools, path: &Path) -> Result<Value> {
    let data = json_probe(tools, path, &[
        "-select_streams", "a:0", "-show_packets", "-show_streams", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts:packet=pts,dts,duration,size,data_hash,side_data_list:packet_side_data=side_data_type,skip_samples,discard_padding",
    ])?;
    let a = &data["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(number(&a["sample_rate"])?, RATE as i128);
    assert_eq!(number(&a["channels"])?, 2);
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(number(&a["start_pts"])?, 0);
    assert_eq!(number(&a["duration_ts"])?, 72_000);
    let packets = data["packets"].as_array().context("actual AAC packets")?;
    assert_eq!(number(&packets[0]["pts"])?, -1024);
    assert_eq!(
        number(&packets[0]["side_data_list"][0]["skip_samples"])?,
        1024
    );
    for (i, p) in packets.iter().enumerate() {
        assert_eq!(number(&p["pts"])?, (i as i128 - 1) * 1024);
        assert_eq!(p["pts"], p["dts"]);
        assert!(p["data_hash"].as_str().is_some_and(|s| s.len() == 71));
    }
    Ok(data)
}

fn existing(a: &Media, b: &Media, fps: u32) -> Result<Timeline> {
    let q = u64::from(fps) / 4;
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (WIDTH as u32, HEIGHT as u32, fps);
    t.base.clips.extend(
        [(LEFT, a), (MIDDLE, b), (RIGHT, a)].map(|(id, media)| Clip {
            id,
            media: media.clone(),
            in_ms: 0,
            out_ms: media.duration_ms,
            blur_frames: 0,
            volume: 0.0,
        }),
    );
    let native = NativeV1 {
        fps,
        clips: vec![
            NativeClip {
                id: LEFT,
                gap: 0,
                source_in: q + 1,
                source_out: 3 * q + 1,
            },
            NativeClip {
                id: MIDDLE,
                gap: 0,
                source_in: q + 2,
                source_out: 3 * q + 2,
            },
            NativeClip {
                id: RIGHT,
                gap: 0,
                source_in: 5 * q + 1,
                source_out: 7 * q + 1,
            },
        ],
    };
    native.apply_projection(&mut t)?;
    t.native_v1 = Some(native);
    t.audio.push(AudioClip {
        id: BED,
        path: a.path.clone(),
        source_duration_ms: a.duration_ms,
        in_ms: BED_IN_MS,
        out_ms: BED_OUT_MS,
        start_ms: BED_PROGRAM_MS,
        gain: BED_GAIN,
        track: 0,
    });
    t.set_edit_lock(Lane::Audio(0), true)?;
    t.validate()?;
    Ok(t)
}

#[derive(PartialEq, Eq)]
struct Rendered {
    video: Vec<u8>,
    pts: Vec<(i128, i128)>,
    aac: Value,
    audio: Vec<u8>,
}

fn export(tools: &MediaTools, t: &Timeline, output: &Path, fps: u32) -> Result<Rendered> {
    let mut settings = ExportSettings::from_timeline(t);
    settings.video_rate = VideoRate::Crf(0);
    settings.audio_kbps = 320;
    render_with_settings(tools, t, output, &settings, |_| {})?;
    let count = fps as usize * 3 / 2;
    Ok(Rendered {
        video: pixels(tools, output, count)?,
        pts: pts(tools, output, fps, count)?,
        aac: aac(tools, output)?,
        audio: pcm(tools, output, true)?,
    })
}

fn check_picture(
    actual: &[u8],
    originals: [&[u8]; 2],
    p_window: Range<usize>,
    a_offset: usize,
    b_in: usize,
) {
    for (n, frame) in actual.chunks_exact(FRAME).enumerate() {
        let (source, ordinal, label) = if p_window.contains(&n) {
            let from = b_in + n - p_window.start;
            (originals[1], from, B_BANK + from)
        } else {
            let from = a_offset + n;
            (originals[0], from, from)
        };
        assert_eq!(code(frame), label, "physical Program ordinal {n}");
        assert!(
            frame == &source[ordinal * FRAME..(ordinal + 1) * FRAME],
            "one physical source differs at Program {n}"
        );
    }
}

fn check_bed(audio: &[u8], fps: u32, program: Range<usize>, b_in: usize) {
    assert_eq!(audio.len() % 8, 0);
    assert!((72_000..73_024).contains(&(audio.len() / 8)));
    // Read an interior section from the switched picture interval. Predict
    // audio solely from the independent A1 milliseconds and original PCM.
    let samples_per_frame = RATE / fps as usize;
    let p_first = program.start * samples_per_frame;
    let lower = p_first + 2400;
    let upper = program.end * samples_per_frame - 2400;
    let measure = |lag: isize, inject_b: bool| -> f64 {
        let mut squares = 0.0;
        for n in lower..upper {
            let a = sample_truth(
                false,
                (n + 48 * (BED_IN_MS - BED_PROGRAM_MS) as usize)
                    .checked_add_signed(lag)
                    .unwrap(),
            );
            let b = sample_truth(true, b_in * samples_per_frame + n - p_first);
            for lane in 0..2 {
                let p = 8 * n + 4 * lane;
                let physical = f64::from(f32::from_le_bytes(audio[p..p + 4].try_into().unwrap()));
                let want = (f64::from(a[lane]) * f64::from(BED_GAIN)
                    + if inject_b { f64::from(b[lane]) } else { 0.0 })
                    / 32_768.0;
                squares += (physical - want).powi(2);
            }
        }
        (squares / (2 * (upper - lower)) as f64).sqrt()
    };
    let match_a = measure(0, false);
    assert!(match_a < 0.0025, "decoded A1 residual {match_a}");
    assert!(match_a < 0.8 * measure(-1, false));
    assert!(match_a < 0.8 * measure(1, false));
    assert!(
        measure(0, true) > 0.1,
        "would not distinguish physically present B sound"
    );
}

fn verify_fingerprinted_wire(
    path: &Path,
    fingerprints: &[(&str, usize); 2],
    fps: u32,
    program: Range<u64>,
    anchors: [u64; 3],
) -> Result<()> {
    let document: Value = serde_json::from_slice(&fs::read(path)?)?;
    assert_eq!(document["version"], 63);
    let binding = &document["timeline"]["angle_alignment"];
    assert_eq!(
        binding.as_object().context("missing v63 binding")?.len(),
        12
    );
    for (field, wanted) in [
        ("left_id", LEFT),
        ("middle_id", MIDDLE),
        ("right_id", RIGHT),
        ("a1_id", BED),
        ("fps", u64::from(fps)),
        ("program_in", program.start),
        ("program_out", program.end),
        ("program_anchor", anchors[0]),
        ("a_source_anchor", anchors[1]),
        ("b_source_anchor", anchors[2]),
    ] {
        assert_eq!(binding[field].as_u64(), Some(wanted), "v63 {field}");
    }
    for (field, (sha, size)) in ["a_fingerprint", "b_fingerprint"]
        .into_iter()
        .zip(fingerprints)
    {
        let v = &binding[field];
        assert_eq!(v.as_object().context("fingerprint object")?.len(), 2);
        assert_eq!(v["sha256"].as_str(), Some(*sha), "{field}");
        assert_eq!(v["bytes"].as_u64(), Some(*size as u64), "{field}");
    }
    Ok(())
}

#[test]
fn existing_switch_adopts_exact_pair_then_realigns_and_forgets_without_retiming() -> Result<()> {
    let tools = MediaTools::discover()?;
    let root = tempfile::tempdir()?;
    let root_path = root.path().canonicalize()?;
    let stop = AtomicBool::new(false);
    for (fps, pa_left, pa_right, source_right, old_in, shifted_in, p_in, p_out) in [
        (24, 5, 29, 28, 8, 11, 12, 24),
        (60, 14, 74, 64, 17, 20, 30, 60),
        (120, 29, 149, 124, 32, 35, 60, 120),
    ] {
        let stage = root_path.join(format!("Native-{fps}"));
        let live = stage.join("Originals");
        fs::create_dir_all(&live)?;
        let a_file = live.join("A-original.mov");
        let b_file = live.join("B-original.mov");
        let source_count = fps as usize * 2;
        for (b, path, bank) in [(false, &a_file, 0), (true, &b_file, B_BANK)] {
            original(&tools, path, &stage, fps, b)?;
            pts(&tools, path, fps, source_count)?;
            let audio = pcm(&tools, path, false)?;
            assert_eq!(audio.len(), 2 * RATE * 4);
            for (n, row) in audio.chunks_exact(4).enumerate() {
                let decoded = [
                    i16::from_le_bytes([row[0], row[1]]),
                    i16::from_le_bytes([row[2], row[3]]),
                ];
                assert_eq!(decoded, sample_truth(b, n));
            }
            let frames = pixels(&tools, path, source_count)?;
            assert!(frames
                .chunks_exact(FRAME)
                .map(code)
                .eq(bank..bank + source_count));
        }
        let source_a_yuv = pixels(&tools, &a_file, source_count)?;
        let source_b_yuv = pixels(&tools, &b_file, source_count)?;
        let originals = [&source_a_yuv[..], &source_b_yuv[..]];
        let (a_bytes, b_bytes) = (fs::read(&a_file)?, fs::read(&b_file)?);
        let (a_sha, b_sha) = (sha256_hex(&a_bytes), sha256_hex(&b_bytes));
        assert_ne!(a_sha, b_sha);
        let fingerprints = [
            (a_sha.as_str(), a_bytes.len()),
            (b_sha.as_str(), b_bytes.len()),
        ];
        let a = tools.probe(&a_file)?;
        let b = tools.probe(&b_file)?;
        assert_eq!((a.duration_ms, b.duration_ms), (2_000, 2_000));
        assert!(a.has_audio && b.has_audio);
        let old_project = stage.join("Existing unbound v19.kadrs");
        existing(&a, &b, fps)?.save(&old_project)?;
        let old_wire = fs::read(&old_project)?;
        let old: Value = serde_json::from_slice(&old_wire)?;
        assert_eq!(old["version"], 19);
        assert!(old["timeline"].get("angle_alignment").is_none());
        let initial = Timeline::load(&old_project)?;
        assert!(initial.angle_alignment().is_none());
        let before = export(&tools, &initial, &stage.join("Before.mp4"), fps)?;

        let p_window = p_in as usize..p_out as usize;
        let a_offset = fps as usize / 4 + 1;
        check_picture(
            &before.video,
            originals,
            p_window.clone(),
            a_offset,
            old_in as usize,
        );
        check_bed(&before.audio, fps, p_window.clone(), old_in as usize);
        assert_eq!(source_for_anchor(&initial, MIDDLE, pa_left)?, &a);
        assert_eq!(
            code(&before.video[pa_left as usize * FRAME..(pa_left as usize + 1) * FRAME]),
            pa_left as usize + a_offset,
        );
        let award = AlignPlan::new(&initial, MIDDLE, pa_left, 1)?;
        assert_eq!(award.program_range(), p_in..p_out);
        assert_eq!(award.old_source_range(), old_in..old_in + p_out - p_in);
        assert_eq!(award.source_range(), award.old_source_range());
        assert_eq!(award.anchors(), (pa_left, 1));
        assert_eq!(award.a_media(), &a);
        assert_eq!(award.b_media(), &b);
        let review = award.verify(&tools, &stop)?;
        review.revalidate()?;
        let still = review.read_frame(&tools, old_in, &stop)?;
        assert_eq!((still.width, still.height), (WIDTH as u32, HEIGHT as u32));
        assert_eq!(still.ordinal, old_in);
        assert_eq!(rail(|p| still.rgb[3 * p + 1], 10), B_BANK + old_in as usize);
        let mut bound = initial.clone();
        review.apply(&mut bound)?;
        let mut no_binding = bound.clone();
        assert!(clear(&mut no_binding, MIDDLE)?);
        assert_eq!(
            no_binding, initial,
            "adopting an existing mapped interval changes only its record"
        );
        let as_adopted = stage.join("First anchors v63.kadrs");
        bound.save(&as_adopted)?;
        verify_fingerprinted_wire(
            &as_adopted,
            &fingerprints,
            fps,
            p_in..p_out,
            [pa_left, pa_left + a_offset as u64, 1],
        )?;
        let mut reopened = Timeline::load(&as_adopted)?;
        assert_eq!(reopened, bound);
        assert_eq!(fs::read(&old_project)?, old_wire);
        // Same record and same source window must not accumulate changes.
        AlignPlan::new(&reopened, MIDDLE, pa_left, 1)?
            .verify(&tools, &stop)?
            .apply(&mut reopened)?;
        assert_eq!(reopened, bound);
        let same_out = export(&tools, &reopened, &stage.join("First anchors.mp4"), fps)?;
        assert!(
            same_out == before,
            "adoption changed the old external output"
        );

        assert_eq!(source_for_anchor(&reopened, MIDDLE, pa_right)?, &a);
        assert_eq!(
            code(&same_out.video[pa_right as usize * FRAME..(pa_right as usize + 1) * FRAME]),
            pa_right as usize + a_offset,
        );
        let next = AlignPlan::new(&reopened, MIDDLE, pa_right, source_right)?;
        assert_eq!(next.anchors(), (pa_right, source_right));
        assert_eq!(next.program_range(), p_in..p_out);
        assert_eq!(next.old_source_range(), old_in..old_in + p_out - p_in);
        assert_eq!(next.source_range(), shifted_in..shifted_in + p_out - p_in);
        let verify = next.verify(&tools, &stop)?;
        let physical = verify.read_frame(&tools, shifted_in, &stop)?;
        assert_eq!(physical.ordinal, shifted_in);
        assert_eq!(
            i128::from(physical.pts) * i128::from(physical.tb_num) * i128::from(fps),
            i128::from(shifted_in) * i128::from(physical.tb_den)
        );
        assert_eq!(
            rail(|p| physical.rgb[3 * p + 1], 10),
            B_BANK + shifted_in as usize
        );
        verify.apply(&mut reopened)?;
        assert_eq!(reopened.duration_ms(), 1500);
        assert_eq!(reopened.audio, bound.audio);
        assert_eq!(reopened.track_locks, bound.track_locks);
        assert_eq!(reopened.base.clips[0], bound.base.clips[0]);
        assert_eq!(reopened.base.clips[2], bound.base.clips[2]);
        assert_eq!(reopened.base.clips[1].media, bound.base.clips[1].media);
        assert_eq!(reopened.base.clips[1].volume.to_bits(), 0.0_f32.to_bits());
        let before_spans = bound.native_v1.as_ref().unwrap().spans()?;
        let after_spans = reopened.native_v1.as_ref().unwrap().spans()?;
        assert_eq!(before_spans[0], after_spans[0]);
        assert_eq!(before_spans[2], after_spans[2]);
        assert_eq!(
            (after_spans[1].id, after_spans[1].start, after_spans[1].end),
            (MIDDLE, p_in, p_out)
        );
        assert_eq!(after_spans[1].source_in, shifted_in);
        assert_eq!(after_spans[1].source_out, shifted_in + p_out - p_in);
        assert_ne!(reopened.angle_alignment(), bound.angle_alignment());

        let shifted = stage.join("Second anchors v63.kadrs");
        reopened.save(&shifted)?;
        verify_fingerprinted_wire(
            &shifted,
            &fingerprints,
            fps,
            p_in..p_out,
            [pa_right, pa_right + a_offset as u64, source_right],
        )?;
        let r = Timeline::load(&shifted)?;
        assert_eq!(r, reopened);
        let after = export(&tools, &r, &stage.join("Second anchors.mp4"), fps)?;
        check_picture(
            &after.video,
            originals,
            p_window.clone(),
            a_offset,
            shifted_in as usize,
        );
        check_bed(&after.audio, fps, p_window.clone(), shifted_in as usize);
        for (n, (old, new)) in before
            .video
            .chunks_exact(FRAME)
            .zip(after.video.chunks_exact(FRAME))
            .enumerate()
        {
            assert_eq!(old != new, p_window.contains(&n));
        }
        assert_eq!(before.pts, after.pts);
        assert_eq!(before.aac, after.aac);
        assert!(
            before.audio == after.audio,
            "protected decoded stereo changed"
        );

        let mut cleared = r.clone();
        assert!(clear(&mut cleared, MIDDLE)?);
        assert!(!clear(&mut cleared, MIDDLE)?);
        assert!(cleared.angle_alignment().is_none());
        assert_eq!(cleared.base, r.base);
        assert_eq!(cleared.native_v1, r.native_v1);
        assert_eq!(cleared.audio, r.audio);
        assert_eq!(cleared.track_locks, r.track_locks);
        let cleared_file = stage.join("Forget only v19.kadrs");
        cleared.save(&cleared_file)?;
        let wire: Value = serde_json::from_slice(&fs::read(&cleared_file)?)?;
        assert_eq!(wire["version"], 19);
        assert!(wire["timeline"].get("angle_alignment").is_none());
        let forgotten = export(
            &tools,
            &Timeline::load(&cleared_file)?,
            &stage.join("Forgotten.mp4"),
            fps,
        )?;
        assert!(
            forgotten == after,
            "clearing alignment changed rendered picture/sound/clock"
        );
        assert_eq!(fs::read(&a_file)?, a_bytes);
        assert_eq!(fs::read(&b_file)?, b_bytes);

        if fps == 24 {
            let packed = stage.join("Portable original location");
            let receipts = write_portable_copy(&r, &packed, &stop)?;
            assert_eq!(receipts.assets, 2);
            assert_eq!(verify_portable_copy(&packed, &stop)?, receipts);
            let moved = stage.join("Portable relocated");
            fs::rename(&packed, &moved)?;
            fs::rename(&live, stage.join("Original paths withheld"))?;
            assert!(!a_file.exists() && !b_file.exists() && !packed.exists());

            let cold_tools = MediaTools::discover()?;
            let packed = verify_portable_copy(&moved, &stop)?;
            verify_fingerprinted_wire(
                &packed.project_file,
                &fingerprints,
                fps,
                p_in..p_out,
                [pa_right, pa_right + a_offset as u64, source_right],
            )?;
            let mut portable = Timeline::load(&packed.project_file)?;
            assert_eq!(portable.angle_alignment(), r.angle_alignment());
            let before = portable.clone();
            assert!(portable
                .base
                .clips
                .iter()
                .all(|c| c.media.path.starts_with(&moved)));
            assert_eq!(portable.audio[0].path, portable.base.clips[0].media.path);
            let cold = export(
                &cold_tools,
                &portable,
                &stage.join("Cold moved portable.mp4"),
                fps,
            )?;
            assert!(cold == after, "Portable alignment changed physical output");
            AlignPlan::new(&portable, MIDDLE, pa_right, source_right)?
                .verify(&cold_tools, &stop)?
                .apply(&mut portable)?;
            assert_eq!(portable, before);
        }
        eprintln!(
            "{fps}p re-alignment: B {old_in}→{shifted_in} at stable Program {p_in}..{p_out}; \
             {} physical frames, {} decoded AAC stereo pairs, all unrelated pictures intact",
            after.pts.len(),
            after.audio.len() / 8,
        );
    }
    Ok(())
}
