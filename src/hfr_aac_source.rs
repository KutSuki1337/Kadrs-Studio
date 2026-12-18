//! Strict source AAC admission for exact HFR lower-pitch playback.
//! This does not tune or render audio, reconstruct pre-encode PCM, or
//! accept AAC in general. It audits only one QuickTime priming dialect.

use crate::{
    catalog_assets::Sha256,
    hfr_aac_clock::{
        prove_aac_packet_clock, AacPacket, AacSkip, AAC_BLOCK_SAMPLES, MAX_AAC_SOURCE_PACKETS,
    },
    hfr_pitch_audio_source::{remaining, HfrPitchAudioSourceProof, MOV},
    high_rate_source::HighRateSource,
    media::{checked_output_with_cancel, command, wait_bounded_with_cancel, MediaTools},
    model::Media,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    process::Stdio,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

#[path = "hfr_aac_atoms.rs"]
mod atoms;

const HEADER_BYTES: usize = 32 * 1024;
const PACKET_BYTES: usize = 768 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_LINE_BYTES: usize = 4096;
const MAX_CLOCK_BYTES: usize = 1024 * 1024;
const CLOCK_LABEL: &[u8] = b"[ashowinfo@kadrs_aac_pcm ";
const STEREO_F32_BYTES: u64 = 8;

/// Prove the AAC logical Source [0,N) window and decoder padding on the
/// exact original previously observed at 144/240 FPS. Render must trim
/// at `receipt.samples()` on the presented selected stream before reproportioning.
pub fn prove_hfr_pitch_aac_source(
    tools: &MediaTools,
    media: &Media,
    video: &HighRateSource,
    cancel: &AtomicBool,
) -> Result<HfrPitchAudioSourceProof> {
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    remaining(deadline, cancel)?;
    let witness = HfrPitchAudioSourceProof::begin_aac(media, video)?;
    let mut probe = command(tools.ffprobe());
    probe.args(["-hide_banner", "-v", "error"])
        .args(MOV)
        .args([
            "-ignore_editlist", "0", "-show_entries",
            "stream=index,id,codec_type,codec_name,codec_tag_string,profile,sample_fmt,channels,channel_layout,sample_rate,time_base,start_pts,duration_ts:format=format_name:format_tags=major_brand",
            "-of", "json", "-i",
        ]).arg(witness.source_path());
    let report = checked_output_with_cancel(
        probe,
        "FFprobe: заголовок AAC HFR",
        HEADER_BYTES,
        remaining(deadline, cancel)?.min(PROBE_TIMEOUT),
        Some(cancel),
    )?;
    let (video_id, audio_id) = check_header(
        &report,
        video.video_stream(),
        witness.stream(),
        witness.samples(),
    )?;
    witness.revalidate()?;
    let file = witness.aac_file();
    let audit = atoms::audit(
        file,
        file.metadata()?.len(),
        video_id,
        audio_id,
        witness.samples(),
        || remaining(deadline, cancel).map(|_| ()),
    )?;
    witness.revalidate()?;

    let (shown, positions) = packets(tools, &witness, &audit, false, deadline, cancel)?;
    witness.revalidate()?;
    let (raw, raw_positions) = packets(tools, &witness, &audit, true, deadline, cancel)?;
    ensure!(
        positions == raw_positions,
        "AAC HFR: edit list меняет физические пакеты mdat"
    );
    let window = prove_aac_packet_clock(witness.samples(), &shown, &raw)?;
    witness.revalidate()?;
    let presented_audio_hash = inspect_pcm(
        tools,
        &witness,
        false,
        window.presented_decoded_samples,
        0,
        deadline,
        cancel,
    )?;
    witness.revalidate()?;
    let raw_audio_hash = inspect_pcm(
        tools,
        &witness,
        true,
        window.physical_decoded_samples,
        window.priming,
        deadline,
        cancel,
    )?;
    ensure!(
        presented_audio_hash == raw_audio_hash,
        "Фактическое декодирование AAC HFR после priming не совпадает с представленным PCM"
    );
    remaining(deadline, cancel)?;
    witness.revalidate_for(media, video)?;
    Ok(witness.finish_aac(window.padding))
}

fn unsigned(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let s = value.as_str()?;
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    })
}

fn signed(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        let s = value.as_str()?;
        s.strip_prefix('-')
            .unwrap_or(s)
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    })
}

fn small(value: &Value) -> Option<u32> {
    unsigned(value).and_then(|n| u32::try_from(n).ok())
}

fn track_id(value: &Value) -> Option<u32> {
    if let Some(hex) = value.as_str().and_then(|s| s.strip_prefix("0x")) {
        if (1..=8).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return u32::from_str_radix(hex, 16).ok().filter(|&id| id != 0);
        }
        return None;
    }
    small(value).filter(|&id| id != 0)
}

fn check_header(
    bytes: &[u8],
    video_index: u32,
    audio_index: u32,
    logical: u64,
) -> Result<(u32, u32)> {
    let value: Value = serde_json::from_slice(bytes).context("Неверный заголовок QuickTime AAC")?;
    ensure!(
        value["format"]["format_name"]
            .as_str()
            .is_some_and(|f| f.split(',').any(|n| n == "mov"))
            && value["format"]["tags"]["major_brand"].as_str() == Some("qt  "),
        "Для AAC HFR требуется настоящий QuickTime MOV (ftyp qt)"
    );
    let streams = value["streams"]
        .as_array()
        .context("В QuickTime нет таблицы дорожек AAC")?;
    ensure!(
        streams.len() == 2 && video_index != audio_index,
        "Для AAC HFR нужны одно видео и одна звуковая дорожка"
    );
    let video = streams
        .iter()
        .find(|s| {
            small(&s["index"]) == Some(video_index)
                && s["codec_type"].as_str() == Some("video")
                && s["codec_name"].as_str() == Some("h264")
        })
        .context("Не найден подтверждённый поток H.264 HFR")?;
    let audio = streams
        .iter()
        .find(|s| {
            small(&s["index"]) == Some(audio_index) && s["codec_type"].as_str() == Some("audio")
        })
        .context("Не найден выбранный звук AAC HFR")?;
    ensure!(
        audio["codec_name"].as_str() == Some("aac")
            && audio["codec_tag_string"].as_str() == Some("mp4a")
            && audio["profile"].as_str() == Some("LC")
            && audio["sample_fmt"].as_str() == Some("fltp")
            && small(&audio["sample_rate"]) == Some(48_000)
            && small(&audio["channels"]) == Some(2)
            && audio["channel_layout"].as_str() == Some("stereo"),
        "Звуку HFR AAC требуется один AAC-LC mp4a, стерео 48 кГц"
    );
    ensure!(
        audio["time_base"].as_str() == Some("1/48000")
            && unsigned(&audio["start_pts"]) == Some(0)
            && unsigned(&audio["duration_ts"]) == Some(logical),
        "Дорожка HFR AAC не имеет точного нулевого такта и длины {logical} стереосэмплов"
    );
    let a = track_id(&audio["id"]).context("Нет физического ID дорожки AAC")?;
    let v = track_id(&video["id"]).context("Нет физического ID дорожки H.264")?;
    ensure!(
        a != v,
        "Видео H.264 и звук AAC получили одинаковый QuickTime ID"
    );
    Ok((v, a))
}

fn parse_hash(value: &Value) -> Option<[u8; 32]> {
    let hex = value.as_str()?.strip_prefix("SHA256:")?.as_bytes();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0; 32];
    let digit = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
    for (pair, target) in hex.chunks_exact(2).zip(out.iter_mut()) {
        *target = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(out)
}

fn parse_skip(packet: &Value) -> Result<Option<AacSkip>> {
    let Some(field) = packet.get("side_data_list") else {
        return Ok(None);
    };
    let list = field
        .as_array()
        .context("Неизвестные side data пакета AAC")?;
    ensure!(
        list.len() == 1 && list[0]["side_data_type"].as_str() == Some("Skip Samples"),
        "Неизвестные или повторные side data пакета AAC"
    );
    let element = &list[0];
    let byte = |key: &str| small(&element[key]).and_then(|n| u8::try_from(n).ok());
    let record = AacSkip {
        leading: small(&element["skip_samples"]).context("Неизвестный priming AAC")?,
        discard: small(&element["discard_padding"]).context("Неизвестный discard AAC")?,
        reason_skip: byte("skip_reason").context("Неизвестная причина priming AAC")?,
        reason_discard: byte("discard_reason").context("Неизвестная причина discard AAC")?,
    };
    Ok(Some(record))
}

fn packets(
    tools: &MediaTools,
    witness: &HfrPitchAudioSourceProof,
    audit: &atoms::AtomProof,
    raw: bool,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(Vec<AacPacket>, Vec<u64>)> {
    let mut process = command(tools.ffprobe());
    process.args(["-hide_banner", "-v", "error"])
        .args(MOV)
        .args([
            "-ignore_editlist", if raw { "1" } else { "0" },
            "-select_streams", &witness.stream().to_string(),
            "-show_packets", "-show_data_hash", "sha256", "-show_entries",
            "packet=stream_index,pts,dts,duration,size,pos,data_hash:packet_side_data=side_data_type,skip_samples,discard_padding,skip_reason,discard_reason",
            "-of", "json", "-i",
        ]).arg(witness.source_path());
    let report = checked_output_with_cancel(
        process,
        "FFprobe: карта пакетов AAC HFR",
        PACKET_BYTES,
        remaining(deadline, cancel)?.min(PROBE_TIMEOUT),
        Some(cancel),
    )?;
    parse_packets(&report, witness.stream(), |pos, count| {
        audit.contains_packet(pos, count)
    })
}

fn parse_packets(
    bytes: &[u8],
    audio_index: u32,
    mut contains: impl FnMut(u64, u32) -> bool,
) -> Result<(Vec<AacPacket>, Vec<u64>)> {
    let value: Value = serde_json::from_slice(bytes).context("Неверный отчёт пакетов AAC")?;
    let list = value["packets"]
        .as_array()
        .context("FFprobe не вернул пакеты AAC")?;
    ensure!(
        (1..=MAX_AAC_SOURCE_PACKETS).contains(&list.len()),
        "Слишком много или нет пакетов AAC"
    );
    let mut packets = Vec::with_capacity(list.len());
    let mut offsets = Vec::with_capacity(list.len());
    let mut last_end = 0;
    for packet in list {
        ensure!(
            small(&packet["stream_index"]) == Some(audio_index),
            "Смена звукового потока AAC в карте"
        );
        let start = unsigned(&packet["pos"]).context("Неизвестное положение пакета AAC в MOV")?;
        let bytes = small(&packet["size"]).context("Неизвестный размер пакета AAC")?;
        ensure!(
            start >= last_end && contains(start, bytes),
            "AAC-пакеты вне mdat, повторены или переставлены"
        );
        last_end = start
            .checked_add(u64::from(bytes))
            .context("Переполнение позиции пакета AAC")?;
        offsets.push(start);
        packets.push(AacPacket {
            pts: signed(&packet["pts"]).context("Отсутствует PTS пакета AAC")?,
            dts: signed(&packet["dts"]).context("Отсутствует DTS пакета AAC")?,
            duration: small(&packet["duration"]).context("Отсутствует длина пакета AAC")?,
            bytes,
            sha256: parse_hash(&packet["data_hash"])
                .context("Отсутствует точный SHA-256 пакета AAC")?,
            skip: parse_skip(packet)?,
        });
    }
    Ok((packets, offsets))
}

fn inspect_pcm(
    tools: &MediaTools,
    witness: &HfrPitchAudioSourceProof,
    raw: bool,
    expected: u64,
    skip_hash: u64,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<String> {
    remaining(deadline, cancel)?;
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "info",
            "-xerror",
            "-copyts",
            "-filter_threads",
            "1",
        ])
        .args(MOV)
        .args(["-ignore_editlist", if raw { "1" } else { "0" }, "-i"])
        .arg(witness.source_path())
        .args([
            "-map",
            &format!("0:{}", witness.stream()),
            "-vn",
            "-dn",
            "-sn",
            "-af",
            "ashowinfo@kadrs_aac_pcm",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]);
    let mut child = ffmpeg
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не удалось начать физическую проверку PCM AAC")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("Не открылись каналы декодирования AAC HFR");
    };
    let (status, hash, pcm_clock) = thread::scope(|s| {
        let pcm = s.spawn(move || scan_pcm(stdout, expected, skip_hash));
        let clock = s.spawn(move || scan_clock(stderr, expected));
        let status = wait_bounded_with_cancel(
            &mut child,
            "FFmpeg декодирование AAC HFR",
            deadline.saturating_duration_since(Instant::now()),
            Some(cancel),
        );
        (status, pcm.join(), clock.join())
    });
    let status = status?;
    pcm_clock.map_err(|_| anyhow::anyhow!("Проверка такта AAC HFR прервана"))??;
    ensure!(status.success(), "Ошибка декодирования AAC HFR: {status}");
    hash.map_err(|_| anyhow::anyhow!("Проверка отсчётов AAC HFR прервана"))?
}

fn scan_clock(stderr: impl Read, expected: u64) -> Result<()> {
    let mut stderr = BufReader::with_capacity(8192, stderr);
    let mut line = Vec::with_capacity(512);
    let mut bytes = 0;
    let mut count = 0;
    let mut offset = 0;
    loop {
        line.clear();
        let n = (&mut stderr)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        bytes += n;
        ensure!(
            n <= MAX_LINE_BYTES && bytes <= MAX_CLOCK_BYTES,
            "Слишком большой отчёт декодирования AAC HFR"
        );
        if !line.starts_with(CLOCK_LABEL) {
            continue;
        }
        let (_, fields) = std::str::from_utf8(&line)?
            .split_once("] ")
            .context("Неверная строка такта AAC HFR")?;
        let field = |key: &str| {
            let mut entries = fields
                .split_ascii_whitespace()
                .filter_map(|token| token.strip_prefix(key));
            let first = entries.next()?;
            entries.next().is_none().then_some(first)
        };
        let num = |key: &str| {
            field(key).and_then(|s| {
                s.bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| s.parse::<u64>().ok())
                    .flatten()
            })
        };
        ensure!(
            num("n:") == Some(count)
                && num("pts:") == Some(offset)
                && num("nb_samples:") == Some(AAC_BLOCK_SAMPLES)
                && field("fmt:") == Some("fltp")
                && num("rate:") == Some(48_000)
                && num("channels:") == Some(2)
                && field("chlayout:") == Some("stereo")
                && expected - offset >= AAC_BLOCK_SAMPLES,
            "Точный декодированный такт AAC HFR нарушен у сэмпла {offset}"
        );
        count += 1;
        offset += AAC_BLOCK_SAMPLES;
    }
    ensure!(
        offset == expected,
        "Декодированный AAC HFR короче ожидаемого: {offset} вместо {expected}"
    );
    Ok(())
}

fn scan_pcm(mut pcm: impl Read, expected: u64, skip_hash: u64) -> Result<String> {
    ensure!(
        skip_hash < expected,
        "Пустой интервал декодирования AAC HFR"
    );
    let mut end = expected
        .checked_mul(STEREO_F32_BYTES)
        .context("Слишком длинный PCM AAC")?;
    let mut skip = skip_hash
        .checked_mul(STEREO_F32_BYTES)
        .context("Слишком длинный priming AAC")?;
    let mut bytes = [0; 8192];
    let mut hash = Sha256::new();
    while end > 0 {
        let n = end.min(bytes.len() as u64) as usize;
        pcm.read_exact(&mut bytes[..n])
            .context("Неполные декодированные стереосэмплы AAC HFR")?;
        ensure!(
            bytes[..n]
                .chunks_exact(4)
                .all(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]) & 0x7f800000 != 0x7f800000),
            "Декодированные стереосэмплы AAC содержат NaN или бесконечность"
        );
        let after = skip.min(n as u64);
        hash.update(&bytes[after as usize..n]);
        end -= n as u64;
        skip -= after;
    }
    ensure!(
        pcm.read(&mut bytes[..1])? == 0,
        "Декодировано лишнее PCM за доказанной границей AAC"
    );
    Ok(hash.finish_hex())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn f32_proof_never_hides_short_extra_or_nonfinite_data() {
        let finite = [0u8; 16];
        let mut bytes = [0u8; 24];
        bytes[0..4].copy_from_slice(&0.25f32.to_le_bytes());
        assert_eq!(
            scan_pcm(&bytes[..], 3, 1).unwrap(),
            scan_pcm(&finite[..], 2, 0).unwrap()
        );
        assert!(scan_pcm(&bytes[..23], 3, 1).is_err());
        assert!(scan_pcm(&bytes[..], 2, 0).is_err());
        bytes[4..8].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(scan_pcm(&bytes[..], 3, 1).is_err());
        bytes[4..8].copy_from_slice(&0f32.to_le_bytes());
        bytes[20..24].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert!(scan_pcm(&bytes[..], 3, 1).is_err());
    }

    #[test]
    fn clock_checks_source_frame_ordinals_and_the_last_full_block() {
        let log = |n: u32, pts: i32, size: u32| {
            format!(
            "[ashowinfo@kadrs_aac_pcm @ 0x1] n:{n} pts:{pts} pts_time:0 fmt:fltp channels:2 chlayout:stereo rate:48000 nb_samples:{size}\n")
        };
        assert!(scan_clock(
            format!("{}{}", log(0, 0, 1024), log(1, 1024, 1024)).as_bytes(),
            2048
        )
        .is_ok());
        for (n, pts, size, len) in [
            (1, 1024, 1023, 2048),
            (1, 1025, 1024, 2048),
            (0, 1024, 1024, 2048),
            (1, 1024, 1024, 1024),
        ] {
            assert!(scan_clock(
                format!("{}{}", log(0, 0, 1024), log(n, pts, size)).as_bytes(),
                len
            )
            .is_err());
        }
    }

    #[test]
    fn packet_side_data_and_positions_are_not_ignored() {
        let mut packet = json!({
            "stream_index":1, "pts":-1024, "dts":-1024, "duration":1024,"size":"55","pos":"124",
            "data_hash": format!("SHA256:{}","fa".repeat(32)),
            "side_data_list":[{"side_data_type":"Skip Samples","skip_samples":1024,
                "discard_padding":0,"skip_reason":0,"discard_reason":0}]
        });
        let read = |packets: Vec<Value>| {
            parse_packets(
                &serde_json::to_vec(&json!({"packets":packets})).unwrap(),
                1,
                |pos, n| pos >= 100 && pos + u64::from(n) <= 300,
            )
        };
        let (valid, offsets) = read(vec![packet.clone()]).unwrap();
        assert_eq!(offsets, vec![124]);
        assert_eq!(valid[0].pts, -1024);
        assert_eq!(valid[0].sha256, [0xfa; 32]);
        assert!(read(vec![packet.clone(), packet.clone()]).is_err());
        packet["side_data_list"][0]["side_data_type"] = json!("Other Side Data");
        assert!(read(vec![packet]).is_err());
    }
}
