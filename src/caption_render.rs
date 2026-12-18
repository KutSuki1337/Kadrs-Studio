//! Numeric-only layout for the caption burn-in. Cue text never enters FFmpeg's filter graph.
use super::{check_cancel, frame, FONT_FILE};
use crate::caption_model::CaptionCue;
use ab_glyph::{Font, FontRef, GlyphId, ScaleFont};
use anyhow::{anyhow, Context, Result};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

pub(super) fn bounds(cue: &CaptionCue, fps: u32) -> (u64, u64) {
    let start = frame(cue.start_ms, fps);
    (start, frame(cue.end_ms, fps).max(start + 1))
}

pub(super) struct Plan {
    rows: Vec<Row>,
    size: u32,
    padding: u32,
    line_spacing: u32,
    bottom_margin: u32,
}

struct Row {
    start: u64,
    end: u64,
    text: String,
    stride: u32,
    offsets: Vec<(u64, u32)>,
}

#[derive(Debug)]
enum TooLarge {
    Width { id: u64 },
    Height { at_frame: u64, active: usize },
}

/// The subtitle lane expands upwards as needed. Its global font size is stable
/// across all cue changes. We look for the largest caption size that leaves safe
/// margins; if the minimum readable size cannot fit, report what needs editing.
pub(super) fn plan(
    cues: &[CaptionCue],
    width: u32,
    height: u32,
    fps: u32,
    cancel: &AtomicBool,
) -> Result<Option<Plan>> {
    if cues.is_empty() {
        return Ok(None);
    }
    let font = FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT)
        .context("Cannot read bundled caption font metrics")?;
    let units_per_em = font
        .units_per_em()
        .context("Caption font has no units-per-em value")?;
    let mut cues: Vec<_> = cues.iter().collect();
    cues.sort_unstable_by_key(|cue| (cue.start_ms, cue.id));
    let intervals: Vec<_> = cues.iter().map(|cue| bounds(cue, fps)).collect();
    let mut events = Vec::with_capacity(cues.len() * 2);
    for (i, &(start, end)) in intervals.iter().enumerate() {
        // False sorts first; all events on the boundary are applied together.
        events.extend([(start, true, i), (end, false, i)]);
    }
    events.sort_unstable();

    let short = width.min(height);
    let min_size = (short * 3 / 100).max(8);
    let preferred_size = (short * 6).div_ceil(100).max(min_size);
    let bottom_margin = (height * 7 / 100).max(2);
    let try_size = |size: u32| -> Result<_> {
        let padding = (size / 5).max(2);
        let line_spacing = (size / 9).max(1);
        let gap = (size / 4).max(2);
        let inner_width = width.saturating_sub(2 * ((width / 20).max(1) + padding));
        let inner_height = height.saturating_sub(bottom_margin + (height / 20).max(1));
        // FreeType's pixel size is an EM size; ab_glyph scales to ascender minus descender.
        let glyphs = font.as_scaled(size as f32 * font.height_unscaled() / units_per_em);
        let mut rows = Vec::with_capacity(cues.len());
        for (cue, &(start, end)) in cues.iter().zip(&intervals) {
            check_cancel(cancel)?;
            let Some((text, lines)) = wrap(&cue.text, &glyphs, inner_width) else {
                return Ok(Err(TooLarge::Width { id: cue.id }));
            };
            // Deliberately reserve at least a full font line box, even for a
            // cue of lowercase glyphs. FFmpeg positions the actual box via `th`.
            let full_line = (size * 14).div_ceil(10) + line_spacing;
            rows.push(Row {
                start,
                end,
                text,
                stride: lines * full_line + 2 * padding + gap,
                offsets: Vec::new(),
            });
        }
        let mut active = BTreeSet::new();
        let mut remaining = events.as_slice();
        while let Some(&(stamp, _, _)) = remaining.first() {
            check_cancel(cancel)?;
            let count = remaining.partition_point(|event| event.0 == stamp);
            for &(_, add, index) in &remaining[..count] {
                if add {
                    active.insert(index);
                } else {
                    active.remove(&index);
                }
            }
            remaining = &remaining[count..];
            let mut used = 0;
            for &index in &active {
                let row = &mut rows[index];
                if row.offsets.last().is_none_or(|&(_, old)| old != used) {
                    row.offsets.push((stamp, used));
                }
                used += row.stride;
            }
            if used.saturating_sub(gap) > inner_height {
                return Ok(Err(TooLarge::Height {
                    at_frame: stamp,
                    active: active.len(),
                }));
            }
        }
        Ok(Ok(Plan {
            rows,
            size,
            padding,
            line_spacing,
            bottom_margin,
        }))
    };

    if let Ok(ideal) = try_size(preferred_size)? {
        return Ok(Some(ideal));
    }
    let mut best = try_size(min_size)?.map_err(|why| match why {
        TooLarge::Width { id } => anyhow!(
            "Caption #{id} cannot fit the output width at a readable size. Widen the canvas or edit the cue; captions can be kept in the SRT by turning burn-in off."
        ),
        TooLarge::Height { at_frame, active } => anyhow!(
            "{active} active caption cue(s) cannot fit at {:.3} s. Shorten the lines, stagger overlapping cues, or turn burn-in off and keep the SRT.",
            at_frame as f64 / f64::from(fps)
        ),
    })?;
    let mut low = min_size + 1;
    let mut high = preferred_size - 1;
    while low <= high {
        let mid = low + (high - low) / 2;
        match try_size(mid)? {
            Ok(candidate) => {
                best = candidate;
                low = mid + 1;
            }
            Err(_) => high = mid - 1,
        }
    }
    Ok(Some(best))
}

/// Word-wrap ordinary text without interpreting markup. Long unbroken tokens
/// can wrap mid-word. Retain explicit newlines and keep zero-advance marks on
/// the preceding glyph. Tabs use four spaces for consistent, font-only metrics.
fn wrap<F: Font>(text: &str, glyphs: &impl ScaleFont<F>, width: u32) -> Option<(String, u32)> {
    // Account for pixel hinting/side bearings and differences from HarfBuzz.
    let budget = (width as f32 - 2.0) * 0.96;
    if budget <= 0.0 {
        return None;
    }
    let expanded = text.replace("\r\n", "\n").replace('\t', "    ");
    let mut result = Vec::new();
    for paragraph in expanded.split('\n') {
        if paragraph.trim_matches(' ').is_empty() {
            result.push("");
            continue;
        }
        let mut rest = paragraph;
        while !rest.is_empty() {
            let mut used = 0.0;
            let mut fit = 0;
            let mut word_break = None;
            let mut prev: Option<GlyphId> = None;
            let mut in_breakable_space = false;
            for (at, ch) in rest.char_indices() {
                if ch == ' ' && !in_breakable_space && at != 0 {
                    word_break = Some(at);
                }
                in_breakable_space = ch == ' ';
                let glyph = glyphs.glyph_id(ch);
                let advance = glyphs.h_advance(glyph);
                let kern = prev.map_or(0.0, |prev| glyphs.kern(prev, glyph));
                // Do not assume negative kerning is applied by the renderer.
                used += advance.max(0.0) + kern.max(0.0);
                if used > budget && advance > 0.0 {
                    break;
                }
                fit = at + ch.len_utf8();
                prev = Some(glyph);
            }
            if fit == 0 {
                return None;
            }
            if fit == rest.len() {
                result.push(rest.trim_end_matches(' '));
                break;
            }
            // Whitespace at the very start is indentation, not a split point.
            let split = word_break.filter(|&at| at <= fit).unwrap_or(fit);
            result.push(rest[..split].trim_end_matches(' '));
            rest = rest[split..].trim_start_matches(' ');
        }
    }
    Some((result.join("\n"), result.len() as u32))
}

impl Plan {
    pub(super) fn append(
        self,
        workspace: &Path,
        fps: u32,
        background: &mut String,
        graph: &mut Vec<String>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        for (i, row) in self.rows.into_iter().enumerate() {
            check_cancel(cancel)?;
            let name = format!("caption-{i:04}.txt");
            fs::write(workspace.join(&name), row.text)
                .context("Cannot write temporary UTF-8 caption")?;
            let output = format!("caption{i}");
            let mut offsets = row.offsets.into_iter();
            let mut previous = offsets.next().expect("positive cue interval").1 as i64;
            let mut y = format!("h-{}-th-{previous}", self.bottom_margin + self.padding);
            for (stamp, offset) in offsets {
                let delta = previous - i64::from(offset);
                write!(&mut y, "+({delta})*gte(t*{fps},{stamp}-0.25)")?;
                previous = i64::from(offset);
            }
            let Row { start, end, .. } = row;
            graph.push(format!(
                "[{background}]drawtext=fontfile={FONT_FILE}:textfile={name}:expansion=none:fontsize={}:\
                 fontcolor=white:line_spacing={}:x='(w-tw)/2':y='{y}':box=1:boxcolor=black@0.80:boxborderw={}:\
                 enable='gte(t*{fps},{start}-0.25)*lt(t*{fps},{end}-0.25)'[{output}]",
                self.size, self.line_spacing, self.padding,
            ));
            *background = output;
        }
        Ok(())
    }
}
