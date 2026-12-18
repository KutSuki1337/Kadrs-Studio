//! Physical PCM admission and the bounded sample-index curve for A1.
//! No original PCM is buffered or written; the common compositor owns
//! source trim, silence fill, placement, mix and final output.

use crate::{
    a1_gain_envelope::{A1GainEnvelope, A1GainKey},
    media::{checked_output_with_cancel, command, local_file, MediaTools},
};
use anyhow::{ensure, Context, Result};
#[cfg(not(unix))]
use same_file::Handle;
use serde_json::Value;
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const RATE: u64 = 48_000;
const STEREO_SAMPLE_BYTES: u64 = 4;
const MAX_CHUNKS: usize = 256;
const WAVE_FORMAT_PCM_GUID: [u8; 16] = [
    1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];

/// Current local source identity and physical stereo sample count, not a
/// serialized receipt, content hash, or permanent file lock. Keep it for
/// the authoring candidate or render that used this original.
#[derive(Debug)]
pub struct A1GainSourceWitness {
    requested: PathBuf,
    canonical: PathBuf,
    #[cfg(not(unix))]
    file: Handle,
    before: Metadata,
    count: u64,
    stream: u32,
}

impl A1GainSourceWitness {
    /// Count of stereo sample pairs, with the exclusive source OUT bound.
    pub fn samples(&self) -> u64 {
        self.count
    }

    pub(crate) fn stream(&self) -> u32 {
        self.stream
    }

    pub(crate) fn path(&self) -> &Path {
        &self.canonical
    }

    /// Cheap late check. Neither the decoder nor the WAV parser is run again.
    pub fn revalidate(&self) -> Result<()> {
        let current = fs::symlink_metadata(&self.canonical).context("Исходник A1 изменился")?;
        ensure!(
            fs::symlink_metadata(&self.requested).is_ok_and(|m| m.is_file())
                && self.requested.canonicalize().ok().as_deref() == Some(self.canonical.as_path())
                && current.is_file()
                && current.len() == self.before.len()
                && current.modified()? == self.before.modified()?,
            "Исходник огибающей A1 изменился после проверки"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                (
                    current.dev(),
                    current.ino(),
                    current.ctime(),
                    current.ctime_nsec()
                ) == (
                    self.before.dev(),
                    self.before.ino(),
                    self.before.ctime(),
                    self.before.ctime_nsec()
                ),
                "Исходник огибающей A1 изменился после проверки"
            );
        }
        #[cfg(not(unix))]
        ensure!(
            Handle::from_path(&self.canonical)? == self.file,
            "Исходник огибающей A1 изменился после проверки"
        );
        Ok(())
    }
}

/// Check a regular local WAV on the same actual FFmpeg input backend as
/// rendering, plus bounded physical RIFF extent validation. This excludes
/// alternate WAV codecs, rates, layouts, RF64/W64 and ambiguous chunk maps.
pub fn prove_a1_gain_source(
    tools: &MediaTools,
    path: &Path,
    cancel: &AtomicBool,
) -> Result<A1GainSourceWitness> {
    open_a1_pcm_source(tools, path, 2, cancel).map(|source| source.witness)
}

/// Reuse the same opened original for the Bell processor. The offsets
/// refer to this descriptor, not to a second attempt at opening the path.
#[derive(Debug)]
pub(crate) struct A1PcmSource {
    pub(crate) witness: A1GainSourceWitness,
    pub(crate) file: File,
    pub(crate) data_offset: u64,
}

pub(crate) fn open_a1_pcm_source(
    tools: &MediaTools,
    path: &Path,
    minimum_pairs: u64,
    cancel: &AtomicBool,
) -> Result<A1PcmSource> {
    check_cancel(cancel)?;
    ensure!(
        path.extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.eq_ignore_ascii_case("wav"))
            && fs::symlink_metadata(path).is_ok_and(|m| m.is_file()),
        "Огибающая A1 требует обычный локальный файл WAV без символических ссылок"
    );
    let (canonical, _) = local_file(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Same flags as other bounded original readers: a swapped FIFO
        // cannot block the probe worker or be treated as a WAV original.
        options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    let mut file = options
        .open(&canonical)
        .context("Не удаётся прочитать исходник A1")?;
    let before = file.metadata()?;
    ensure!(
        before.is_file(),
        "Исходник огибающей A1 не является обычным файлом"
    );
    #[cfg(not(unix))]
    let handle = Handle::from_file(file.try_clone()?)?;
    let (data_offset, count) = riff_samples(&mut file, before.len(), minimum_pairs, cancel)?;
    let mut witness = A1GainSourceWitness {
        requested: std::path::absolute(path)?,
        canonical,
        #[cfg(not(unix))]
        file: handle,
        before,
        count,
        stream: 0,
    };
    witness.revalidate()?;

    let mut probe = command(tools.ffprobe());
    probe.args([
        "-hide_banner", "-v", "error", "-protocol_whitelist", "file", "-format_whitelist", "wav",
        "-max_alloc", "67108864", "-max_streams", "2", "-probesize", "32768",
        "-analyzeduration", "5000000", "-show_streams", "-show_format", "-show_entries",
        "stream=index,codec_type,codec_name,sample_fmt,sample_rate,channels,channel_layout,bits_per_sample,time_base,duration_ts,start_pts:format=format_name",
        "-of", "json", "-i",
    ]).arg(witness.path());
    let bytes = checked_output_with_cancel(
        probe,
        "Проверка PCM WAV для огибающей A1",
        16 * 1024,
        Duration::from_secs(8),
        Some(cancel),
    )?;
    let parsed: Value = serde_json::from_slice(&bytes).context("Неверный отчёт о PCM WAV A1")?;
    let streams = parsed["streams"]
        .as_array()
        .context("В WAV A1 нет потока")?;
    ensure!(
        parsed["format"]["format_name"].as_str() == Some("wav") && streams.len() == 1,
        "Огибающей A1 нужен один обычный звуковой поток WAV"
    );
    let stream = &streams[0];
    let integer = |name: &str| {
        stream[name]
            .as_u64()
            .or_else(|| stream[name].as_str()?.parse().ok())
    };
    ensure!(
        stream["codec_type"].as_str() == Some("audio")
            && stream["codec_name"].as_str() == Some("pcm_s16le")
            && stream["sample_fmt"].as_str() == Some("s16")
            && integer("bits_per_sample") == Some(16)
            && integer("sample_rate") == Some(RATE)
            && integer("channels") == Some(2)
            && stream["channel_layout"]
                .as_str()
                .is_none_or(|layout| layout == "stereo")
            && stream["time_base"].as_str() == Some("1/48000")
            && (stream["start_pts"].is_null() || integer("start_pts") == Some(0))
            && integer("duration_ts") == Some(count),
        "Огибающая A1 требует физический PCM S16LE, стерео, 48 кГц и точную длину WAV"
    );
    witness.stream = u32::try_from(integer("index").context("Не выбран поток PCM WAV A1")?)?;
    witness.revalidate()?;
    check_cancel(cancel)?;
    Ok(A1PcmSource {
        witness,
        file,
        data_offset,
    })
}

pub fn verify_a1_gain_source(tools: &MediaTools, path: &Path, cancel: &AtomicBool) -> Result<()> {
    prove_a1_gain_source(tools, path, cancel).map(|_| ())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходника A1 отменена"
    );
    Ok(())
}

fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes[..2].try_into().unwrap())
}
fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

/// Walk only bounded chunk headers/fmt; seek over uninterpreted payloads.
/// Read both raw PCM end blocks. Every S16 byte pattern is valid; the
/// complete physical data extent and exact stream sample clock are what
/// substantiate the length, not a decimal FFprobe duration or a file suffix.
fn riff_samples(
    file: &mut (impl Read + Seek),
    len: u64,
    minimum_pairs: u64,
    cancel: &AtomicBool,
) -> Result<(u64, u64)> {
    let mut head = [0; 12];
    file.read_exact(&mut head)?;
    ensure!(
        &head[..4] == b"RIFF" && &head[8..] == b"WAVE" && u64::from(le32(&head[4..])) + 8 == len,
        "Огибающая A1 требует полный стандартный RIFF/WAVE (не RF64)"
    );
    let mut at = 12u64;
    let mut fmt = false;
    let mut data = None;
    for _ in 0..MAX_CHUNKS {
        check_cancel(cancel)?;
        if at == len {
            break;
        }
        ensure!(at + 8 <= len, "Обрезан заголовок блока WAV A1");
        file.seek(SeekFrom::Start(at))?;
        let mut chunk = [0; 8];
        file.read_exact(&mut chunk)?;
        let count = u64::from(le32(&chunk[4..]));
        let body = at + 8;
        let next = body + count + count % 2;
        ensure!(next <= len, "Обрезаны данные WAV A1");
        match &chunk[..4] {
            b"fmt " => {
                ensure!(
                    !fmt && matches!(count, 16 | 18 | 40),
                    "Неоднозначный формат WAV A1"
                );
                let mut format = [0; 40];
                file.read_exact(&mut format[..count as usize])?;
                let encoding = le16(&format);
                let pcm = match (encoding, count) {
                    (1, 16) => true,
                    (1, 18) => le16(&format[16..]) == 0,
                    (0xfffe, 40) => {
                        le16(&format[16..]) == 22
                            && le16(&format[18..]) == 16
                            && matches!(le32(&format[20..]), 0 | 3)
                            && format[24..] == WAVE_FORMAT_PCM_GUID
                    }
                    _ => false,
                };
                ensure!(
                    pcm && le16(&format[2..]) == 2
                        && le32(&format[4..]) == RATE as u32
                        && le32(&format[8..]) == (RATE * STEREO_SAMPLE_BYTES) as u32
                        && le16(&format[12..]) == STEREO_SAMPLE_BYTES as u16
                        && le16(&format[14..]) == 16,
                    "Огибающая A1 поддерживает только WAV PCM S16LE, 48 кГц, стерео L/R"
                );
                fmt = true;
            }
            b"data" => {
                ensure!(
                    fmt && data.is_none()
                        && count >= minimum_pairs * STEREO_SAMPLE_BYTES
                        && count % STEREO_SAMPLE_BYTES == 0,
                    "Неоднозначные или неполные стереосэмплы WAV A1"
                );
                let mut edge = [0; STEREO_SAMPLE_BYTES as usize];
                file.read_exact(&mut edge)?;
                file.seek(SeekFrom::Start(body + count - STEREO_SAMPLE_BYTES))?;
                file.read_exact(&mut edge)?;
                data = Some((body, count / STEREO_SAMPLE_BYTES));
            }
            _ => {}
        }
        at = next;
    }
    ensure!(at == len, "Слишком много блоков WAV A1");
    data.context("В WAV A1 нет целого блока PCM")
}

/// Numeric-only convex interpolation, with one division by an exact
/// integer denominator. At each key, weighted terms hit the authored
/// value exactly. Equal endpoints can use the constant expression.
fn expression(keys: &[A1GainKey]) -> String {
    if let [a, b] = keys {
        if a.gain_permille == b.gain_permille {
            return format!("({}/1000)", a.gain_permille);
        }
        return format!(
            "(({}*({}-n)+{}*(n-{}))/{})",
            a.gain_permille,
            b.sample,
            b.gain_permille,
            a.sample,
            (b.sample - a.sample) * 1000,
        );
    }
    let split = keys.len() / 2;
    format!(
        "if(lte(n,{}),{},{})",
        keys[split].sample,
        expression(&keys[..=split]),
        expression(&keys[split..])
    )
}

/// Append on finite, zero-origin 48 kHz stereo PCM after SoundPlan's
/// fill. FFmpeg initializes n at zero and advances once per stereo
/// sample pair, irrespective of decoder packet size. Restore precisely
/// the ordinary channel labels/float layout before placement and mix.
pub(crate) fn append_normalized(filter: &mut String, envelope: &A1GainEnvelope) -> Result<()> {
    envelope.validate()?;
    if !envelope.is_unity() {
        let curve = expression(&envelope.keys);
        filter.push_str(&format!(
            ",aeval=exprs='val(0)*({curve})|val(1)*({curve})':c=stereo,             aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo"
        ));
    }
    Ok(())
}
