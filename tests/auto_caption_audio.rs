use anyhow::{ensure, Result};
use kadrs::auto_caption::{Language, Request};
use kadrs::auto_caption_audio::{decode_selected_audio, MAX_CAPTION_PCM_SAMPLES};
use kadrs::media::{command, MediaTools};
use kadrs::timeline::{AudioClip, Timeline};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const PLACED: u64 = 1739;
const TRIMMED: u64 = 1307;
const FROM_PROG: u64 = 3279;
const LEN_MS: u64 = 293;
const FIRST: usize = 2847 * 16;
const COUNT: usize = 293 * 16;

fn private_dir() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt};
        builder.permissions(Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

fn waveform(rate: u32, length: u32, channels: u16) -> Vec<i16> {
    let mut result = Vec::new();
    for n in 0..length {
        let t = f64::from(n) / f64::from(rate);
        let x = std::f64::consts::TAU * (337.0 * t + 6.0 * t * t);
        let tone = x.sin() * 5_000.0 + (3.0 * x).sin() * 800.0;
        let pulse = if (2.861..2.883).contains(&t) || (3.101..3.119).contains(&t) {
            7_000.0
        } else {
            0.0
        };
        result.push((tone + pulse) as i16);
        if channels == 2 {
            result.push((tone * 0.6 - pulse * 0.5) as i16);
        }
    }
    result
}

fn write_pcm(path: &Path, rate: u32, channels: u16, samples: &[i16]) -> Result<()> {
    let size = u32::try_from(samples.len() * 2)?;
    let mut data = Vec::new();
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(size + 36).to_le_bytes());
    data.extend_from_slice(b"WAVEfmt ");
    data.extend_from_slice(&16_u32.to_le_bytes());
    data.extend_from_slice(&1_u16.to_le_bytes());
    data.extend_from_slice(&channels.to_le_bytes());
    data.extend_from_slice(&rate.to_le_bytes());
    data.extend_from_slice(&(rate * 2 * u32::from(channels)).to_le_bytes());
    data.extend_from_slice(&(2 * channels).to_le_bytes());
    data.extend_from_slice(&16_u16.to_le_bytes());
    data.extend_from_slice(b"data");
    data.extend_from_slice(&size.to_le_bytes());
    for x in samples {
        data.extend_from_slice(&x.to_le_bytes());
    }
    fs::write(path, data)?;
    Ok(())
}

fn authored(path: &Path, reported: u64, input: u64, start: u64) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.audio.push(AudioClip {
        id: 1,
        path: path.to_path_buf(),
        source_duration_ms: reported,
        in_ms: input,
        out_ms: reported,
        start_ms: start,
        gain: 0.19,
        track: 0,
    });
    t.validate()?;
    Ok(t)
}

fn request(t: &Timeline) -> Result<Request> {
    Request::from_timeline(t, 1, FROM_PROG, FROM_PROG + LEN_MS, Language::Ru)
}

fn payload(path: &Path, count: usize) -> Result<Vec<u8>> {
    let bytes = fs::read(path)?;
    assert_eq!(bytes.len(), 44 + count * 2);
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(
        u32::from_le_bytes(bytes[4..8].try_into()?) as usize,
        bytes.len() - 8
    );
    assert_eq!(&bytes[8..16], b"WAVEfmt ");
    assert_eq!(&bytes[20..24], &[1, 0, 1, 0]);
    assert_eq!(u32::from_le_bytes(bytes[24..28].try_into()?), 16_000);
    assert_eq!(u32::from_le_bytes(bytes[28..32].try_into()?), 32_000);
    assert_eq!(&bytes[32..36], &[2, 0, 16, 0]);
    assert_eq!(&bytes[36..40], b"data");
    assert_eq!(
        u32::from_le_bytes(bytes[40..44].try_into()?) as usize,
        count * 2
    );
    Ok(bytes[44..].to_vec())
}

#[test]
fn exact_nonzero_sample_window_uses_original_not_authored_gain_or_mix() -> Result<()> {
    let d = private_dir()?;
    let input = d.path().join("Источник #1.wav");
    let samples = waveform(16_000, 80_000, 1);
    write_pcm(&input, 16_000, 1, &samples)?;
    let t = authored(&input, 5_000, TRIMMED, PLACED)?;
    let before = t.clone();
    let before_bytes = fs::read(&input)?;
    let job = private_dir()?;
    let output = job.path().join("selected-audio.wav");
    let req = request(&t)?;
    assert_eq!(req.source_from_ms(), 2847);
    assert_eq!(req.expected_samples(), COUNT as u64);
    decode_selected_audio(&req, &output, &AtomicBool::new(false))?;
    let bytes = payload(&output, COUNT)?;
    let actual: Vec<_> = bytes
        .chunks_exact(2)
        .map(|p| i16::from_le_bytes([p[0], p[1]]))
        .collect();
    let expected = &samples[FIRST..FIRST + COUNT];
    assert!(
        actual == expected,
        "first sample mismatch {:?}",
        actual.iter().zip(expected).position(|(a, b)| a != b)
    );
    assert_eq!(t, before);
    assert_eq!(fs::read(&input)?, before_bytes);
    assert_eq!(fs::read_dir(job.path())?.count(), 1);
    Ok(())
}

#[test]
fn wav_and_flac_resampling_seek_match_zero_origin_reference_bit_for_bit() -> Result<()> {
    let tools = MediaTools::discover()?;
    for (rate, channels, flac) in [(48_000, 2, false), (44_100, 1, false), (44_100, 1, true)] {
        let d = private_dir()?;
        let wav = d.path().join("Source.wav");
        write_pcm(&wav, rate, channels, &waveform(rate, rate * 5, channels))?;
        let input = if flac {
            let path = d.path().join("Source.flac");
            let encode = command(tools.ffmpeg())
                .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
                .arg(&wav)
                .args(["-c:a", "flac"])
                .arg(&path)
                .output()?;
            ensure!(
                encode.status.success(),
                "{}",
                String::from_utf8_lossy(&encode.stderr)
            );
            path
        } else {
            wav
        };
        // Full *short synthetic fixture*, zero-origin, no seek or trim.
        let reference = command(tools.ffmpeg())
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
            .arg(&input)
            .args([
                "-af",
                "aresample=16000:async=0,aformat=sample_fmts=s16:channel_layouts=mono",
                "-f",
                "s16le",
                "-c:a",
                "pcm_s16le",
                "pipe:1",
            ])
            .output()?;
        ensure!(
            reference.status.success(),
            "{}",
            String::from_utf8_lossy(&reference.stderr)
        );
        let expected = &reference.stdout[2 * FIRST..2 * (FIRST + COUNT)];
        let job = private_dir()?;
        let output = job.path().join("selected-audio.wav");
        let req = request(&authored(&input, 5_000, TRIMMED, PLACED)?)?;
        decode_selected_audio(&req, &output, &AtomicBool::new(false))?;
        let actual = payload(&output, COUNT)?;
        assert!(
            actual.as_slice() == expected,
            "{rate} Hz/{channels}ch/FLAC={flac}: first byte mismatch {:?}",
            actual.iter().zip(expected).position(|(a, b)| a != b)
        );
    }
    Ok(())
}

#[test]
fn cancel_or_missing_source_does_not_publish_and_destination_is_never_replaced() -> Result<()> {
    let d = private_dir()?;
    let input = d.path().join("Source.wav");
    write_pcm(&input, 16_000, 1, &waveform(16_000, 80_000, 1))?;
    let req = request(&authored(&input, 5_000, TRIMMED, PLACED)?)?;
    let job = private_dir()?;
    let wave = job.path().join("selected-audio.wav");
    assert!(decode_selected_audio(&req, &wave, &AtomicBool::new(true)).is_err());
    assert_eq!(fs::read_dir(job.path())?.count(), 0);
    fs::write(&wave, b"existing sentinel")?;
    assert!(decode_selected_audio(&req, &wave, &AtomicBool::new(false)).is_err());
    assert_eq!(fs::read(&wave)?, b"existing sentinel");
    fs::remove_file(&wave)?;
    #[cfg(unix)]
    {
        let absent = d.path().join("Absent");
        std::os::unix::fs::symlink(&absent, &wave)?;
        assert!(decode_selected_audio(&req, &wave, &AtomicBool::new(false)).is_err());
        assert_eq!(fs::read_link(&wave)?, absent);
        assert!(!absent.exists());
        fs::remove_file(&wave)?;
    }
    fs::remove_file(&input)?;
    assert!(decode_selected_audio(&req, &wave, &AtomicBool::new(false)).is_err());
    assert_eq!(fs::read_dir(job.path())?.count(), 0);
    Ok(())
}

#[test]
fn actually_short_or_truncated_wav_never_gets_a_silent_tail() -> Result<()> {
    let d = private_dir()?;
    let input = d.path().join("Source.wav");
    let job = private_dir()?;
    let output = job.path().join("selected-audio.wav");
    write_pcm(&input, 16_000, 1, &waveform(16_000, 48_000, 1))?;
    let req = request(&authored(&input, 5_000, TRIMMED, PLACED)?)?;
    assert!(decode_selected_audio(&req, &output, &AtomicBool::new(false)).is_err());
    assert_eq!(fs::read_dir(job.path())?.count(), 0);
    write_pcm(&input, 16_000, 1, &waveform(16_000, 80_000, 1))?;
    fs::OpenOptions::new()
        .write(true)
        .open(&input)?
        .set_len(44 + 48_000 * 2)?;
    let req = request(&authored(&input, 5_000, TRIMMED, PLACED)?)?;
    assert!(decode_selected_audio(&req, &output, &AtomicBool::new(false)).is_err());
    assert_eq!(fs::read_dir(job.path())?.count(), 0);
    Ok(())
}

#[test]
fn thirty_seconds_admit_exact_bounded_payload() -> Result<()> {
    let d = private_dir()?;
    let input = d.path().join("30s.wav");
    write_pcm(
        &input,
        16_000,
        1,
        &vec![123; MAX_CAPTION_PCM_SAMPLES as usize],
    )?;
    let t = authored(&input, 30_000, 0, 200)?;
    assert!(Request::from_timeline(&t, 1, 200, 30_201, Language::En).is_err());
    let req = Request::from_timeline(&t, 1, 200, 30_200, Language::En)?;
    let job = private_dir()?;
    let output = job.path().join("selected-audio.wav");
    decode_selected_audio(&req, &output, &AtomicBool::new(false))?;
    let bytes = payload(&output, 480_000)?;
    assert!(bytes.chunks_exact(2).all(|p| p == 123_i16.to_le_bytes()));
    Ok(())
}

#[test]
fn discontinuous_zero_origin_flac_with_intact_duration_is_refused() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = private_dir()?;
    let wav = dir.path().join("Source.wav");
    let original = dir.path().join("Original.flac");
    let gapped = dir.path().join("Packet gap.flac");
    write_pcm(&wav, 48_000, 1, &waveform(48_000, 240_000, 1))?;
    let encode = command(tools.ffmpeg())
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
        .arg(&wav)
        .args(["-c:a", "flac"])
        .arg(&original)
        .output()?;
    ensure!(
        encode.status.success(),
        "{}",
        String::from_utf8_lossy(&encode.stderr)
    );
    // Keep FLAC's original frame numbers but remove whole packets whose
    // starts fall within the middle of the requested source range.
    let drop = command(tools.ffmpeg())
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
        .arg(&original)
        .args([
            "-c:a",
            "copy",
            "-bsf:a",
            "noise=drop='gte(pts,138000)*lt(pts,147000)'",
        ])
        .arg(&gapped)
        .output()?;
    ensure!(
        drop.status.success(),
        "{}",
        String::from_utf8_lossy(&drop.stderr)
    );
    let intact = request(&authored(&original, 5_000, TRIMMED, PLACED)?)?;
    let missing = request(&authored(&gapped, 5_000, TRIMMED, PLACED)?)?;
    let job = private_dir()?;
    let output = job.path().join("selected-audio.wav");
    decode_selected_audio(&intact, &output, &AtomicBool::new(false))?;
    payload(&output, COUNT)?;
    fs::remove_file(&output)?;
    let error = decode_selected_audio(&missing, &output, &AtomicBool::new(false)).unwrap_err();
    let error = format!("{error:#}");
    assert!(
        error.contains("не покрыл весь выбранный диапазон") || error.contains("разрыв"),
        "{error}"
    );
    assert_eq!(fs::read_dir(job.path())?.count(), 0);
    Ok(())
}
