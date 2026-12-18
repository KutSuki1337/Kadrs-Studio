//! Independent Linux FFmpeg oracle for exact Program stills. The oracle is
//! a full, sequential, zero-seek RGBA decode of the real baked MP4, plus
//! physical source bars and FFprobe integer ticks. It does not use either
//! Program selector, clock rounding, or a fresh FPS filter to pick frames.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{GraphNodeKind, TransitionPreset},
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::NativeV1,
    program_clock::ProgramClock,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const W: usize = 192;
const H: usize = 112;
const Y: usize = W * H;
const YUV: usize = Y * 3 / 2;
const RGBA: usize = Y * 4;
const RATE: usize = 48_000;
const LEFT_CODE: usize = 0;
const RIGHT_CODE: usize = 144;
const CELL: usize = 4;
const NATIVE_RATE: usize = 120;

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

fn read_output(c: &mut Command) -> Result<Vec<u8>> {
    let status = c.output().with_context(|| format!("starting {c:?}"))?;
    ensure!(
        status.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    Ok(status.stdout)
}

fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let bin = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut c = command(if bin.is_file() {
        &bin
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&read_output(
        c.args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(p),
    )?)?)
}

fn number(v: &Value) -> Result<i128> {
    if let Some(n) = v.as_i64() {
        Ok(i128::from(n))
    } else {
        Ok(v.as_str().context("missing FFprobe integer")?.parse()?)
    }
}

fn tracks(tools: &MediaTools, p: &Path) -> Result<Value> {
    probe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base,r_frame_rate,avg_frame_rate,start_pts,duration_ts,nb_frames",
        ],
    )
}

fn write_source(
    tools: &MediaTools,
    p: &Path,
    side_b: bool,
    input_rate: &str,
    timescale: u32,
    count: usize,
) -> Result<()> {
    assert!((1..=256).contains(&count));
    let (a, b, gate) = if side_b {
        (880, 1130, "0.600")
    } else {
        (400, 560, "0.350")
    };
    let wave = format!(
        "aevalsrc=gte(t\\,{gate})*0.18*sin(2*PI*{a}*t)|gte(t\\,{gate})*0.12*sin(2*PI*{b}*t):s=48000:d=3"
    );
    let mut process = ff(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "192x112",
            "-framerate",
            input_rate,
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            &wave,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "8",
            "-g",
            "17",
            "-bf",
            "3",
            "-threads:v",
            "1",
            "-video_track_timescale",
            &timescale.to_string(),
            "-c:a",
            "alac",
            "-shortest",
        ])
        .arg(p)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let encoded = (|| -> Result<()> {
        let mut writer = process.stdin.take().context("no native fixture pipe")?;
        let mut data = vec![128_u8; YUV];
        let (u, v) = if side_b { (149, 111) } else { (108, 151) };
        data[Y..Y + Y / 4].fill(u);
        data[Y + Y / 4..].fill(v);
        for n in 0..count {
            for y in 0..H {
                for x in 0..W {
                    data[y * W + x] = if side_b {
                        let mark = 40 + n / 3 % 95;
                        if (mark..mark + 9).contains(&x) && (44..79).contains(&y) {
                            206
                        } else {
                            (127 + (x / 7 + y / 5 + n / 2) % 46) as u8
                        }
                    } else {
                        let mark = 12 + n / 2 % 146;
                        if (mark..mark + 10).contains(&x) && (20..76).contains(&y) {
                            194
                        } else {
                            (58 + (x / 6 + y / 5 + n / 3) % 42) as u8
                        }
                    };
                }
            }
            for origin in [LEFT_CODE, RIGHT_CODE] {
                for c in 0..12 {
                    let light = match c {
                        0 => true,
                        1 => side_b,
                        2..=9 => n & (1 << (c - 2)) != 0,
                        10 => !side_b,
                        _ => false,
                    };
                    let at = origin + c * CELL;
                    for row in 2..14 {
                        data[row * W + at..row * W + at + CELL].fill(if light { 228 } else { 23 });
                    }
                }
            }
            writer.write_all(&data)?;
        }
        Ok(())
    })();
    let done = process.wait_with_output()?;
    ensure!(
        done.status.success(),
        "native source fixture: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    encoded
}

fn code(plane: &[u8], slot_right: bool) -> (bool, usize) {
    let slot = if slot_right { RIGHT_CODE } else { LEFT_CODE };
    let bit = |i: usize| {
        let p = 4 * (7 * W + slot + i * CELL + 2);
        let y = plane[p..p + 3].iter().map(|&px| u16::from(px)).sum::<u16>() / 3;
        assert!(
            y < 82 || y > 172,
            "unreadable physical barcode at cell {i}: {y}"
        );
        y > 127
    };
    assert!(
        bit(0) && !bit(11) && bit(1) != bit(10),
        "physical frame guards are damaged"
    );
    (bit(1), (0..8).map(|i| usize::from(bit(i + 2)) << i).sum())
}

fn render(tools: &MediaTools, t: &Timeline, dst: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(t)
    };
    render_with_settings(tools, t, dst, &settings, |_| {})
}

fn sequential(tools: &MediaTools, p: &Path, w: u32, h: u32) -> Result<Vec<u8>> {
    // The RGBA conversion matches the presentation raster only; seeking,
    // target-specific trims, new clocks, and an fps filter are absent.
    read_output(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-an",
        "-sn",
        "-dn",
        "-fps_mode",
        "passthrough",
        "-vf",
        &format!("scale={w}:{h}:flags=bilinear,setsar=1,format=rgba"),
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

fn at(raw: &[u8], i: u64) -> &[u8] {
    let i = i as usize;
    &raw[i * RGBA..(i + 1) * RGBA]
}

fn verify_program_header(tools: &MediaTools, p: &Path, fps: u32, n: u64) -> Result<()> {
    let payload = tracks(tools, p)?;
    let st = &payload["streams"][0];
    assert_eq!(st["time_base"], format!("1/{fps}"));
    assert_eq!(st["avg_frame_rate"], format!("{fps}/1"));
    assert_eq!(number(&st["start_pts"])?, 0);
    assert_eq!(number(&st["duration_ts"])?, i128::from(n));
    assert_eq!(number(&st["nb_frames"])?, i128::from(n));
    let pts = probe(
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
    let physical = pts["frames"].as_array().context("missing real PTS")?;
    assert_eq!(physical.len() as u64, n);
    for (i, p) in physical.iter().enumerate() {
        assert_eq!(number(&p["pts"])?, i as i128);
        assert_eq!(number(&p["best_effort_timestamp"])?, i as i128);
    }
    Ok(())
}

fn read_one(tools: &MediaTools, m: &Media, c: ProgramClock, raw: &[u8], frame: u64) -> Result<()> {
    let image = tools.preview_baked_program_frame(m, c, frame, W as u32, H as u32)?;
    ensure!(
        image == at(raw, frame),
        "wrong physical image at {}p programme ordinal {frame}",
        c.fps()
    );
    Ok(())
}

fn synopsis(d: &mut [Duration]) -> (f64, f64) {
    d.sort_unstable();
    let p = |percent: usize| {
        d[(d.len() * percent).div_ceil(100).saturating_sub(1)].as_secs_f64() * 1000.0
    };
    (p(50), p(95))
}

fn verified_clock(
    tools: &MediaTools,
    path: &Path,
    fps: u32,
    n: u64,
) -> Result<(Media, ProgramClock)> {
    let started = Instant::now();
    let (media, clock) = tools.probe_baked_program(path, fps)?;
    assert_eq!((clock.fps(), clock.frames(), clock.last()), (fps, n, n - 1));
    eprintln!(
        "{fps}p/header: {:.2} ms cold verified probe",
        started.elapsed().as_secs_f64() * 1000.
    );
    Ok((media, clock))
}

fn stress(tools: &MediaTools, media: &Media, clock: ProgramClock, raw: &[u8]) -> Result<()> {
    let fps = u64::from(clock.fps());
    let last = clock.last();
    let mut read_times = Vec::new();
    let mut check = |frame| {
        let before = Instant::now();
        read_one(tools, media, clock, raw, frame)?;
        read_times.push(before.elapsed());
        Ok::<(), anyhow::Error>(())
    };
    let mut current = fps - 6;
    for _ in 0..14 {
        check(current)?;
        let next = clock.step(current, 1);
        assert_eq!(next, current + 1);
        current = next;
    }
    for _ in 0..14 {
        check(current)?;
        let next = clock.step(current, -1);
        assert_eq!(next, current - 1);
        current = next;
    }
    for frame in [
        0,
        last,
        1,
        2 * fps - 1,
        fps - 1,
        2 * fps,
        last - 1,
        2 * fps + 1,
    ] {
        check(frame)?;
    }
    for ms in [0, 20, 21, 1_001, 1_499, 1_508, 2_001, u64::MAX] {
        let wide = (u128::from(ms) * u128::from(fps) + 500) / 1_000;
        let expected = wide.min(u128::from(last)) as u64;
        let frame = clock.frame_at_ms(ms);
        assert_eq!(frame, expected);
        check(frame)?;
    }
    assert_eq!(clock.step(0, -1), 0);
    assert_eq!(clock.step(last, 1), last);
    let (median, p95) = synopsis(&mut read_times);
    eprintln!("{fps}p: {} verified forward/back/random/boundary stills, p50 {median:.2} ms, p95 {p95:.2} ms",read_times.len());
    Ok(())
}

fn audio_trim(tools: &MediaTools, p: &Path, fps: u32, frames: u64) -> Result<Vec<u8>> {
    let st = probe(
        tools,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,start_pts,duration_ts,time_base,sample_rate,channels",
        ],
    )?;
    let a = &st["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(number(&a["start_pts"])?, 0);
    assert_eq!(number(&a["channels"])?, 2);
    let length = frames * RATE as u64 / u64::from(fps);
    assert_eq!(number(&a["duration_ts"])?, i128::from(length));
    read_output(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-ac",
        "2",
        "-ar",
        "48000",
        "-f",
        "s16le",
        "pipe:1",
    ]))
}

fn energy(pcm: &[u8], start: usize, end: usize) -> f64 {
    let r: f64 = (start..end)
        .map(|i| f64::from(i16::from_le_bytes([pcm[i * 4], pcm[i * 4 + 1]])).powi(2))
        .sum();
    (r / (end - start) as f64).sqrt()
}

fn timeline(tools: &MediaTools, a: &Path, b: &Path, fps: u32) -> Result<Timeline> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, fps);
    let id = t.append_video(tools.probe(a)?)?;
    t.append_video(tools.probe(b)?)?;
    t.trim_video(0, 250, 1750)?;
    t.trim_video(1, 500, 2000)?;
    let mut hard = TransitionPreset::sweep();
    for n in &mut hard.graph.nodes {
        if let GraphNodeKind::Reveal { feather, .. } = &mut n.kind {
            *feather = 0.;
        }
    }
    t.set_transition_graph(id, 625, hard)?;
    assert_eq!(t.duration_ms(), 2375);
    Ok(t)
}

fn compare_generic(tools: &MediaTools, m: &Media, c: ProgramClock, raw: &[u8]) -> Result<()> {
    let source = Clip {
        id: 1,
        media: m.clone(),
        in_ms: 0,
        out_ms: m.duration_ms,
        volume: 0.,
        blur_frames: 0,
    };
    let fixed = [
        1, 2, 4, 9, 18, 24, 31, 43, 61, 72, 93, 102, 182, 183, 184, 187, 209, 221, 235, 239, 240,
        251, 264, 271,
    ];
    let mut exact = Vec::new();
    let mut old = Vec::new();
    let mut old_wrong = 0;
    let mut old_wrong_id = 0;
    for (ordinal, i) in fixed.into_iter().enumerate() {
        let i = u64::try_from(i)?;
        let ms = c.ms_for_frame(i);
        // Alternate ordering across the same requests, both against the same
        // cached baked movie, output canvas, and independently decoded ordinal.
        let mut current = || -> Result<()> {
            let start = Instant::now();
            let picture = tools.preview_baked_program_frame(m, c, i, W as u32, H as u32)?;
            exact.push(start.elapsed());
            assert_eq!(picture.as_slice(), at(raw, i));
            Ok(())
        };
        let mut legacy = || -> Result<()> {
            let start = Instant::now();
            let picture = tools.preview(&source, ms, W as u32, H as u32, c.fps())?;
            old.push(start.elapsed());
            old_wrong += usize::from(picture.as_slice() != at(raw, i));
            old_wrong_id += usize::from(code(&picture, false) != code(at(raw, i), false));
            Ok(())
        };
        if ordinal % 2 == 0 {
            current()?;
            legacy()?;
        } else {
            legacy()?;
            current()?;
        }
    }
    let (a, b) = synopsis(&mut exact);
    let (x, y) = synopsis(&mut old);
    assert!(
        old_wrong_id > 0,
        "legacy fresh seek unexpectedly matched all fractional physical frame IDs"
    );
    eprintln!("matched 120p benchmark {} same targets: exact p50 {a:.2} ms p95 {b:.2} ms, old generic p50 {x:.2} ms p95 {y:.2} ms, old physical ID / RGB mismatches {old_wrong_id}/{old_wrong} of {}",exact.len(),old.len());
    Ok(())
}

#[test]
fn legacy_program_exact_24_60_120_trims_transition_pcm_and_boundary_stress() -> Result<()> {
    let tools = MediaTools::discover()?;
    let test = tempfile::tempdir()?;
    let a = test.path().join("physical A #α.mp4");
    let b = test.path().join("physical B #β.mp4");
    write_source(&tools, &a, false, "120", 120_000, 256)?;
    write_source(&tools, &b, true, "120", 120_000, 256)?;
    let inputs = [fs::read(&a)?, fs::read(&b)?];
    for (fps, n, begin, count) in [(24, 57, 21, 15), (60, 143, 53, 37), (120, 285, 105, 75)] {
        let program = test.path().join(format!("legacy baked {fps}.mp4"));
        let cut = timeline(&tools, &a, &b, fps)?;
        let captured = cut.clone();
        render(&tools, &cut, &program)?;
        assert_eq!(cut, captured);
        let baked = fs::read(&program)?;
        verify_program_header(&tools, &program, fps, n)?;
        let raw = sequential(&tools, &program, W as u32, H as u32)?;
        assert_eq!(raw.len(), n as usize * RGBA);
        let pcm = audio_trim(&tools, &program, fps, n)?;
        ensure!(
            energy(&pcm, 960, 3600) < energy(&pcm, 7200, 12000) * 0.07,
            "original A's 350ms gate did not arrive 100ms after trimmed programme start"
        );
        ensure!(energy(&pcm, 7200, 12000) > 2000.0);
        let stride = NATIVE_RATE / fps as usize;
        assert_eq!(code(at(&raw, 0), false), (false, 30));
        for i in [begin - 1, begin] {
            assert_eq!(code(at(&raw, i), true), (false, 30 + i as usize * stride));
        }
        let mid = begin + count / 2; // at this phase both code strips are fully visible
        assert_eq!(
            code(at(&raw, mid), false),
            (true, 60 + (mid - begin) as usize * stride)
        );
        assert_eq!(
            code(at(&raw, mid), true),
            (false, 30 + mid as usize * stride)
        );
        let pure = begin + count;
        assert_eq!(
            code(at(&raw, pure), false),
            (true, 60 + count as usize * stride)
        );
        assert_eq!(
            code(at(&raw, n - 1), true),
            (true, 60 + (n - 1 - begin) as usize * stride)
        );
        let (m, c) = verified_clock(&tools, &program, fps, n)?;
        stress(&tools, &m, c, &raw)?;
        if fps == 120 {
            compare_generic(&tools, &m, c, &raw)?;
        }
        assert!(tools
            .preview_baked_program_frame(&m, c, n, W as u32, H as u32)
            .is_err());
        assert_eq!(fs::read(program)?, baked);
    }
    assert_eq!(fs::read(a)?, inputs[0]);
    assert_eq!(fs::read(b)?, inputs[1]);
    Ok(())
}

#[test]
fn actual_native_v1_exact_trim_fractional_tail_and_fine_timescale_legacy_compatibility(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("installed exact CFR fixture.mp4");
    write_source(&tools, &source, false, "60", 120_000, 160)?;
    let st = tracks(&tools, &source)?;
    assert_eq!(st["streams"][0]["time_base"], "1/120000");
    // Legacy public consumers use a finer video timescale even on an
    // integer CFR input. They were not redirected through the new admission.
    assert!(tools.probe_baked_program(&source, 60).is_err());
    let original = tools.probe(&source)?;
    let fine = sequential(&tools, &source, W as u32, H as u32)?;
    assert_eq!(fine.len(), 160 * RGBA);
    for i in [0, 1, 59, 60, 61, 128, 159] {
        assert_eq!(
            tools
                .preview_program_frame(&original, i, W as u32, H as u32, 60)?
                .as_slice(),
            at(&fine, i)
        );
        assert_eq!(code(at(&fine, i), false), (false, i as usize));
    }

    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, 60);
    t.append_video(original)?;
    t.trim_video(0, 250, 2250)?;
    let mut proposed = NativeV1::from_legacy(&t)?;
    // Author exact source [16,138), and a genuine three-frame leading gap.
    // These are not reconstructible by repeatedly stepping rounded ms.
    proposed.clips[0].source_in = 16;
    proposed.clips[0].source_out = 138;
    proposed.clips[0].gap = 3;
    proposed.apply_projection(&mut t)?;
    t.native_v1 = Some(proposed);
    t.validate()?;
    let baked = dir.path().join("native exact V1.mp4");
    render(&tools, &t, &baked)?;
    verify_program_header(&tools, &baked, 60, 125)?;
    let raw = sequential(&tools, &baked, W as u32, H as u32)?;
    assert_eq!(raw.len(), 125 * RGBA);
    for i in 0..3 {
        assert!(at(&raw, i)
            .chunks_exact(4)
            .all(|p| p[..3].iter().all(|v| *v <= 3) && p[3] == 255));
    }
    for i in 3..125 {
        assert_eq!(code(at(&raw, i), true), (false, (i + 13) as usize));
    }
    let (m, c) = verified_clock(&tools, &baked, 60, 125)?;
    for i in [0, 2, 3, 4, 58, 59, 60, 61, 119, 120, 121, 123, 124] {
        read_one(&tools, &m, c, &raw, i)?;
        assert_eq!(
            tools
                .preview_program_frame(&m, i, W as u32, H as u32, 60)?
                .as_slice(),
            at(&raw, i)
        );
    }
    let smaller = sequential(&tools, &baked, 96, 56)?;
    let step = 96 * 56 * 4;
    assert_eq!(
        tools
            .preview_baked_program_frame(&m, c, 124, 96, 56)?
            .as_slice(),
        &smaller[124 * step..125 * step]
    );
    let pcm = audio_trim(&tools, &baked, 60, 125)?;
    // First audible original A occurs at about sample 6400, not at
    // Programme 0 or the original source's absolute gate of 350ms.
    ensure!(energy(&pcm, 960, 4700) < energy(&pcm, 7800, 12000) * 0.07);
    ensure!(energy(&pcm, 7800, 12000) > 2000.0);
    eprintln!("native 60p: first/last picture IDs 16/137, exact 125 programme frames incl. 3 gap, last ordinal 124 at 2066 2/3 ms");
    Ok(())
}

#[test]
fn real_30000_over_1001_source_normalizes_to_29p_and_rejects_foreign_or_replaced_metadata(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("raw fractional source.mp4");
    write_source(&tools, &source, false, "30000/1001", 30_000, 80)?;
    let headers = tracks(&tools, &source)?;
    let raw_info = &headers["streams"][0];
    assert_eq!(raw_info["time_base"], "1/30000");
    assert_eq!(raw_info["avg_frame_rate"], "30000/1001");
    assert_eq!(number(&raw_info["nb_frames"])?, 80);
    let list = probe(
        &tools,
        &source,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts",
        ],
    )?;
    for (i, p) in list["frames"]
        .as_array()
        .context("missing physical NTSC source PTS")?
        .iter()
        .enumerate()
    {
        assert_eq!(number(&p["pts"])?, 1001 * i as i128);
    }
    assert!(tools.probe_baked_program(&source, 29).is_err());
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, 29);
    t.append_video(tools.probe(&source)?)?;
    t.trim_video(0, 333, 2407)?;
    let baked = dir.path().join("integer baked 29.mp4");
    render(&tools, &t, &baked)?;
    const N: u64 = 60;
    verify_program_header(&tools, &baked, 29, N)?;
    let seq = sequential(&tools, &baked, W as u32, H as u32)?;
    assert_eq!(seq.len(), N as usize * RGBA);
    let actual_ids: Vec<_> = (0..N).map(|p| code(at(&seq, p), false).1).collect();
    assert!(actual_ids.windows(2).all(|window| window[0] < window[1]));
    for (i, &id) in actual_ids.iter().enumerate() {
        // Source physical time is n*1001/30000 seconds. The legacy
        // normalizer should select within one original tick (its native
        // sampling bias is not the subject of the exact Program locator).
        let predicted = ((333.0 / 1000.0 + i as f64 / 29.0) * 30_000.0 / 1001.0).floor() as usize;
        assert!(
            id.abs_diff(predicted) <= 1,
            "wrong physical NTSC source for {i}: {id}/{predicted}"
        );
    }
    let (media, clock) = verified_clock(&tools, &baked, 29, N)?;
    for i in [0, 1, 2, 17, 28, 29, 30, 31, 57, 58, 59] {
        read_one(&tools, &media, clock, &seq, i)?;
    }
    assert!(tools
        .preview_baked_program_frame(&media, clock, N, W as u32, H as u32)
        .is_err());
    assert!(tools
        .preview_baked_program_frame(&media, clock, u64::MAX, W as u32, H as u32)
        .is_err());
    assert!(tools
        .preview_baked_program_frame(&media, clock, 0, u32::MAX, u32::MAX)
        .is_err());
    assert!(tools
        .preview_baked_program_frame(&media, clock, 0, 0, H as u32)
        .is_err());
    assert!(tools
        .preview_baked_program_frame(&media, ProgramClock::new(29, N - 1)?, 0, W as u32, H as u32)
        .is_err());
    assert!(tools
        .preview_baked_program_frame(&media, ProgramClock::new(24, N)?, 0, W as u32, H as u32)
        .is_err());
    assert!(tools.probe_baked_program(&baked, 24).is_err());
    for unsupported in [0, 241, u32::MAX] {
        assert!(tools.probe_baked_program(&baked, unsupported).is_err());
    }
    let mut foreign = media.clone();
    foreign.duration_ms += 1;
    assert!(tools
        .preview_baked_program_frame(&foreign, clock, 0, W as u32, H as u32)
        .is_err());
    foreign = media.clone();
    foreign.has_audio = !media.has_audio;
    assert!(tools
        .preview_baked_program_frame(&foreign, clock, 0, W as u32, H as u32)
        .is_err());

    let audio_only = dir.path().join("audio only.mp4");
    read_output(
        ff(&tools)
            .arg("-i")
            .arg(&baked)
            .args(["-map", "0:a:0", "-vn", "-c:a", "copy"])
            .arg(&audio_only),
    )?;
    assert!(tools.probe_baked_program(&audio_only, 29).is_err());
    let malformed = dir.path().join("malformed.mp4");
    fs::write(&malformed, b"not a baked picture stream")?;
    assert!(tools.probe_baked_program(&malformed, 29).is_err());
    assert!(tools
        .probe_baked_program(&dir.path().join("missing.mp4"), 29)
        .is_err());

    let shifted = dir.path().join("shifted nonzero origin.mp4");
    read_output(
        ff(&tools)
            .arg("-i")
            .arg(&baked)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-c:v",
                "copy",
                "-output_ts_offset",
                "0.500",
                "-video_track_timescale",
                "29",
            ])
            .arg(&shifted),
    )?;
    let shifted_track = tracks(&tools, &shifted)?;
    assert_eq!(shifted_track["streams"][0]["time_base"], "1/29");
    assert!(number(&shifted_track["streams"][0]["start_pts"])? > 0);
    assert!(tools.probe_baked_program(&shifted, 29).is_err());

    // A real differently sized replacement, not a byte-random file. The
    // directory entry was already trusted above via an exact old clock.
    let mut shorter = t.clone();
    shorter.trim_video(0, 333, 1407)?;
    let replacement = dir.path().join("shorter but valid 29p.mp4");
    render(&tools, &shorter, &replacement)?;
    let (_, fresh) = tools.probe_baked_program(&replacement, 29)?;
    assert_eq!(fresh.frames(), 31);
    fs::rename(&replacement, &baked)?;
    assert!(tools
        .preview_baked_program_frame(&media, clock, 0, W as u32, H as u32)
        .is_err());
    eprintln!(
        "real NTSC (30000/1001) → integer 29: 60 programme frames, source ID {}…{}, exact frame 59; rejects incompatible clock/metadata/nonzero start/replaced entry",
        actual_ids[0],actual_ids[59]
    );
    Ok(())
}
