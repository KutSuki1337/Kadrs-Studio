use anyhow::Result;
use kadrs::{
    auto_caption::{
        Draft, Language, NoSpeech, RecognizedCue, Request, AUTO_CAPTION_SAMPLE_RATE,
        MAX_AUTO_CAPTION_MS,
    },
    caption_model::{CaptionText, MAX_CAPTION_CUES, MAX_CAPTION_END_MS, MAX_CAPTION_TEXT_BYTES},
    model::Media,
    timeline::{AudioClip, Timeline, Title, TrackKind},
    track_locks::Lane,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

fn pcm_wav(path: &Path) -> Result<()> {
    let n: u32 = 40 * AUTO_CAPTION_SAMPLE_RATE * 2;
    let mut file = File::create(path)?;
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + n).to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16_u32.to_le_bytes())?;
    file.write_all(&1_u16.to_le_bytes())?; // PCM format
    file.write_all(&1_u16.to_le_bytes())?; // mono
    file.write_all(&AUTO_CAPTION_SAMPLE_RATE.to_le_bytes())?;
    file.write_all(&(2 * AUTO_CAPTION_SAMPLE_RATE).to_le_bytes())?;
    file.write_all(&2_u16.to_le_bytes())?; // block alignment
    file.write_all(&16_u16.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&n.to_le_bytes())?;
    // The local file/clock tests don't diagnose sound or run an ASR model.
    file.set_len(44 + u64::from(n))?;
    Ok(())
}

fn fixture(dir: &Path) -> Result<Timeline> {
    let mut timeline = Timeline::default();
    let path = dir.join("Оригинал A1.wav");
    pcm_wav(&path)?;
    timeline.audio.push(AudioClip {
        id: 17,
        path,
        source_duration_ms: 40_000,
        in_ms: 703,
        out_ms: 35_703,
        start_ms: 2_001,
        gain: 0.79,
        track: 0,
    });
    timeline.validate()?;
    Ok(timeline)
}

fn request(t: &Timeline) -> Result<Request> {
    Request::from_timeline(t, 17, 2_119, 3_263, Language::Ru)
}

fn row(start_ms: u64, end_ms: u64, text: &str) -> RecognizedCue {
    RecognizedCue {
        start_ms,
        end_ms,
        text: text.into(),
    }
}

fn caption(start_ms: u64, end_ms: u64, text: &str) -> CaptionText {
    CaptionText {
        start_ms,
        end_ms,
        text: text.into(),
    }
}

#[test]
fn exact_absolute_program_and_source_clocks_after_nonzero_clip_placement_and_trim() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t = fixture(dir.path())?;
    let r = request(&t)?;
    assert_eq!(r.audio_id(), 17);
    assert_eq!((r.from_ms(), r.to_ms()), (2_119, 3_263));
    assert_eq!((r.source_from_ms(), r.source_to_ms()), (821, 1_965));
    assert_eq!(
        (r.source_start_sample(), r.source_end_sample()),
        (13_136, 31_440)
    );
    assert_eq!(r.expected_samples(), 18_304);
    assert_eq!(r.language().as_str(), "ru");
    assert_eq!(r.source_path(), t.audio[0].path.canonicalize()?);
    r.verify_source()?;

    let whole_bound =
        Request::from_timeline(&t, 17, 2_001, 2_001 + MAX_AUTO_CAPTION_MS, Language::En)?;
    assert_eq!(whole_bound.expected_samples(), 480_000);
    assert_eq!(whole_bound.language().as_str(), "en");
    let last_ms = Request::from_timeline(&t, 17, 37_000, 37_001, Language::En)?;
    assert_eq!(last_ms.source_to_ms(), t.audio[0].out_ms);
    assert_eq!(last_ms.expected_samples(), 16);
    for (from, to) in [
        (2_000, 2_100),
        (37_000, 37_002),
        (3_000, 3_000),
        (3_000, 2_999),
        (2_001, 2_001 + MAX_AUTO_CAPTION_MS + 1),
        (MAX_CAPTION_END_MS - 1, MAX_CAPTION_END_MS + 1),
    ] {
        assert!(Request::from_timeline(&t, 17, from, to, Language::Ru).is_err());
    }
    assert!(Request::from_timeline(&t, 18, 2_119, 3_263, Language::Ru).is_err());

    let mut extreme = t;
    let input = u64::MAX / 16 + 1;
    extreme.audio[0].in_ms = input;
    extreme.audio[0].out_ms = input + 10_000;
    extreme.audio[0].source_duration_ms = u64::MAX;
    let err = request(&extreme).unwrap_err();
    assert!(format!("{err:#}").contains("16 кГц"));
    Ok(())
}

#[test]
fn rejects_detached_jl_and_missing_or_nonregular_local_sources() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = fixture(dir.path())?;
    let id = t.append_video(Media {
        path: dir.path().join("unopened source.mp4"),
        duration_ms: 1_500,
        has_audio: true,
    })?;
    let link = t.detach_source_audio(id, 1, 1)?;
    let err = Request::from_timeline(&t, link, 0, 100, Language::Ru).unwrap_err();
    assert!(format!("{err:#}").contains("J/L"));
    t.audio[0].path = dir.path().join("missing.wav");
    assert!(request(&t).is_err());
    t.audio[0].path = dir.path().to_path_buf();
    assert!(request(&t).is_err());
    Ok(())
}

#[test]
fn no_speech_is_explicit_and_draft_edits_are_strict_and_failure_atomic() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t = fixture(dir.path())?;
    let r = request(&t)?;
    let empty = Draft::from_recognition(r.clone(), Vec::new()).unwrap_err();
    assert!(empty.is::<NoSpeech>());
    let mut draft = Draft::from_recognition(
        r.clone(),
        vec![
            row(10, 300, "  Привет\r\nмиру\t "),
            row(300, 1_144, "  hello  "),
        ],
    )?;
    assert_eq!(
        draft.rows(),
        [row(10, 300, "Привет\nмиру"), row(300, 1_144, "hello")]
    );
    let preserved = draft.rows().to_vec();
    let oversized = "я".repeat(MAX_CAPTION_TEXT_BYTES / 2 + 1);
    for rows in [
        vec![],
        vec![row(0, 0, "zero")],
        vec![row(1_144, 1_145, "outside")],
        vec![row(300, 320, "first"), row(10, 100, "out of order")],
        vec![row(10, 100, "first"), row(99, 110, "overlap")],
        vec![row(0, 10, " \n\t")],
        vec![row(0, 10, "bad\u{0}text")],
        vec![row(0, 10, "lone carriage return\r")],
        vec![row(0, 10, &oversized)],
        vec![row(0, 10, "excess"); MAX_CAPTION_CUES + 1],
    ] {
        assert!(draft.replace_rows(rows.clone()).is_err());
        assert_eq!(draft.rows(), preserved);
        assert!(Draft::from_recognition(r.clone(), rows).is_err());
    }
    draft.replace_rows(vec![row(7, 42, "  исправлено  ")])?;
    assert_eq!(draft.rows(), [row(7, 42, "исправлено")]);
    Ok(())
}

#[test]
fn adds_only_reviewed_cc_normal_ids_preserving_existing_data_and_visibility() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = fixture(dir.path())?;
    t.captions_visible = false;
    t.set_edit_lock(Lane::Audio(0), true)?;
    t.set_sync_lock(0, true)?;
    let draft = Draft::from_recognition(
        request(&t)?,
        vec![row(10, 300, "новая реплика"), row(300, 1_144, "ещё одна")],
    )?;

    // Add unrelated state AFTER recognition. Matching current source
    // permits a fresh candidate without overwriting those changes.
    let first_existing = t.add_caption(caption(2_000, 2_129, "слева вплотную"))?;
    let last_existing = t.add_caption(caption(3_263, 3_600, "справа вплотную"))?;
    t.titles.push(title(t.fresh_id()?));
    let before = t.clone();
    let first_new = t.fresh_id()?;
    let candidate = draft.candidate(&t)?;
    assert_eq!(t, before);
    assert!(!candidate.captions_visible);
    assert_eq!(
        candidate
            .captions
            .iter()
            .map(|cue| (cue.id, cue.start_ms, cue.end_ms, cue.text.as_str()))
            .collect::<Vec<_>>(),
        [
            (first_existing, 2_000, 2_129, "слева вплотную"),
            (first_new, 2_129, 2_419, "новая реплика"),
            (first_new + 1, 2_419, 3_263, "ещё одна"),
            (last_existing, 3_263, 3_600, "справа вплотную"),
        ]
    );
    let mut without_additions = candidate.clone();
    without_additions.captions.clone_from(&t.captions);
    assert_eq!(without_additions, t);
    assert_eq!(candidate.duration_ms(), t.duration_ms());
    candidate.validate()?;
    Ok(())
}

#[test]
fn conflicting_existing_captions_capacity_and_id_exhaustion_do_not_apply_partial_rows() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let mut t = fixture(dir.path())?;
    let draft = Draft::from_recognition(
        request(&t)?,
        vec![row(0, 70, "non-overlapping"), row(90, 150, "overlaps late")],
    )?;
    let base = t.clone();
    t.add_caption(caption(2_248, 2_299, "не заменять"))?;
    let before = t.clone();
    assert!(format!("{:#}", draft.candidate(&t).unwrap_err()).contains("пересекается"));
    assert_eq!(t, before);

    let mut full = base.clone();
    full.replace_captions(vec![caption(0, 1, "старые"); MAX_CAPTION_CUES - 1])?;
    let before = full.clone();
    assert!(draft.candidate(&full).is_err()); // one slot, two draft cues
    assert_eq!(full, before);

    let mut max_id = base;
    max_id.titles.push(title(u64::MAX - 1)); // first new fits; second would not
    let before = max_id.clone();
    assert!(format!("{:#}", draft.candidate(&max_id).unwrap_err()).contains("ID"));
    assert_eq!(max_id, before);
    Ok(())
}

fn title(id: u64) -> Title {
    Title {
        id,
        text: "Независимый заголовок".into(),
        start_ms: 10,
        end_ms: 190,
        x: 0.15,
        y: 0.20,
        size: 0.07,
        color: [210, 149, 51],
    }
}

#[test]
fn changed_audio_geometry_or_file_identity_refuses_stale_draft() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t = fixture(dir.path())?;
    let draft = Draft::from_recognition(request(&t)?, vec![row(0, 100, "original")])?;
    let edits: [fn(&mut AudioClip); 4] = [
        |a| a.start_ms += 1,
        |a| a.in_ms += 1,
        |a| a.out_ms += 1,
        |a| a.track = 1,
    ];
    for change in edits {
        let mut current = t.clone();
        change(&mut current.audio[0]);
        assert!(draft.candidate(&current).is_err());
    }
    let mut current = t.clone();
    current.audio.clear();
    assert!(draft.candidate(&current).is_err());

    // Clip gain/mute change the mix, not which original was transcribed.
    let mut current = t.clone();
    current.audio[0].gain = 0.3;
    current.set_track_enabled(TrackKind::Audio, 0, false)?;
    assert!(draft.candidate(&current).is_ok());

    // Same-size in-place mutation; force a changed timestamp so this
    // assertion is independent of test filesystem timestamp resolution.
    let source = &t.audio[0].path;
    let mut file = OpenOptions::new().write(true).open(source)?;
    file.seek(SeekFrom::Start(47))?;
    file.write_all(&[1])?;
    file.sync_all()?;
    file.set_modified(UNIX_EPOCH + Duration::from_secs(15_000))?;
    assert!(draft.request().verify_source().is_err());
    assert!(draft.candidate(&t).is_err());

    #[cfg(unix)]
    {
        let fresh = request(&t)?;
        let replacement = dir.path().join("replacement.wav");
        fs::copy(source, &replacement)?;
        let stamp = fs::metadata(source)?.modified()?;
        OpenOptions::new()
            .write(true)
            .open(&replacement)?
            .set_modified(stamp)?;
        fs::rename(&replacement, source)?;
        assert_eq!(fs::metadata(source)?.modified()?, stamp);
        assert!(fresh.verify_source().is_err());
    }
    Ok(())
}
