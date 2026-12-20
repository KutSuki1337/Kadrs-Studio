//! Narrow timing and packet-location witnesses for QuickTime HFR and flat ISO AAC.
//! Every offset is under the held regular-file extent. Only box headers
//! and short fixed timing fields are read, never atom-sized payloads.

use anyhow::{bail, ensure, Context, Result};
use std::{
    io::{Read, Seek, SeekFrom},
    ops::Range,
};

const MAX_BOXES: usize = 1024;
const MAX_MDATS: usize = 32;
const MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_BRANCH_FILE: u64 = 64 * 1024 * 1024;
const MAX_BRANCH_CHUNK_ROWS: u32 = 2048;
const RATE: u64 = 48_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    HfrQuickTime,
    BranchIso,
}

impl Profile {
    fn brand(self) -> [u8; 4] {
        match self {
            Self::HfrQuickTime => *b"qt  ",
            Self::BranchIso => *b"isom",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::HfrQuickTime => "HFR AAC",
            Self::BranchIso => "MP4 AAC",
        }
    }
}

pub(super) struct AtomProof {
    media_data: Vec<Range<u64>>,
}

impl AtomProof {
    pub(super) fn contains_packet(&self, pos: u64, bytes: u32) -> bool {
        bytes > 0
            && pos.checked_add(u64::from(bytes)).is_some_and(|end| {
                self.media_data
                    .iter()
                    .any(|mdat| mdat.start <= pos && end <= mdat.end)
            })
    }
}

#[derive(Clone, Copy)]
struct Atom {
    kind: [u8; 4],
    data: u64,
    end: u64,
}

impl Atom {
    fn size(self) -> u64 {
        self.end - self.data
    }

    fn range(self) -> Range<u64> {
        self.data..self.end
    }
}

struct Reader<R, F> {
    read: R,
    used: usize,
    file_end: u64,
    check: F,
}

impl<R: Read + Seek, F: FnMut() -> Result<()>> Reader<R, F> {
    fn read_at<const N: usize>(&mut self, offset: u64, limit: u64) -> Result<[u8; N]> {
        (self.check)()?;
        ensure!(
            offset
                .checked_add(N as u64)
                .is_some_and(|end| end <= limit && end <= self.file_end),
            "Поле QuickTime выходит за границу атома AAC"
        );
        self.read.seek(SeekFrom::Start(offset))?;
        let mut bytes = [0; N];
        self.read
            .read_exact(&mut bytes)
            .context("Обрезанный атом QuickTime AAC")?;
        Ok(bytes)
    }

    fn field<const N: usize>(&mut self, atom: Atom, offset: u64) -> Result<[u8; N]> {
        self.read_at(
            atom.data
                .checked_add(offset)
                .context("Переполнение смещения QuickTime")?,
            atom.end,
        )
    }

    fn children(&mut self, range: Range<u64>) -> Result<Vec<Atom>> {
        let mut at = range.start;
        let mut out = Vec::new();
        while at < range.end {
            self.used += 1;
            ensure!(self.used <= MAX_BOXES, "Слишком много атомов QuickTime AAC");
            let [a, b, c, d, k, l, m, n] = self.read_at::<8>(at, range.end)?;
            let kind = [k, l, m, n];
            let short = u32::from_be_bytes([a, b, c, d]);
            let (size, header) = match short {
                0 => bail!("Неподтверждённый атом QuickTime AAC без явной длины"),
                1 => (u64::from_be_bytes(self.read_at(at + 8, range.end)?), 16),
                size => (u64::from(size), 8),
            };
            let header = header + if &kind == b"uuid" { 16 } else { 0 };
            let end = at
                .checked_add(size)
                .context("Переполнение длины QuickTime AAC")?;
            ensure!(
                size >= header && end <= range.end,
                "Некорректные границы атома QuickTime AAC"
            );
            out.push(Atom {
                kind,
                data: at + header,
                end,
            });
            at = end;
        }
        Ok(out)
    }

    fn time(&mut self, atom: Atom) -> Result<(u32, u64)> {
        let head = self.field::<4>(atom, 0)?;
        ensure!(
            head[1..] == [0, 0, 0],
            "Неизвестные флаги часов QuickTime AAC"
        );
        match head[0] {
            0 => {
                let scale = u32::from_be_bytes(self.field(atom, 12)?);
                let duration = u32::from_be_bytes(self.field(atom, 16)?);
                Ok((scale, u64::from(duration)))
            }
            1 => Ok((
                u32::from_be_bytes(self.field(atom, 20)?),
                u64::from_be_bytes(self.field(atom, 24)?),
            )),
            _ => bail!("Неизвестная версия часов QuickTime AAC"),
        }
    }

    fn track(&mut self, atom: Atom) -> Result<(u32, u64)> {
        let [v] = self.field::<1>(atom, 0)?;
        let (id, duration) = match v {
            0 => (
                u32::from_be_bytes(self.field(atom, 12)?),
                u64::from(u32::from_be_bytes(self.field(atom, 20)?)),
            ),
            1 => (
                u32::from_be_bytes(self.field(atom, 20)?),
                u64::from_be_bytes(self.field(atom, 28)?),
            ),
            _ => bail!("Неизвестная версия дорожки QuickTime AAC"),
        };
        ensure!(id > 0, "В QuickTime нет номера дорожки AAC");
        Ok((id, duration))
    }

    fn check_decode_table(
        &mut self,
        children: &[Atom],
        logical: u64,
        profile: Profile,
    ) -> Result<()> {
        let label = profile.label();
        ensure!(
            !children
                .iter()
                .any(|a| matches!(&a.kind, b"ctts" | b"cslg")),
            "В {label} не допускается отдельная шкала композиции ctts/cslg"
        );
        let stts = unique(children, b"stts")?;
        let (whole, tail) = (1 + logical / 1024, logical % 1024);
        let rows: u32 = if tail == 0 { 1 } else { 2 };
        ensure!(
            stts.size() == 8 + 8 * u64::from(rows)
                && self.field::<4>(stts, 0)? == [0; 4]
                && u32::from_be_bytes(self.field(stts, 4)?) == rows
                && u64::from(u32::from_be_bytes(self.field(stts, 8)?)) == whole
                && u32::from_be_bytes(self.field(stts, 12)?) == 1024,
            "Неверный физический stts {label}: нужны полные блоки по 1024"
        );
        if tail != 0 {
            ensure!(
                u32::from_be_bytes(self.field(stts, 16)?) == 1
                    && u64::from(u32::from_be_bytes(self.field(stts, 20)?)) == tail,
                "Неверная длина последнего физического AAC-пакета в stts"
            );
        }
        Ok(())
    }

    fn check_edit(
        &mut self,
        elst: Atom,
        assessed_movie_ticks: u64,
        profile: Profile,
    ) -> Result<()> {
        let label = profile.label();
        let [version, a, b, c, n0, n1, n2, n3] = self.field::<8>(elst, 0)?;
        ensure!(
            [a, b, c] == [0, 0, 0] && [n0, n1, n2, n3] == [0, 0, 0, 1],
            "Звуку {label} нужен ровно один edit list без пустого сегмента"
        );
        let (duration, start, rate) = match (version, elst.size()) {
            (0, 20) => (
                u64::from(u32::from_be_bytes(self.field(elst, 8)?)),
                i64::from(i32::from_be_bytes(self.field(elst, 12)?)),
                self.field::<4>(elst, 16)?,
            ),
            (1, 28) => (
                u64::from_be_bytes(self.field(elst, 8)?),
                i64::from_be_bytes(self.field(elst, 16)?),
                self.field::<4>(elst, 24)?,
            ),
            _ => bail!("Некорректный размер или версия edit list звука {label}"),
        };
        ensure!(
            duration == assessed_movie_ticks && start == 1024 && rate == [0,1,0,0],
            "Edit list {label} обязан начинаться с 1024, иметь скорость 1 и точную полную длительность"
        );
        Ok(())
    }

    fn single_full_box_entry(&mut self, parent: Atom) -> Result<Atom> {
        let prefix = self.field::<8>(parent, 0)?;
        ensure!(
            prefix == [0, 0, 0, 0, 0, 0, 0, 1],
            "Для MP4 AAC нужно ровно одно описание и одна локальная ссылка данных"
        );
        let entries = self.children(parent.data + 8..parent.end)?;
        let [entry] = entries.as_slice() else {
            bail!("Физическое число записей stsd/dref MP4 AAC расходится с заголовком");
        };
        Ok(*entry)
    }

    fn check_single_iso_chunk_description(&mut self, stsc: Atom) -> Result<()> {
        let count = u32::from_be_bytes(self.field(stsc, 4)?);
        ensure!(
            self.field::<4>(stsc, 0)? == [0; 4]
                && (1..=MAX_BRANCH_CHUNK_ROWS).contains(&count)
                && stsc.size() == 8 + u64::from(count) * 12,
            "Некорректная или превышающая предел таблица stsc MP4 AAC"
        );
        let mut last_chunk = 0;
        for i in 0..u64::from(count) {
            let row = self.field::<12>(stsc, 8 + 12 * i)?;
            let chunk = u32::from_be_bytes(row[0..4].try_into().unwrap());
            let count = u32::from_be_bytes(row[4..8].try_into().unwrap());
            ensure!(
                chunk > last_chunk
                    && (i != 0 || chunk == 1)
                    && count != 0
                    && row[8..12] == [0, 0, 0, 1],
                "Таблица stsc MP4 AAC не использует единственное локальное описание отсчётов"
            );
            last_chunk = chunk;
        }
        Ok(())
    }

    /// Both selected tracks must reference the sole self-contained ISO
    /// data entry. A local-looking URL or a second alternate is not proof.
    fn check_iso_track_data(&mut self, minf: &[Atom], samples: &[Atom], video: bool) -> Result<()> {
        let data = self.children(unique(minf, b"dinf")?.range())?;
        let entry = self.single_full_box_entry(unique(&data, b"dref")?)?;
        ensure!(
            entry.kind == *b"url "
                && entry.size() == 4
                && self.field::<4>(entry, 0)? == [0, 0, 0, 1],
            "MP4 AAC не поддерживает внешний или неоднозначный источник данных дорожки"
        );
        ensure!(
            !samples
                .iter()
                .any(|a| matches!(&a.kind, b"senc" | b"saio" | b"saiz" | b"pssh")),
            "MP4 AAC не поддерживает шифрование или вспомогательные таблицы защищённых отсчётов"
        );
        for group in samples
            .iter()
            .filter(|a| matches!(&a.kind, b"sbgp" | b"sgpd"))
        {
            ensure!(
                self.field::<4>(*group, 4)? != *b"seig",
                "MP4 AAC не поддерживает группы шифрования отсчётов"
            );
        }
        self.check_single_iso_chunk_description(unique(samples, b"stsc")?)?;
        let entry = self.single_full_box_entry(unique(samples, b"stsd")?)?;
        let (kind, fields, config) = if video {
            (*b"avc1", 78, b"avcC")
        } else {
            (*b"mp4a", 28, b"esds")
        };
        ensure!(
            entry.kind == kind
                && entry.size() >= fields
                && self.field::<8>(entry, 0)? == [0, 0, 0, 0, 0, 0, 0, 1],
            "В MP4 AAC нужна одна дорожка avc1 и одна mp4a с локальной ссылкой №1"
        );
        if !video {
            // Plain ISO AudioSampleEntry, not the longer QuickTime variants.
            ensure!(
                self.field::<2>(entry, 8)? == [0, 0],
                "MP4 AAC требует обычное описание звуковых отсчётов ISO"
            );
        }
        let children = self.children(entry.data + fields..entry.end)?;
        ensure!(
            !children
                .iter()
                .any(|a| matches!(&a.kind, b"sinf" | b"schm" | b"schi" | b"tenc" | b"pssh"))
                && unique(&children, config)?.size() > 0,
            "MP4 AAC не поддерживает защищённый или пустой формат отсчётов"
        );
        Ok(())
    }
}

fn unique(atoms: &[Atom], kind: &[u8; 4]) -> Result<Atom> {
    let mut found = atoms.iter().copied().filter(|a| &a.kind == kind);
    let item = found
        .next()
        .with_context(|| format!("В QuickTime нет атома {}", String::from_utf8_lossy(kind)))?;
    ensure!(
        found.next().is_none(),
        "Повтор атома {} в QuickTime AAC",
        String::from_utf8_lossy(kind)
    );
    Ok(item)
}

pub(super) fn audit(
    original: impl Read + Seek,
    file_len: u64,
    video_id: u32,
    audio_id: u32,
    logical: u64,
    check: impl FnMut() -> Result<()>,
) -> Result<AtomProof> {
    audit_profile(
        original,
        file_len,
        video_id,
        audio_id,
        logical,
        check,
        Profile::HfrQuickTime,
    )
}

/// Separate physical-ISO admission for short ordinary video. The legacy
/// QuickTime entry point retains its own brand and HFR caller preconditions.
pub(super) fn audit_branch_flat_mp4(
    file: impl Read + Seek,
    file_len: u64,
    video_id: u32,
    audio_id: u32,
    logical: u64,
    check: impl FnMut() -> Result<()>,
) -> Result<AtomProof> {
    ensure!(
        (8..=MAX_BRANCH_FILE).contains(&file_len) && (1..=6 * RATE).contains(&logical),
        "MP4 AAC требует короткий оригинал до 6 секунд и 64 МиБ"
    );
    audit_profile(
        file,
        file_len,
        video_id,
        audio_id,
        logical,
        check,
        Profile::BranchIso,
    )
}

fn audit_profile(
    original: impl Read + Seek,
    file_len: u64,
    video_id: u32,
    audio_id: u32,
    logical: u64,
    check: impl FnMut() -> Result<()>,
    profile: Profile,
) -> Result<AtomProof> {
    let label = profile.label();
    ensure!(
        (8..=MAX_FILE).contains(&file_len) && video_id > 0 && audio_id > 0 && video_id != audio_id,
        "Неподтверждённый файл или номера дорожек {label}"
    );
    let mut r = Reader {
        read: original,
        used: 0,
        file_end: file_len,
        check,
    };
    let top = r.children(0..file_len)?;
    ensure!(
        !top.iter()
            .any(|a| matches!(&a.kind, b"moof" | b"mfra" | b"styp" | b"sidx" | b"cmov")),
        "Фрагментированный или сжатый контейнер {label} не поддерживается"
    );
    let ftyp = unique(&top, b"ftyp")?;
    ensure!(
        top.first().is_some_and(|a| a.data == ftyp.data)
            && (8..=4096).contains(&ftyp.size())
            && ftyp.size() % 4 == 0
            && r.field::<4>(ftyp, 0)? == profile.brand(),
        "{}",
        match profile {
            Profile::HfrQuickTime => "Требуется настоящий QuickTime MOV: ftyp major brand qt",
            Profile::BranchIso => "Требуется плоский ISO MP4: ftyp major brand isom",
        }
    );
    let media_data: Vec<_> = top
        .iter()
        .filter(|a| &a.kind == b"mdat" && a.size() > 0)
        .map(|a| a.range())
        .collect();
    ensure!(
        (1..=MAX_MDATS).contains(&media_data.len()),
        "Нет ограниченной области mdat для {label}"
    );

    let movie = unique(&top, b"moov")?;
    let movie_children = r.children(movie.range())?;
    ensure!(
        !movie_children
            .iter()
            .any(|a| matches!(&a.kind, b"mvex" | b"cmov" | b"moof")),
        "Фрагментированный или сжатый контейнер {label} не поддерживается"
    );
    if profile == Profile::BranchIso {
        ensure!(
            !top.iter()
                .chain(&movie_children)
                .any(|a| &a.kind == b"pssh"),
            "MP4 AAC не поддерживает защищённый контейнер"
        );
    }
    let (scale, movie_duration) = r.time(unique(&movie_children, b"mvhd")?)?;
    let exact = u128::from(logical) * u128::from(scale);
    ensure!(
        scale != 0 && movie_duration > 0 && exact == u128::from(movie_duration) * u128::from(RATE),
        "Часы mvhd не соответствуют точной длительности {label}"
    );
    let tracks: Vec<_> = movie_children
        .iter()
        .copied()
        .filter(|a| &a.kind == b"trak")
        .collect();
    ensure!(
        tracks.len() == 2,
        "Контейнер {label} должен содержать ровно две дорожки"
    );
    let mut audio_seen = false;
    let mut video_seen = false;
    for track in tracks {
        let fields = r.children(track.range())?;
        let (id, duration) = r.track(unique(&fields, b"tkhd")?)?;
        let mdia = r.children(unique(&fields, b"mdia")?.range())?;
        let handler = r.field::<4>(unique(&mdia, b"hdlr")?, 8)?;
        let media_header = unique(&mdia, b"mdhd")?;
        if id == video_id && handler == *b"vide" && !video_seen {
            if profile == Profile::BranchIso {
                ensure!(
                    duration == movie_duration,
                    "Часы tkhd видеодорожки MP4 не совпадают с длительностью фильма"
                );
                let minf = r.children(unique(&mdia, b"minf")?.range())?;
                let samples = r.children(unique(&minf, b"stbl")?.range())?;
                r.check_iso_track_data(&minf, &samples, true)?;
            }
            video_seen = true;
            continue;
        }
        ensure!(
            id == audio_id && handler == *b"soun" && !audio_seen,
            "Номер выбранного AAC-потока не совпадает с физической дорожкой tkhd"
        );
        audio_seen = true;
        let (rate, media_duration) = r.time(media_header)?;
        ensure!(
            u64::from(rate) == RATE
                && logical.checked_add(1024) == Some(media_duration)
                && duration == movie_duration,
            "Звуковые часы mdhd/tkhd не соответствуют точному AAC с priming 1024"
        );
        let minf = r.children(unique(&mdia, b"minf")?.range())?;
        let samples = r.children(unique(&minf, b"stbl")?.range())?;
        if profile == Profile::BranchIso {
            r.check_iso_track_data(&minf, &samples, false)?;
        }
        r.check_decode_table(&samples, logical, profile)?;
        let edts = r.children(unique(&fields, b"edts")?.range())?;
        ensure!(edts.len() == 1, "У дорожки AAC должен быть один атом elst");
        r.check_edit(unique(&edts, b"elst")?, movie_duration, profile)?;
    }
    ensure!(
        audio_seen && video_seen,
        "Дорожки QuickTime AAC не совпадают с проверенными потоками"
    );
    Ok(AtomProof { media_data })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn atom(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend(name);
        bytes.extend(payload);
        bytes
    }

    fn combine(name: &[u8; 4], parts: &[Vec<u8>]) -> Vec<u8> {
        atom(name, &parts.concat())
    }

    fn clock(kind: &[u8; 4], timescale: u32, duration: u64, wide: bool) -> Vec<u8> {
        let mut fields = vec![0; if wide { 32 } else { 20 }];
        if wide {
            fields[0] = 1;
            fields[20..24].copy_from_slice(&timescale.to_be_bytes());
            fields[24..32].copy_from_slice(&duration.to_be_bytes());
        } else {
            fields[12..16].copy_from_slice(&timescale.to_be_bytes());
            fields[16..20].copy_from_slice(&(duration as u32).to_be_bytes());
        }
        atom(kind, &fields)
    }

    fn track(wide: bool, audio: bool, raw: u64, start: i64, entries: u32) -> Vec<u8> {
        let id: u32 = if audio { 13 } else { 7 };
        let mut track_header = vec![0; if wide { 36 } else { 24 }];
        track_header[0] = u8::from(wide);
        if wide {
            track_header[20..24].copy_from_slice(&id.to_be_bytes());
            track_header[28..36].copy_from_slice(&1000_u64.to_be_bytes());
        } else {
            track_header[12..16].copy_from_slice(&id.to_be_bytes());
            track_header[20..24].copy_from_slice(&1000_u32.to_be_bytes());
        }
        let mut parts = vec![atom(b"tkhd", &track_header)];
        if audio {
            let mut edit = vec![u8::from(wide), 0, 0, 0];
            edit.extend(entries.to_be_bytes());
            if wide {
                edit.extend(1000_u64.to_be_bytes());
                edit.extend(start.to_be_bytes());
            } else {
                edit.extend(1000_u32.to_be_bytes());
                edit.extend((start as i32).to_be_bytes());
            }
            edit.extend([0, 1, 0, 0]);
            parts.push(combine(b"edts", &[atom(b"elst", &edit)]));
        }
        let mut handler = [0; 12];
        handler[8..12].copy_from_slice(if audio { b"soun" } else { b"vide" });
        let mut media = vec![
            clock(b"mdhd", 48000, if audio { raw } else { 48000 }, wide),
            atom(b"hdlr", &handler),
        ];
        if audio {
            let table: Vec<_> = [0_u32, 2, 47, 1024, 1, 896]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect();
            let stbl = combine(b"stbl", &[atom(b"stts", &table)]);
            media.push(combine(b"minf", &[stbl]));
        }
        parts.push(combine(b"mdia", &media));
        combine(b"trak", &parts)
    }

    fn fixture(wide: bool, raw: u64, start: i64, entries: u32) -> Vec<u8> {
        let ftyp = atom(b"ftyp", b"qt  \0\0\0\0qt  ");
        let mdat = atom(b"mdat", &[45; 80]);
        let mvhd = clock(b"mvhd", 1000, 1000, wide);
        let moov = combine(
            b"moov",
            &[
                mvhd,
                track(wide, false, 0, 0, 0),
                track(wide, true, raw, start, entries),
            ],
        );
        [ftyp, mdat, moov].concat()
    }

    fn approve(bytes: &[u8], audio: u32) -> Result<AtomProof> {
        audit(
            Cursor::new(bytes),
            bytes.len() as u64,
            7,
            audio,
            48000,
            || Ok(()),
        )
    }

    // Minimal atom witnesses, not playable substitutes for integration
    // fixtures: the calling proof still needs stock FFmpeg packet+PCM reads.
    fn iso_track(wide: bool, video: bool, logical: u64) -> Vec<u8> {
        let id: u32 = if video { 7 } else { 13 };
        let mut header = vec![0; if wide { 36 } else { 24 }];
        header[0] = u8::from(wide);
        if wide {
            header[20..24].copy_from_slice(&id.to_be_bytes());
            header[28..36].copy_from_slice(&logical.to_be_bytes());
        } else {
            header[12..16].copy_from_slice(&id.to_be_bytes());
            header[20..24].copy_from_slice(&(logical as u32).to_be_bytes());
        }
        let mut track = vec![atom(b"tkhd", &header)];
        let (kind, config, slots, timescale, media_count) = if video {
            (b"avc1", b"avcC", 78, 24, logical / 2_000)
        } else {
            (b"mp4a", b"esds", 28, 48_000, logical + 1_024)
        };
        let mut sample = vec![0; slots];
        sample[7] = 1;
        sample.extend(atom(config, &[1, 0, 1]));
        let prefix: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 1];
        let single =
            |wrapper, kind, entry| atom(wrapper, &[prefix.to_vec(), atom(kind, entry)].concat());
        let desc = single(b"stsd", kind, &sample);
        let refs = single(b"dref", b"url ", &[0, 0, 0, 1]);
        let mut stsc = prefix.to_vec();
        stsc.extend([1_u32, 1, 1].into_iter().flat_map(u32::to_be_bytes));
        let mut sample_tables = vec![desc, atom(b"stsc", &stsc)];
        if !video {
            let tail = logical % 1024;
            let mut rows = vec![
                0,
                if tail == 0 { 1 } else { 2 },
                (1 + logical / 1024) as u32,
                1024,
            ];
            if tail != 0 {
                rows.extend([1, tail as u32]);
            }
            let timing = rows
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            sample_tables.push(atom(b"stts", &timing));
            // Actual AAC sample groups may describe preroll, not encryption.
            sample_tables.push(atom(b"sgpd", b"\0\0\0\0roll"));
            let mut edit = vec![u8::from(wide), 0, 0, 0, 0, 0, 0, 1];
            if wide {
                edit.extend(logical.to_be_bytes());
                edit.extend(1024_i64.to_be_bytes());
            } else {
                edit.extend((logical as u32).to_be_bytes());
                edit.extend(1024_i32.to_be_bytes());
            }
            edit.extend([0, 1, 0, 0]);
            track.push(combine(b"edts", &[atom(b"elst", &edit)]));
        }
        let mut handler = [0; 12];
        handler[8..12].copy_from_slice(if video { b"vide" } else { b"soun" });
        let mdia = combine(
            b"mdia",
            &[
                clock(b"mdhd", timescale, media_count, wide),
                atom(b"hdlr", &handler),
                combine(
                    b"minf",
                    &[combine(b"dinf", &[refs]), combine(b"stbl", &sample_tables)],
                ),
            ],
        );
        track.push(mdia);
        combine(b"trak", &track)
    }

    fn iso_fixture(wide: bool, logical: u64, fast_start: bool) -> Vec<u8> {
        let ftyp = atom(b"ftyp", b"isom\0\0\0\0isomiso2avc1mp41");
        let mdat = atom(b"mdat", &[0x35; 80]);
        let moov = combine(
            b"moov",
            &[
                clock(b"mvhd", 48_000, logical, wide),
                iso_track(wide, true, logical),
                iso_track(wide, false, logical),
            ],
        );
        if fast_start {
            [ftyp, moov, mdat].concat()
        } else {
            [ftyp, mdat, moov].concat()
        }
    }

    fn approve_iso(bytes: &[u8], logical: u64) -> Result<AtomProof> {
        audit_branch_flat_mp4(
            Cursor::new(bytes),
            bytes.len() as u64,
            7,
            13,
            logical,
            || Ok(()),
        )
    }

    fn type_at(bytes: &[u8], kind: &[u8; 4], occurrence: usize) -> usize {
        bytes
            .windows(4)
            .enumerate()
            .filter(|(_, x)| *x == kind.as_slice())
            .nth(occurrence)
            .unwrap()
            .0
    }

    #[test]
    fn flat_iso_checks_fractional_source_seconds_without_widening_hfr() -> Result<()> {
        for (wide, n, fast) in [
            (false, 72_000, false),
            (true, 204_000, true),
            (true, 128_000, true),
        ] {
            let bytes = iso_fixture(wide, n, fast);
            let proof = approve_iso(&bytes, n)?;
            let mdat = (type_at(&bytes, b"mdat", 0) + 4) as u64;
            assert!(proof.contains_packet(mdat, 80));
            assert!(!proof.contains_packet(mdat - 1, 2));
            assert!(!proof.contains_packet(mdat + 79, 2));
            assert!(audit(Cursor::new(&bytes), bytes.len() as u64, 7, 13, n, || Ok(())).is_err());
            assert!(approve_iso(&bytes, n + 1).is_err());
            assert!(approve_iso(&bytes[..bytes.len() - 1], n).is_err());
        }
        let mov = fixture(false, 49_024, 1_024, 1);
        assert!(approve(&mov, 13).is_ok());
        assert!(approve_iso(&mov, 48_000).is_err());
        assert!(audit_branch_flat_mp4(
            Cursor::new(&mov),
            MAX_BRANCH_FILE + 1,
            7,
            13,
            48_000,
            || Ok(())
        )
        .is_err());
        assert!(
            audit_branch_flat_mp4(Cursor::new(&mov), mov.len() as u64, 7, 13, 0, || Ok(()))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn flat_iso_refuses_external_alternate_encrypted_and_fragmented_tracks() {
        let n = 72_000;
        let original = iso_fixture(false, n, true);
        for (kind, occurrence, offset, bad) in [
            // ftyp still has compatible isom; major brand is authoritative.
            (b"ftyp", 0, 4, *b"mp42"),
            (b"url ", 0, 4, [0; 4]), // no self-contained flag, even with no path
            (b"url ", 1, 4, [0; 4]),
            (b"dref", 1, 8, 2_u32.to_be_bytes()), // advertised alternate dref
            (b"dref", 0, 0, *b"free"),
            (b"stsd", 1, 8, 2_u32.to_be_bytes()), // advertised alternate description
            (b"avc1", 1, 8, [0, 0, 0, 2]),        // movie video sample data_reference_index
            (b"mp4a", 0, 0, *b"enca"),
            (b"avcC", 0, 0, *b"sinf"),
            (b"stsc", 1, 20, 2_u32.to_be_bytes()), // actual chunk uses nonexistent stsd index
            (b"sgpd", 0, 8, *b"seig"),
            (b"sgpd", 0, 0, *b"pssh"),
            (b"sgpd", 0, 0, *b"ctts"),
        ] {
            let mut bytes = original.clone();
            let at = type_at(&bytes, kind, occurrence) + offset;
            bytes[at..at + 4].copy_from_slice(&bad);
            assert!(
                approve_iso(&bytes, n).is_err(),
                "allowed {:?}/{occurrence} changed at {offset}",
                kind
            );
        }
        let bytes = [original, atom(b"moof", &[])].concat();
        assert!(approve_iso(&bytes, n).is_err());
    }

    #[test]
    fn flat_iso_rejects_mismatched_movie_scale_ids_media_clock_edits_and_tail() {
        let n = 72_000;
        let original = iso_fixture(false, n, false);
        for (kind, occurrence, offset, bad) in [
            (b"mvhd", 0, 20, 71_999_u32),
            (b"tkhd", 0, 24, 71_999),
            (b"tkhd", 1, 16, 7), // duplicate selected physical track ID
            (b"mdhd", 1, 20, 73_023),
            (b"elst", 0, 8, 2),
            (b"elst", 0, 16, 512),
            (b"elst", 0, 20, 65_535),
            (b"stts", 0, 24, 2),
            (b"stts", 0, 28, 319),
        ] {
            let mut bytes = original.clone();
            let at = type_at(&bytes, kind, occurrence) + offset;
            bytes[at..at + 4].copy_from_slice(&bad.to_be_bytes());
            assert!(
                approve_iso(&bytes, n).is_err(),
                "allowed {:?}/{occurrence} changed at {offset}",
                kind
            );
        }
        assert!(audit_branch_flat_mp4(
            Cursor::new(&original),
            original.len() as u64,
            7,
            2,
            n,
            || Ok(())
        )
        .is_err());
        let mut reads = 0;
        assert!(audit_branch_flat_mp4(
            Cursor::new(&original),
            original.len() as u64,
            7,
            13,
            n,
            || {
                reads += 1;
                ensure!(reads < 12, "cancel");
                Ok(())
            }
        )
        .is_err());
        assert_eq!(reads, 12);
    }

    #[test]
    fn exact_small_and_large_edit_windows_bind_to_track_and_mdat() {
        for wide in [false, true] {
            let bytes = fixture(wide, 49024, 1024, 1);
            let proved = approve(&bytes, 13).unwrap();
            assert!(proved.contains_packet(28, 80));
            assert!(proved.contains_packet(29, 79));
            for &(pos, len) in &[(27, 1), (108, 1), (107, 2), (28, 0), (u64::MAX, 1)] {
                assert!(!proved.contains_packet(pos, len));
            }
            assert!(approve(&bytes, 14).is_err());
            assert!(audit(
                Cursor::new(&bytes),
                bytes.len() as u64,
                7,
                13,
                48000,
                || bail!("cancel")
            )
            .is_err());
        }
    }

    #[test]
    fn rejects_mismatched_times_empty_or_second_edit_and_incomplete_atoms() {
        for &(raw, start, count) in &[
            (49023, 1024, 1),
            (49024, -1, 1),
            (49024, 1025, 1),
            (49024, 1024, 2),
        ] {
            assert!(approve(&fixture(false, raw, start, count), 13).is_err());
        }
        let bytes = fixture(false, 49024, 1024, 1);
        assert!(approve(&bytes[..bytes.len() - 1], 13).is_err());
        let mut short_packet = bytes.clone();
        let timing = short_packet
            .windows(4)
            .position(|field| field == b"stts")
            .unwrap();
        short_packet[timing + 24..timing + 28].copy_from_slice(&895_u32.to_be_bytes());
        assert!(format!("{:#}", approve(&short_packet, 13).err().unwrap()).contains("stts"));
        let duplicate = [bytes.clone(), atom(b"ftyp", b"qt  \0\0\0\0")].concat();
        assert!(approve(&duplicate, 13).is_err());
        let fragmented = [bytes, atom(b"moof", &[])].concat();
        assert!(approve(&fragmented, 13).is_err());
    }
}
