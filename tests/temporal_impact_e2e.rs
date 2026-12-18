//! Independent source-picture and AAC/clock oracle for Temporal Brush × Impact.
//! Cutter, donor timing, pulse and alpha expectations come from fixture
//! constants and film-strip codes, never from the production brush planner.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::{render_with_settings, render_with_settings_cancelable},
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    impact_preview::{render_temporal_impact_ab, TemporalImpactAbUnavailable},
    impact_v2::{ImpactChroma, ImpactChromaDirection},
    media::{command, MediaTools},
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_impact::TemporalImpactBinding,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const FRAME: usize = Y * 3 / 2;
const SRC_FPS: usize = 120;
const RATE: usize = 48_000;
const SAMPLES: usize = 72_000;
const PREFIX_MS: usize = 500;
const TRIM_IN: usize = 750;
const TRIM_OUT: usize = 1750;
const FROZEN: u64 = 101;
const DELAYED: u64 = 102;
const SHORT_PULSE: u64 = 201;
const WIDE_PULSE: u64 = 202;
const CORE_X: [usize; 2] = [32, 72];
const CORE_Y: usize = 37;
const NATIVE_ID_Y: usize = 78;
const RADIUS: f64 = 18.0;
const HOLD_CORE: f64 = 9.0;
const STROKE_STRENGTH: [f32; 2] = [0.8, 0.72];
const AMOUNTS: [u16; 2] = [625, 425];
const START: [usize; 2] = [961, 800];
const END: [usize; 2] = [1384, 1510];
const FREEZE_ANCHOR: usize = 1450;
const DELAY_MS: usize = 230;
const PULSES: [ImpactPulse; 2] = [
    ImpactPulse {
        id: SHORT_PULSE,
        peak_sample: 40_043,
        attack_samples: 109,
        hold_samples: 51,
        decay_samples: 229,
        intensity: 0.75,
        flash: 0.45,
        duck: 0.24,
    },
    ImpactPulse {
        id: WIDE_PULSE,
        peak_sample: 29_723,
        attack_samples: 5_911,
        hold_samples: 3301,
        decay_samples: 23_011,
        intensity: 0.7,
        flash: 0.22,
        duck: 0.65,
    },
];

fn ff(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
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

fn output(c: &mut Command) -> Result<Vec<u8>> {
    let o = c.output().with_context(|| format!("starting {c:?}"))?;
    ensure!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o.stdout)
}

fn probe(tools: &MediaTools, file: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut c = command(if sibling.is_file() {
        &sibling
    } else {
        Path::new("ffprobe")
    });
    let bytes = output(
        c.args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(file),
    )?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn value(n: usize, x: usize, y: usize) -> u8 {
    if (72..86).contains(&y) && (16..136).contains(&x) {
        return if n & (1 << ((x - 16) / 15)) != 0 {
            187
        } else {
            52
        };
    }
    if (14..61).contains(&y) {
        if (12..52).contains(&x) {
            return (46 + (n % 61) * 2) as u8;
        }
        if (52..95).contains(&x) {
            return (194 - (n % 35) * 3) as u8;
        }
    }
    37
}

fn make_video(tools: &MediaTools, path: &Path) -> Result<()> {
    let mut enc = ff(tools)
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
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut writer = enc.stdin.take().context("no raw fixture pipe")?;
        let mut frame = vec![0_u8; FRAME];
        // The chroma edge is static and distant from both brush masks. Impact
        // may shift it, but the bound brush should never modify this plane.
        for uv in 0..Y / 4 {
            let x = uv % (W / 2);
            frame[Y + uv] = if x >= 56 { 147 } else { 101 };
            frame[Y + Y / 4 + uv] = if x >= 56 { 97 } else { 154 };
        }
        for n in 0..2 * SRC_FPS {
            for y in 0..H {
                for x in 0..W {
                    frame[y * W + x] = value(n, x, y);
                }
            }
            writer.write_all(&frame)?;
        }
        Ok(())
    })();
    let rc = enc.wait_with_output()?;
    ensure!(
        rc.status.success(),
        "fixture video: {}",
        String::from_utf8_lossy(&rc.stderr)
    );
    written
}

fn make_audio(path: &Path) -> Result<()> {
    let bytes = (SAMPLES * 4) as u32;
    let mut wave = b"RIFF".to_vec();
    wave.extend((36 + bytes).to_le_bytes());
    wave.extend(b"WAVEfmt ");
    wave.extend(16_u32.to_le_bytes());
    wave.extend(1_u16.to_le_bytes());
    wave.extend(2_u16.to_le_bytes());
    wave.extend(48_000_u32.to_le_bytes());
    wave.extend(192_000_u32.to_le_bytes());
    wave.extend(4_u16.to_le_bytes());
    wave.extend(16_u16.to_le_bytes());
    wave.extend(b"data");
    wave.extend(bytes.to_le_bytes());
    for sample in 0..SAMPLES {
        for (frequency, volume) in [(500.0, 0.23), (710.0, 0.19)] {
            let phase = std::f64::consts::TAU * frequency * sample as f64 / RATE as f64;
            wave.extend(((phase.sin() * volume * 32767.0).round() as i16).to_le_bytes());
        }
    }
    fs::write(path, wave)?;
    Ok(())
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    a: PathBuf,
    tone: PathBuf,
}

impl Fixture {
    fn new(tools: &MediaTools) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().to_path_buf();
        let a = root.join("native source #1 име.mp4");
        let tone = root.join("original audible PCM.wav");
        make_video(tools, &a)?;
        make_audio(&tone)?;
        Ok(Self {
            _dir: dir,
            root,
            a,
            tone,
        })
    }

    fn timeline(&self, tools: &MediaTools, fps: u32) -> Result<(Timeline, u64)> {
        let mut t = Timeline::default();
        (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, fps);
        let media = tools.probe(&self.a)?;
        t.append_video(media.clone())?;
        let owner = t.append_video(media)?;
        t.trim_video(0, 0, PREFIX_MS as u64)?;
        t.trim_video(1, TRIM_IN as u64, TRIM_OUT as u64)?;
        t.audio.push(AudioClip {
            id: t.fresh_id()?,
            path: self.tone.clone(),
            source_duration_ms: 1500,
            in_ms: 0,
            out_ms: 1500,
            start_ms: 0,
            gain: 1.0,
            track: 0,
        });
        t.set_impact_state(
            PULSES.to_vec(),
            BTreeMap::from([(
                WIDE_PULSE,
                ImpactChroma {
                    amount: 6,
                    direction: ImpactChromaDirection::Right,
                    offset_samples: 1517,
                },
            )]),
        )?;
        let strokes = [
            (
                FROZEN,
                TemporalMode::Freeze {
                    anchor_ms: FREEZE_ANCHOR as u64,
                },
            ),
            (
                DELAYED,
                TemporalMode::Delay {
                    delay_ms: DELAY_MS as u64,
                },
            ),
        ];
        t.set_temporal_strokes(
            owner,
            strokes
                .into_iter()
                .enumerate()
                .map(|(i, (id, mode))| TemporalStroke {
                    id,
                    mode,
                    start_ms: START[i] as u64,
                    end_ms: END[i] as u64,
                    points: vec![BrushPoint {
                        x: (CORE_X[i] as f32 + 0.5) / W as f32,
                        y: (CORE_Y as f32 + 0.5) / H as f32,
                    }],
                    radius: 0.1875,
                    feather: 0.5,
                    strength: STROKE_STRENGTH[i],
                })
                .collect(),
        )?;
        t.validate()?;
        assert_eq!(t.duration_ms(), 1500);
        Ok((t, owner))
    }
}

fn bind(t: &mut Timeline, clip: u64, which: usize) -> Result<()> {
    t.set_temporal_impact(
        clip,
        [FROZEN, DELAYED][which],
        Some(TemporalImpactBinding {
            pulse_id: [SHORT_PULSE, WIDE_PULSE][which],
            amount_permille: AMOUNTS[which],
        }),
    )
}

fn settings(t: &Timeline, fps: u32) -> ExportSettings {
    ExportSettings {
        fps,
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(t)
    }
}

fn render_raw(tools: &MediaTools, t: &Timeline, fps: u32, p: &Path) -> Result<Vec<u8>> {
    render_with_settings(tools, t, p, &settings(t, fps), |_| {})?;
    decode_video(tools, p, fps)
}

fn decode_video(tools: &MediaTools, p: &Path, fps: u32) -> Result<Vec<u8>> {
    let raw = output(ff(tools).arg("-i").arg(p).args([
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
    ]))?;
    ensure!(
        raw.len() == (fps as usize * 3 / 2) * FRAME,
        "wrong decoded frame count: {}",
        raw.len()
    );
    Ok(raw)
}

fn read_id(frame: &[u8]) -> usize {
    (0..8)
        .map(|i| usize::from(frame[NATIVE_ID_Y * W + 21 + 15 * i] >= 117) << i)
        .sum()
}

fn integer(v: &Value) -> Result<i128> {
    if let Some(n) = v.as_i64() {
        Ok(i128::from(n))
    } else {
        Ok(v.as_str()
            .context("Missing exact FFprobe integer")?
            .parse()?)
    }
}

fn clock(tools: &MediaTools, p: &Path, fps: u32) -> Result<()> {
    let stream = probe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base,duration_ts,nb_frames,width,height",
        ],
    )?;
    let s = &stream["streams"][0];
    let (num, den) = s["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing video time base")?;
    let (num, den): (i128, i128) = (num.parse()?, den.parse()?);
    let frames = (fps * 3 / 2) as usize;
    ensure!(
        integer(&s["duration_ts"])? * num * 2 == den * 3
            && integer(&s["nb_frames"])? == frames as i128
            && integer(&s["width"])? == W as i128
            && integer(&s["height"])? == H as i128
    );
    let order = probe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,best_effort_timestamp",
        ],
    )?;
    let presentation = order["frames"]
        .as_array()
        .context("missing FFprobe presentation frames")?;
    let packet_records = probe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts",
        ],
    )?;
    let mut pts = packet_records["packets"]
        .as_array()
        .context("missing video packets")?
        .iter()
        .map(|p| integer(&p["pts"]))
        .collect::<Result<Vec<_>>>()?;
    pts.sort_unstable();
    assert_eq!(presentation.len(), frames);
    assert_eq!(pts.len(), frames);
    for (index, (record, packet_pts)) in presentation.iter().zip(pts).enumerate() {
        for ticks in [
            integer(&record["pts"])?,
            integer(&record["best_effort_timestamp"])?,
            packet_pts,
        ] {
            ensure!(
                ticks * num * i128::from(fps) == index as i128 * den,
                "incorrect {fps}p video clock at frame {index}: {ticks} × {num}/{den}"
            );
        }
    }
    Ok(())
}

fn audio(tools: &MediaTools, p: &Path) -> Result<(Value, Vec<u8>)> {
    let packets = probe(tools, p, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256",
        "-show_entries", "stream=codec_name,sample_rate,channels,time_base,duration_ts:packet=pts,dts,duration,side_data_list,data_hash",
    ])?;
    let info = &packets["streams"][0];
    ensure!(
        info["codec_name"] == "aac"
            && info["time_base"] == "1/48000"
            && integer(&info["sample_rate"])? == RATE as i128
            && integer(&info["channels"])? == 2
            && integer(&info["duration_ts"])? == SAMPLES as i128,
        "unexpected AAC audio stream: {info}"
    );
    let rows = packets["packets"]
        .as_array()
        .context("missing AAC packets")?;
    ensure!(integer(&rows[0]["pts"])? < 0, "AAC priming was not visible");
    let end = rows.last().context("missing final AAC packet")?;
    ensure!(
        integer(&end["pts"])? + integer(&end["duration"])? == SAMPLES as i128,
        "AAC audible programme does not terminate on the exact project clock"
    );
    for pair in rows.windows(2) {
        ensure!(
            integer(&pair[0]["pts"])? + integer(&pair[0]["duration"])? == integer(&pair[1]["pts"])?,
            "AAC packets contain a gap or overlap"
        );
    }
    let pcm = output(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    ensure!(pcm.len() >= SAMPLES * 4 && pcm.len() <= (SAMPLES + 1023) * 4);
    Ok((packets, pcm))
}

fn exact_weight(p: ImpactPulse, s: usize, amount: u16) -> f64 {
    let (s, peak) = (s as i64, p.peak_sample as i64);
    let begin = peak - i64::from(p.attack_samples);
    let release = peak + i64::from(p.hold_samples);
    let end = release + i64::from(p.decay_samples);
    if p.peak_sample >= SAMPLES as u64 || s <= begin || s >= end {
        return 0.0;
    }
    let level = if s < peak {
        (s - begin) as f64 / (peak - begin) as f64
    } else if s < release {
        1.0
    } else {
        (end - s) as f64 / (end - release) as f64
    };
    level * f64::from(p.intensity) * (f64::from(amount) / 1000.0)
}

fn mask_alpha(i: usize, x: usize, y: usize) -> u32 {
    let dist = (x as f64 - CORE_X[i] as f64).hypot(y as f64 - CORE_Y as f64);
    let q = ((RADIUS - dist) / (RADIUS - HOLD_CORE)).clamp(0.0, 1.0);
    (255.0 * f64::from(STROKE_STRENGTH[i]) * q * q * (3.0 - 2.0 * q)).round() as u32
}

fn mix(base: u8, donor: u8, alpha: u32) -> i32 {
    ((u32::from(base) * (255 - alpha) + u32::from(donor) * alpha + 127) / 255) as i32
}

fn rms(pcm: &[u8], lo: usize, hi: usize) -> f64 {
    let squares: f64 = (lo..hi)
        .map(|i| {
            f64::from(i16::from_le_bytes(
                pcm[4 * i..4 * i + 2].try_into().unwrap(),
            ))
            .powi(2)
        })
        .sum();
    (squares / (hi - lo) as f64).sqrt()
}

struct NumericReport {
    max_error: i32,
    changed: [usize; 2],
    narrow_control: u8,
    narrow_bound: u8,
    narrow_legacy: u8,
}

fn compare_pictures(
    clean: &[u8],
    legacy: &[u8],
    bound: &[u8],
    fps: usize,
) -> Result<NumericReport> {
    let a_frames = PREFIX_MS * fps / 1000;
    let skip = SRC_FPS / fps;
    let first_source = TRIM_IN * SRC_FPS / 1000;
    let entries = [0, 1].map(|i| ((START[i] - TRIM_IN) * fps).div_ceil(1000));
    let exits = [0, 1].map(|i| ((END[i] - TRIM_IN) * fps).div_ceil(1000));
    let freeze = (FREEZE_ANCHOR - TRIM_IN) * fps / 1000;
    let delay = (DELAY_MS * fps).div_ceil(1000);
    let mut max_error = 0_i32;
    let mut changed = [0_usize; 2];
    let mut narrow = None;
    for (program, ((c, baseline), target)) in clean
        .chunks_exact(FRAME)
        .zip(legacy.chunks_exact(FRAME))
        .zip(bound.chunks_exact(FRAME))
        .enumerate()
    {
        let local = program.saturating_sub(a_frames);
        let original = if program < a_frames {
            program * skip
        } else {
            first_source + local * skip
        };
        for frame in [c, baseline, target] {
            ensure!(
                read_id(frame) == original,
                "{fps}p physical source ID at programme {program}: expected {original}, got {}",
                read_id(frame)
            );
        }
        let s = program * RATE / fps;
        let donors = [
            first_source + freeze * skip,
            first_source + local.saturating_sub(delay) * skip,
        ];
        let gain = [0, 1].map(|i| exact_weight(PULSES[i], s, AMOUNTS[i]));
        let active = [0, 1].map(|i| program >= a_frames && (entries[i]..exits[i]).contains(&local));
        assert_eq!(
            &target[Y..],
            &baseline[Y..],
            "brush unexpectedly changed chroma at {fps}p/{program}"
        );
        for y in 0..H {
            for x in 0..W {
                let at = y * W + x;
                let spatial = [0, 1].map(|i| if active[i] { mask_alpha(i, x, y) } else { 0 });
                if spatial == [0, 0] {
                    ensure!(c[at] == baseline[at] && c[at] == target[at],
                        "brush leaked outside its authored ROI/interval, {fps}p/{program} ({x},{y})");
                    continue;
                }
                let i = usize::from(spatial[1] > 0);
                let src = value(original, x, y);
                let donor = value(donors[i], x, y);
                // Global Flash runs in both branches. The clean export supplies
                // just its additive Y lift at this exact pixel; mask coverage,
                // donor color, old-alpha quantization and gain are all authored.
                let flash_lift = i32::from(c[at]) - i32::from(src);
                let old_expected = mix(src, donor, spatial[i]) + flash_lift;
                let effective = (f64::from(spatial[i]) * gain[i]).round() as u32;
                let expected = mix(src, donor, effective) + flash_lift;
                let error = (i32::from(target[at]) - expected).abs();
                max_error = max_error.max(error);
                ensure!((i32::from(baseline[at]) - old_expected).abs() <= 1 && error <= 1,
                    "{fps}p/{program} ({x},{y}) s={s} source {original} donor {} alpha {} → {effective}, expected {old_expected}/{expected}, actual {}/{}",
                    donors[i], spatial[i], baseline[at], target[at]);
                if effective == 0 {
                    ensure!(
                        target[at] == c[at],
                        "{fps}p zero effective alpha changed picture at {x},{y}"
                    );
                } else if target[at] != c[at] {
                    changed[i] += 1;
                }
            }
        }
        if s == 40_000 {
            let p = CORE_Y * W + CORE_X[0];
            narrow = Some((c[p], target[p], baseline[p]));
            ensure!(
                target[p].abs_diff(c[p]) >= 16 && baseline[p].abs_diff(target[p]) >= 20,
                "{fps}p exact fractional programme flash witness is not discriminating"
            );
            // A rounded whole millisecond clock lands at 39,984 instead.
            let q = mask_alpha(0, CORE_X[0], CORE_Y);
            let wrong = (f64::from(q) * exact_weight(PULSES[0], 39_984, AMOUNTS[0])).round() as u32;
            let src = value(original, CORE_X[0], CORE_Y);
            let dst = value(donors[0], CORE_X[0], CORE_Y);
            let wrong_luma = mix(src, dst, wrong) + i32::from(c[p]) - i32::from(src);
            ensure!(
                (wrong_luma - i32::from(target[p])).abs() >= 4,
                "fixture cannot distinguish fractional clock from whole milliseconds"
            );
        }
    }
    let (narrow_control, narrow_bound, narrow_legacy) =
        narrow.context("fractional witness did not render")?;
    ensure!(changed[0] > 300 && changed[1] > 1000);
    Ok(NumericReport {
        max_error,
        changed,
        narrow_control,
        narrow_bound,
        narrow_legacy,
    })
}

#[test]
fn real_24_60_120_export_matches_independent_programme_envelope_donors_roi_and_aac() -> Result<()> {
    let tools = MediaTools::discover()?;
    let fixture = Fixture::new(&tools)?;
    let originals = [fs::read(&fixture.a)?, fs::read(&fixture.tone)?];
    // Keep authored at 30; actual movie CFR and programme ordinal come
    // from the selected supported delivery settings.
    let (legacy, owner) = fixture.timeline(&tools, 30)?;
    let mut clean = legacy.clone();
    clean.set_temporal_strokes(owner, Vec::new())?;
    let mut bound = legacy.clone();
    bind(&mut bound, owner, 0)?;
    bind(&mut bound, owner, 1)?;
    let before = bound.clone();
    let project = fixture.root.join("authored project.kadrs");
    bound.save(&project)?;
    let original_project = fs::read(&project)?;
    for fps in [24, 60, 120] {
        let cp = fixture.root.join(format!("control-{fps}.mp4"));
        let un = fixture.root.join(format!("unbound-{fps}.mp4"));
        let bn = fixture.root.join(format!("bound-{fps}.mp4"));
        let control = render_raw(&tools, &clean, fps, &cp)?;
        let old = render_raw(&tools, &legacy, fps, &un)?;
        let mixed = render_raw(&tools, &bound, fps, &bn)?;
        for movie in [&cp, &un, &bn] {
            clock(&tools, movie, fps)?;
        }
        let original_audio = audio(&tools, &cp)?;
        for movie in [&un, &bn] {
            let actual = audio(&tools, movie)?;
            assert_eq!(
                actual.0, original_audio.0,
                "{fps}p AAC packet hashes/pts changed"
            );
            assert_eq!(
                actual.1, original_audio.1,
                "{fps}p decoded stereo PCM changed"
            );
        }
        let ratio = rms(&original_audio.1, 29_800, 32_400) / rms(&original_audio.1, 14_400, 17_400);
        ensure!(
            (0.47..0.63).contains(&ratio),
            "test audio is not measurably ducked: {ratio}"
        );
        let r = compare_pictures(&control, &old, &mixed, fps as usize)?;
        println!("{fps}p exact packets/PCM, {ratio:.3} duck ratio, max Y error {}, changed pixels {:?}, fractional Y clean/bound/legacy {}/{}/{}",
            r.max_error, r.changed, r.narrow_control, r.narrow_bound, r.narrow_legacy);
        let protected = fs::read(&bn)?;
        assert!(render_with_settings(&tools, &bound, &bn, &settings(&bound, fps), |_| {}).is_err());
        assert_eq!(fs::read(&bn)?, protected);
    }
    assert_eq!(bound, before);
    assert_eq!(fs::read(project)?, original_project);
    assert_eq!(fs::read(&fixture.a)?, originals[0]);
    assert_eq!(fs::read(&fixture.tone)?, originals[1]);
    Ok(())
}

#[test]
fn genuine_ab_uses_visible_fractional_frame_and_zero_dormant_bindings_have_clean_output(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let fixture = Fixture::new(&tools)?;
    let (unbound, owner) = fixture.timeline(&tools, 24)?;
    let mut one = unbound.clone();
    bind(&mut one, owner, 0)?;
    let snapshots = (unbound.clone(), one.clone());
    let token = AtomicBool::new(false);
    let a_b = render_temporal_impact_ab(&tools, &unbound, &one, owner, FROZEN, &token)?;
    assert_eq!(
        (a_b.width, a_b.height, a_b.fps, a_b.frame),
        (W as u32, H as u32, 24, 20)
    );
    assert_eq!(a_b.before.len(), 4 * W * H);
    assert_eq!(a_b.after.len(), a_b.before.len());
    let rgb = |buffer: &[u8], x: usize, y: usize| {
        let at = 4 * (y * W + x);
        buffer[at..at + 3]
            .iter()
            .map(|&c| u32::from(c))
            .sum::<u32>()
            / 3
    };
    ensure!(
        rgb(&a_b.before, CORE_X[0], CORE_Y).abs_diff(rgb(&a_b.after, CORE_X[0], CORE_Y)) >= 22,
        "normal A/B still did not show visible mask modulation"
    );
    ensure!(
        rgb(&a_b.before, 125, 64).abs_diff(rgb(&a_b.after, 125, 64)) <= 5,
        "A/B changed distant untouched canvas"
    );
    assert!(render_temporal_impact_ab(
        &tools,
        &unbound,
        &one,
        owner,
        FROZEN,
        &AtomicBool::new(true)
    )
    .is_err());
    let mut unrelated = one.clone();
    unrelated.base.clips[0].volume = 0.7;
    assert!(
        render_temporal_impact_ab(&tools, &unbound, &unrelated, owner, FROZEN, &token).is_err()
    );
    let mut long = unbound.clone();
    long.set_gap_before(owner, 31_000)?;
    let mut long_candidate = long.clone();
    bind(&mut long_candidate, owner, 0)?;
    let too_long = render_temporal_impact_ab(&tools, &long, &long_candidate, owner, FROZEN, &token)
        .unwrap_err();
    assert_eq!(
        too_long.downcast_ref::<TemporalImpactAbUnavailable>(),
        Some(&TemporalImpactAbUnavailable::Duration)
    );
    assert_eq!((unbound.clone(), one.clone()), snapshots);

    let interrupted = fixture.root.join("cancelled-integrated-render.mp4");
    let cancelled = AtomicBool::new(false);
    let result = render_with_settings_cancelable(
        &tools,
        &one,
        &interrupted,
        &settings(&one, 24),
        &cancelled,
        |_| cancelled.store(true, Ordering::Relaxed),
    );
    assert!(result.is_err() && !interrupted.exists());
    let mut zero = one;
    bind(&mut zero, owner, 1)?;
    let mut pulses = PULSES;
    pulses[0].intensity = 0.0;
    pulses[1].peak_sample = SAMPLES as u64 + 73; // entire pulse dormant, even overlapping attack
    pulses[1].attack_samples = RATE as u32;
    zero.set_impact_pulses(pulses.to_vec())?;
    assert!(zero.temporal_impact(owner, FROZEN).is_some());
    assert!(zero.temporal_impact(owner, DELAYED).is_some());
    let mut manual = zero.clone();
    manual.set_temporal_impact(owner, FROZEN, None)?;
    let no_sample =
        render_temporal_impact_ab(&tools, &manual, &zero, owner, FROZEN, &token).unwrap_err();
    assert_eq!(
        no_sample.downcast_ref::<TemporalImpactAbUnavailable>(),
        Some(&TemporalImpactAbUnavailable::NoActiveFrame)
    );
    let mut clean = zero.clone();
    clean.set_temporal_strokes(owner, Vec::new())?;
    let plain = fixture.root.join("zero-clean.mp4");
    let bound = fixture.root.join("zero-and-dormant-linked.mp4");
    assert_eq!(
        render_raw(&tools, &clean, 24, &plain)?,
        render_raw(&tools, &zero, 24, &bound)?
    );
    assert_eq!(audio(&tools, &plain)?, audio(&tools, &bound)?);
    // Deletion falls back to the ordinary full Freeze. Even an exact ID
    // reuse does not restore its old zero-gain attachment.
    let mut deleted = zero;
    deleted.set_impact_pulses(vec![pulses[1]])?;
    assert!(deleted.temporal_impact(owner, FROZEN).is_none());
    deleted.set_impact_pulses(pulses.to_vec())?;
    assert!(deleted.temporal_impact(owner, FROZEN).is_none());
    let deleted_path = fixture.root.join("pulse-deleted-and-recreated.mp4");
    let manual_path = fixture.root.join("explicitly-unbound-full-freeze.mp4");
    let explicit = render_raw(&tools, &manual, 24, &manual_path)?;
    let fallback = render_raw(&tools, &deleted, 24, &deleted_path)?;
    assert_eq!(fallback, explicit);
    let exact_pixel = 20 * FRAME + CORE_Y * W + CORE_X[0];
    assert!(fallback[exact_pixel].abs_diff(decode_video(&tools, &bound, 24)?[exact_pixel]) > 40);
    assert_eq!(audio(&tools, &manual_path)?, audio(&tools, &deleted_path)?);
    Ok(())
}
