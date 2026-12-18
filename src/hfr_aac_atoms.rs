//! Narrow QuickTime timing and packet-location witness for source AAC.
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
const RATE: u64 = 48_000;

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

    fn check_decode_table(&mut self, stbl: Atom, logical: u64) -> Result<()> {
        let children = self.children(stbl.range())?;
        ensure!(
            !children
                .iter()
                .any(|a| matches!(&a.kind, b"ctts" | b"cslg")),
            "В AAC HFR не допускается отдельная шкала композиции ctts/cslg"
        );
        let stts = unique(&children, b"stts")?;
        let (whole, tail) = (1 + logical / 1024, logical % 1024);
        let rows: u32 = if tail == 0 { 1 } else { 2 };
        ensure!(
            stts.size() == 8 + 8 * u64::from(rows)
                && self.field::<4>(stts, 0)? == [0; 4]
                && u32::from_be_bytes(self.field(stts, 4)?) == rows
                && u64::from(u32::from_be_bytes(self.field(stts, 8)?)) == whole
                && u32::from_be_bytes(self.field(stts, 12)?) == 1024,
            "Неверный физический stts AAC HFR: нужны полные блоки по 1024"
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

    fn check_edit(&mut self, elst: Atom, assessed_movie_ticks: u64) -> Result<()> {
        let [version, a, b, c, n0, n1, n2, n3] = self.field::<8>(elst, 0)?;
        ensure!(
            [a, b, c] == [0, 0, 0] && [n0, n1, n2, n3] == [0, 0, 0, 1],
            "Звуку HFR AAC нужен ровно один edit list без пустого сегмента"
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
            _ => bail!("Некорректный размер или версия edit list звука HFR AAC"),
        };
        ensure!(
            duration == assessed_movie_ticks && start == 1024 && rate == [0,1,0,0],
            "Edit list HFR AAC обязан начинаться с 1024, иметь скорость 1 и точную полную длительность"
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
    ensure!(
        (8..=MAX_FILE).contains(&file_len) && video_id > 0 && audio_id > 0 && video_id != audio_id,
        "Неподтверждённый файл или номера дорожек MOV AAC"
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
        "Фрагментированный или сжатый QuickTime AAC не поддерживается"
    );
    let ftyp = unique(&top, b"ftyp")?;
    ensure!(
        top.first().is_some_and(|a| a.data == ftyp.data)
            && (8..=4096).contains(&ftyp.size())
            && ftyp.size() % 4 == 0
            && r.field::<4>(ftyp, 0)? == *b"qt  ",
        "Требуется настоящий QuickTime MOV: ftyp major brand qt"
    );
    let media_data: Vec<_> = top
        .iter()
        .filter(|a| &a.kind == b"mdat" && a.size() > 0)
        .map(|a| a.range())
        .collect();
    ensure!(
        (1..=MAX_MDATS).contains(&media_data.len()),
        "QuickTime AAC без ограниченной области mdat"
    );

    let movie = unique(&top, b"moov")?;
    let movie_children = r.children(movie.range())?;
    ensure!(
        !movie_children
            .iter()
            .any(|a| matches!(&a.kind, b"mvex" | b"cmov" | b"moof")),
        "Фрагментированный или сжатый QuickTime AAC не поддерживается"
    );
    let (scale, movie_duration) = r.time(unique(&movie_children, b"mvhd")?)?;
    let exact = u128::from(logical) * u128::from(scale);
    ensure!(
        scale != 0 && movie_duration > 0 && exact == u128::from(movie_duration) * u128::from(RATE),
        "Часы mvhd QuickTime не соответствуют точной длительности HFR AAC"
    );
    let tracks: Vec<_> = movie_children
        .iter()
        .copied()
        .filter(|a| &a.kind == b"trak")
        .collect();
    ensure!(
        tracks.len() == 2,
        "QuickTime HFR AAC должен содержать ровно две дорожки"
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
        r.check_decode_table(unique(&minf, b"stbl")?, logical)?;
        let edts = r.children(unique(&fields, b"edts")?.range())?;
        ensure!(edts.len() == 1, "У дорожки AAC должен быть один атом elst");
        r.check_edit(unique(&edts, b"elst")?, movie_duration)?;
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
