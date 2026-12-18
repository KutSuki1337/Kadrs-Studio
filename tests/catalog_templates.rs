use anyhow::Result;
use kadrs::caption_model::{CaptionText, TitleDecoration, TitleFont, TitleStyle};
use kadrs::catalog_synth::{sound_info, SoundId};
use kadrs::catalog_templates::{
    sound_candidate, template_candidate, template_duration_ms, template_info, TemplateId,
    MAX_CATALOG_TIMELINE_MS, TEMPLATES,
};
use kadrs::impact::{ImpactPreset, ImpactPulse, MAX_IMPACT_PULSES};
use kadrs::model::Media;
use kadrs::rhythm::BeatMarker;
use kadrs::timeline::{AudioClip, Timeline, Title, TrackKind, MAX_TRACKS_PER_KIND};
use std::fs;
use std::path::{Path, PathBuf};

fn original(root: &Path, id: SoundId) -> PathBuf {
    root.join(sound_info(id).filename)
}

fn title(t: &mut Timeline, from: u64, to: u64) -> Result<u64> {
    let id = t.fresh_id()?;
    t.titles.push(Title {
        id,
        start_ms: from,
        end_ms: to,
        text: "Уже существует".into(),
        x: 0.1,
        y: 0.15,
        size: 0.08,
        color: [210, 180, 120],
    });
    t.set_title_style(
        id,
        TitleStyle {
            font: TitleFont::Mono,
            decoration: TitleDecoration::Outline,
            decoration_color: [10, 23, 30],
        },
    )?;
    Ok(id)
}

fn sound(t: &mut Timeline, dir: &Path, track: u8, from: u64, to: u64) -> Result<u64> {
    let id = t.fresh_id()?;
    t.audio.push(AudioClip {
        id,
        path: dir.join("programme bed.wav"),
        source_duration_ms: 20_000,
        in_ms: 400,
        out_ms: 400 + to - from,
        start_ms: from,
        gain: 0.51,
        track,
    });
    Ok(id)
}

#[test]
fn three_staged_recipes_make_distinct_ordinary_timeline_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let before = Timeline::default();
    let anchor = 840;
    let cases: [(TemplateId, SoundId, u64, u64, &[(u64, u64)]); 3] = [
        (
            TemplateId::SignalLowerThird,
            SoundId::Signal,
            2600,
            180,
            &[(100, 2600), (260, 2600)],
        ),
        (
            TemplateId::PulseHighlight,
            SoundId::PulseLoop,
            4000,
            0,
            &[(0, 1550), (900, 2700), (2240, 4000)],
        ),
        (
            TemplateId::AirEndCard,
            SoundId::AirRise,
            3450,
            650,
            &[(0, 3450), (760, 3450)],
        ),
    ];
    let mut plans = Vec::new();
    for (recipe, id, duration, sound_offset, title_spans) in cases {
        let path = original(dir.path(), id);
        let info = template_info(recipe);
        assert!(TEMPLATES.iter().any(|entry| entry == info));
        assert_eq!(info.id, recipe);
        assert_eq!(info.sound, id);
        assert_eq!(template_duration_ms(recipe), duration);
        let snapshot = template_candidate(&before, recipe, anchor, &path)?;
        assert_eq!(
            snapshot,
            template_candidate(&before, recipe, anchor, &path)?
        );
        assert_eq!(snapshot.duration_ms(), anchor + duration);
        assert!(
            snapshot.base.clips.is_empty()
                && snapshot.overlays.is_empty()
                && snapshot.scene_clips.is_empty()
        );
        assert_eq!(snapshot.audio.len(), 1);
        let sound = &snapshot.audio[0];
        let length = sound_info(id).duration_ms;
        assert_eq!(
            (sound.in_ms, sound.out_ms, sound.source_duration_ms),
            (0, length, length)
        );
        assert_eq!(sound.path, path);
        assert_eq!(sound.start_ms, anchor + sound_offset);
        assert_eq!(sound.track, before.audio_tracks[0].id);
        assert!(sound.gain.is_finite() && sound.gain > 0.0 && sound.gain <= 1.0);
        assert_eq!(snapshot.titles.len(), title_spans.len());
        for (t, (start, end)) in snapshot.titles.iter().zip(title_spans.iter().copied()) {
            assert_eq!((t.start_ms, t.end_ms), (anchor + start, anchor + end));
            assert_ne!(t.id, sound.id);
            assert!(t.x.is_finite() && t.y.is_finite() && t.size.is_finite());
        }
        match recipe {
            TemplateId::SignalLowerThird => {
                let t = &snapshot.titles[1];
                assert!(t.x < 0.1 && t.y > 0.7);
                assert_eq!(snapshot.title_style(t.id).decoration, TitleDecoration::Box);
                assert!(snapshot.impact_pulses.is_empty());
            }
            TemplateId::PulseHighlight => {
                let p = snapshot.impact_pulses[0];
                assert_eq!(snapshot.impact_pulses.len(), 1);
                assert_eq!(p.peak_sample, (anchor + 1000) * 48);
                assert_eq!(p.duck, 0.0);
                assert!(p.effect_at_sample(p.peak_sample as f64).0 > 0.14);
                assert_eq!(
                    snapshot.title_style(snapshot.titles[0].id).font,
                    TitleFont::Mono
                );
                assert_eq!(
                    snapshot.title_style(snapshot.titles[1].id).font,
                    TitleFont::Sans
                );
            }
            TemplateId::AirEndCard => {
                assert!(snapshot.titles.iter().all(|t| t.x > 0.18 && t.x < 0.5));
                assert!(snapshot.impact_pulses.is_empty());
            }
        }
        snapshot.validate()?;
        plans.push(snapshot);
    }
    assert!(plans
        .windows(2)
        .all(|p| p[0].titles != p[1].titles && p[0].audio != p[1].audio));
    assert_eq!(before, Timeline::default());
    Ok(())
}

#[test]
fn insertion_is_additive_preserves_history_and_never_uses_an_occupied_or_disabled_lane(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut old = Timeline::default();
    old.append_video(Media {
        path: dir.path().join("original footage.mp4"),
        duration_ms: 13_000,
        has_audio: true,
    })?;
    let title_id = title(&mut old, 8_000, 12_000)?;
    let audio_id = sound(&mut old, dir.path(), 0, 1_000, 5_000)?;
    old.rename_track(TrackKind::Audio, 0, "Каталог".into())?;
    old.set_track_enabled(TrackKind::Audio, 1, false)?;
    old.set_beat_markers(vec![BeatMarker {
        id: 7,
        sample: 1_100 * 48,
    }])?;
    let older_pulse = ImpactPulse::from_preset(8, 7_100 * 48, ImpactPreset::default())?;
    old.set_impact_pulses(vec![older_pulse])?;
    let project = dir.path().join("programme.kadrs");
    old.save(&project)?;
    let bytes = fs::read(&project)?;
    let snapshot = old.clone();
    let trial = template_candidate(
        &old,
        TemplateId::PulseHighlight,
        1_000,
        &original(dir.path(), SoundId::PulseLoop),
    )?;
    assert_eq!(old, snapshot);
    assert_eq!(fs::read(&project)?, bytes);
    assert_eq!(trial.audio[0].id, audio_id);
    assert_eq!(trial.titles[0].id, title_id);
    assert_eq!(&trial.audio[..old.audio.len()], old.audio.as_slice());
    assert_eq!(&trial.titles[..old.titles.len()], old.titles.as_slice());
    assert_eq!(trial.base, old.base);
    assert_eq!(
        trial.title_styles.get(&title_id),
        old.title_styles.get(&title_id)
    );
    assert_eq!(trial.beat_markers, old.beat_markers);
    assert_eq!(trial.impact_pulses.len(), 2);
    assert_eq!(trial.impact_pulses[1], older_pulse);
    assert_eq!(trial.duration_ms(), old.duration_ms());
    assert_eq!(&trial.audio_tracks[..2], old.audio_tracks.as_slice());
    assert_eq!(trial.audio_tracks[2].name, "Каталог 2");
    assert_eq!(trial.audio.last().unwrap().track, trial.audio_tracks[2].id);
    assert!(trial.audio.last().unwrap().id > title_id.max(audio_id));
    let path = dir.path().join("candidate.kadrs");
    trial.save(&path)?;
    assert_eq!(Timeline::load(&path)?, trial);
    assert_eq!(Timeline::load(&project)?, snapshot);
    Ok(())
}

#[test]
fn audio_only_respects_half_open_bounds_never_unmutes_and_refuses_full_tracks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = Timeline::default();
    let path = original(dir.path(), SoundId::Signal);
    sound(&mut t, dir.path(), 0, 0, 500)?;
    sound(&mut t, dir.path(), 0, 1_250, 2_000)?;
    let touching = sound_candidate(&t, SoundId::Signal, 500, &path)?;
    assert_eq!(touching.audio.last().unwrap().track, 0);
    assert_eq!(touching.audio.last().unwrap().end_ms(), 1_250);
    assert!(touching.titles.is_empty() && touching.impact_pulses.is_empty());
    assert_eq!(touching.audio_tracks, t.audio_tracks);

    t.set_track_enabled(TrackKind::Audio, 0, false)?;
    t.set_track_enabled(TrackKind::Audio, 1, false)?;
    while t.audio_tracks.len() < MAX_TRACKS_PER_KIND {
        let n = t.audio_tracks.len();
        let id = t.add_track(TrackKind::Audio, format!("Аудио {n}"))?;
        sound(&mut t, dir.path(), id, 500, 1300)?;
    }
    let before = t.clone();
    assert!(sound_candidate(&t, SoundId::Signal, 500, &path)
        .unwrap_err()
        .to_string()
        .contains("Нет свободной"));
    assert_eq!(t, before);
    Ok(())
}

#[test]
fn collisions_and_untrusted_path_shapes_fail_without_partial_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = Timeline::default();
    let signal = original(dir.path(), SoundId::Signal);
    let pulse = original(dir.path(), SoundId::PulseLoop);
    assert!(sound_candidate(&t, SoundId::Signal, 0, &pulse).is_err());
    assert!(sound_candidate(
        &t,
        SoundId::Signal,
        0,
        Path::new(sound_info(SoundId::Signal).filename)
    )
    .is_err());

    title(&mut t, 800, 1_050)?;
    let snapshot = t.clone();
    assert!(
        template_candidate(&t, TemplateId::SignalLowerThird, 600, &signal)
            .unwrap_err()
            .to_string()
            .contains("уже есть титр")
    );
    assert_eq!(t, snapshot);
    // A one-millisecond title may occupy an entire preview frame. It still
    // can't be silently obscured by a nominally touching new title.
    let mut quantized = Timeline::default();
    title(&mut quantized, 499, 500)?;
    assert!(template_candidate(&quantized, TemplateId::PulseHighlight, 500, &pulse).is_err());

    let mut captions = Timeline::default();
    captions.add_caption(CaptionText {
        start_ms: 200,
        end_ms: 500,
        text: "Речь".into(),
    })?;
    assert!(
        template_candidate(&captions, TemplateId::SignalLowerThird, 0, &signal)
            .unwrap_err()
            .to_string()
            .contains("субтитры")
    );
    captions.captions_visible = false;
    assert!(template_candidate(&captions, TemplateId::SignalLowerThird, 0, &signal).is_ok());

    let mut effects = Timeline::default();
    effects.set_impact_pulses(vec![ImpactPulse::from_preset(
        1,
        1_020 * 48,
        ImpactPreset::default(),
    )?])?;
    let before = effects.clone();
    assert!(
        template_candidate(&effects, TemplateId::PulseHighlight, 0, &pulse)
            .unwrap_err()
            .to_string()
            .contains("уже есть Impact")
    );
    assert_eq!(effects, before);
    let full = (0..MAX_IMPACT_PULSES)
        .map(|i| {
            ImpactPulse::from_preset(
                i as u64 + 1,
                (6_000 + i as u64 * 500) * 48,
                ImpactPreset::default(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    effects.set_impact_pulses(full)?;
    assert!(
        template_candidate(&effects, TemplateId::PulseHighlight, 0, &pulse)
            .unwrap_err()
            .to_string()
            .contains("Лимит Impact")
    );
    assert!(sound_candidate(&effects, SoundId::PulseLoop, 0, &pulse).is_ok());
    Ok(())
}

#[test]
fn layouts_fit_standard_portrait_and_small_landscape_and_placements_are_bounded() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (width, height) in [
        (160, 90),
        (320, 180),
        (720, 1280),
        (1080, 1920),
        (2048, 858),
    ] {
        let mut t = Timeline::default();
        t.base.width = width;
        t.base.height = height;
        for info in TEMPLATES {
            let next = template_candidate(&t, info.id, 0, &original(dir.path(), info.sound))?;
            assert!(next.titles.iter().all(|t| t.x >= 0.06
                && t.x <= 0.5
                && t.size * height as f32 >= 6.99
                && t.y + t.size < 0.9));
        }
    }
    let t = Timeline::default();
    let signal = original(dir.path(), SoundId::Signal);
    let pulse = original(dir.path(), SoundId::PulseLoop);
    let last = MAX_CATALOG_TIMELINE_MS - sound_info(SoundId::Signal).duration_ms;
    assert_eq!(
        sound_candidate(&t, SoundId::Signal, last, &signal)?.duration_ms(),
        MAX_CATALOG_TIMELINE_MS
    );
    assert!(sound_candidate(&t, SoundId::Signal, last + 1, &signal).is_err());
    assert!(sound_candidate(&t, SoundId::Signal, u64::MAX, &signal).is_err());
    assert!(template_candidate(&t, TemplateId::PulseHighlight, u64::MAX, &pulse).is_err());
    let last = MAX_CATALOG_TIMELINE_MS - template_duration_ms(TemplateId::PulseHighlight);
    assert_eq!(
        template_candidate(&t, TemplateId::PulseHighlight, last, &pulse)?.duration_ms(),
        MAX_CATALOG_TIMELINE_MS
    );
    let mut tiny = t.clone();
    tiny.base.width = 158;
    assert!(template_candidate(&tiny, TemplateId::PulseHighlight, 0, &pulse).is_err());
    assert!(sound_candidate(&tiny, SoundId::PulseLoop, 0, &pulse).is_ok());
    Ok(())
}

#[test]
fn pulse_at_very_low_fps_needs_a_native_frame_in_its_visible_flash_window() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = original(dir.path(), SoundId::PulseLoop);
    let mut t = Timeline::default();
    t.base.fps = 1;
    // At 12 ms the 1 s output frame is exactly halfway up the attack.
    // One more millisecond removes it from the ≥half-depth window.
    let early = template_candidate(&t, TemplateId::PulseHighlight, 12, &path)?;
    assert!((early.impact_pulses[0].effect_at_sample(48_000.0).0 - 0.078).abs() < 1e-6);
    assert!(
        template_candidate(&t, TemplateId::PulseHighlight, 13, &path)
            .unwrap_err()
            .to_string()
            .contains("не попадает в кадр")
    );
    // The matching decaying edge sees the 2 s frame instead.
    let late = template_candidate(&t, TemplateId::PulseHighlight, 905, &path)?;
    assert!((late.impact_pulses[0].effect_at_sample(96_000.0).0 - 0.078).abs() < 1e-6);
    assert!(template_candidate(&t, TemplateId::PulseHighlight, 904, &path).is_err());
    t.base.fps = 12;
    template_candidate(&t, TemplateId::PulseHighlight, 13, &path)?;
    Ok(())
}

#[test]
fn catalogue_cards_reach_real_ffmpeg_titles_and_original_audio() -> Result<()> {
    use kadrs::{catalog_synth::wav_bytes, compose, media::MediaTools};
    use std::process::Command;

    let dir = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let mut before = Timeline::default();
    before.base.width = 320;
    before.base.height = 180;
    before.base.fps = 24;
    let mut decoded = Vec::new();
    for info in TEMPLATES {
        let input = original(dir.path(), info.sound);
        fs::write(&input, wav_bytes(info.sound)?)?;
        let timeline = template_candidate(&before, info.id, 0, &input)?;
        let out = dir.path().join(format!("{}.mp4", info.slug));
        compose::render(&tools, &timeline, &out, |_| {})?;
        let pixels = Command::new(tools.ffmpeg())
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
            .arg(&out)
            .args([
                "-ss",
                "1.100",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()?;
        assert!(
            pixels.status.success(),
            "{}",
            String::from_utf8_lossy(&pixels.stderr)
        );
        assert_eq!(pixels.stdout.len(), 320 * 180 * 3);
        let bright_y = |from: usize, to: usize| {
            pixels
                .stdout
                .chunks_exact(320 * 3)
                .skip(from)
                .take(to - from)
                .flat_map(|row| row.chunks_exact(3))
                .filter(|p| p[0].max(p[1]).max(p[2]) > 160)
                .count()
        };
        match info.id {
            TemplateId::SignalLowerThird => {
                assert_eq!(bright_y(0, 100), 0);
                assert!(bright_y(112, 164) > 30);
            }
            TemplateId::PulseHighlight => {
                assert!(bright_y(14, 48) > 30);
                assert!(bright_y(58, 103) > 30);
            }
            TemplateId::AirEndCard => {
                assert_eq!(bright_y(0, 42), 0);
                assert!(bright_y(50, 115) > 30);
                assert_eq!(bright_y(130, 180), 0);
            }
        }
        let audio = Command::new(tools.ffmpeg())
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
            .arg(&out)
            .args(["-map", "0:a:0", "-ac", "1", "-f", "f32le", "pipe:1"])
            .output()?;
        assert!(
            audio.status.success(),
            "{}",
            String::from_utf8_lossy(&audio.stderr)
        );
        let magnitude = |p: &[u8]| f32::from_le_bytes(p.try_into().unwrap()).abs();
        let start = timeline.audio[0].start_ms as usize * 48;
        let len = timeline.audio[0].duration_ms() as usize * 48;
        assert!(audio
            .stdout
            .chunks_exact(4)
            .skip(start)
            .take(len)
            .any(|p| magnitude(p) > 0.02));
        if start > 0 {
            assert!(audio
                .stdout
                .chunks_exact(4)
                .take(start / 2)
                .all(|p| magnitude(p) < 0.0001));
        }
        decoded.push(pixels.stdout);
    }
    assert!(decoded.windows(2).all(|pair| pair[0] != pair[1]));
    Ok(())
}
