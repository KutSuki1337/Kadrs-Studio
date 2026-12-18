//! Independent authored 48 kHz beat → actual A/B still and real FFmpeg exports.
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::{ImpactPreset, ImpactPulse},
    impact_preview::render_impact_ab,
    impact_v2::{
        plan_impact_from_beats, ImpactBeatRequest, ImpactChroma, ImpactChromaDirection,
        ImpactPresetFx,
    },
    media::MediaTools,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};
const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const UV: usize = Y / 4;
const FRAME: usize = Y + 2 * UV;
const SAMPLES: i64 = 120_000;
const MARKS: [u64; 5] = [2407, 32_407, 62_407, 92_407, 119_801];
const PEAKS: [i64; 3] = [32_407, 62_407, 92_407];
const FREQS: [f64; 2] = [400., 640.];
const TONES: [f64; 2] = [0.15, 0.18];
const SHAPE: ImpactPreset = ImpactPreset {
    attack_samples: 6400,
    hold_samples: 5600,
    decay_samples: 8800,
    intensity: 0.8,
    flash: 0.42,
    duck: 0.65,
};
const AMOUNT: u8 = 9;
const LATER: i32 = 3607;
const EARLIER: i32 = -2807;

fn ff(tool: &MediaTools) -> Command {
    let mut c = Command::new(tool.ffmpeg());
    c.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}
fn out(c: &mut Command) -> Vec<u8> {
    let o = c.output().unwrap_or_else(|e| panic!("{c:?}: {e}"));
    assert!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}
fn probe(tool: &MediaTools, p: &Path, args: &[&str]) -> Value {
    let rel = tool
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut c = if rel.is_file() {
        Command::new(rel)
    } else {
        Command::new("ffprobe")
    };
    serde_json::from_slice(&out(c
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(p)))
    .unwrap()
}
fn fixture_audio(path: &Path) {
    let bytes = SAMPLES as u32 * 4;
    let mut pcm = b"RIFF".to_vec();
    pcm.extend((36 + bytes).to_le_bytes());
    pcm.extend(b"WAVEfmt ");
    for n in [16u32] {
        pcm.extend(n.to_le_bytes());
    }
    for n in [1u16, 2] {
        pcm.extend(n.to_le_bytes());
    }
    for n in [48_000u32, 192_000] {
        pcm.extend(n.to_le_bytes());
    }
    for n in [4u16, 16] {
        pcm.extend(n.to_le_bytes());
    }
    pcm.extend(b"data");
    pcm.extend(bytes.to_le_bytes());
    let osc = |freq: f64, t: i64| (std::f64::consts::TAU * freq * t as f64 / 48_000.).sin();
    for s in 0..SAMPLES {
        let click = MARKS
            .iter()
            .map(|p| s - *p as i64)
            .find(|d| (0..600).contains(d))
            .map_or(0., |d| 0.12 * (1. - d as f64 / 600.).powi(2) * osc(950., d));
        for ch in 0..2 {
            let v = TONES[ch] * osc(FREQS[ch], s) + click * [1., 0.65][ch];
            pcm.extend(((v * 32767.).round() as i16).to_le_bytes());
        }
    }
    fs::write(path, pcm).unwrap();
}
fn fixture_video(tool: &MediaTools, p: &Path) {
    let mut child = ff(tool)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "160x96",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-an",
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
        ])
        .arg(p)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let mut frame = vec![0; FRAME];
    for n in 0..SAMPLES as usize / 400 {
        for y in 0..H {
            for x in 0..W {
                frame[y * W + x] = if (12..26).contains(&y) && (12..120).contains(&x) {
                    if (n >> ((x - 12) / 12)) & 1 == 1 {
                        193
                    } else {
                        51
                    }
                } else {
                    (76 + y * 3 / 2) as u8
                };
            }
        }
        for y in 0..H / 2 {
            for x in 0..W / 2 {
                frame[Y + y * W / 2 + x] = (43 + (7 * x + 11 * y) % 156) as u8;
                frame[Y + UV + y * W / 2 + x] = (55 + (13 * x + 7 * y) % 147) as u8;
            }
        }
        pipe.write_all(&frame).unwrap();
    }
    drop(pipe);
    let r = child.wait_with_output().unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
}
fn make(tool: &MediaTools, video: &Path, audio: &Path, fps: u32) -> Timeline {
    let mut p = Timeline::default();
    p.base.width = W as u32;
    p.base.height = H as u32;
    p.base.fps = fps;
    p.append_video(tool.probe(video).unwrap()).unwrap();
    let id = p.fresh_id().unwrap();
    p.audio.push(AudioClip {
        id,
        path: audio.to_path_buf(),
        source_duration_ms: 2500,
        in_ms: 0,
        out_ms: 2500,
        start_ms: 0,
        gain: 1.,
        track: 0,
    });
    let id = p.fresh_id().unwrap();
    p.set_impact_pulses(vec![ImpactPulse {
        id,
        peak_sample: 14_000,
        attack_samples: 700,
        hold_samples: 350,
        decay_samples: 1100,
        intensity: 0.7,
        flash: 0.1,
        duck: 0.28,
    }])
    .unwrap();
    let id = p.fresh_id().unwrap();
    p.set_beat_markers(
        MARKS
            .into_iter()
            .enumerate()
            .map(|(i, s)| BeatMarker {
                id: id + i as u64,
                sample: s,
            })
            .collect(),
    )
    .unwrap();
    p
}
fn request(direction: ImpactChromaDirection, offset_samples: i32) -> ImpactBeatRequest {
    ImpactBeatRequest {
        start_sample: 0,
        end_sample: SAMPLES as u64,
        stride: 1,
        preset: ImpactPresetFx {
            shape: SHAPE,
            chroma: Some(ImpactChroma {
                amount: AMOUNT,
                direction,
                offset_samples,
            }),
        },
    }
}
fn mp4(tool: &MediaTools, p: &Timeline, fps: u32, file: &Path) {
    let settings = ExportSettings {
        fps,
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(p)
    };
    render_with_settings(tool, p, file, &settings, |_| {})
        .unwrap_or_else(|e| panic!("{}: {e:#}", file.display()));
}
fn raw(tool: &MediaTools, p: &Path) -> Vec<u8> {
    out(ff(tool).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}
fn pcm(tool: &MediaTools, p: &Path) -> Vec<u8> {
    out(ff(tool).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))
}
fn clock(tool: &MediaTools, p: &Path, fps: u32, n: usize) -> Value {
    let v=probe(tool,p,&["-select_streams","v:0","-show_entries",
        "stream=codec_name,width,height,avg_frame_rate,time_base,duration_ts:frame=best_effort_timestamp"]);
    let s = &v["streams"][0];
    assert_eq!(s["codec_name"], "h264");
    assert_eq!(s["width"], W);
    assert_eq!(s["height"], H);
    assert_eq!(s["avg_frame_rate"], format!("{fps}/1"));
    assert_eq!(s["time_base"], format!("1/{fps}"));
    assert_eq!(s["duration_ts"], n);
    let pts = v["frames"].as_array().unwrap();
    assert_eq!(pts.len(), n);
    for (i, x) in pts.iter().enumerate() {
        assert_eq!(x["best_effort_timestamp"], i);
    }
    let a = probe(
        tool,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,sample_rate,channels,time_base,duration_ts:packet=pts,dts,duration",
        ],
    );
    let s = &a["streams"][0];
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(s["sample_rate"], "48000");
    assert_eq!(s["channels"], 2);
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(s["duration_ts"], SAMPLES);
    a["packets"].clone()
}

// Independent analytic fixture clock/slope; not derived from a draft or renderer.
fn unit(t: i64) -> f64 {
    if t < 0 {
        (1. + t as f64 / 6400.).max(0.)
    } else if t <= 5600 {
        1.
    } else {
        (1. - (t - 5600) as f64 / 8800.).max(0.)
    }
}
fn shift(fps: u32, n: usize, offset: i32) -> usize {
    let t = n as i64 * 48_000 / i64::from(fps);
    let w = PEAKS
        .iter()
        .map(|p| unit(t - p - i64::from(offset)))
        .fold(0., f64::max);
    (7.2 * w).floor() as usize
}
fn verify_shift(base: &[u8], edited: &[u8], fps: u32, right: bool, offset: i32) -> usize {
    assert_eq!(base.len(), edited.len());
    let (mut moved, mut differs_from_unshifted_clock) = (0, 0);
    for (i, (a, b)) in base
        .chunks_exact(FRAME)
        .zip(edited.chunks_exact(FRAME))
        .enumerate()
    {
        let n = shift(fps, i, offset);
        assert_eq!(&a[..Y], &b[..Y], "Y unchanged at {i}/{fps}");
        if n == 0 {
            assert_eq!(a, b, "zero shift at {i}/{fps}");
        } else {
            assert_ne!(a, b);
            moved += 1;
        }
        differs_from_unshifted_clock += (n != shift(fps, i, 0)) as usize;
        for plane in [Y, Y + UV] {
            for y in 0..H / 2 {
                for x in 0..W / 2 {
                    let sx = if right {
                        x.saturating_sub(n)
                    } else {
                        (x + n).min(W / 2 - 1)
                    };
                    assert_eq!(b[plane+y*W/2+x],a[plane+y*W/2+sx],
                        "fps {fps}, frame {i}, signed offset {offset}, shift {n}, plane {plane}, x={x}, y={y}");
                }
            }
        }
    }
    assert!(differs_from_unshifted_clock > 10 && moved > 15);
    moved
}
fn decode(a: &[u8]) -> Vec<[f64; 2]> {
    assert_eq!(a.len() % 8, 0);
    a.chunks_exact(8)
        .map(|b| {
            [
                f32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
                f32::from_le_bytes(b[4..].try_into().unwrap()) as f64,
            ]
        })
        .collect()
}
fn audio_oracle(dry: &[u8], wet: &[u8]) -> f64 {
    let a = decode(dry);
    let b = decode(wet);
    assert_eq!(a.len(), b.len());
    assert!(a.len() >= SAMPLES as usize);
    let mut error = 0f64;
    for p in PEAKS {
        for anchor in [-9300, -3200, 3000, 9600, 17200] {
            let mid = p + anchor;
            for c in 0..2 {
                let (mut sa, mut sb, mut predicted) = (0., 0., 0.);
                for i in mid - 512..mid + 512 {
                    let dry = a[i as usize][c];
                    sa += dry * dry;
                    sb += b[i as usize][c].powi(2);
                    predicted += (dry * (1. - 0.52 * unit(i - p))).powi(2);
                }
                assert!(sa > 3.);
                let ratio = (sb / sa).sqrt();
                let want = (predicted / sa).sqrt();
                let dev = (ratio - want).abs();
                assert!(
                    dev < 0.055,
                    "sample {mid}, channel {c}: decoded AAC gain {ratio}, expected {want}"
                );
                if anchor == 3000 {
                    assert!((0.43..0.53).contains(&ratio));
                }
                if anchor == -9300 || anchor == 17200 {
                    assert!((0.96..1.04).contains(&ratio));
                }
                error = error.max(dev);
            }
        }
    }
    // Check known carrier phase away from transitions, including AAC priming and channel order.
    for c in 0..2 {
        let q = (18_000..22_800)
            .map(|i| {
                let source =
                    TONES[c] * (std::f64::consts::TAU * FREQS[c] * i as f64 / 48_000.).sin();
                (source - a[i][c]).powi(2)
            })
            .sum::<f64>();
        assert!(
            (q / 4800.).sqrt() < 0.015,
            "exact 48 kHz carrier phase/channel {c}"
        );
    }
    error
}

#[test]
fn exact_fractional_beats_review_stale_reject_and_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let tool = MediaTools::discover().expect("real FFmpeg");
    let video = t.join("bars.mp4");
    let audio = t.join("carriers.wav");
    fixture_video(&tool, &video);
    fixture_audio(&audio);
    let before = make(&tool, &video, &audio, 60);
    let file = t.join("confirmed existing.kadrs");
    before.save(&file).unwrap();
    let bytes = fs::read(&file).unwrap();
    let origins = (fs::read(&video).unwrap(), fs::read(&audio).unwrap());
    let draft =
        plan_impact_from_beats(&before, request(ImpactChromaDirection::Right, LATER)).unwrap();
    assert_eq!(draft.picked_peaks, PEAKS.map(|x| x as u64));
    assert_eq!((draft.in_range_count, draft.skipped_edges), (5, 2));
    let preview = draft.preview_timeline(&before).unwrap();
    assert_eq!(before.base, preview.base);
    assert_eq!(before.audio, preview.audio);
    assert_eq!(before.beat_markers, preview.beat_markers);
    let ab = render_impact_ab(&tool, &before, &preview, 32_407, &AtomicBool::new(false)).unwrap();
    assert_eq!(ab.fps, 60);
    assert_eq!(ab.frame, 41); // 32407/800=40.50875, nearest 41.
    assert_eq!(ab.before.len(), (ab.width * ab.height * 4) as usize);
    assert_eq!(ab.after.len(), ab.before.len());
    assert!(
        ab.before
            .chunks_exact(4)
            .zip(ab.after.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count()
            > W * H / 4
    );
    let mut stale = before.clone();
    let mut marks = stale.beat_markers.clone();
    marks[1].sample += 1;
    stale.set_beat_markers(marks).unwrap();
    let after = stale.clone();
    assert!(draft.apply(&mut stale).is_err());
    assert_eq!(stale, after);
    let mut absent = before.clone();
    absent.set_beat_markers(Vec::new()).unwrap();
    assert!(plan_impact_from_beats(&absent, request(ImpactChromaDirection::Right, LATER)).is_err());
    assert_eq!(before.impact_pulses.len(), 1);
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(
        (fs::read(&video).unwrap(), fs::read(&audio).unwrap()),
        origins
    );
    let mut applied = before.clone();
    assert_eq!(draft.apply(&mut applied).unwrap(), 3);
    assert_eq!(applied, preview);
    assert!(
        plan_impact_from_beats(&applied, request(ImpactChromaDirection::Right, LATER)).is_err()
    );
    let saved = t.join("new v25.kadrs");
    applied.save(&saved).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&saved).unwrap()).unwrap()["version"],
        25
    );
    assert_eq!(Timeline::load(&saved).unwrap(), applied);
}

#[test]
fn real_24_60_120_exact_planes_clock_and_independent_stereo_duck() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let tool = MediaTools::discover().expect("real FFmpeg");
    let video = t.join("bars.mp4");
    let audio = t.join("carriers.wav");
    fixture_video(&tool, &video);
    fixture_audio(&audio);
    for fps in [24, 60, 120] {
        let before = make(&tool, &video, &audio, fps);
        let by = |d, o| {
            plan_impact_from_beats(&before, request(d, o))
                .unwrap()
                .preview_timeline(&before)
                .unwrap()
        };
        let right = by(ImpactChromaDirection::Right, LATER);
        let left = by(ImpactChromaDirection::Left, EARLIER);
        assert_eq!(right.impact_pulses, left.impact_pulses);
        let mut no_chroma = right.clone();
        no_chroma
            .set_impact_state(right.impact_pulses.clone(), Default::default())
            .unwrap();
        let files = ["dry", "flash-duck", "right-later", "left-earlier"]
            .map(|s| t.join(format!("{fps}-{s}.mp4")));
        for (p, f) in [&before, &no_chroma, &right, &left].into_iter().zip(&files) {
            mp4(&tool, p, fps, f);
        }
        let n = (SAMPLES * i64::from(fps) / 48_000) as usize;
        let packets = clock(&tool, &files[0], fps, n);
        for f in &files[1..] {
            assert_eq!(clock(&tool, f, fps, n), packets);
        }
        let dry = pcm(&tool, &files[0]);
        let wet = pcm(&tool, &files[1]);
        assert_eq!(wet, pcm(&tool, &files[2]));
        assert_eq!(wet, pcm(&tool, &files[3]));
        let error = audio_oracle(&dry, &wet);
        let legacy = raw(&tool, &files[0]);
        let flash = raw(&tool, &files[1]);
        let rv = raw(&tool, &files[2]);
        let lv = raw(&tool, &files[3]);
        assert_eq!(flash.len(), n * FRAME);
        let mut flash_frames = 0;
        for (i, (a, b)) in legacy
            .chunks_exact(FRAME)
            .zip(flash.chunks_exact(FRAME))
            .enumerate()
        {
            let time = i as i64 * 48_000 / i64::from(fps);
            if PEAKS.iter().all(|&p| unit(time - p) == 0.) {
                assert_eq!(a, b);
            }
            flash_frames += (a[..Y] != b[..Y]) as usize;
            if fps == 120
                && PEAKS.iter().all(|&p| unit(time - p) == 0.)
                && !(13_300..15_450).contains(&time)
            {
                let id = (0..9).fold(0, |id, j| {
                    id + ((b[18 * W + 12 + 12 * j + 4] > 120) as usize) * (1 << j)
                });
                assert_eq!(id, i, "native source ordinal barcode");
            }
        }
        assert!(flash_frames > 15);
        let moved_r = verify_shift(&flash, &rv, fps, true, LATER);
        let moved_l = verify_shift(&flash, &lv, fps, false, EARLIER);
        eprintln!("fps={fps} PTS={n} Flash={flash_frames} right_later={moved_r} left_earlier={moved_l} PCM_identical={} bytes max_RMS_gain_error={error:.5}",wet.len());
    }
}
