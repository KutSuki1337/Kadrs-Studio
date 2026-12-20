//! Actual Native V1 two-angle picture switch and preservation of the
//! independent, protected A1 master from the original A media.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::{NativeClip, NativeSpan, NativeV1},
    three_point::OverwritePlan,
    three_point_source::SourceProof,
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
const UV: usize = Y / 4;
const FRAME: usize = Y + 2 * UV;
const SAMPLE_RATE: usize = 48_000;
const INPUT_TIME_BASE: usize = 120_000;
const A: usize = 0;
const B: usize = 256;
const LEAD: u64 = 10;
const TARGET: u64 = 20;
const TAIL: u64 = 30;
const BED: u64 = 77;
const BED_IN_MS: u64 = 117;
const BED_OUT_MS: u64 = 1957;
const BED_PROGRAM_MS: u64 = 73;
const BED_GAIN: f32 = 0.75;

fn checked(c: &mut Command) -> Result<Vec<u8>> {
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

fn probe(tools: &MediaTools, media: &Path, args: &[&str]) -> Result<Value> {
    let alongside = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if alongside.is_file() {
        alongside.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&checked(
        command(bin)
            .args(["-v", "error", "-of", "json"])
            .args(args)
            .arg(media),
    )?)?)
}

fn number(v: &Value) -> Result<i128> {
    if let Some(value) = v.as_i64() {
        return Ok(i128::from(value));
    }
    Ok(v.as_str().context("missing integer metadata")?.parse()?)
}

fn pcm_amp(sample: usize, period: usize, amount: i32) -> i16 {
    // Deterministic independent shape, not generated from the mixer API.
    let phase = sample % period;
    (phase.min(period - phase) as i32 * (4 * amount) / period as i32 - amount) as i16
}

fn audio_at(angle: usize, sample: usize) -> [i16; 2] {
    if angle == A {
        [
            pcm_amp(sample, 149, 9_800),
            pcm_amp(sample + 41, 187, 8_800),
        ]
    } else {
        [
            pcm_amp(sample + 9, 47, 14_000),
            pcm_amp(sample + 23, 71, 11_000),
        ]
    }
}

fn encode_original(
    tools: &MediaTools,
    path: &Path,
    angle: usize,
    fps: u32,
    scratch: &Path,
) -> Result<()> {
    let source_yuv = scratch.join("forms.yuv");
    let source_pcm = scratch.join("forms.s16le");
    {
        let mut yuv = BufWriter::new(File::create(&source_yuv)?);
        let mut frame = vec![0; FRAME];
        for n in 0..fps as usize * 2 {
            frame[..Y].fill((if angle == A { 49 } else { 162 } + n % 32) as u8);
            frame[Y..Y + UV].fill(if angle == A { 106 } else { 147 });
            frame[Y + UV..].fill(if angle == A { 114 } else { 153 });
            let marker_x = 18 + (5 * n + angle) % 70;
            for y in 35..47 {
                frame[y * WIDTH + marker_x..y * WIDTH + marker_x + 12].fill(113);
            }
            // One direct 9-bit counter and one independent complemented
            // strip; B uses its own ID bank even when n happens to match.
            for (top, code) in [(7, angle + n), (80, 511 - angle - n)] {
                for j in 0..11 {
                    let on = match j {
                        0 => true,
                        1 => false,
                        _ => (code >> (j - 2)) & 1 == 1,
                    };
                    let x = 8 + 10 * j;
                    for y in top..top + 8 {
                        frame[y * WIDTH + x..y * WIDTH + x + 8].fill(if on { 218 } else { 26 });
                    }
                }
            }
            yuv.write_all(&frame)?;
        }
        yuv.flush()?;
    }
    {
        let mut pcm = BufWriter::new(File::create(&source_pcm)?);
        for n in 0..2 * SAMPLE_RATE {
            for s in audio_at(angle, n) {
                pcm.write_all(&s.to_le_bytes())?;
            }
        }
        pcm.flush()?;
    }
    checked(ffmpeg(tools).args([
        "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "128x96", "-framerate",
    ]).arg(fps.to_string()).arg("-i").arg(&source_yuv).args([
        "-f", "s16le", "-ar", "48000", "-ac", "2", "-i",
    ]).arg(&source_pcm).args([
        "-map", "0:v:0", "-map", "1:a:0", "-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-bf", "0", "-threads:v", "1",
        "-pix_fmt", "yuv420p", "-color_range", "tv", "-colorspace", "bt709", "-color_trc", "bt709",
        "-color_primaries", "bt709", "-video_track_timescale", "120000", "-movie_timescale", "48000",
        "-movflags", "+write_colr", "-c:a", "pcm_s16le",
    ]).arg(path))?;
    fs::remove_file(source_yuv)?;
    fs::remove_file(source_pcm)?;
    Ok(())
}

fn rail(mut physical_green_or_luma: impl FnMut(usize) -> u8, y: usize) -> usize {
    let mut at = |i: usize| {
        let sample = physical_green_or_luma(y * WIDTH + 12 + 10 * i);
        assert!(
            sample < 80 || sample > 175,
            "ambiguous physical rail code {sample}"
        );
        sample > 175
    };
    assert!(at(0));
    assert!(!at(1));
    (0..9).fold(0, |code, bit| code | (usize::from(at(bit + 2)) << bit))
}

fn frame_id(frame: &[u8]) -> usize {
    let ordinal = rail(|p| frame[p], 10);
    assert_eq!(rail(|p| frame[p], 83), 511 - ordinal);
    ordinal
}

fn yuv(tools: &MediaTools, input: &Path, count: usize) -> Result<Vec<u8>> {
    let bytes = checked(ffmpeg(tools).arg("-i").arg(input).args([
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
    assert_eq!(bytes.len(), count * FRAME, "{input:?}");
    Ok(bytes)
}

fn pcm(tools: &MediaTools, path: &Path, format: &str, codec: &str) -> Result<Vec<u8>> {
    checked(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-c:a", codec, "-f", format, "pipe:1",
    ]))
}

fn source_sound(tools: &MediaTools, path: &Path, angle: usize) -> Result<()> {
    let audio = pcm(tools, path, "s16le", "pcm_s16le")?;
    assert_eq!(audio.len(), 2 * SAMPLE_RATE * 4);
    for (n, frame) in audio.chunks_exact(4).enumerate() {
        assert_eq!(
            [
                i16::from_le_bytes([frame[0], frame[1]]),
                i16::from_le_bytes([frame[2], frame[3]])
            ],
            audio_at(angle, n),
            "real source audio {angle}, sample {n}",
        );
    }
    Ok(())
}

fn video_clock(
    tools: &MediaTools,
    media: &Path,
    fps: u32,
    count: usize,
    original: bool,
) -> Result<Vec<(i128, i128)>> {
    let source = probe(tools, media, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=time_base,start_pts,duration_ts,width,height:frame=pts,best_effort_timestamp,duration,pkt_duration",
    ])?;
    let stream = &source["streams"][0];
    assert_eq!(
        (number(&stream["width"])?, number(&stream["height"])?),
        (WIDTH as i128, HEIGHT as i128)
    );
    assert_eq!(number(&stream["start_pts"])?, 0);
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("video clock")?;
    let (a, b): (i128, i128) = (a.parse()?, b.parse()?);
    if original {
        assert_eq!((a, b), (1, INPUT_TIME_BASE as i128));
    }
    assert!(a > 0 && b > 0);
    let scale = a * i128::from(fps);
    assert_eq!(number(&stream["duration_ts"])? * scale, count as i128 * b);
    let frames = source["frames"]
        .as_array()
        .context("decoded video frames")?;
    assert_eq!(frames.len(), count);
    frames
        .iter()
        .enumerate()
        .map(|(n, frame)| {
            let p = number(&frame["pts"])?;
            let d = number(frame.get("duration").unwrap_or(&frame["pkt_duration"]))?;
            assert_eq!(p, number(&frame["best_effort_timestamp"])?);
            assert_eq!(p * scale, n as i128 * b, "{media:?} exact frame {n}");
            assert_eq!(d * scale, b, "{media:?} duration at frame {n}");
            Ok((p, d))
        })
        .collect()
}

fn aac_ledger(tools: &MediaTools, media: &Path) -> Result<Value> {
    let data = probe(
        tools,
        media,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            concat!(
                "stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts:",
                "packet=pts,dts,duration,size,data_hash,side_data_list:",
                "packet_side_data=side_data_type,skip_samples,discard_padding"
            ),
        ],
    )?;
    let a = &data["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(number(&a["channels"])?, 2);
    assert_eq!(number(&a["sample_rate"])?, SAMPLE_RATE as i128);
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(number(&a["start_pts"])?, 0);
    assert_eq!(number(&a["duration_ts"])?, 96_000);
    let packets = data["packets"].as_array().context("real AAC packets")?;
    assert!(packets.len() >= 94);
    assert_eq!(number(&packets[0]["pts"])?, -1024);
    assert_eq!(
        number(&packets[0]["side_data_list"][0]["skip_samples"])?,
        1024
    );
    for (i, packet) in packets.iter().enumerate() {
        assert_eq!(number(&packet["pts"])?, (i as i128 - 1) * 1024);
        assert_eq!(packet["pts"], packet["dts"]);
        assert!(packet["data_hash"].as_str().is_some_and(|s| s.len() == 71));
    }
    Ok(data)
}

fn initial(a: &Media, fps: u32) -> Result<Timeline> {
    let f = u64::from(fps);
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (WIDTH as u32, HEIGHT as u32, fps);
    cut.base.clips.extend([LEAD, TARGET, TAIL].map(|id| Clip {
        id,
        media: a.clone(),
        in_ms: 0,
        out_ms: a.duration_ms,
        blur_frames: 0,
        volume: 0.0,
    }));
    let native = NativeV1 {
        fps,
        clips: vec![
            NativeClip {
                id: LEAD,
                gap: 0,
                source_in: 0,
                source_out: f / 2,
            },
            NativeClip {
                id: TARGET,
                gap: 0,
                source_in: f / 4 + 1,
                source_out: 5 * f / 4 + 1,
            },
            NativeClip {
                id: TAIL,
                gap: 0,
                source_in: 3 * f / 2,
                source_out: 2 * f,
            },
        ],
    };
    native.apply_projection(&mut cut)?;
    cut.native_v1 = Some(native);
    cut.audio.push(AudioClip {
        id: BED,
        path: a.path.clone(),
        source_duration_ms: a.duration_ms,
        in_ms: BED_IN_MS,
        out_ms: BED_OUT_MS,
        start_ms: BED_PROGRAM_MS,
        gain: BED_GAIN,
        track: 0,
    });
    cut.set_edit_lock(Lane::Audio(0), true)?;
    cut.validate()?;
    Ok(cut)
}

fn export(tools: &MediaTools, t: &Timeline, output: &Path) -> Result<()> {
    let mut settings = ExportSettings::from_timeline(t);
    settings.video_rate = VideoRate::Crf(0);
    settings.audio_kbps = 320;
    render_with_settings(tools, t, output, &settings, |_| {})
}

fn check_pixels(
    before: &[u8],
    after: &[u8],
    source_a: &[u8],
    source_b: &[u8],
    f: usize,
    actual_switch: Range<usize>,
    b_in: usize,
) {
    // Oracle authored independently from the plan or candidate's Native spans.
    let original_ordinal = |k| {
        if (f / 2..3 * f / 2).contains(&k) {
            (f / 4 + 1) + k - f / 2
        } else {
            k
        }
    };
    for (k, (old, new)) in before
        .chunks_exact(FRAME)
        .zip(after.chunks_exact(FRAME))
        .enumerate()
    {
        let from_a = original_ordinal(k);
        let a = &source_a[from_a * FRAME..(from_a + 1) * FRAME];
        assert_eq!(frame_id(old), from_a, "{f} fps before Program {k}");
        assert_eq!(old, a, "{f} fps baseline pixels at Program {k}");
        if actual_switch.contains(&k) {
            let from_b = b_in + k - actual_switch.start;
            let b = &source_b[from_b * FRAME..(from_b + 1) * FRAME];
            assert_eq!(frame_id(new), B + from_b, "{f} fps B at Program {k}");
            assert_eq!(new, b, "{f} fps switched pixels at Program {k}");
            assert_ne!(new, old);
        } else {
            assert_eq!(frame_id(new), from_a, "{f} fps outside Program {k}");
            assert_eq!(new, old, "{f} fps unaffected frame {k}");
        }
    }
}

fn sample(pcm: &[u8], n: usize, lane: usize) -> f64 {
    let offset = n * 8 + lane * 4;
    f64::from(f32::from_le_bytes(
        pcm[offset..offset + 4].try_into().unwrap(),
    ))
}

fn check_protected_audio(after: &[u8], fps: usize, program: Range<usize>, b_in: usize) {
    let decoded_pairs = after.len() / 8;
    assert_eq!(after.len() % 8, 0);
    assert!((96_000..97_024).contains(&decoded_pairs), "{decoded_pairs}");
    let samples_per_frame = SAMPLE_RATE / fps;
    let switch_start = program.start * samples_per_frame;
    let switch_end = program.end * samples_per_frame;
    let a1_start = BED_PROGRAM_MS as usize * 48;
    let a1_in = BED_IN_MS as usize * 48;
    let a1_end = a1_start + (BED_OUT_MS - BED_IN_MS) as usize * 48;
    let windows = [
        12_000..23_000,
        switch_start + 1800..switch_end - 1800,
        62_000..78_000,
    ];
    for window in windows {
        assert!(a1_start < window.start && window.end < a1_end);
        let sample_error = |lag: isize, pretend_leak: bool| -> f64 {
            let mut error = 0.0;
            for n in window.clone() {
                let src = (n - a1_start + a1_in).checked_add_signed(lag).unwrap();
                let wanted = audio_at(A, src);
                for (lane, master) in wanted.into_iter().enumerate() {
                    let mut truth = f64::from(BED_GAIN) * f64::from(master) / 32_768.0;
                    if pretend_leak && (switch_start..switch_end).contains(&n) {
                        let source = b_in * samples_per_frame + n - switch_start;
                        truth += f64::from(audio_at(B, source)[lane]) / 32_768.0;
                    }
                    error += (sample(after, n, lane) - truth).powi(2);
                }
            }
            (error / (2 * window.len()) as f64).sqrt()
        };
        let observed = sample_error(0, false);
        assert!(observed < 0.0025, "decoded master actual RMS {observed}");
        assert!(observed < 0.8 * sample_error(-1, false));
        assert!(observed < 0.8 * sample_error(1, false));
        if switch_start < window.start && window.end < switch_end {
            assert!(
                sample_error(0, true) > 0.1,
                "negative B leakage reference was not distinguishable"
            );
        }
    }
    // A nonzero real bed with distinct channels, but still quiet well clear
    // of both edges. Bounds are not inferred from AAC metadata alone.
    for n in [500, 94_000] {
        assert!(sample(after, n, 0).abs() < 0.0001 && sample(after, n, 1).abs() < 0.0001);
    }
}

#[test]
fn explicit_two_angle_switch_replaces_only_the_witnessed_native_pictures() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let stop = AtomicBool::new(false);
    // Hand-selected points. Both sync points lie after their corresponding
    // switch range. In each, B IN - SB is negative and is not one edit edge.
    for (fps, pa, sb, b_from, b_to, p_from, p_to) in [
        (24, 31, 25, 13, 19, 19, 25),
        (60, 76, 61, 31, 46, 46, 61),
        (120, 151, 121, 61, 91, 91, 121),
    ] {
        let work = root.join(format!("Native-{fps}"));
        let originals = work.join("Original cameras");
        fs::create_dir_all(&originals)?;
        let a_path = originals.join("Original A.mov");
        let b_path = originals.join("Original B.mov");
        for (path, angle) in [(&a_path, A), (&b_path, B)] {
            encode_original(&tools, path, angle, fps, &work)?;
            source_sound(&tools, path, angle)?;
            video_clock(&tools, path, fps, fps as usize * 2, true)?;
        }
        let a_file = fs::read(&a_path)?;
        let b_file = fs::read(&b_path)?;
        let a_media = tools.probe(&a_path)?;
        let b_media = tools.probe(&b_path)?;
        assert_eq!(a_media.duration_ms, 2_000);
        assert_eq!(b_media.duration_ms, 2_000);
        assert!(a_media.has_audio && b_media.has_audio);
        let f = fps as usize;
        let a_yuv = yuv(&tools, &a_path, f * 2)?;
        let b_yuv = yuv(&tools, &b_path, f * 2)?;
        for (angle, source) in [(A, &a_yuv), (B, &b_yuv)] {
            assert_eq!(
                source.chunks_exact(FRAME).map(frame_id).collect::<Vec<_>>(),
                (angle..angle + 2 * f).collect::<Vec<_>>()
            );
        }

        let original = initial(&a_media, fps)?;
        let old_project = work.join("Before.kadrs");
        original.save(&old_project)?;
        let prior = Timeline::load(&old_project)?;
        let unchanged = serde_json::to_vec(&prior)?;
        let plan = OverwritePlan::new_angle(&prior, TARGET, &b_media, pa, sb, b_from, b_to)?;
        assert_eq!(plan.program_range(), p_from..p_to);
        assert_eq!(plan.source_range(), b_from..b_to);
        assert_eq!(
            plan.target_range(),
            u64::from(fps) / 2..u64::from(fps) * 3 / 2
        );
        let b_proof = SourceProof::verify(&tools, &b_media, fps, &stop)?;
        let a_proof = SourceProof::verify(&tools, &a_media, fps, &stop)?;
        assert!(!b_proof.same_file(&a_proof)?);
        assert_eq!(b_proof.frame_count(), u64::from(fps) * 2);
        assert_eq!(a_proof.frame_count(), u64::from(fps) * 2);
        for ordinal in [sb, b_from, b_to - 1] {
            let still = b_proof.read_frame(&tools, ordinal, &stop)?;
            assert_eq!((still.width, still.height), (WIDTH as u32, HEIGHT as u32));
            assert_eq!(still.ordinal, ordinal);
            assert_eq!(
                i128::from(still.pts) * i128::from(still.tb_num) * i128::from(fps),
                i128::from(ordinal) * i128::from(still.tb_den)
            );
            assert_eq!(rail(|p| still.rgb[p * 3 + 1], 10), B + ordinal as usize);
            assert_eq!(
                rail(|p| still.rgb[p * 3 + 1], 83),
                511 - B - ordinal as usize
            );
        }
        assert_eq!(serde_json::to_vec(&prior)?, unchanged);
        let before = work.join("Before.mp4");
        export(&tools, &prior, &before)?;

        let mut after = prior.clone();
        let change = plan.apply(&mut after, &b_proof, &a_proof)?;
        assert_eq!(change.left_id, TARGET);
        let [lead, left, b_clip, right, tail] = after.base.clips.as_slice() else {
            panic!("expected two unchanged neighbors and split A/B/A");
        };
        assert_eq!(lead, &prior.base.clips[0]);
        assert_eq!(tail, &prior.base.clips[2]);
        assert_eq!(
            (left.id, b_clip.id, right.id),
            (TARGET, change.replacement_id, change.right_id)
        );
        assert_eq!(left.media, a_media);
        assert_eq!(right.media, a_media);
        assert_eq!(b_clip.media, b_media);
        for clip in &after.base.clips {
            assert_eq!(clip.volume.to_bits(), 0.0f32.to_bits());
        }
        let old_spans = prior.native_v1.as_ref().unwrap().spans()?;
        let new_spans = after.native_v1.as_ref().unwrap().spans()?;
        assert_eq!(new_spans[0], old_spans[0]);
        assert_eq!(new_spans[4], old_spans[2]);
        assert_eq!(
            new_spans[2],
            NativeSpan {
                id: b_clip.id,
                start: p_from,
                end: p_to,
                source_in: b_from,
                source_out: b_to
            }
        );
        assert_eq!(new_spans[1].source_in, old_spans[1].source_in);
        assert_eq!(
            new_spans[1].source_out,
            old_spans[1].source_in + p_from - old_spans[1].start
        );
        assert_eq!(
            new_spans[3].source_in,
            old_spans[1].source_in + p_to - old_spans[1].start
        );
        assert_eq!(new_spans[3].source_out, old_spans[1].source_out);
        assert_eq!((after.duration_ms(), prior.duration_ms()), (2_000, 2_000));
        assert_eq!(after.audio, prior.audio);
        assert_eq!(after.track_locks, prior.track_locks);
        assert!(after.track_locks.is_edit_locked(Lane::Audio(0)));
        assert!(after.detached_audio.is_empty());

        let new_project = work.join("After.kadrs");
        after.save(&new_project)?;
        let reopened = Timeline::load(&new_project)?;
        assert_eq!(reopened, after);
        let old_version: Value = serde_json::from_slice(&fs::read(&old_project)?)?;
        let new_version: Value = serde_json::from_slice(&fs::read(&new_project)?)?;
        assert!(old_version["version"].is_number());
        assert_eq!(old_version["version"], new_version["version"]);

        let output = work.join("After reopened.mp4");
        export(&tools, &reopened, &output)?;
        let counts = f * 2;
        let clock = video_clock(&tools, &output, fps, counts, false)?;
        assert_eq!(clock, video_clock(&tools, &before, fps, counts, false)?);
        let switched = yuv(&tools, &output, counts)?;
        let baseline = yuv(&tools, &before, counts)?;
        let program = p_from as usize..p_to as usize;
        check_pixels(
            &baseline,
            &switched,
            &a_yuv,
            &b_yuv,
            f,
            program.clone(),
            b_from as usize,
        );
        let aac = aac_ledger(&tools, &output)?;
        assert_eq!(aac, aac_ledger(&tools, &before)?);
        let audio = pcm(&tools, &output, "f32le", "pcm_f32le")?;
        assert_eq!(audio, pcm(&tools, &before, "f32le", "pcm_f32le")?);
        check_protected_audio(&audio, f, program, b_from as usize);
        assert_eq!(fs::read(&a_path)?, a_file);
        assert_eq!(fs::read(&b_path)?, b_file);

        if fps == 24 {
            let packed = work.join("Portable original location");
            let receipt = write_portable_copy(&reopened, &packed, &stop)?;
            assert_eq!(
                receipt.assets, 2,
                "A video and the independent A1 share one copied original"
            );
            assert_eq!(verify_portable_copy(&packed, &stop)?, receipt);
            let relocated = work.join("Portable relocated elsewhere");
            fs::rename(&packed, &relocated)?;
            fs::rename(&originals, work.join("Originals withheld"))?;
            assert!(!a_path.exists() && !b_path.exists() && !packed.exists());
            let receipt = verify_portable_copy(&relocated, &stop)?;
            let independent = Timeline::load(&receipt.project_file)?;
            assert_eq!(independent.native_v1, reopened.native_v1);
            assert_eq!(independent.track_locks, reopened.track_locks);
            assert_eq!(
                independent.audio[0].path,
                independent.base.clips[1].media.path
            );
            let mut remapped_master = reopened.audio[0].clone();
            remapped_master.path = independent.audio[0].path.clone();
            assert_eq!(independent.audio, vec![remapped_master]);
            assert!(independent
                .base
                .clips
                .iter()
                .all(|c| c.media.path.starts_with(&relocated)));

            let cold_tools = MediaTools::discover()?;
            let cold = work.join("Cold portable switch.mp4");
            export(&cold_tools, &independent, &cold)?;
            assert_eq!(clock, video_clock(&cold_tools, &cold, fps, counts, false)?);
            assert_eq!(switched, yuv(&cold_tools, &cold, counts)?);
            assert_eq!(aac, aac_ledger(&cold_tools, &cold)?);
            assert_eq!(audio, pcm(&cold_tools, &cold, "f32le", "pcm_f32le")?);
        }
        eprintln!(
            "{fps}p: Program {p_from}..{p_to}, B {b_from}..{b_to}, anchors {pa}/{sb}; \
             {counts} actual matched frames, AAC payload/skip and {} actual decoded stereo pairs unchanged",
            audio.len() / 8,
        );
    }
    Ok(())
}
