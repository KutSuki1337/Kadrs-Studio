//! Three offline editorial recipes. Insertion yields a validated ordinary
//! Timeline, not a component with hidden ownership or a special render path.

use crate::caption_model::{TitleDecoration, TitleFont, TitleStyle};
use crate::catalog_synth::{sound_info, SoundId};
use crate::impact::{ImpactPreset, ImpactPulse, IMPACT_SAMPLE_RATE, MAX_IMPACT_PULSES};
use crate::timeline::{AudioClip, Timeline, Title, TrackKind, MAX_TRACKS_PER_KIND};
use ab_glyph::{Font, FontRef, ScaleFont};
use anyhow::{ensure, Context, Result};
use std::ffi::OsStr;
use std::path::Path;

pub const MAX_CATALOG_TIMELINE_MS: u64 = 24 * 60 * 60 * 1_000;
pub const MIN_TEMPLATE_WIDTH: u32 = 160;
pub const MIN_TEMPLATE_HEIGHT: u32 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateId {
    SignalLowerThird,
    PulseHighlight,
    AirEndCard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateInfo {
    pub id: TemplateId,
    pub slug: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub sound: SoundId,
}

pub const TEMPLATES: [TemplateInfo; 3] = [
    TemplateInfo {
        id: TemplateId::SignalLowerThird,
        slug: "signal-lower-third",
        title: "Сигнал · нижний титр",
        description: "Две строки для имени и темы, с коротким звуковым сигналом.",
        sound: SoundId::Signal,
    },
    TemplateInfo {
        id: TemplateId::PulseHighlight,
        slug: "pulse-highlight",
        title: "Пульс · хайлайт",
        description:
            "Три титра, ритмическая петля и одна мягкая вспышка без приглушения вашего звука.",
        sound: SoundId::PulseLoop,
    },
    TemplateInfo {
        id: TemplateId::AirEndCard,
        slug: "air-end-card",
        title: "Воздух · финальная карточка",
        description: "Две центральные строки с плавным подводящим звуком.",
        sound: SoundId::AirRise,
    },
];

pub fn template_info(id: TemplateId) -> &'static TemplateInfo {
    &TEMPLATES[match id {
        TemplateId::SignalLowerThird => 0,
        TemplateId::PulseHighlight => 1,
        TemplateId::AirEndCard => 2,
    }]
}

pub fn template_duration_ms(id: TemplateId) -> u64 {
    match id {
        TemplateId::SignalLowerThird => 2_600,
        TemplateId::PulseHighlight => 4_000,
        TemplateId::AirEndCard => 3_450,
    }
}

#[derive(Clone, Copy)]
enum Align {
    Left(f32),
    Center,
}

#[derive(Clone, Copy)]
struct TitleSpec {
    from: u64,
    to: u64,
    text: &'static str,
    align: Align,
    y: f32,
    size: f32,
    color: [u8; 3],
    style: TitleStyle,
}

const fn style(font: TitleFont, decoration: TitleDecoration, color: [u8; 3]) -> TitleStyle {
    TitleStyle {
        font,
        decoration,
        decoration_color: color,
    }
}

const SIGNAL_TITLES: [TitleSpec; 2] = [
    TitleSpec {
        from: 100,
        to: 2_600,
        text: "01 / В КАДРЕ",
        align: Align::Left(0.07),
        y: 0.655,
        size: 0.037,
        color: [98, 229, 224],
        style: style(TitleFont::Mono, TitleDecoration::None, [0; 3]),
    },
    TitleSpec {
        from: 260,
        to: 2_600,
        text: "ИМЯ / ТЕМА",
        align: Align::Left(0.07),
        y: 0.725,
        size: 0.087,
        color: [241, 252, 248],
        style: style(TitleFont::Sans, TitleDecoration::Box, [18, 49, 61]),
    },
];

const PULSE_TITLES: [TitleSpec; 3] = [
    TitleSpec {
        from: 0,
        to: 1_550,
        text: "01 / АКЦЕНТ",
        align: Align::Left(0.082),
        y: 0.125,
        size: 0.049,
        color: [255, 207, 123],
        style: style(TitleFont::Mono, TitleDecoration::Box, [72, 30, 44]),
    },
    TitleSpec {
        from: 900,
        to: 2_700,
        text: "МОМЕНТ",
        align: Align::Center,
        y: 0.365,
        size: 0.146,
        color: [255, 239, 213],
        style: style(TitleFont::Sans, TitleDecoration::Outline, [121, 51, 53]),
    },
    TitleSpec {
        from: 2_240,
        to: 4_000,
        text: "ПОВТОР",
        align: Align::Left(0.085),
        y: 0.72,
        size: 0.071,
        color: [255, 179, 78],
        style: style(TitleFont::Mono, TitleDecoration::Outline, [67, 25, 45]),
    },
];

const AIR_TITLES: [TitleSpec; 2] = [
    TitleSpec {
        from: 0,
        to: 3_450,
        text: "ДО ВСТРЕЧИ",
        align: Align::Center,
        y: 0.335,
        size: 0.123,
        color: [228, 245, 254],
        style: style(TitleFont::Sans, TitleDecoration::Outline, [33, 54, 74]),
    },
    TitleSpec {
        from: 760,
        to: 3_450,
        text: "СПАСИБО ЗА ПРОСМОТР",
        align: Align::Center,
        y: 0.545,
        size: 0.043,
        color: [152, 208, 221],
        style: style(TitleFont::Mono, TitleDecoration::None, [0; 3]),
    },
];

fn recipe(id: TemplateId) -> (&'static [TitleSpec], u64) {
    match id {
        TemplateId::SignalLowerThird => (&SIGNAL_TITLES, 180),
        TemplateId::PulseHighlight => (&PULSE_TITLES, 0),
        TemplateId::AirEndCard => (&AIR_TITLES, 650),
    }
}

/// Place only the selected sound, without muting or shortening existing clips.
pub fn sound_candidate(
    before: &Timeline,
    id: SoundId,
    start_ms: u64,
    audio_source: &Path,
) -> Result<Timeline> {
    before
        .validate()
        .context("Исходный таймлайн не прошёл проверку")?;
    let mut next = before.clone();
    insert_sound(&mut next, id, start_ms, audio_source, 0.80)?;
    next.validate()
        .context("Не удалось собрать звуковую вставку")?;
    crate::track_locks::authorize_edit(before, &next)?;
    Ok(next)
}

/// Insert an original editable recipe at an authored programme position.
/// Nothing is written and the snapshot passed by the caller is untouched.
pub fn template_candidate(
    before: &Timeline,
    id: TemplateId,
    start_ms: u64,
    audio_source: &Path,
) -> Result<Timeline> {
    before
        .validate()
        .context("Исходный таймлайн не прошёл проверку")?;
    ensure!(
        before.base.width >= MIN_TEMPLATE_WIDTH && before.base.height >= MIN_TEMPLATE_HEIGHT,
        "Для шаблона нужен холст не меньше {MIN_TEMPLATE_WIDTH}×{MIN_TEMPLATE_HEIGHT}"
    );
    let (titles, sound_offset) = recipe(id);
    bounded_end(start_ms, template_duration_ms(id))?;
    check_title_room(before, start_ms, titles, id)?;

    let info = template_info(id);
    let sound_start = start_ms + sound_offset;
    let mut next = before.clone();
    let gain = match id {
        TemplateId::SignalLowerThird => 0.70,
        TemplateId::PulseHighlight => 0.65,
        TemplateId::AirEndCard => 0.58,
    };
    insert_sound(&mut next, info.sound, sound_start, audio_source, gain)?;

    for spec in titles {
        let (x, size) = geometry(spec, next.base.width, next.base.height)?;
        let item = next.fresh_id()?;
        next.titles.push(Title {
            id: item,
            text: spec.text.to_owned(),
            start_ms: start_ms + spec.from,
            end_ms: start_ms + spec.to,
            x,
            y: spec.y,
            size,
            color: spec.color,
        });
        next.set_title_style(item, spec.style)?;
    }

    if id == TemplateId::PulseHighlight {
        insert_pulse(&mut next, start_ms)?;
    }
    next.validate()
        .context("Не удалось собрать вставку шаблона")?;
    crate::track_locks::authorize_edit(before, &next)?;
    Ok(next)
}

fn bounded_end(start_ms: u64, duration_ms: u64) -> Result<u64> {
    ensure!(
        duration_ms != 0,
        "Каталог не поддерживает пустой звуковой файл"
    );
    let end = start_ms
        .checked_add(duration_ms)
        .context("Переполнение времени вставки")?;
    ensure!(
        end <= MAX_CATALOG_TIMELINE_MS,
        "Вставка из каталога должна закончиться в первых 24 часах таймлайна"
    );
    Ok(end)
}

fn intersects(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

fn frame_range(start: u64, end: u64, fps: u32) -> (u64, u64) {
    let frame = |ms| ((u128::from(ms) * u128::from(fps) + 500) / 1_000) as u64;
    let start_frame = frame(start);
    (start_frame, frame(end).max(start_frame + 1))
}

fn check_title_room(
    before: &Timeline,
    anchor: u64,
    titles: &[TitleSpec],
    id: TemplateId,
) -> Result<()> {
    for spec in titles {
        let from = anchor + spec.from;
        let to = anchor + spec.to;
        let (head, tail) = frame_range(from, to, before.base.fps);
        let conflicts = |start, end| {
            let (left, right) = frame_range(start, end, before.base.fps);
            intersects(from, to, start, end) || intersects(head, tail, left, right)
        };
        ensure!(
            !before
                .titles
                .iter()
                .any(|t| conflicts(t.start_ms, t.end_ms)),
            "В этом месте уже есть титр. Выберите свободное место или вставьте только звук"
        );
        if id == TemplateId::SignalLowerThird && before.captions_visible {
            ensure!(
                !before
                    .captions
                    .iter()
                    .any(|c| conflicts(c.start_ms, c.end_ms)),
                "Нижний титр пересекает видимые субтитры. Выберите другой момент"
            );
        }
    }
    Ok(())
}

fn geometry(spec: &TitleSpec, width: u32, height: u32) -> Result<(f32, f32)> {
    let data = match spec.style.font {
        TitleFont::Sans => epaint_default_fonts::UBUNTU_LIGHT,
        TitleFont::Mono => epaint_default_fonts::HACK_REGULAR,
    };
    let font =
        FontRef::try_from_slice(data).context("Не удалось открыть встроенный шрифт шаблона")?;
    let em = font
        .units_per_em()
        .context("Встроенный шрифт не содержит размера EM")?;
    let width = width as f32;
    let height = height as f32;
    let desired = (spec.size * height).round().max(7.0);
    // FFmpeg font size is EM pixels, not the ascent + descent used by ab_glyph.
    let scaled = font.as_scaled(desired * font.height_unscaled() / em);
    let mut previous = None;
    let mut measured = 0.0;
    for c in spec.text.chars() {
        let glyph = scaled.glyph_id(c);
        if let Some(prev) = previous {
            measured += scaled.kern(prev, glyph);
        }
        measured += scaled.h_advance(glyph);
        previous = Some(glyph);
    }
    let left = match spec.align {
        Align::Left(x) => x,
        Align::Center => 0.08,
    };
    let available = (0.92 - left) * width - 8.0;
    let size_px = (desired * (available / measured).min(1.0)).floor();
    ensure!(
        size_px.is_finite() && size_px >= 7.0,
        "Текст шаблона не помещается на этом холсте"
    );
    let approximate_width = measured * size_px / desired;
    let x = match spec.align {
        Align::Left(x) => x,
        Align::Center => (1.0 - approximate_width / width) * 0.5,
    };
    Ok((x, size_px / height))
}

fn insert_sound(
    next: &mut Timeline,
    id: SoundId,
    start_ms: u64,
    path: &Path,
    gain: f32,
) -> Result<()> {
    let info = sound_info(id);
    ensure!(
        path.is_absolute() && path.file_name() == Some(OsStr::new(info.filename)),
        "Для вставки нужен проверенный оригинал этого звука из локального каталога"
    );
    let end = bounded_end(start_ms, info.duration_ms)?;
    let free = next
        .audio_tracks
        .iter()
        .find(|track| {
            track.enabled
                && !next
                    .track_locks
                    .is_edit_locked(crate::track_locks::Lane::Audio(track.id))
                && !next.track_locks.is_sync_locked(track.id)
                && !next.audio.iter().any(|clip| {
                    clip.track == track.id
                        && intersects(start_ms, end, clip.start_ms, clip.end_ms())
                })
        })
        .map(|track| track.id);
    let track = match free {
        Some(id) => id,
        None => {
            ensure!(
                next.audio_tracks.len() < MAX_TRACKS_PER_KIND,
                "Нет свободной звуковой дорожки. Освободите место или включите свободную A-дорожку"
            );
            let name = (1..=MAX_TRACKS_PER_KIND + 1)
                .find_map(|i| {
                    let name = if i == 1 {
                        "Каталог".to_owned()
                    } else {
                        format!("Каталог {i}")
                    };
                    (!next.audio_tracks.iter().any(|track| track.name == name)).then_some(name)
                })
                .context("Не удалось назвать новую дорожку каталога")?;
            next.add_track(TrackKind::Audio, name)?
        }
    };
    let item = next.fresh_id()?;
    next.audio.push(AudioClip {
        id: item,
        path: path.to_path_buf(),
        source_duration_ms: info.duration_ms,
        in_ms: 0,
        out_ms: info.duration_ms,
        start_ms,
        gain,
        track,
    });
    Ok(())
}

fn impact_window(pulse: &ImpactPulse) -> (u64, u64) {
    (
        pulse
            .peak_sample
            .saturating_sub(u64::from(pulse.attack_samples)),
        pulse.peak_sample + u64::from(pulse.hold_samples) + u64::from(pulse.decay_samples),
    )
}

fn insert_pulse(next: &mut Timeline, start_ms: u64) -> Result<()> {
    ensure!(
        next.impact_pulses.len() < MAX_IMPACT_PULSES,
        "Лимит Impact заполнен; снимите отметку или вставьте только звук"
    );
    let id = next
        .impact_pulses
        .iter()
        .map(|p| p.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("Не осталось свободных ID Impact")?;
    let peak = (start_ms + 1_000) * (u64::from(IMPACT_SAMPLE_RATE) / 1_000);
    let pulse = ImpactPulse::from_preset(
        id,
        peak,
        ImpactPreset {
            attack_samples: 1_152, // 24 ms
            hold_samples: 1_200,   // 25 ms
            decay_samples: 6_720,  // 140 ms
            intensity: 0.60,
            flash: 0.26,
            duck: 0.0,
        },
    )?;
    // The renderer samples at exact output frame times n/fps, not at every
    // audio sample. Refuse an anchor that would miss a useful flash entirely
    // at a very low project FPS. Every ≥12 FPS lattice has a frame inside
    // this closed, 107 ms half-depth window.
    let rate = u128::from(IMPACT_SAMPLE_RATE);
    let fps = u128::from(next.base.fps);
    let half_depth_start = pulse.peak_sample - u64::from(pulse.attack_samples / 2);
    let half_depth_end =
        pulse.peak_sample + u64::from(pulse.hold_samples) + u64::from(pulse.decay_samples / 2);
    let first_frame = (u128::from(half_depth_start) * fps).div_ceil(rate);
    ensure!(
        first_frame * rate <= u128::from(half_depth_end) * fps,
        "Вспышка Пульса не попадает в кадр на этом FPS. Сместите вставку, повысьте FPS или вставьте только звук"
    );
    let (from, to) = impact_window(&pulse);
    ensure!(
        !next.impact_pulses.iter().any(|old| {
            let (start, end) = impact_window(old);
            intersects(from, to, start, end)
        }),
        "Рядом уже есть Impact. Сместите шаблон или вставьте только звук"
    );
    // Keep established markers in their existing relative order. Normal
    // authored timelines are sorted by (peak_sample, id), as on save/reopen.
    let index = next
        .impact_pulses
        .iter()
        .position(|old| (old.peak_sample, old.id) > (pulse.peak_sample, pulse.id))
        .unwrap_or(next.impact_pulses.len());
    next.impact_pulses.insert(index, pulse);
    Ok(())
}
