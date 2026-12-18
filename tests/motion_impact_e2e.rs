//! Motion → Impact pilot tested through the public draft, real A/B compositor
//! and lossless-picture MP4 export. Original generated picture/PCM only.
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPreset,
    impact_preview::render_impact_ab,
    impact_v2::{
        plan_impact_from_motion, ImpactChroma, ImpactChromaDirection, ImpactMotionRequest,
        ImpactPresetFx,
    },
    media::MediaTools,
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        SimilaritySample,
    },
    timeline::{AudioClip, Overlay, Timeline},
};
use std::{
    f64::consts::TAU,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const RATE: usize = 48_000;
const SAMPLES: usize = 2 * RATE;
const W: usize = 96;
const H: usize = 54;
const AREA: usize = W * H;
const FRAME: usize = AREA * 3 / 2;
const START_MS: u64 = 375;
const DURATION_MS: u64 = 1_250;
const FREQ: [f64; 2] = [601.0, 937.0];
const PRESET: ImpactPresetFx = ImpactPresetFx {
    shape: ImpactPreset {
        attack_samples: 3200,
        hold_samples: 2400,
        decay_samples: 4800,
        intensity: 0.8,
        flash: 0.85,
        duck: 0.65,
    },
    chroma: Some(ImpactChroma {
        amount: 12,
        direction: ImpactChromaDirection::Left,
        offset_samples: 617,
    }),
};

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-hide_banner", "-v", "error", "-filter_threads", "1"]);
    cmd
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let output = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn luma_id(luma: &[u8]) -> usize {
    (0..8).fold(0, |id, bit| {
        id | (usize::from(luma[7 * W + 5 + bit * 9] > 113) << bit)
    })
}

fn make_barcode_clip(tools: &MediaTools, path: &Path, fps: usize, offset: usize) {
    let mut cmd = ffmpeg(tools);
    let mut child = cmd
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "96x54",
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            &fps.to_string(),
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("local barcode source");
    let mut writer = child.stdin.take().unwrap();
    let mut frame = vec![0; FRAME];
    frame[..AREA].fill(86);
    for y in 0..H / 2 {
        for x in 0..W / 2 {
            let i = y * (W / 2) + x;
            // Preserve a neutral YUV measurement row to allow robust
            // independently encoded RGB A/B stills. Rest is a chroma chart.
            frame[AREA + i] = if (7..=11).contains(&y) {
                128
            } else {
                60 + ((2 * x + y) % 112) as u8
            };
            frame[AREA + AREA / 4 + i] = if (7..=11).contains(&y) {
                128
            } else {
                192 - ((3 * x + y) % 105) as u8
            };
        }
    }
    for id in offset..offset + fps {
        for bit in 0..8 {
            let left = 2 + bit * 9;
            let value = if id & (1 << bit) != 0 { 145 } else { 63 };
            for y in 4..11 {
                frame[y * W + left..y * W + left + 7].fill(value);
            }
        }
        writer.write_all(&frame).unwrap();
    }
    drop(writer);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn wave(path: &Path) {
    let bytes = (SAMPLES * 4) as u32;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + bytes).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16u32.to_le_bytes());
    data.extend(1u16.to_le_bytes());
    data.extend(2u16.to_le_bytes());
    data.extend((RATE as u32).to_le_bytes());
    data.extend((RATE as u32 * 4).to_le_bytes());
    data.extend(4u16.to_le_bytes());
    data.extend(16u16.to_le_bytes());
    data.extend(b"data");
    data.extend(bytes.to_le_bytes());
    for i in 0..SAMPLES {
        for (ch, f) in FREQ.into_iter().enumerate() {
            let value = ((6500 + 1000 * ch) as f64 * (TAU * f * i as f64 / RATE as f64).sin())
                .round() as i16;
            data.extend(value.to_le_bytes());
        }
    }
    fs::write(path, data).unwrap();
}

fn tracking() -> MotionBinding {
    let samples = (0..=16)
        .map(|i| {
            let quality = if i == 0 {
                MotionQuality::Anchor
            } else if i == 3 {
                MotionQuality::Unreliable
            } else {
                MotionQuality::Measured
            };
            MotionSample {
                at_ms: 83 * i,
                // A real change in exact binary adjacent displacements
                // (1/128 to 5/128), with a single acceleration at row eight.
                x: (i + 4 * i.saturating_sub(8)) as f32 / 128.0,
                y: 0.0,
                confidence: if i == 3 { 0.0 } else { 1.0 },
                quality,
            }
        })
        .collect();
    MotionBinding {
        profile: MotionProfile {
            samples,
            similarity: Some(MotionSimilarity {
                source_clock: None,
                samples: vec![
                    SimilaritySample {
                        log2_zoom: 0.0,
                        roll_deg: 0.0
                    };
                    17
                ],
                translation_enabled: true,
                zoom_enabled: false,
                roll_enabled: false,
            }),
        },
        strength: 1.0,
    }
}

fn make_project(tools: &MediaTools, dir: &Path, fps: usize) -> (Timeline, u64) {
    let a = dir.join(format!("left-{fps}.mp4"));
    let b = dir.join(format!("right-{fps}.mp4"));
    make_barcode_clip(tools, &a, fps, 0);
    make_barcode_clip(tools, &b, fps, fps);
    let target = dir.join("motion-target.mp4");
    if !target.exists() {
        run(ffmpeg(tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=c=0x775533:s=24x16:r=120:d=1.5",
                "-an",
                "-c:v",
                "libx264",
                "-crf",
                "0",
                "-threads:v",
                "1",
            ])
            .arg(&target));
    }
    let pcm = dir.join("native-48k-stereo.wav");
    if !pcm.exists() {
        wave(&pcm);
    }
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = fps as u32;
    cut.append_video(tools.probe(&a).unwrap()).unwrap();
    cut.append_video(tools.probe(&b).unwrap()).unwrap();
    assert_eq!(cut.duration_ms(), 2000);

    let (path, source_duration_ms) = tools.probe_audio(&pcm).unwrap();
    let audio_id = cut.fresh_id().unwrap();
    cut.audio.push(AudioClip {
        id: audio_id,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 2000,
        start_ms: 0,
        gain: 1.0,
        track: 0,
    });
    let overlay_id = cut.fresh_id().unwrap();
    cut.overlays.push(Overlay {
        id: overlay_id,
        media: tools.probe(&target).unwrap(),
        in_ms: 125,
        out_ms: 125 + DURATION_MS,
        start_ms: START_MS,
        x: 0.10,
        y: 0.52,
        width: 0.2,
        opacity: 1.0,
    });
    cut.set_motion_binding(overlay_id, Some(tracking()))
        .unwrap();
    cut.validate().unwrap();
    (cut, overlay_id)
}

fn peak_for(fps: usize) -> (u64, usize) {
    let nearest = |ms: u64| (ms * fps as u64 + 500) / 1000;
    let first = nearest(START_MS);
    let last = nearest(START_MS + DURATION_MS) - 1;
    // The independent curve acceleration is at the exact normalized
    // midpoint of the authored, inclusive displayed phase.
    let peak = (first + last) * RATE as u64 / (2 * fps as u64);
    let ordinal = ((first + last + 1) / 2) as usize;
    (peak, ordinal)
}

fn weight(sample: f64, peak: u64) -> f64 {
    let d = sample - peak as f64;
    let attack = f64::from(PRESET.shape.attack_samples);
    let hold = f64::from(PRESET.shape.hold_samples);
    let decay = f64::from(PRESET.shape.decay_samples);
    if d < 0.0 {
        (1.0 + d / attack).max(0.0)
    } else {
        (1.0 - (d - hold).max(0.0) / decay).max(0.0)
    }
}

fn render(tools: &MediaTools, cut: &Timeline, path: &Path) {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, path, &settings, |_| {})
        .unwrap_or_else(|e| panic!("{path:?}: {e:#}"));
}

fn clock(tools: &MediaTools, path: &Path, fps: usize) {
    let binary = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let raw = run(Command::new(binary)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=codec_type,time_base,duration_ts:frame=media_type,best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path));
    let json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let streams = json["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["time_base"], format!("1/{fps}"));
    assert_eq!(streams[0]["duration_ts"], 2 * fps);
    assert_eq!(streams[1]["time_base"], "1/48000");
    assert_eq!(streams[1]["duration_ts"], SAMPLES);
    let video = json["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["media_type"] == "video")
        .collect::<Vec<_>>();
    assert_eq!(video.len(), 2 * fps);
    for (i, f) in video.into_iter().enumerate() {
        assert_eq!(f["best_effort_timestamp"], i);
    }
}

fn decode(tools: &MediaTools, p: &Path, video: bool) -> Vec<u8> {
    let mut cmd = ffmpeg(tools);
    cmd.arg("-i").arg(p);
    if video {
        cmd.args([
            "-map",
            "0:v:0",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
        ]);
    } else {
        cmd.args(["-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "f32le"]);
    }
    run(cmd.arg("pipe:1"))
}

fn rendered_picture(
    tools: &MediaTools,
    before: &Path,
    after: &Path,
    fps: usize,
    peak: u64,
    nearest: usize,
) {
    let dry = decode(tools, before, true);
    let wet = decode(tools, after, true);
    assert_eq!(dry.len(), 2 * fps * FRAME);
    assert_eq!(wet.len(), dry.len());
    let mut lifted = vec![];
    let chroma = PRESET.chroma.unwrap();
    for (n, (before, after)) in dry
        .chunks_exact(FRAME)
        .zip(wet.chunks_exact(FRAME))
        .enumerate()
    {
        assert_eq!(luma_id(before), n, "baseline barcode at {fps} fps");
        assert_eq!(
            luma_id(after),
            n,
            "Impact changed/dropped/reordered picture at {fps} fps"
        );
        let sample = (n * RATE) as f64 / fps as f64;
        let flash = weight(sample, peak);
        let aim = 255.0
            * 0.25
            * f64::from(PRESET.shape.intensity)
            * f64::from(PRESET.shape.flash)
            * flash;
        let lift = f64::from(after[18 * W + 78]) - f64::from(before[18 * W + 78]);
        if flash == 0.0 {
            assert_eq!(
                before[..AREA],
                after[..AREA],
                "unchanged exterior luma {fps}/{n}"
            );
        } else {
            assert!(
                (lift - aim).abs() <= 5.0,
                "Flash {fps}fps frame {n}: got {lift}, expected ~{aim}"
            );
            lifted.push((n, lift));
        }
        let shift = (f64::from(chroma.amount)
            * f64::from(PRESET.shape.intensity)
            * weight(sample - f64::from(chroma.offset_samples), peak))
        .floor() as usize;
        if shift == 0 && flash == 0.0 {
            assert_eq!(before, after, "complete exterior frame {fps}/{n}");
        }
        for (u, v) in before[AREA..]
            .chunks_exact(W / 2)
            .zip(after[AREA..].chunks_exact(W / 2))
        {
            for (x, &after) in v.iter().enumerate() {
                assert_eq!(
                    after,
                    u[(x + shift).min(W / 2 - 1)],
                    "chroma sample {fps}/{n} x{x} shift{shift}"
                );
            }
        }
    }
    let at = lifted.iter().find(|&&(n, _)| n == nearest).unwrap().1;
    assert!(
        at > 35.0,
        "nearest peak frame must visibly flash: {fps}/{nearest} {at}"
    );
}

fn pcm(raw: Vec<u8>) -> Vec<[f64; 2]> {
    assert!(raw.len() % 8 == 0);
    raw.chunks_exact(8)
        .map(|p| {
            std::array::from_fn(|i| {
                f64::from(f32::from_le_bytes(
                    p[i * 4..(i + 1) * 4].try_into().unwrap(),
                ))
            })
        })
        .collect()
}

fn rendered_sound(tools: &MediaTools, before: &Path, after: &Path, peak: u64) {
    let dry = pcm(decode(tools, before, false));
    let wet = pcm(decode(tools, after, false));
    assert_eq!(dry.len(), wet.len());
    assert!((SAMPLES..=SAMPLES + 1023).contains(&dry.len()));
    let peak = peak as usize;
    for ch in 0..2 {
        let gain = |first: usize, last: usize| {
            let numerator = (first..last).map(|i| dry[i][ch] * wet[i][ch]).sum::<f64>();
            let denominator = (first..last).map(|i| dry[i][ch].powi(2)).sum::<f64>();
            numerator / denominator
        };
        let depth = f64::from(PRESET.shape.intensity) * f64::from(PRESET.shape.duck);
        let (hold_from, hold_to) = (peak + 300, peak + 1800);
        let middle = gain(hold_from, hold_to);
        assert!(
            (middle - (1.0 - depth)).abs() < 0.03,
            "duck: {middle}, channel {ch}"
        );
        let attack_mid = peak - PRESET.shape.attack_samples as usize / 2;
        assert!((gain(attack_mid - 150, attack_mid + 150) - (1.0 - depth / 2.0)).abs() < 0.05);
        for (first, last) in [
            (8000, peak - 8500),
            (
                peak + PRESET.shape.hold_samples as usize
                    + PRESET.shape.decay_samples as usize
                    + 6000,
                SAMPLES - 5000,
            ),
        ] {
            let relative_rms = ((first..last)
                .map(|i| (wet[i][ch] - dry[i][ch]).powi(2))
                .sum::<f64>()
                / (first..last).map(|i| dry[i][ch].powi(2)).sum::<f64>())
            .sqrt();
            assert!(
                relative_rms < 0.015,
                "unaffected exterior PCM RMS {relative_rms}, channel {ch}"
            );
        }
        // Phase lag from actual decoded damped samples, not packet tags.
        let score = |lag: isize| {
            let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
            for n in hold_from..hold_to {
                let a = dry[n][ch];
                let b = wet[(n as isize + lag) as usize][ch];
                ab += a * b;
                aa += a * a;
                bb += b * b;
            }
            ab / (aa * bb).sqrt()
        };
        let lag = (-8..=8)
            .max_by(|&a, &b| score(a).total_cmp(&score(b)))
            .unwrap();
        assert_eq!(
            lag,
            0,
            "PCM shifted on channel {ch}, corr {:.7}",
            score(lag)
        );
        assert!(score(0) > 0.9995);
        eprintln!(
            "peak {peak}: channel {ch}, duck gain {middle:.5}, decoded lag {lag}, r={:.7}",
            score(0)
        );
    }
}

#[test]
fn actual_motion_review_and_apply_keep_barcode_pts_and_coincident_flash_duck_at_24_60_120() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    for fps in [24, 60, 120] {
        let (before, id) = make_project(&tools, dir.path(), fps);
        let request = ImpactMotionRequest {
            overlay_id: id,
            min_acceleration: 1.0,
            min_separation_samples: 14_400,
            preset: PRESET,
        };
        let draft =
            plan_impact_from_motion(&before, request).unwrap_or_else(|e| panic!("{fps}: {e:#}"));
        let (peak, nearest) = peak_for(fps);
        assert_eq!(
            draft.picked_peaks.len(),
            1,
            "{fps}fps peaks: {:?}",
            draft.picked_peaks
        );
        assert_eq!(draft.picked_peaks[0].sample, peak);
        assert_eq!(draft.picked_peaks[0].source_at_ms, 664);
        assert_eq!(draft.picked_peaks[0].min_confidence, 1.0);
        assert!(draft.insufficient_windows > 0);
        assert_eq!(draft.skipped_edges, 0);
        assert!(before.impact_pulses.is_empty());

        let preview = draft.preview_timeline(&before).unwrap();
        let still = render_impact_ab(&tools, &before, &preview, peak, &cancel).unwrap();
        assert_eq!(
            (still.width, still.height, still.fps, still.frame),
            (W as u32, H as u32, fps as u32, nearest as u64)
        );
        let ab_byte = 4 * (18 * W + 78);
        assert!(i16::from(still.after[ab_byte]) - i16::from(still.before[ab_byte]) >= 25);
        assert_eq!(still.before.len(), AREA * 4);
        assert_eq!(still.after.len(), AREA * 4);

        let mut stale = before.clone();
        stale.base.clips[0].volume = 0.5;
        let unchanged = stale.clone();
        assert!(draft.apply(&mut stale).is_err());
        assert_eq!(stale, unchanged);
        let mut after = before.clone();
        assert_eq!(draft.apply(&mut after).unwrap(), 1);
        assert_eq!(after, preview);
        assert_eq!(after.impact_pulses[0].peak_sample, peak);
        assert_eq!(after.impact_chroma.values().next(), PRESET.chroma.as_ref());
        let mut only_impact = before.clone();
        only_impact
            .set_impact_state(after.impact_pulses.clone(), after.impact_chroma.clone())
            .unwrap();
        assert_eq!(
            after, only_impact,
            "Motion→Impact must not rewrite cuts/bindings/audio/Rhythm"
        );
        let mut disabled = before.clone();
        let mut binding = tracking();
        binding
            .profile
            .similarity
            .as_mut()
            .unwrap()
            .translation_enabled = false;
        disabled.set_motion_binding(id, Some(binding)).unwrap();
        assert!(plan_impact_from_motion(
            &disabled,
            ImpactMotionRequest {
                overlay_id: id,
                min_acceleration: 1.0,
                min_separation_samples: 14_400,
                preset: PRESET,
            }
        )
        .is_err());

        let flat = dir.path().join(format!("baseline-{fps}.mp4"));
        let pulsed = dir.path().join(format!("impact-{fps}.mp4"));
        render(&tools, &before, &flat);
        render(&tools, &after, &pulsed);
        clock(&tools, &flat, fps);
        clock(&tools, &pulsed, fps);
        rendered_picture(&tools, &flat, &pulsed, fps, peak, nearest);
        rendered_sound(&tools, &flat, &pulsed, peak);
    }
}
