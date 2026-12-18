//! Stream one physical PCM trim through the Rust Bell kernel. The temporary
//! float WAV is not the final mix and never owns or writes the original.

use crate::{
    a1_bell_eq::{A1BellEq, BellStereo, A1_BELL_SAMPLE_RATE, MAX_A1_BELL_SAMPLES},
    a1_gain_render::{open_a1_pcm_source, A1PcmSource},
    media::MediaTools,
};
use anyhow::{ensure, Context, Result};
use std::{
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

const INPUT_PAIR_BYTES: usize = 4;
const OUTPUT_PAIR_BYTES: usize = 8;
const CHUNK_PAIRS: usize = 8192;
const HEADER_BYTES: usize = 58;
const PREPARE_LIMIT: Duration = Duration::from_secs(30);

/// Internal source proof and writer shared by the two A1 DSP stages. The
/// stage only owns its private output; its source descriptor stays read-only.
#[derive(Clone, Copy, Debug)]
pub(crate) enum A1PcmEffect {
    Bell,
    Compressor,
    BellThenCompressor,
}

impl fmt::Display for A1PcmEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bell => "Bell EQ A1",
            Self::Compressor => "Компрессор A1",
            Self::BellThenCompressor => "Bell EQ → компрессор A1",
        })
    }
}

/// Transient witness for the same opened WAV used by the preparing DSP.
/// Exposes no seekable user handle through the public API.
#[derive(Debug)]
pub struct A1BellSourceWitness(A1PcmEffectSource);

impl A1BellSourceWitness {
    pub fn samples(&self) -> u64 {
        self.0.samples()
    }

    pub fn revalidate(&self) -> Result<()> {
        self.0.revalidate()
    }
}

/// The authoring preflight and the preparation both use this exact physical
/// proof, including the selected file identity and the declared RIFF extent.
pub fn prove_a1_bell_source(
    tools: &MediaTools,
    source: &Path,
    cancel: &AtomicBool,
) -> Result<A1BellSourceWitness> {
    A1PcmEffectSource::prove(A1PcmEffect::Bell, tools, source, cancel).map(A1BellSourceWitness)
}

#[derive(Debug)]
pub(crate) struct A1PcmEffectSource {
    effect: A1PcmEffect,
    requested: PathBuf,
    original: FileStamp,
    pcm: A1PcmSource,
}

impl A1PcmEffectSource {
    pub(crate) fn samples(&self) -> u64 {
        self.pcm.witness.samples()
    }

    pub(crate) fn revalidate(&self) -> Result<()> {
        let check = || -> Result<()> {
            check_path(self.effect, &self.requested)?;
            let named = fs::symlink_metadata(&self.requested)?;
            ensure!(
                FileStamp::read(self.effect, &named)? == self.original
                    && FileStamp::read(self.effect, &self.pcm.file.metadata()?)? == self.original,
                "Файл или его физическое удостоверение изменились"
            );
            self.pcm.witness.revalidate()
        };
        check().with_context(|| format!("Исходник {} изменился после проверки", self.effect))
    }

    pub(crate) fn prove(
        effect: A1PcmEffect,
        tools: &MediaTools,
        source: &Path,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        check_cancel(effect, cancel)?;
        check_path(effect, source)?;
        let original = FileStamp::read(
            effect,
            &fs::symlink_metadata(source)
                .with_context(|| format!("Не удалось проверить исходный WAV {effect}"))?,
        )?;
        let pcm = open_a1_pcm_source(tools, source, 1, cancel).with_context(|| {
            format!("{effect} требует проверенный локальный WAV PCM S16LE, 48 кГц, стерео")
        })?;
        let witness = Self {
            effect,
            requested: source.to_owned(),
            original,
            pcm,
        };
        witness.revalidate()?;
        check_cancel(effect, cancel)?;
        Ok(witness)
    }
}

/// Owner of one private stage and its live original. Dropping a successful
/// stage removes only the file inode created by this writer.
#[derive(Debug)]
pub struct A1BellPrepared(A1PcmPrepared);

impl A1BellPrepared {
    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn samples(&self) -> u64 {
        self.0.samples()
    }

    /// Check both the live original and the private PCM file before use.
    /// Does not repeat a sample read through the source or the stage.
    pub fn revalidate(&self) -> Result<()> {
        self.0.revalidate()
    }
}

pub fn prepare_a1_bell_audio(
    tools: &MediaTools,
    source: &Path,
    in_sample: u64,
    out_sample: u64,
    settings: &A1BellEq,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<A1BellPrepared> {
    let stage = A1PcmPreparation::new(A1PcmEffect::Bell, cancel)?;
    settings.validate()?;
    let span = stage.check_span(
        in_sample..out_sample,
        settings.is_active(),
        settings.visible_samples,
        MAX_A1_BELL_SAMPLES,
    )?;
    stage
        .prepare(tools, source, span, destination, || {
            let mut bell = BellStereo::new(settings)?;
            Ok(move |pair| bell.process_pair(pair))
        })
        .map(A1BellPrepared)
}

#[derive(Debug)]
pub(crate) struct A1PcmPrepared {
    file: Stage,
    stage_stamp: FileStamp,
    original: A1PcmEffectSource,
    samples: u64,
}

impl A1PcmPrepared {
    pub(crate) fn path(&self) -> &Path {
        &self.file.path
    }

    pub(crate) fn samples(&self) -> u64 {
        self.samples
    }

    pub(crate) fn revalidate(&self) -> Result<()> {
        self.original.revalidate()?;
        self.file
            .revalidate(self.original.effect, &self.stage_stamp)
    }
}

pub(crate) struct A1PcmSpan {
    start: u64,
    end: u64,
    samples: u64,
}

pub(crate) struct A1PcmPreparation<'a> {
    effect: A1PcmEffect,
    cancel: &'a AtomicBool,
    deadline: Instant,
}

impl<'a> A1PcmPreparation<'a> {
    pub(crate) fn new(effect: A1PcmEffect, cancel: &'a AtomicBool) -> Result<Self> {
        let stage = Self {
            effect,
            cancel,
            deadline: Instant::now() + PREPARE_LIMIT,
        };
        stage.check()?;
        Ok(stage)
    }

    fn check(&self) -> Result<()> {
        check_cancel(self.effect, self.cancel)?;
        ensure!(
            Instant::now() < self.deadline,
            "Подготовка {} не уложилась в 30 секунд",
            self.effect
        );
        Ok(())
    }

    pub(crate) fn check_span(
        &self,
        span: Range<u64>,
        active: bool,
        visible_samples: u64,
        maximum_samples: u64,
    ) -> Result<A1PcmSpan> {
        let effect = self.effect;
        ensure!(active, "Неактивный {effect} обходит подготовку WAV");
        let samples = span
            .end
            .checked_sub(span.start)
            .with_context(|| format!("Неверные границы PCM {effect}"))?;
        ensure!(
            (1..=maximum_samples).contains(&samples) && samples == visible_samples,
            "Физическая длина {effect} не соответствует выбранному интервалу"
        );
        Ok(A1PcmSpan {
            start: span.start,
            end: span.end,
            samples,
        })
    }

    /// The exact selected descriptor is streamed from the original RIFF data
    /// chunk. The callback starts at IN and gets no samples before IN or at OUT.
    pub(crate) fn prepare<P>(
        self,
        tools: &MediaTools,
        source: &Path,
        span: A1PcmSpan,
        destination: &Path,
        make_processor: impl FnOnce() -> Result<P>,
    ) -> Result<A1PcmPrepared>
    where
        P: FnMut([f32; 2]) -> Result<[f32; 2]>,
    {
        let effect = self.effect;
        ensure!(
            source != destination,
            "Нельзя заменить исходник результатом {effect}"
        );
        check_path(effect, destination)?;
        let header = float_wave_header(effect, span.samples)?;
        let mut process_pair = make_processor()?;
        let mut original = A1PcmEffectSource::prove(effect, tools, source, self.cancel)?;
        ensure!(
            span.end <= original.samples(),
            "Конец {effect} выходит за физические стереосэмплы WAV"
        );
        let start_byte = span
            .start
            .checked_mul(INPUT_PAIR_BYTES as u64)
            .and_then(|bytes| original.pcm.data_offset.checked_add(bytes))
            .with_context(|| format!("Переполнение физической позиции PCM {effect}"))?;
        original.revalidate()?;
        self.check()?;
        original.pcm.file.seek(SeekFrom::Start(start_byte))?;

        let mut destination = Stage::create(effect, destination)?;
        destination.file.write_all(&header)?;
        let mut input = vec![0; CHUNK_PAIRS * INPUT_PAIR_BYTES];
        let mut output = vec![0; CHUNK_PAIRS * OUTPUT_PAIR_BYTES];
        let mut left = span.samples;
        while left > 0 {
            self.check()?;
            let pairs = left.min(CHUNK_PAIRS as u64) as usize;
            let input = &mut input[..pairs * INPUT_PAIR_BYTES];
            let output = &mut output[..pairs * OUTPUT_PAIR_BYTES];
            original
                .pcm
                .file
                .read_exact(input)
                .with_context(|| format!("Исходный PCM {effect} обрезан во время чтения"))?;
            self.check()?;
            for (pcm, dest) in input
                .chunks_exact(INPUT_PAIR_BYTES)
                .zip(output.chunks_exact_mut(OUTPUT_PAIR_BYTES))
            {
                let pair = [
                    f32::from(i16::from_le_bytes([pcm[0], pcm[1]])) / 32768.0,
                    f32::from(i16::from_le_bytes([pcm[2], pcm[3]])) / 32768.0,
                ];
                let [l, r] = process_pair(pair)?;
                dest[..4].copy_from_slice(&l.to_le_bytes());
                dest[4..].copy_from_slice(&r.to_le_bytes());
            }
            self.check()?;
            destination
                .file
                .write_all(output)
                .with_context(|| format!("Не удалось записать временный PCM {effect}"))?;
            left -= pairs as u64;
        }
        let bytes = HEADER_BYTES as u64 + span.samples * OUTPUT_PAIR_BYTES as u64;
        self.check()?;
        destination
            .file
            .sync_all()
            .with_context(|| format!("Не удалось завершить временный WAV {effect}"))?;
        let stage_stamp = FileStamp::read(effect, &destination.file.metadata()?)?;
        ensure!(
            stage_stamp.bytes == bytes,
            "Временный WAV {effect} имеет неверную длину"
        );
        let prepared = A1PcmPrepared {
            file: destination,
            stage_stamp,
            original,
            samples: span.samples,
        };
        prepared.revalidate()?;
        self.check()?;
        Ok(prepared)
    }
}

fn check_cancel(effect: A1PcmEffect, cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Подготовка {effect} отменена"
    );
    Ok(())
}

fn check_path(effect: A1PcmEffect, path: &Path) -> Result<()> {
    let raw = path.as_os_str().as_encoded_bytes();
    let separator = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && !raw.starts_with(b"//")
            && !raw.windows(3).any(|v| v == b"://")
            && !raw.last().is_some_and(|&b| separator(b))
            && raw
                .split(|&b| separator(b))
                .all(|part| part != b"." && part != b".."),
        "{effect} требует однозначный абсолютный локальный путь к файлу"
    );
    for (index, component) in path.components().enumerate() {
        ensure!(
            index < 256 && !matches!(component, Component::ParentDir | Component::CurDir),
            "Путь {effect} неоднозначен"
        );
        #[cfg(windows)]
        match component {
            Component::Prefix(p) => ensure!(
                matches!(
                    p.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                ),
                "{effect} не принимает сети и устройства"
            ),
            Component::Normal(p) => ensure!(
                !p.as_encoded_bytes().contains(&b':')
                    && !p
                        .as_encoded_bytes()
                        .last()
                        .is_some_and(|&b| matches!(b, b'.' | b' ')),
                "{effect} не принимает неоднозначные имена Windows"
            ),
            _ => {}
        }
    }
    for parent in path.ancestors().skip(1) {
        let meta = fs::symlink_metadata(parent)
            .with_context(|| format!("Нет обычной папки WAV {effect}"))?;
        ensure!(
            meta.is_dir() && !alias(&meta),
            "{effect} не принимает ссылку вместо папки"
        );
    }
    Ok(())
}

fn alias(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x0400 != 0 // reparse point (junction/placeholder/etc.)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}

impl FileStamp {
    fn read(effect: A1PcmEffect, meta: &Metadata) -> Result<Self> {
        ensure!(
            meta.is_file() && !alias(meta),
            "{effect} нужен обычный файл без ссылок"
        );
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            ensure!(meta.nlink() == 1, "{effect} не принимает жёсткие ссылки");
            (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        Ok(Self {
            bytes: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            inode,
        })
    }
}

#[derive(Debug)]
struct Stage {
    path: PathBuf,
    file: File,
}

impl Stage {
    fn create(effect: A1PcmEffect, path: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(path)
            .with_context(|| format!("Не удалось создать новый частный WAV {effect}"))?;
        Ok(Self {
            path: path.to_owned(),
            file,
        })
    }

    fn revalidate(&self, effect: A1PcmEffect, stamp: &FileStamp) -> Result<()> {
        check_path(effect, &self.path)?;
        let direct = fs::symlink_metadata(&self.path)?;
        ensure!(
            self.owns_name(&direct)
                && FileStamp::read(effect, &direct)? == *stamp
                && FileStamp::read(effect, &self.file.metadata()?)? == *stamp,
            "Частный WAV {effect} изменился после подготовки"
        );
        Ok(())
    }

    fn owns_name(&self, named: &Metadata) -> bool {
        if !named.is_file() || alias(named) {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.file
                .metadata()
                .is_ok_and(|opened| (opened.dev(), opened.ino()) == (named.dev(), named.ino()))
        }
        #[cfg(not(unix))]
        {
            use same_file::Handle;
            let held = self.file.try_clone().and_then(Handle::from_file);
            match (held, Handle::from_path(&self.path)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            }
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Do not unlink a replacement path after a late stale-file failure.
        if fs::symlink_metadata(&self.path).is_ok_and(|meta| self.owns_name(&meta)) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn float_wave_header(effect: A1PcmEffect, samples: u64) -> Result<[u8; HEADER_BYTES]> {
    let samples = u32::try_from(samples)?;
    let payload = samples
        .checked_mul(OUTPUT_PAIR_BYTES as u32)
        .with_context(|| format!("{effect}: размер PCM вне RIFF"))?;
    let riff = payload
        .checked_add((HEADER_BYTES - 8) as u32)
        .with_context(|| format!("{effect}: переполнение RIFF"))?;
    let mut bytes = [0u8; HEADER_BYTES];
    bytes[..4].copy_from_slice(b"RIFF");
    bytes[4..8].copy_from_slice(&riff.to_le_bytes());
    bytes[8..16].copy_from_slice(b"WAVEfmt ");
    bytes[16..20].copy_from_slice(&18u32.to_le_bytes());
    bytes[20..22].copy_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    bytes[22..24].copy_from_slice(&2u16.to_le_bytes());
    bytes[24..28].copy_from_slice(&A1_BELL_SAMPLE_RATE.to_le_bytes());
    bytes[28..32].copy_from_slice(&(A1_BELL_SAMPLE_RATE * OUTPUT_PAIR_BYTES as u32).to_le_bytes());
    bytes[32..34].copy_from_slice(&(OUTPUT_PAIR_BYTES as u16).to_le_bytes());
    bytes[34..36].copy_from_slice(&32u16.to_le_bytes());
    // fmt.cbSize = 0
    bytes[38..42].copy_from_slice(b"fact");
    bytes[42..46].copy_from_slice(&4u32.to_le_bytes());
    bytes[46..50].copy_from_slice(&samples.to_le_bytes());
    bytes[50..54].copy_from_slice(b"data");
    bytes[54..58].copy_from_slice(&payload.to_le_bytes());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eq(samples: u64) -> A1BellEq {
        A1BellEq {
            clip_id: 3,
            visible_samples: samples,
            center_hz: 1200,
            q_milli: 1500,
            gain_cdb: 1200,
            enabled: true,
        }
    }

    fn wav(path: &Path, pcm: &[[i16; 2]]) -> Vec<u8> {
        let raw: Vec<_> = pcm
            .iter()
            .flat_map(|pair| pair.iter().flat_map(|word| word.to_le_bytes()))
            .collect();
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(48000u32.to_le_bytes());
        bytes.extend(192000u32.to_le_bytes());
        bytes.extend(4u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        // Odd-size non-audio data before real PCM changes the physical offset.
        bytes.extend(b"JUNK\x03\0\0\0abc\0data");
        bytes.extend((raw.len() as u32).to_le_bytes());
        bytes.extend(raw);
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        fs::write(path, &bytes).unwrap();
        bytes
    }

    #[test]
    fn real_decoded_stage_exact_nonzero_source_trim_and_isolated_state() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("исходный звук.wav");
        let out = root.path().join("подготовленный.wav");
        let mut input = vec![[28731, -13148]; 17]; // must never warm the filter
        input.extend((0..411).map(|i| {
            [
                ((i as f64 * std::f64::consts::TAU / 40.0).sin() * 24188.0) as i16,
                if i == 0 { -14000 } else { 0 },
            ]
        }));
        let frozen = wav(&source, &input);
        let cancel = AtomicBool::new(false);
        let prepare =
            prepare_a1_bell_audio(&tools, &source, 17, 417, &eq(400), &out, &cancel).unwrap();
        assert_eq!(prepare.samples(), 400);
        assert_eq!(prepare.path(), out);
        let file = fs::read(&out).unwrap();
        assert_eq!(file.len(), HEADER_BYTES + 400 * OUTPUT_PAIR_BYTES);
        assert_eq!(
            file[..HEADER_BYTES],
            float_wave_header(A1PcmEffect::Bell, 400).unwrap()
        );
        let mut dp = BellStereo::new(&eq(400)).unwrap();
        let mut peak = 0f32;
        for (old, changed) in input[17..417]
            .iter()
            .zip(file[HEADER_BYTES..].chunks_exact(8))
        {
            let expected = dp
                .process_pair(old.map(|word| f32::from(word) / 32768.0))
                .unwrap();
            let [l, r] = expected;
            assert_eq!(&changed[..4], &l.to_le_bytes());
            assert_eq!(&changed[4..], &r.to_le_bytes());
            peak = peak.max(l.abs());
        }
        assert!(peak > 1.0); // no hidden clamp or level normalization
        let decoded = crate::media::command(tools.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args([
                "-map",
                "0:a:0",
                "-f",
                "f32le",
                "-c:a",
                "pcm_f32le",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert_eq!(decoded.stdout, file[HEADER_BYTES..]);
        assert_eq!(fs::read(&source).unwrap(), frozen);
        prepare.revalidate().unwrap();
        drop(prepare);
        assert!(!out.exists());
    }

    #[test]
    fn bounds_cancellation_bad_source_and_no_clobber_do_not_leave_partial_output() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("valid.wav");
        let out = root.path().join("stage.wav");
        let frozen = wav(&source, &[[1200, 10000]; 60]);
        let run = AtomicBool::new(false);
        let stop = AtomicBool::new(true);
        assert!(prepare_a1_bell_audio(&tools, &source, 0, 60, &eq(60), &out, &stop).is_err());
        assert!(prepare_a1_bell_audio(&tools, &source, 0, 61, &eq(61), &out, &run).is_err());
        assert!(prepare_a1_bell_audio(&tools, &source, 0, 60, &eq(59), &out, &run).is_err());
        assert!(!out.exists());
        let bad = root.path().join("truncated.wav");
        fs::write(&bad, &frozen[..frozen.len() - 1]).unwrap();
        assert!(prepare_a1_bell_audio(&tools, &bad, 0, 60, &eq(60), &out, &run).is_err());
        assert!(!out.exists());
        fs::write(&out, b"occupied").unwrap();
        assert!(prepare_a1_bell_audio(&tools, &source, 0, 60, &eq(60), &out, &run).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"occupied");
        assert_eq!(fs::read(&source).unwrap(), frozen);
    }

    #[test]
    fn late_stale_source_and_stage_replacement_fail_independently() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("valid.wav");
        let out = root.path().join("stage.wav");
        let kept = root.path().join("kept-stage.wav");
        let prev = root.path().join("kept-source.wav");
        let original = wav(&source, &[[1200, 10000]; 12]);
        let run = AtomicBool::new(false);
        let render = prepare_a1_bell_audio(&tools, &source, 0, 12, &eq(12), &out, &run).unwrap();
        fs::rename(&out, &kept).unwrap();
        fs::copy(&kept, &out).unwrap();
        assert!(render.revalidate().is_err());
        drop(render);
        assert_eq!(fs::read(&out).unwrap(), fs::read(&kept).unwrap());
        fs::remove_file(&out).unwrap();
        let render = prepare_a1_bell_audio(&tools, &source, 0, 12, &eq(12), &out, &run).unwrap();
        fs::rename(&source, &prev).unwrap();
        fs::copy(&prev, &source).unwrap();
        assert!(render.revalidate().is_err());
        drop(render);
        assert!(!out.exists());
        assert_eq!(fs::read(&source).unwrap(), original);
    }

    #[test]
    fn one_pair_and_maximum_header_are_finite_and_exact() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("one.wav");
        let out = root.path().join("stage.wav");
        wav(&source, &[[1200, -13000]]);
        let run = AtomicBool::new(false);
        let renderer = prepare_a1_bell_audio(&tools, &source, 0, 1, &eq(1), &out, &run).unwrap();
        assert_eq!(renderer.samples(), 1);
        assert_eq!(fs::metadata(&out).unwrap().len(), 66);
        let max = float_wave_header(A1PcmEffect::Bell, MAX_A1_BELL_SAMPLES).unwrap();
        assert_eq!(
            u32::from_le_bytes(max[54..58].try_into().unwrap()),
            46_080_000
        );
    }
}
