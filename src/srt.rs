//! Bounded UTF-8 SubRip codec. True empty lines delimit cues; spaces and tabs
//! on a nonempty line are literal caption text, as are all markup characters.

use crate::caption_model::{CaptionText, MAX_CAPTION_CUES, MAX_CAPTION_TEXT_BYTES};
use anyhow::{bail, ensure, Context, Result};
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use tempfile::Builder;

pub const MAX_SRT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SRT_CUE_LINES: usize = 256;
pub const MAX_SRT_LINES: usize = MAX_CAPTION_CUES * (MAX_SRT_CUE_LINES + 3) + 32;

/// Parse UTF-8 SubRip. Accept an optional UTF-8 BOM, LF and CRLF, and
/// arbitrary positive block numbering (including gaps/reused numbers). Times
/// are exact milliseconds. Cues are returned in file order; overlap is legal.
pub fn parse(input: &[u8]) -> Result<Vec<CaptionText>> {
    ensure!(
        input.len() <= MAX_SRT_BYTES,
        "SRT exceeds the {MAX_SRT_BYTES}-byte limit"
    );
    let payload = input.strip_prefix(b"\xef\xbb\xbf").unwrap_or(input);
    let source = std::str::from_utf8(payload).map_err(|error| {
        let line = 1 + payload[..error.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        anyhow::anyhow!("SRT line {line}: invalid UTF-8; save the subtitle file as UTF-8")
    })?;
    let mut lines = Vec::new();
    for (index, physical) in source.split_inclusive('\n').enumerate() {
        let line = index + 1;
        ensure!(
            line <= MAX_SRT_LINES,
            "SRT exceeds {MAX_SRT_LINES} lines at line {line}"
        );
        // Remove CR only when it is actually paired with LF.
        let logical = physical
            .strip_suffix('\n')
            .map_or(physical, |line| line.strip_suffix('\r').unwrap_or(line));
        if let Some(ch) = logical.chars().find(|&ch| ch != '\t' && ch.is_control()) {
            bail!(
                "SRT line {line}: unsupported control character U+{:04X}",
                ch as u32
            );
        }
        lines.push(logical);
    }

    let mut out = Vec::new();
    let mut cursor = 0;
    while cursor < lines.len() {
        if lines[cursor].is_empty() {
            cursor += 1;
            continue;
        }
        let number_line = cursor + 1;
        let number = trim_horizontal(lines[cursor]);
        if out.is_empty() && number.starts_with("WEBVTT") {
            bail!("SRT line {number_line}: WebVTT is not SubRip; choose a UTF-8 .srt file");
        }
        ensure!(
            out.len() < MAX_CAPTION_CUES,
            "SRT line {number_line}: subtitle files are limited to {MAX_CAPTION_CUES} cues"
        );
        ensure!(
            positive_index(number),
            "SRT line {number_line}: expected a positive subtitle index followed by a timestamp line"
        );
        cursor += 1;
        let times_line = cursor + 1;
        let times = lines
            .get(cursor)
            .with_context(|| format!("SRT line {times_line}: missing subtitle time range"))?;
        let (start_ms, end_ms) = parse_range(times)
            .with_context(|| format!("SRT line {times_line}: invalid subtitle time range"))?;
        cursor += 1;

        let text_start = cursor + 1;
        let mut text = String::new();
        let mut count = 0;
        while let Some(&next) = lines.get(cursor) {
            if next.is_empty() {
                break;
            }
            let line = cursor + 1;
            ensure!(
                count < MAX_SRT_CUE_LINES,
                "SRT line {line}: one cue may contain at most {MAX_SRT_CUE_LINES} text lines"
            );
            ensure!(
                text.len()
                    .saturating_add(next.len())
                    .saturating_add(usize::from(count != 0))
                    <= MAX_CAPTION_TEXT_BYTES,
                "SRT line {line}: cue text exceeds {MAX_CAPTION_TEXT_BYTES} UTF-8 bytes"
            );
            if count != 0 {
                text.push('\n');
            }
            text.push_str(next);
            count += 1;
            cursor += 1;
        }
        ensure!(count > 0, "SRT line {text_start}: subtitle cue has no text");
        let caption = CaptionText {
            start_ms,
            end_ms,
            text,
        };
        caption
            .validate()
            .with_context(|| format!("SRT cue at line {number_line} is invalid"))?;
        out.push(caption);
    }
    Ok(out)
}

fn trim_horizontal(s: &str) -> &str {
    s.trim_matches(|ch| ch == ' ' || ch == '\t')
}

fn positive_index(s: &str) -> bool {
    // Overflow is invalid, but the value has no bearing on cue order.
    parse_digits(s.as_bytes()).is_some_and(|number| number > 0)
}

fn parse_digits(mut digits: &[u8]) -> Option<u64> {
    if digits.is_empty() {
        return None;
    }
    let mut number = 0u64;
    while let Some((&digit, rest)) = digits.split_first() {
        if !digit.is_ascii_digit() {
            return None;
        }
        number = number
            .checked_mul(10)?
            .checked_add(u64::from(digit - b'0'))?;
        digits = rest;
    }
    Some(number)
}

fn parse_range(line: &str) -> Result<(u64, u64)> {
    let (a, b) = line
        .split_once("-->")
        .context("expected → written as '-->'")?;
    let start = parse_timestamp(trim_horizontal(a)).context("invalid start timestamp")?;
    let end = parse_timestamp(trim_horizontal(b)).context("invalid end timestamp")?;
    ensure!(end > start, "end must be strictly after start");
    Ok((start, end))
}

fn parse_timestamp(value: &str) -> Result<u64> {
    const EXPECTED: &str = "expected HH:MM:SS,mmm (use a comma and three millisecond digits)";
    let b = value.as_bytes();
    // Two canonical hour digits normally; support a third for >=100h to
    // cover the model's full seven-day media range without timing drift.
    let hours = match b.len() {
        12 => 2,
        13 if b[0] != b'0' => 3,
        _ => bail!("{EXPECTED}"),
    };
    ensure!(
        b[hours] == b':' && b[hours + 3] == b':' && b[hours + 6] == b',',
        "{EXPECTED}"
    );
    let h = parse_digits(&b[..hours]).context(EXPECTED)?;
    let m = parse_digits(&b[hours + 1..hours + 3]).context(EXPECTED)?;
    let s = parse_digits(&b[hours + 4..hours + 6]).context(EXPECTED)?;
    let ms = parse_digits(&b[hours + 7..]).context(EXPECTED)?;
    ensure!(m < 60 && s < 60, "minutes and seconds must be 00–59");
    Ok(h * 3_600_000 + m * 60_000 + s * 1_000 + ms)
}

fn timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1_000) % 60;
    format!("{h:02}:{m:02}:{s:02},{:03}", ms % 1_000)
}

/// Canonical LF SubRip, sorted stably by cue start and renumbered 1…N.
/// Reject a true empty line within the text, including at the end: SubRip
/// would interpret it as a block break, so writing it would alter the cue.
pub fn format(cues: &[CaptionText]) -> Result<String> {
    ensure!(
        cues.len() <= MAX_CAPTION_CUES,
        "SRT is limited to {MAX_CAPTION_CUES} cues"
    );
    let mut order: Vec<_> = cues.iter().enumerate().collect();
    order.sort_by_key(|(_, cue)| cue.start_ms);
    let mut out = String::new();
    for (number, (original, cue)) in order.into_iter().enumerate() {
        cue.validate()
            .with_context(|| format!("Cannot write SRT cue {}", original + 1))?;
        let text = if cue.text.contains("\r\n") {
            Cow::Owned(cue.text.replace("\r\n", "\n"))
        } else {
            Cow::Borrowed(cue.text.as_str())
        };
        let mut count = 0;
        for line in text.split('\n') {
            count += 1;
            ensure!(
                count <= MAX_SRT_CUE_LINES,
                "Cannot write SRT cue {}: one cue may contain at most {MAX_SRT_CUE_LINES} text lines",
                original + 1
            );
            ensure!(
                !line.is_empty(),
                "Cannot write SRT cue {}: its text line {count} is empty. A blank line ends a SubRip cue.",
                original + 1
            );
            ensure!(
                line.chars().all(|ch| ch == '\t' || !ch.is_control()),
                "Cannot write SRT cue {}: its text line {count} contains an unsupported control character",
                original + 1
            );
        }
        let header = format!(
            "{}\n{} --> {}\n",
            number + 1,
            timestamp(cue.start_ms),
            timestamp(cue.end_ms)
        );
        ensure!(
            out.len()
                .saturating_add(header.len())
                .saturating_add(text.len())
                .saturating_add(2)
                <= MAX_SRT_BYTES,
            "SRT exceeds the {MAX_SRT_BYTES}-byte limit"
        );
        out.push_str(&header);
        out.push_str(&text);
        out.push_str("\n\n");
    }
    Ok(out)
}

/// Read a regular subtitle file without ever allocating more than its bound.
pub fn read(path: &Path) -> Result<Vec<CaptionText>> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("Could not inspect SRT file {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "Not a regular SRT file: {}",
        path.display()
    );
    ensure!(
        metadata.len() <= MAX_SRT_BYTES as u64,
        "SRT exceeds the {MAX_SRT_BYTES}-byte limit: {}",
        path.display()
    );
    let file =
        File::open(path).with_context(|| format!("Could not open SRT file {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_SRT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Could not read SRT file {}", path.display()))?;
    parse(&bytes).with_context(|| format!("Could not import {}", path.display()))
}

/// Atomically publish to a new name only. The temporary file lives alongside
/// the destination; persist_noclobber closes the check/publish race without
/// following a preexisting symbolic link or replacing an existing entry.
pub fn write_new(path: &Path, cues: &[CaptionText]) -> Result<()> {
    ensure!(
        path.file_name().is_some(),
        "Choose a filename for the SRT file"
    );
    match fs::symlink_metadata(path) {
        Ok(_) => bail!(
            "SRT file already exists; choose a new name: {}",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Could not inspect destination {}", path.display()))
        }
    }
    let text = format(cues)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = Builder::new()
        .prefix(".kadrs-srt-")
        .tempfile_in(parent)
        .with_context(|| format!("Could not prepare an SRT file in {}", parent.display()))?;
    temp.write_all(text.as_bytes())
        .with_context(|| format!("Could not write {}", path.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("Could not save {}", path.display()))?;
    match temp.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => bail!(
            "SRT file already exists; choose a new name: {}",
            path.display()
        ),
        Err(error) => Err(anyhow::Error::from(error.error))
            .with_context(|| format!("Could not publish {}", path.display())),
    }
}
