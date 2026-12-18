//! Independent actual encoded Program audit. Decode the complete AAC waveform
//! once with ordinary FFmpeg, with no audio range filter or seek, then cut out
//! the rational half-open interval on the host. The oracle is post-AAC, not
//! the authored WAV; edit lists, priming and codec overshoot are real.
use anyhow::{ensure, Context, Result};
use kadrs::{
    audio_range::{AudioFrameRange, AudioLevels},
    compose::render,
    media::{command, MediaTools},
    model::{Clip, Media},
    program_audio_levels::measure_program_audio,
    program_clock::ProgramClock,
    timeline::{AudioClip, Timeline, TrackKind},
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
    time::Instant,
};

const HZ: usize = 48_000;
const WIDTH: u32 = 128;
const HEIGHT: u32 = 72;
const VIDEO: &str = "testsrc2=size=128x72:rate=120";
const NOTE: usize = 49_968; // Source trim of 41ms puts this on programme second 1.

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let output = cmd.output().with_context(|| format!("starting {cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}
fn ff(tools: &MediaTools) -> Command {
    let mut cmd = command(tools.ffmpeg());
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-filter_threads",
        "1",
    ]);
    cmd
}
fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let beside = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let binary = if beside.is_file() {
        &beside
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(command(binary)
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path))?)?)
}

fn number(value: &Value) -> Result<u64> {
    if let Some(value) = value.as_u64() {
        Ok(value)
    } else {
        Ok(value.as_str().context("missing FFprobe integer")?.parse()?)
    }
}

fn riff(path: &Path, n: usize, sample: impl Fn(usize) -> [f64; 2]) -> Result<()> {
    let bytes = u32::try_from(4 * n)?;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + bytes).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16_u32.to_le_bytes());
    data.extend(1_u16.to_le_bytes());
    data.extend(2_u16.to_le_bytes());
    data.extend((HZ as u32).to_le_bytes());
    data.extend((4 * HZ as u32).to_le_bytes());
    data.extend(4_u16.to_le_bytes());
    data.extend(16_u16.to_le_bytes());
    data.extend(b"data");
    data.extend(bytes.to_le_bytes());
    for i in 0..n {
        for val in sample(i) {
            assert!(val.is_finite() && val.abs() <= 1.0);
            data.extend(((val * 32_767.0).round() as i16).to_le_bytes());
        }
    }
    fs::write(path, data)?;
    Ok(())
}
fn sine(i: usize, freq: f64) -> f64 {
    (TAU * freq * i as f64 / HZ as f64).sin()
}
fn stimulus(tools: &MediaTools, dir: &Path) -> Result<[PathBuf; 3]> {
    let picture = dir.join("original-picture-and-alac.mp4");
    let source = dir.join("original-alac-input.wav");
    let bed = dir.join("audible-bed.wav");
    let muted = dir.join("muted-bed.wav");
    riff(&source, 3 * HZ, |i| {
        if i < 29_000 {
            return [0.0, 0.0];
        }
        let edge = (i.abs_diff(NOTE) < 6).then_some(match i % 4 {
            0 => [0.77, -0.5],
            1 => [-0.69, 0.31],
            2 => [0.51, 0.42],
            _ => [-0.84, -0.19],
        });
        edge.unwrap_or_else(|| {
            if i < NOTE {
                [0.19 * sine(i, 327.0), 0.41 * sine(i, 1311.0)]
            } else {
                [0.62 * sine(i, 971.0), -0.21 * sine(i, 211.0)]
            }
        })
    })?;
    riff(&bed, 2 * HZ, |i| {
        [0.17 * sine(i, 1531.0), 0.27 * sine(i, 671.0)]
    })?;
    // This would be plainly audible in the independently witnessed silent
    // opening if track mute or linked-source routing were accidentally lost.
    riff(&muted, 2 * HZ, |i| {
        [0.92 * sine(i, 3563.0), -0.92 * sine(i, 3571.0)]
    })?;
    run(ff(tools)
        .args(["-f", "lavfi", "-i", VIDEO, "-i"])
        .arg(source)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-frames:v",
            "360",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            "120",
            "-c:a",
            "alac",
            "-t",
            "3",
        ])
        .arg(&picture))?;
    Ok([picture, bed, muted])
}

fn project(tools: &MediaTools, paths: &[PathBuf; 3], fps: u32) -> Result<Timeline> {
    let mut timeline = Timeline::default();
    timeline.base.width = WIDTH;
    timeline.base.height = HEIGHT;
    timeline.base.fps = fps;
    let original = tools.probe(&paths[0])?;
    assert!(original.has_audio && original.duration_ms >= 2549);
    timeline.base.clips.push(Clip {
        id: 8,
        media: original,
        in_ms: 41,
        out_ms: 2549,
        blur_frames: 0,
        volume: 0.9,
    });
    let selected = tools
        .embedded_audio_stream_index(&paths[0])?
        .context("no ALAC input")?;
    let detached = timeline.detach_source_audio(8, selected, 0)?;
    timeline.update_detached_audio(detached, 41, 2549, 0, 0.78)?;
    let audible = 1;
    let silent = timeline.add_track(TrackKind::Audio, "QA muted".into())?;
    for (id, index, input, start, end, gain, lane) in [
        (101, 1, 187, 713, 1300, 0.73, audible),
        (102, 2, 133, 0, 1273, 1.0, silent),
    ] {
        let (path, source_duration_ms) = tools.probe_audio(&paths[index])?;
        timeline.audio.push(AudioClip {
            id,
            path,
            source_duration_ms,
            in_ms: input,
            out_ms: end,
            start_ms: start,
            gain,
            track: lane,
        });
    }
    timeline.set_track_enabled(TrackKind::Audio, silent, false)?;
    timeline.validate()?;
    Ok(timeline)
}

fn audio_stream(tools: &MediaTools, path: &Path) -> Result<Value> {
    let got = probe(tools, path, &["-select_streams", "a", "-show_streams"])?;
    let streams = got["streams"].as_array().context("no sound streams")?;
    assert_eq!(streams.len(), 1);
    Ok(streams[0].clone())
}
fn physical_audio(tools: &MediaTools, path: &Path, samples: u64) -> Result<Value> {
    let a = audio_stream(tools, path)?;
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["profile"], "LC");
    assert_eq!(number(&a["sample_rate"])?, 48_000);
    assert_eq!(number(&a["channels"])?, 2);
    assert_eq!(a["channel_layout"], "stereo");
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(number(&a["start_pts"])?, 0);
    assert_eq!(number(&a["duration_ts"])?, samples);
    Ok(a)
}
fn complete_pcm(tools: &MediaTools, path: &Path) -> Result<Vec<[f32; 2]>> {
    // No -ss, -t, atrim, -ac or -ar: native decoder's signed samples,
    // from the movie edit list until physical packet exhaustion.
    let bytes = run(ff(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?;
    assert_eq!(bytes.len() % 8, 0);
    let wave: Vec<_> = bytes
        .chunks_exact(8)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect();
    assert!(wave.iter().flatten().all(|v| v.is_finite()));
    Ok(wave)
}
fn packet_witness(tools: &MediaTools, path: &Path) -> Result<Value> {
    probe(tools, path, &[
        "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "packet=stream_index,pts,dts,duration,data_hash:packet_side_data=side_data_type,skip_samples,discard_padding",
    ])
}
type Oracle = [(f64, f64, u64); 2];
fn reference(pcm: &[[f32; 2]]) -> Oracle {
    std::array::from_fn(|ch| {
        let abs = || pcm.iter().map(|x| f64::from(x[ch]).abs());
        (
            abs().fold(0.0, f64::max),
            (abs().map(|x| x.powi(2)).sum::<f64>() / pcm.len() as f64).sqrt(),
            abs().filter(|x| *x >= 1.0).count() as u64,
        )
    })
}
fn compare(got: AudioLevels, range: AudioFrameRange, oracle: Oracle) {
    assert_eq!(got.range.start_frame(), range.start_frame());
    assert_eq!(got.range.end_frame(), range.end_frame());
    assert_eq!(got.range.start_sample(), range.start_sample());
    assert_eq!(got.range.end_sample(), range.end_sample());
    for (i, &(peak, rms, count)) in oracle.iter().enumerate() {
        let x = &got.channels[i];
        assert_eq!(x.sample_peak, peak, "signed-sample abs peak ch={i}");
        assert!(
            (x.rms - rms).abs() <= 2e-13,
            "RMS ch={i}: {} vs {rms}",
            x.rms
        );
        assert_eq!(x.full_scale_or_over, count, ">= 1.0 ch={i}");
    }
}
fn check(
    tools: &MediaTools,
    media: &Media,
    clock: ProgramClock,
    pcm: &[[f32; 2]],
    start: u64,
    end: u64,
) -> Result<Oracle> {
    // Deliberately do not use Program neighboring-frame/timecode or the
    // AudioFrameRange's own sample math to pick an independent slice.
    let lo = usize::try_from(start * HZ as u64 / u64::from(clock.fps()))?;
    let hi = usize::try_from(end * HZ as u64 / u64::from(clock.fps()))?;
    let range = AudioFrameRange::new(clock, start, end)?;
    assert_eq!(range.start_sample(), lo as u64);
    assert_eq!(range.end_sample(), hi as u64);
    assert_eq!(hi - lo, (end - start) as usize * HZ / clock.fps() as usize);
    let oracle = reference(&pcm[lo..hi]);
    compare(
        measure_program_audio(tools, media, clock, range, &AtomicBool::new(false))?,
        range,
        oracle,
    );
    Ok(oracle)
}

#[test]
fn actual_program_mix_has_exact_half_open_rational_pcm_and_preserves_every_original() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let paths = stimulus(&tools, dir.path())?;
    let original: Vec<_> = paths.iter().map(fs::read).collect::<std::io::Result<_>>()?;
    for (fps, frames) in [(24, 60), (30, 75), (60, 150), (120, 301)] {
        let started = Instant::now();
        let authored = project(&tools, &paths, fps)?;
        let saved = dir.path().join(format!("project-{fps}.kadrs"));
        authored.save(&saved)?;
        let on_disk = fs::read(&saved)?;
        let snapshot = serde_json::to_vec(&authored)?;
        let baked = dir.path().join(format!("program-{fps}.mp4"));
        // Same preset and compositor as the actual non-proxy Program bake.
        render(&tools, &authored, &baked, |_| {})?;
        let whole = fs::read(&baked)?;
        let (media, clock) = tools.probe_baked_program(&baked, fps)?;
        assert_eq!(clock.frames(), frames);
        let step = HZ as u64 / u64::from(fps);
        let authored_end = frames * step;
        assert_ne!(authored_end % 1024, 0);
        let header = physical_audio(&tools, &baked, authored_end)?;
        let pcm = complete_pcm(&tools, &baked)?;
        let padding = pcm.len() as u64 - authored_end;
        assert!(
            (1..1024).contains(&padding),
            "expected real hidden AAC tail"
        );
        let packets = packet_witness(&tools, &baked)?;
        let first = packets["packets"]
            .as_array()
            .context("missing MP4 packets")?
            .iter()
            .find(|p| p["stream_index"] == header["index"])
            .context("missing AAC packet")?;
        assert_eq!(first["pts"], -1024);
        assert_eq!(first["side_data_list"][0]["skip_samples"], 1024);
        let silence = check(&tools, &media, clock, &pcm, 0, u64::from(fps / 4))?;
        assert_eq!(silence, [(0., 0., 0); 2]);
        let k = u64::from(fps);
        let left_edge = check(&tools, &media, clock, &pcm, k - 1, k)?;
        let right_edge = check(&tools, &media, clock, &pcm, k, k + 1)?;
        assert_ne!(
            left_edge, right_edge,
            "L/R magnitudes should change across the exact cut"
        );
        let w = HZ / fps as usize;
        assert!(
            (left_edge[0].1 - reference(&pcm[HZ - w + 1..HZ + 1])[0].1).abs() > 1e-8,
            "fixture must detect one off-by-one sample near the source split"
        );
        let both = check(&tools, &media, clock, &pcm, k - 1, k + 1)?;
        assert_ne!(both[0], both[1], "the AAC channels really differ");
        let tail = check(&tools, &media, clock, &pcm, frames - 1, frames)?;
        assert!(
            tail.iter().all(|x| x.0 > 0.10),
            "end of the Program contains real sound"
        );
        let all = check(&tools, &media, clock, &pcm, 0, frames)?;
        assert_eq!(serde_json::to_vec(&authored)?, snapshot);
        assert_eq!(fs::read(&saved)?, on_disk);
        assert_eq!(Timeline::load(&saved)?, authored);
        assert_eq!(
            fs::read(&baked)?,
            whole,
            "the inspector wrote the Program video"
        );

        // A physically new ordinary export must remain byte-identical,
        // which also implies frame/image, PTS and AAC/PCM equivalence.
        let after = dir.path().join(format!("after-{fps}.mp4"));
        render(&tools, &authored, &after, |_| {})?;
        assert_eq!(fs::read(&after)?, whole);
        assert_eq!(packet_witness(&tools, &after)?, packets);
        assert_eq!(complete_pcm(&tools, &after)?, pcm);
        eprintln!(
            "compose {fps} fps / {frames} frames: step={step}, valid={authored_end}, physical={} (pad={padding}); audio pts −1024 and priming skip 1024; silence={silence:?}; [1s−1f,1s)={left_edge:?}; [1s,1s+1f)={right_edge:?}; EOF={tail:?}; entire={all:?}; independent export {} bytes exact; case {}ms",
            pcm.len(), whole.len(), started.elapsed().as_millis()
        );
    }
    for (path, bytes) in paths.iter().zip(original) {
        assert_eq!(fs::read(path)?, bytes);
    }
    Ok(())
}

fn mux(
    tools: &MediaTools,
    video: &Path,
    sound: &Path,
    out: &Path,
    pts_delay: Option<&str>,
    two_streams: bool,
    encoder: &[&str],
) -> Result<()> {
    let mut c = ff(tools);
    c.arg("-i").arg(video);
    if let Some(delay) = pts_delay {
        c.args(["-itsoffset", delay]);
    }
    c.arg("-i")
        .arg(sound)
        .args(["-map", "0:v:0", "-map", "1:a:0"]);
    if two_streams {
        c.args(["-map", "1:a:0"]);
    }
    run(c
        .args([
            "-c:v",
            "copy",
            "-video_track_timescale",
            "60",
            "-movie_timescale",
            "48000",
        ])
        .args(encoder)
        .args(["-movflags", "+faststart"])
        .arg(out))?;
    Ok(())
}

#[test]
fn genuine_aac_lc_bit_rate_variants_preserve_finite_decoded_overshoot_in_each_channel() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let w = dir.path().join("square-stress.wav");
    let pure = dir.path().join("picture.mp4");
    // Authored PCM is strictly below full scale. At low AAC bit rate,
    // real decoder ringing considerably exceeds 1 on both channels.
    riff(&w, 120_000, |i| {
        [
            if (12_000..49_920).contains(&i) {
                0.985 * sine(i, 440.0).signum()
            } else {
                0.
            },
            if (34_800..78_720).contains(&i) {
                0.95 * sine(i, 911.0).signum()
            } else {
                0.
            },
        ]
    })?;
    run(ff(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=60",
            "-frames:v",
            "150",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-video_track_timescale",
            "60",
        ])
        .arg(&pure))?;
    let mut levels = Vec::new();
    for kbps in ["64k", "320k"] {
        let p = dir.path().join(format!("real-{kbps}.mp4"));
        mux(
            &tools,
            &pure,
            &w,
            &p,
            None,
            false,
            &["-c:a", "aac", "-b:a", kbps],
        )?;
        let (m, clock) = tools.probe_baked_program(&p, 60)?;
        let a = physical_audio(&tools, &p, 120_000)?;
        let pcm = complete_pcm(&tools, &p)?;
        assert!(pcm.iter().flatten().any(|&v| v < -1.0));
        let full = check(&tools, &m, clock, &pcm, 0, 150)?;
        if kbps == "64k" {
            assert!(full.iter().all(|x| x.0 > 1.10 && x.2 > 500));
        }
        let left_only = check(&tools, &m, clock, &pcm, 19, 41)?;
        assert!(left_only[0].0 > 1.0 && left_only[1].0 == 0.0);
        eprintln!("genuine AAC LC target={kbps} reported={} bps: L/R full={full:?}, separated early={left_only:?}", a["bit_rate"]);
        levels.push(full);
    }
    assert_ne!(levels[0], levels[1]);
    Ok(())
}

#[test]
fn actual_wrong_audio_clocks_profiles_removed_and_incomplete_aac_refuse_without_result(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let paths = stimulus(&tools, dir.path())?;
    let t = project(&tools, &paths, 60)?;
    let good = dir.path().join("healthy.mp4");
    render(&tools, &t, &good, |_| {})?;
    let original = fs::read(&good)?;
    let (m, clock) = tools.probe_baked_program(&good, 60)?;
    assert_eq!(clock.frames(), 150);
    let range = AudioFrameRange::new(clock, 119, 150)?;
    assert!(measure_program_audio(&tools, &m, clock, range, &AtomicBool::new(true)).is_err());
    let wrong = ProgramClock::new(60, 151)?;
    assert!(measure_program_audio(
        &tools,
        &m,
        wrong,
        AudioFrameRange::new(wrong, 119, 150)?,
        &AtomicBool::new(false)
    )
    .is_err());
    let wrong_grid = AudioFrameRange::new(ProgramClock::new(120, 300)?, 119, 150)?;
    assert!(measure_program_audio(&tools, &m, clock, wrong_grid, &AtomicBool::new(false)).is_err());
    let fake_fps = ProgramClock::new(29, 150)?;
    assert!(AudioFrameRange::new(fake_fps, 0, 1).is_err());
    assert!(AudioFrameRange::new(clock, 150, 150).is_err());
    assert!(AudioFrameRange::new(clock, 149, 151).is_err());
    assert!(AudioFrameRange::new(ProgramClock::new(60, 60 * 1000)?, 0, 60 * 120 + 1).is_err());
    assert!(
        AudioFrameRange::new(ProgramClock::new(60, 60 * 1000)?, 60 * 900, 60 * 900 + 1).is_err()
    );

    let exact = dir.path().join("normal.wav");
    let short = dir.path().join("only-2s.wav");
    let long = dir.path().join("unexpected-audio-after-video.wav");
    for (p, n) in [(&exact, 120_000), (&short, 96_000), (&long, 133_200)] {
        riff(p, n, |i| [0.34 * sine(i, 333.0), 0.41 * sine(i, 641.0)])?;
    }
    for (name, wav, delay, two, encoder) in [
        ("alac", exact.as_path(), None, false, &["-c:a", "alac"][..]),
        (
            "44100",
            exact.as_path(),
            None,
            false,
            &["-c:a", "aac", "-ar", "44100"],
        ),
        (
            "mono",
            exact.as_path(),
            None,
            false,
            &["-c:a", "aac", "-ac", "1"],
        ),
        (
            "origin",
            exact.as_path(),
            Some("0.125"),
            false,
            &["-c:a", "aac"],
        ),
        ("short", short.as_path(), None, false, &["-c:a", "aac"]),
        ("long", long.as_path(), None, false, &["-c:a", "aac"]),
        ("two", exact.as_path(), None, true, &["-c:a", "aac"]),
    ] {
        let p = dir.path().join(format!("{name}.mp4"));
        mux(&tools, &good, wav, &p, delay, two, encoder)?;
        let bytes = fs::read(&p)?;
        let got = probe(&tools, &p, &["-select_streams", "a", "-show_streams"])?;
        let streams = got["streams"].as_array().context("no fixture stream")?;
        let a = &streams[0];
        match name {
            "alac" => assert_eq!(a["codec_name"], "alac"),
            "44100" => assert_eq!(number(&a["sample_rate"])?, 44_100),
            "mono" => assert_eq!(number(&a["channels"])?, 1),
            "origin" => assert!(number(&a["start_pts"])? > 0),
            "short" => assert_eq!(number(&a["duration_ts"])?, 96_000),
            "long" => assert_eq!(number(&a["duration_ts"])?, 133_200),
            "two" => assert_eq!(streams.len(), 2),
            _ => unreachable!(),
        }
        let (bad, actual) = tools.probe_baked_program(&p, 60)?;
        assert_eq!(actual, clock, "the negative has the same valid video clock");
        // Even a small earlier selection wholly within the short track
        // does not turn an inconsistent Program bake into a measurement.
        let first_window = AudioFrameRange::new(clock, 0, 24)?;
        let error =
            measure_program_audio(&tools, &bad, clock, first_window, &AtomicBool::new(false))
                .expect_err("incompatible Program audio unexpectedly accepted");
        assert_eq!(fs::read(&p)?, bytes);
        eprintln!(
            "refused {name}, actual {} / {} / {}ch / start {} / samples {}: {error:#}",
            a["codec_name"], a["sample_rate"], a["channels"], a["start_pts"], a["duration_ts"]
        );
    }

    let none = dir.path().join("without-audio.mp4");
    run(ff(&tools)
        .arg("-i")
        .arg(&good)
        .args([
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-video_track_timescale",
            "60",
            "-movflags",
            "+faststart",
        ])
        .arg(&none))?;
    let (no_audio, v) = tools.probe_baked_program(&none, 60)?;
    assert_eq!(v, clock);
    assert!(!no_audio.has_audio);
    assert!(
        measure_program_audio(&tools, &no_audio, clock, range, &AtomicBool::new(false)).is_err()
    );

    let cut = dir.path().join("truncated-but-valid-moov.mp4");
    // Faststart leaves its complete app-written moov before mdat. Inspect
    // the still-perfect timing header before requiring real decoder failure.
    let removed = original.len() / 4;
    fs::write(&cut, &original[..original.len() - removed])?;
    let (truncated, announced) = tools.probe_baked_program(&cut, 60)?;
    assert_eq!(announced, clock);
    physical_audio(&tools, &cut, 120_000)?;
    let error = measure_program_audio(&tools, &truncated, clock, range, &AtomicBool::new(false))
        .expect_err("truncated packet payload cannot yield a partial statistic");
    eprintln!("truncated faststart by {removed} bytes and intact header: {error:#}");

    let gone = dir.path().join("deleted-after-proof.mp4");
    fs::write(&gone, &original)?;
    let (vanished, _) = tools.probe_baked_program(&gone, 60)?;
    fs::remove_file(&gone)?;
    assert!(
        measure_program_audio(&tools, &vanished, clock, range, &AtomicBool::new(false)).is_err()
    );

    let changed = dir.path().join("rewritten-after-proof.mp4");
    fs::write(&changed, &original)?;
    let (prior, _) = tools.probe_baked_program(&changed, 60)?;
    fs::write(&changed, &original[..original.len() - removed])?;
    assert!(measure_program_audio(&tools, &prior, clock, range, &AtomicBool::new(false)).is_err());
    assert_eq!(fs::read(&good)?, original);
    Ok(())
}
