//! Narrow original/clock admission for listening to two saved V1 takes.
//! Nothing here edits a timeline or branch, mixes audio, or opens a device.

use crate::{
    audio_range::{AudioFrameRange, AUDIO_SAMPLE_RATE},
    compose::{canonical_program_frames, SOURCE_PREROLL_MS},
    foundation::clock::{FrameRate, TimeBase},
    hfr_aac_source::prove_branch_mp4_aac_source,
    impact_catalog_draft::catalog_snapshot_digest,
    media::{checked_output_with_cancel, command, is_local, verify_sdr_lut_signal, MediaTools},
    media_relink_source::{measure_relink_source_limited, RelinkWitness},
    precision_probe::authenticate_sdr_lut,
    program_clock::ProgramClock,
    timeline::Timeline,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MAX_ORIGINAL_MS: u64 = 6_000;
const MAX_ORIGINAL_BYTES: u64 = 64 * 1024 * 1024;
const MIN_LISTEN_SAMPLES: u64 = AUDIO_SAMPLE_RATE / 4;
const MAX_LISTEN_SAMPLES: u64 = AUDIO_SAMPLE_RATE * 3;
const PCM_PAIR_BYTES: u64 = 4;
const MAX_PCM_PACKETS: usize = 2_048;
const HEADER_BYTES: usize = 32 * 1024;
const PACKET_BYTES: usize = 512 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const HEADER_FIELDS: &str = concat!(
    "format=format_name,start_time,nb_streams:format_tags=major_brand:",
    "stream=index,codec_type,codec_name,codec_tag_string,profile,width,height,",
    "start_pts,start_time,duration_ts,time_base,nb_frames,",
    "sample_fmt,sample_rate,channels,channel_layout,bits_per_sample,",
    "field_order,pix_fmt,bits_per_raw_sample,sample_aspect_ratio,",
    "color_space,color_range,color_transfer,color_primaries:",
    "stream_disposition=default,attached_pic,timed_thumbnails,still_image:",
    "stream_tags=rotate:stream_side_data=side_data_type,rotation",
);
const PACKET_FIELDS: &str = concat!(
    "stream=index,time_base:",
    "packet=stream_index,pts,dts,duration,size,pos,flags:",
    "packet_side_data=side_data_type",
);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InputProfile {
    PcmMov,
    AacIsoMp4,
}

impl InputProfile {
    fn current_path(path: &Path) -> Result<Self> {
        let ext = path.extension();
        if ext.is_some_and(|ext| ext.eq_ignore_ascii_case("mov")) {
            Ok(Self::PcmMov)
        } else if ext.is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")) {
            Ok(Self::AacIsoMp4)
        } else {
            bail!("Для A/B звука нужен проверяемый исходник PCM MOV или AAC-LC MP4")
        }
    }

    fn raster_limit(self, fps: u32) -> (u32, u32) {
        match (self, fps) {
            (Self::AacIsoMp4, 60) => (1280, 720),
            _ => (640, 360),
        }
    }

    fn ffprobe_pixel_limit(self) -> &'static str {
        match self {
            Self::PcmMov => "524288",
            // Checked again against the exact visible native raster; the
            // decoder may round its private storage up to a coded stride.
            Self::AacIsoMp4 => "1048576",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Shape {
    clock: ProgramClock,
    raster: (u32, u32),
    original_frames: u64,
    profile: InputProfile,
}

#[derive(Debug)]
pub(crate) struct AudioScope {
    pub(crate) clock: ProgramClock,
    pub(crate) range: AudioFrameRange,
    pub(crate) gains: [f32; 2],
    shape: Shape,
    normalized_snapshot: String,
}

pub(crate) fn check_scope(
    [left, right]: [&Timeline; 2],
    start: u64,
    end: u64,
) -> Result<AudioScope> {
    let (a, a_shape, a_gain) = check_snapshot(left)?;
    let (b, b_shape, b_gain) = check_snapshot(right)?;
    ensure!(
        a_shape == b_shape
            && a.base.clips[0].media.path.as_os_str() == b.base.clips[0].media.path.as_os_str()
            && a == b,
        "В двух ревизиях может отличаться только громкость общего клипа V1"
    );
    let normalized_snapshot = catalog_snapshot_digest(&a)?;
    ensure!(
        normalized_snapshot == catalog_snapshot_digest(&b)?,
        "В двух ревизиях может отличаться только громкость общего клипа V1"
    );
    ensure!(
        a_gain != b_gain,
        "Громкость клипа V1 в двух ревизиях одинакова"
    );
    let range = AudioFrameRange::new(a_shape.clock, start, end)?;
    check_listening_range(range, a_shape.clock)?;
    Ok(AudioScope {
        clock: a_shape.clock,
        range,
        gains: [a_gain, b_gain],
        shape: a_shape,
        normalized_snapshot,
    })
}

fn check_listening_range(range: AudioFrameRange, clock: ProgramClock) -> Result<()> {
    range.validate_for(clock)?;
    ensure!(
        (MIN_LISTEN_SAMPLES..=MAX_LISTEN_SAMPLES).contains(&range.sample_count()),
        "Выберите общий диапазон звука от 0,25 до 3 секунд (конец не включён)"
    );
    Ok(())
}

fn check_snapshot(cut: &Timeline) -> Result<(Timeline, Shape, f32)> {
    let [clip] = cut.base.clips.as_slice() else {
        bail!("Для A/B звука нужен ровно один обычный клип V1 в каждой ревизии");
    };
    let (w, h) = (cut.base.width, cut.base.height);
    let fps = cut.base.fps;
    let profile = InputProfile::current_path(&clip.media.path)?;
    let (max_w, max_h) = profile.raster_limit(fps);
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (80..=max_w).contains(&w)
            && (80..=max_h).contains(&h)
            && w % 2 == 0
            && h % 2 == 0,
        "Для A/B звука нужен чётный общий растр 80×80–{max_w}×{max_h} при 24, 60 или 120 кадрах/с"
    );
    ensure!(
        clip.blur_frames == 0 && (0.0..=2.0).contains(&clip.volume),
        "A/B звука поддерживает только обычный клип V1 с громкостью от 0 до 2"
    );
    // Compare to an explicit default, not a feature blacklist. Retained
    // disabled effects, hidden lanes, locks and new fields also refuse.
    let mut ordinary = Timeline {
        base: cut.base.clone(),
        ..Timeline::default()
    };
    ensure!(
        &ordinary == cut && catalog_snapshot_digest(&ordinary)? == catalog_snapshot_digest(cut)?,
        "Уберите дополнительные дорожки, слои, блокировки и эффекты из сравниваемых ревизий"
    );
    cut.validate()?;
    ensure!(
        clip.media.has_audio
            && clip.media.path.is_absolute()
            && is_local(&clip.media.path)
            && (1..=MAX_ORIGINAL_MS).contains(&clip.media.duration_ms),
        "Для A/B звука нужен локальный оригинал со встроенным звуком не длиннее 6 секунд"
    );
    ensure!(
        profile != InputProfile::AacIsoMp4 || clip.in_ms <= SOURCE_PREROLL_MS,
        "Для точного A/B AAC-LC вход V1 должен быть не позже {SOURCE_PREROLL_MS} мс (штатное чтение с начала исходника)"
    );
    let rate = u64::from(fps);
    // Media retains the ceil-ms descriptor of the entire physical source;
    // only explicitly authored IN/OUT need to lie on exact frame edges.
    let original_frames = clip.media.duration_ms * rate / 1_000;
    ensure!(
        original_frames > 0 && (original_frames * 1_000).div_ceil(rate) == clip.media.duration_ms,
        "Границы исходника не согласуются с физическим кадровым тактом"
    );
    let start = exact_frame(clip.in_ms, rate)?;
    let end = exact_frame(clip.out_ms, rate)?;
    ensure!(
        start < end && end <= original_frames,
        "Обрезка V1 должна занимать целые кадры внутри общего оригинала"
    );
    let frames = end - start;
    ensure!(
        exact_frame(cut.duration_ms(), rate)? == frames && canonical_program_frames(cut)? == frames,
        "Обрезка V1 и длительность Program расходятся"
    );
    ordinary.base.clips[0].volume = 1.0;
    Ok((
        ordinary,
        Shape {
            clock: ProgramClock::new(fps, frames)?,
            raster: (w, h),
            original_frames,
            profile,
        },
        clip.volume,
    ))
}

fn exact_frame(ms: u64, rate: u64) -> Result<u64> {
    let numerator = u128::from(ms) * u128::from(rate);
    ensure!(
        numerator % 1_000 == 0,
        "Обрезка не совпадает с целой границей физического кадра"
    );
    u64::try_from(numerator / 1_000).context("Номер кадра вышел за пределы")
}

/// Bind fully checked v1 scope to a held original, not to the app probe
/// cache. The existing video proof checks every physically decoded PTS.
/// PCM MOV keeps the existing exact packet-path proof. AAC MP4 instead
/// needs independent atom, packet, raw and presented decode proof; the
/// same read-only Program baker is used only after either proof succeeds.
pub(crate) fn prove_original(
    tools: &MediaTools,
    timeline: &Timeline,
    scope: &AudioScope,
    cancel: &AtomicBool,
) -> Result<RelinkWitness> {
    check_cancel(cancel)?;
    let (normalized, shape, gain) = check_snapshot(timeline)?;
    ensure!(
        shape == scope.shape
            && shape.clock == scope.clock
            && scope.gains.iter().any(|g| g.to_bits() == gain.to_bits())
            && catalog_snapshot_digest(&normalized)? == scope.normalized_snapshot,
        "Проверяемый оригинал не соответствует двум ревизиям и диапазону Program"
    );
    check_listening_range(scope.range, shape.clock)?;
    let media = &timeline.base.clips[0].media;
    let witness = measure_relink_source_limited(&media.path, cancel, MAX_ORIGINAL_BYTES)
        .context("Нужен общий локальный оригинал не больше 64 МиБ без ссылок")?;
    ensure!(
        witness.path().as_os_str() == media.path.as_os_str(),
        "Ревизии должны указывать на один прямой канонический путь оригинала"
    );
    let checkpoint = || -> Result<()> {
        check_cancel(cancel)?;
        witness
            .revalidate()
            .context("Общий оригинал двух ревизий изменился")
    };
    let fps = shape.clock.fps();
    let expected_samples = shape.original_frames * (AUDIO_SAMPLE_RATE / u64::from(fps));
    let bytes = witness.fingerprint().bytes;
    checkpoint()?;
    let report = probe(
        tools,
        witness.path(),
        shape.profile,
        false,
        &[
            "-show_streams",
            "-show_format",
            "-show_entries",
            HEADER_FIELDS,
        ],
        HEADER_BYTES,
        cancel,
    )?;
    let source = check_header(&report, shape, expected_samples)?;
    checkpoint()?;
    let cfr = authenticate_sdr_lut(tools, media, FrameRate::new(fps, 1)?, cancel)
        .context("Нужен исходный H.264 8-bit TV/BT.709 с точным CFR и SAR 1:1")?;
    ensure!(
        cfr.path().as_os_str() == witness.path().as_os_str()
            && cfr.integer_fps() == fps
            && cfr
                .decoded_timing()
                .is_some_and(|(count, _, _)| count == shape.original_frames)
            && cfr.decoded_raster() == Some(shape.raster)
            && cfr.streams() == (source.video, Some(source.audio)),
        "Физические кадры, растр или потоки исходника расходятся с сохранёнными ревизиями"
    );
    cfr.revalidate_media(media)?;
    checkpoint()?;

    match shape.profile {
        InputProfile::PcmMov => {
            prove_pcm_mov(
                tools,
                &witness,
                source,
                expected_samples,
                bytes,
                cancel,
                &checkpoint,
            )?;
        }
        InputProfile::AacIsoMp4 => {
            prove_branch_mp4_aac_source(
                tools,
                witness.path(),
                witness.held_source(),
                (source.video, source.audio),
                expected_samples,
                cancel,
                &checkpoint,
            )?;
        }
    }
    ensure!(
        tools.stream_indices_cancelable(witness.path(), cancel)?
            == (source.video, Some(source.audio)),
        "Штатный Program выбирает другой видео- или аудиопоток оригинала"
    );
    cfr.revalidate_media(media)?;
    checkpoint()?;
    Ok(witness)
}

fn prove_pcm_mov(
    tools: &MediaTools,
    witness: &RelinkWitness,
    source: SourceHeader,
    expected_samples: u64,
    bytes: u64,
    cancel: &AtomicBool,
    checkpoint: impl Fn() -> Result<()>,
) -> Result<()> {
    let index = source.audio.to_string();
    let args = [
        "-select_streams",
        &index,
        "-show_streams",
        "-show_packets",
        "-show_entries",
        PACKET_FIELDS,
    ];
    let ledger = |ignore_editlist| -> Result<Vec<PcmPacket>> {
        checkpoint()?;
        let report = probe(
            tools,
            witness.path(),
            InputProfile::PcmMov,
            ignore_editlist,
            &args,
            PACKET_BYTES,
            cancel,
        )?;
        let packets = check_packets(&report, source, expected_samples, bytes, cancel)?;
        checkpoint()?;
        Ok(packets)
    };
    ensure!(
        ledger(false)? == ledger(true)?,
        "Встроенный PCM должен использовать одни физические пакеты с учётом и без учёта edit list"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct SourceHeader {
    video: u32,
    audio: u32,
    audio_time_base: TimeBase,
}

fn check_header(report: &[u8], shape: Shape, expected_samples: u64) -> Result<SourceHeader> {
    let v: Value =
        serde_json::from_slice(report).context("FFprobe вернул неверный заголовок MOV")?;
    let format = &v["format"];
    let expected_brand = match shape.profile {
        InputProfile::PcmMov => "qt  ",
        InputProfile::AacIsoMp4 => "isom",
    };
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|s| s.split(',').any(|name| name == "mov"))
            && format["tags"]["major_brand"].as_str() == Some(expected_brand)
            && number(&format["nb_streams"]) == Some(2)
            && zero_time(&format["start_time"]),
        "Для A/B нужен подтверждённый MOV/MP4 с двумя потоками и нулём времени"
    );
    let [first, second] = v["streams"]
        .as_array()
        .context("Нет потоков исходника")?
        .as_slice()
    else {
        bail!("Исходник должен содержать один видеопоток и один стереопоток, без дополнительных дорожек");
    };
    let (video, audio) = match (first["codec_type"].as_str(), second["codec_type"].as_str()) {
        (Some("video"), Some("audio")) => (first, second),
        (Some("audio"), Some("video")) => (second, first),
        _ => bail!("Исходник должен содержать один видеопоток и один стереопоток"),
    };
    let stream_index = |s: &Value| number(&s["index"]).and_then(|n| u32::try_from(n).ok());
    let (vi, ai) = (stream_index(video), stream_index(audio));
    let (Some(vi @ 0..=1), Some(ai @ 0..=1)) = (vi, ai) else {
        bail!("Неизвестные индексы потоков MOV");
    };
    ensure!(vi != ai, "Повторяющийся индекс потока MOV");
    verify_sdr_lut_signal(video, true)?;
    let video_tb =
        parse_time_base(&video["time_base"]).context("Нет точного видеотакта исходника")?;
    ensure!(
        number(&video["width"]) == Some(u64::from(shape.raster.0))
            && number(&video["height"]) == Some(u64::from(shape.raster.1))
            && number(&video["start_pts"]) == Some(0)
            && zero_time(&video["start_time"])
            && number(&video["duration_ts"]).and_then(|ticks| scale_ticks(
                ticks,
                video_tb,
                u64::from(shape.clock.fps())
            )) == Some(shape.original_frames)
            && number(&video["nb_frames"]).is_none_or(|count| count == shape.original_frames),
        "Заголовок исходника не соответствует общему растру, нулю и длительности видеокадров"
    );
    let audio_tb =
        parse_time_base(&audio["time_base"]).context("Нет точного такта звука 48 кГц")?;
    match shape.profile {
        InputProfile::PcmMov => ensure!(
            audio["codec_name"].as_str() == Some("pcm_s16le")
                && matches!(audio["codec_tag_string"].as_str(), Some("sowt" | "lpcm"))
                && audio["sample_fmt"].as_str() == Some("s16")
                && number(&audio["bits_per_sample"]) == Some(16),
            "Для A/B QuickTime MOV по-прежнему нужен встроенный PCM s16le"
        ),
        InputProfile::AacIsoMp4 => ensure!(
            video["codec_tag_string"].as_str() == Some("avc1")
                && audio["codec_name"].as_str() == Some("aac")
                && audio["codec_tag_string"].as_str() == Some("mp4a")
                && audio["profile"].as_str() == Some("LC")
                && audio["sample_fmt"].as_str() == Some("fltp")
                && audio["time_base"].as_str() == Some("1/48000"),
            "Для A/B MP4 требуется H.264 avc1 и AAC-LC mp4a с точным тактом 48 кГц"
        ),
    }
    ensure!(
        number(&audio["sample_rate"]) == Some(AUDIO_SAMPLE_RATE)
            && number(&audio["channels"]) == Some(2)
            && audio["channel_layout"].as_str() == Some("stereo")
            && number(&audio["start_pts"]) == Some(0)
            && zero_time(&audio["start_time"])
            && number(&audio["duration_ts"]).and_then(|ticks| scale_ticks(
                ticks,
                audio_tb,
                AUDIO_SAMPLE_RATE
            )) == Some(expected_samples),
        "Нужен встроенный стереозвук 48 кГц с нулевым началом и точной длительностью видео"
    );
    Ok(SourceHeader {
        video: vi,
        audio: ai,
        audio_time_base: audio_tb,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct PcmPacket {
    position: u64,
    samples: u64,
}

fn check_packets(
    report: &[u8],
    source: SourceHeader,
    expected_samples: u64,
    file_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Vec<PcmPacket>> {
    let report: Value = serde_json::from_slice(report).context("Неверная карта пакетов PCM")?;
    let [audio] = report["streams"]
        .as_array()
        .context("Нет такта пакетов PCM")?
        .as_slice()
    else {
        bail!("В карте PCM должен быть ровно один выбранный поток");
    };
    ensure!(
        number(&audio["index"]) == Some(u64::from(source.audio))
            && parse_time_base(&audio["time_base"]) == Some(source.audio_time_base),
        "Поток или такт PCM изменился при проверке пакетов"
    );
    let packets = report["packets"]
        .as_array()
        .context("Нет пакетов встроенного PCM")?;
    ensure!(
        (1..=MAX_PCM_PACKETS).contains(&packets.len()),
        "Неподдерживаемое число пакетов PCM"
    );
    let mut cursor = 0;
    let mut prior_end = 0;
    let mut out = Vec::with_capacity(packets.len());
    for packet in packets {
        check_cancel(cancel)?;
        let samples = |name: &str| {
            number(&packet[name])
                .and_then(|n| scale_ticks(n, source.audio_time_base, AUDIO_SAMPLE_RATE))
        };
        ensure!(
            number(&packet["stream_index"]) == Some(u64::from(source.audio))
                && samples("pts") == Some(cursor)
                && samples("dts") == Some(cursor)
                && packet["flags"].as_str().is_some_and(|f| {
                    !f.is_empty() && f.bytes().all(|b| matches!(b, b'K' | b'_'))
                })
                && packet
                    .get("side_data_list")
                    .is_none_or(|list| list.as_array().is_some_and(Vec::is_empty)),
            "Пакеты встроенного PCM должны идти без сдвига, пропусков или дополнительных правок"
        );
        let count = samples("duration")
            .filter(|&n| n > 0)
            .context("Неизвестная длина пакета PCM")?;
        let position = number(&packet["pos"]).context("Неизвестная позиция пакета PCM")?;
        let bytes = count
            .checked_mul(PCM_PAIR_BYTES)
            .context("Слишком большой пакет PCM")?;
        ensure!(
            number(&packet["size"]) == Some(bytes) && position >= prior_end,
            "Пакеты PCM не соответствуют физическим стереопарам или наложены друг на друга"
        );
        prior_end = position
            .checked_add(bytes)
            .filter(|&p| p <= file_bytes)
            .context("Пакет PCM за пределами исходника")?;
        cursor = cursor
            .checked_add(count)
            .filter(|&n| n <= expected_samples)
            .context("Избыток стереопар PCM в исходнике")?;
        out.push(PcmPacket {
            position,
            samples: count,
        });
    }
    ensure!(
        cursor == expected_samples,
        "Длительность физического PCM не совпадает с длительностью видео"
    );
    Ok(out)
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn parse_time_base(value: &Value) -> Option<TimeBase> {
    let (num, den) = value.as_str()?.split_once('/')?;
    TimeBase::new(num.parse().ok()?, den.parse().ok()?).ok()
}

fn scale_ticks(ticks: u64, time_base: TimeBase, rate: u64) -> Option<u64> {
    let den = u128::from(time_base.denominator());
    let num = u128::from(ticks)
        .checked_mul(u128::from(time_base.numerator()))?
        .checked_mul(u128::from(rate))?;
    if num % den != 0 {
        return None;
    }
    u64::try_from(num / den).ok()
}

fn zero_time(value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    let s = s.strip_prefix('-').unwrap_or(s);
    let zeros = |s: &str| !s.is_empty() && s.bytes().all(|b| b == b'0');
    s.split_once('.')
        .map_or_else(|| zeros(s), |(a, b)| zeros(a) && zeros(b))
}

fn probe(
    tools: &MediaTools,
    path: &Path,
    profile: InputProfile,
    ignore_editlist: bool,
    args: &[&str],
    cap: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut process = command(tools.ffprobe());
    process
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-enable_drefs",
            "0",
            "-use_absolute_path",
            "0",
            "-max_alloc",
            "67108864",
            "-max_pixels",
            profile.ffprobe_pixel_limit(),
            "-max_streams",
            "2",
            "-threads",
            "1",
            "-probesize",
            "8388608",
            "-analyzeduration",
            "5000000",
            "-err_detect",
            "explode",
            "-ignore_editlist",
            if ignore_editlist { "1" } else { "0" },
        ])
        .args(args)
        .args(["-of", "json", "-i"])
        .arg(path);
    checked_output_with_cancel(
        process,
        "FFprobe: встроенный звук исходника A/B",
        cap,
        PROBE_TIMEOUT,
        Some(cancel),
    )
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Сравнение звука ревизий отменено"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Media, track_locks::Lane};
    use serde_json::json;

    fn cuts(fps: u32) -> Result<[Timeline; 2]> {
        let mut a = Timeline::default();
        (a.base.width, a.base.height, a.base.fps) = (160, 96, fps);
        a.append_video(Media {
            path: std::env::temp_dir().join("unopened-branch-audio.mov"),
            duration_ms: 4_000,
            has_audio: true,
        })?;
        a.base.clips[0].in_ms = 250;
        a.base.clips[0].out_ms = 3_750;
        a.base.clips[0].volume = 0.0;
        let mut b = a.clone();
        b.base.clips[0].volume = 1.75;
        Ok([a, b])
    }

    #[test]
    fn same_exact_program_sample_interval_accepts_zero_and_true_eof() -> Result<()> {
        for (fps, per_frame) in [(24, 2_000), (60, 800), (120, 400)] {
            let [a, b] = cuts(fps)?;
            let (before_a, before_b) = (a.clone(), b.clone());
            let f = u64::from(fps);
            let end = f * 7 / 2;
            let start = end - 3 * f;
            let scope = check_scope([&a, &b], start, end)?;
            assert_eq!(scope.clock, ProgramClock::new(fps, end)?);
            assert_eq!(scope.shape.original_frames, f * 4);
            assert_eq!(scope.gains, [0.0, 1.75]);
            assert_eq!(scope.range.start_sample(), start * per_frame);
            assert_eq!(scope.range.end_sample(), 168_000);
            assert_eq!(scope.range.sample_count(), 144_000);
            assert_eq!(
                check_scope([&b, &a], 1, 1 + f / 4)?.range.sample_count(),
                12_000
            );
            assert!(check_scope([&a, &b], 0, f / 4 - 1).is_err());
            assert!(check_scope([&a, &b], start - 1, end).is_err());
            assert!(check_scope([&a, &b], start, end + 1).is_err());
            assert!(check_scope([&a, &b], end, start).is_err());
            assert_eq!((a, b), (before_a, before_b));
        }
        Ok(())
    }

    #[test]
    fn volume_only_strict_default_shape_and_frame_lattice() -> Result<()> {
        let [a, b] = cuts(24)?;
        let accepts = |a: &Timeline, b: &Timeline| check_scope([a, b], 0, 12).is_ok();
        assert!(accepts(&a, &b));
        assert!(!accepts(&a, &a));
        let mut changed = b.clone();
        changed.base.clips[0].volume = -0.0;
        assert!(!accepts(&a, &changed));
        for gain in [f32::NAN, f32::INFINITY, -0.01, 2.01] {
            changed = b.clone();
            changed.base.clips[0].volume = gain;
            assert!(!accepts(&a, &changed));
        }
        changed = b.clone();
        changed.base.clips[0].in_ms = 251; // same rounded frame is not authority
        assert!(!accepts(&a, &changed));
        changed = b.clone();
        let path = &b.base.clips[0].media.path;
        changed.base.clips[0].media.path = path
            .parent()
            .unwrap()
            .join(".")
            .join(path.file_name().unwrap());
        assert_ne!(
            changed.base.clips[0].media.path.as_os_str(),
            path.as_os_str()
        );
        assert!(!accepts(&a, &changed));
        changed = b.clone();
        changed.set_edit_lock(Lane::V1, true)?;
        assert!(!accepts(&a, &changed));
        changed = b.clone();
        changed.base.clips[0].blur_frames = 2;
        assert!(!accepts(&a, &changed));
        changed = b.clone();
        changed.base.clips[0].media.has_audio = false;
        assert!(!accepts(&a, &changed));
        let [mut shadow_a, mut shadow_b] = [a.clone(), b.clone()];
        for t in [&mut shadow_a, &mut shadow_b] {
            t.base.clips[0].media.duration_ms = 4_042; // ceil(97 * 1000 / 24)
        }
        assert_eq!(
            check_scope([&shadow_a, &shadow_b], 0, 12)?
                .shape
                .original_frames,
            97
        );
        shadow_a.base.clips[0].media.duration_ms = 4_041;
        assert!(!accepts(&shadow_a, &shadow_b));
        assert!(check_scope([&a, &b], u64::MAX - 1, u64::MAX).is_err());
        assert!(check_scope([&cuts(30)?[0], &cuts(30)?[1]], 0, 12).is_err());
        Ok(())
    }

    #[test]
    fn aac_mp4_admission_keeps_legacy_trim_and_raster_limits_distinct() -> Result<()> {
        let rename = |t: &mut Timeline, name: &str| {
            t.base.clips[0].media.path.set_extension(name);
        };
        let wide = |t: &mut Timeline| {
            t.base.width = 1280;
            t.base.height = 720;
        };
        for fps in [24, 60, 120] {
            let [mut a, mut b] = cuts(fps)?;
            for t in [&mut a, &mut b] {
                rename(t, "MP4");
                t.base.clips[0].in_ms = SOURCE_PREROLL_MS;
            }
            assert_eq!(
                check_scope([&a, &b], 0, 30)?.shape.profile,
                InputProfile::AacIsoMp4
            );
            let [mut late_a, mut late_b] = [a.clone(), b.clone()];
            // Exactly three/one/etc. physical frames further in at all three
            // supported rates; rejection is from nonzero input seek, not trim lattice.
            for t in [&mut late_a, &mut late_b] {
                t.base.clips[0].in_ms += 250;
            }
            let Err(error) = check_scope([&late_a, &late_b], 0, 30) else {
                panic!("AAC accepted an unproved nonzero input seek at {fps} fps");
            };
            assert!(error.to_string().contains("2000"));
            for t in [&mut late_a, &mut late_b] {
                rename(t, "mov");
            }
            assert!(check_scope([&late_a, &late_b], 0, 30).is_ok());
            for t in [&mut a, &mut b] {
                wide(t);
            }
            assert_eq!(check_scope([&a, &b], 0, 30).is_ok(), fps == 60);
            for t in [&mut a, &mut b] {
                rename(t, "mov");
            }
            assert!(check_scope([&a, &b], 0, 30).is_err());
        }
        Ok(())
    }

    #[test]
    fn quicktime_header_checks_both_selected_streams_and_exact_pcm_length() -> Result<()> {
        let [a, b] = cuts(24)?;
        let shape = check_scope([&a, &b], 0, 12)?.shape;
        let header = json!({
            "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2", "nb_streams":2,
                      "start_time":"0.000000", "tags":{"major_brand":"qt  "}},
            "streams":[
                {"index":0,"codec_type":"video","codec_name":"h264","width":160,"height":96,
                 "field_order":"progressive","pix_fmt":"yuv420p","sample_aspect_ratio":"1:1",
                 "color_space":"bt709","color_range":"tv","color_transfer":"bt709","color_primaries":"bt709",
                 "start_pts":0,"start_time":"0.000000","duration_ts":480_000,"time_base":"1/120000","nb_frames":"96"},
                {"index":1,"codec_type":"audio","codec_name":"pcm_s16le","codec_tag_string":"sowt",
                 "sample_fmt":"s16","bits_per_sample":16,"sample_rate":"48000","channels":2,
                 "channel_layout":"stereo","time_base":"1/48000","start_pts":0,"start_time":"0.000000","duration_ts":192_000}
            ]
        });
        let validate = |v| check_header(&serde_json::to_vec(&v).unwrap(), shape, 192_000);
        let ok = validate(header.clone())?;
        assert_eq!((ok.video, ok.audio), (0, 1));
        for (field, value) in [
            ("codec_name", json!("aac")),
            ("sample_rate", json!("44100")),
            ("channel_layout", json!("unknown")),
            ("channels", json!(1)),
            ("start_pts", json!(1)),
            ("duration_ts", json!(191_999)),
            ("duration_ts", json!(192_001)),
        ] {
            let mut bad = header.clone();
            bad["streams"][1][field] = value;
            assert!(validate(bad).is_err(), "allowed {field}");
        }
        let mut bad = header.clone();
        bad["format"]["tags"]["major_brand"] = json!("isom");
        assert!(validate(bad).is_err());
        let mut bad = header.clone();
        bad["streams"][0]["duration_ts"] = json!(480_001);
        assert!(validate(bad).is_err());
        let mut bad = header.clone();
        bad["streams"]
            .as_array_mut()
            .unwrap()
            .push(header["streams"][1].clone());
        assert!(validate(bad).is_err());
        assert!(!zero_time(&json!("0.000001")));
        assert!(!zero_time(&json!("0e-200")));
        Ok(())
    }

    #[test]
    fn pcm_packet_proof_rejects_offset_gap_preroll_discard_and_physical_overlap() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let source = SourceHeader {
            video: 0,
            audio: 1,
            audio_time_base: TimeBase::new(1, 96_000)?,
        };
        let ledger = json!({
            "streams":[{"index":1, "time_base":"1/96000"}],
            "packets":[
                {"stream_index":1,"pts":0,"dts":0,"duration":4,"size":"8","pos":"128","flags":"K__"},
                {"stream_index":1,"pts":4,"dts":4,"duration":8,"size":"16","pos":"144","flags":"K__"}
            ]
        });
        let validate = |v| check_packets(&serde_json::to_vec(&v).unwrap(), source, 6, 160, &cancel);
        let correct = validate(ledger.clone())?;
        assert_eq!(
            correct,
            [
                PcmPacket {
                    position: 128,
                    samples: 2
                },
                PcmPacket {
                    position: 144,
                    samples: 4
                }
            ]
        );
        for (i, field, value) in [
            (0, "pts", json!(-2)),
            (0, "dts", json!(2)),
            (0, "duration", json!(3)), // cannot encode half a stereo pair
            (1, "pts", json!(6)),
            (1, "duration", json!(6)),
            (1, "size", json!(15)),
            (1, "pos", json!(135)),
            (1, "pos", json!(145)),
            (1, "flags", json!("KD_")),
            (
                0,
                "side_data_list",
                json!([{"side_data_type":"Skip Samples"}]),
            ),
        ] {
            let mut bad = ledger.clone();
            bad["packets"][i][field] = value;
            assert!(validate(bad).is_err(), "allowed {i} {field}");
        }
        let mut shifted_bytes = ledger.clone();
        shifted_bytes["packets"][0]["pos"] = json!("127");
        assert_ne!(correct, validate(shifted_bytes)?); // edit list picks different physical bytes
        cancel.store(true, Ordering::Relaxed);
        assert!(validate(ledger).is_err());
        Ok(())
    }
}
