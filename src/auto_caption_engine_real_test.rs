use super::recognize_local;
use crate::auto_caption::{Language, RecognizedCue};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn known_path(env: &str) -> PathBuf {
    std::env::var_os(env)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("Set {env} to an absolute path for the explicit real-model test"))
}

#[test]
fn pre_cancel_and_missing_model_fail_before_worker_spawn() {
    let absent = std::env::temp_dir().join("kadrs-asr-not-installed-b9e13aaa-model");
    let err = recognize_local(&absent, &absent, Language::Ru, &AtomicBool::new(true))
        .unwrap_err()
        .to_string();
    assert!(err.contains("отменено"), "{err}");
    let err = recognize_local(&absent, &absent, Language::En, &AtomicBool::new(false))
        .unwrap_err()
        .to_string();
    assert!(err.contains("папка модели"), "{err}");
}

fn readable(rows: &[RecognizedCue], durations: u64) -> String {
    let mut previous = 0;
    for cue in rows {
        assert!(cue.start_ms >= previous);
        assert!(cue.start_ms < cue.end_ms && cue.end_ms <= durations);
        previous = cue.end_ms;
    }
    rows.iter()
        .map(|r| r.text.to_lowercase().replace('ё', "е"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Deliberately opt-in: the verified model assets and separate Rust worker
/// aren't installed/downloading implicitly in an ordinary cargo test.
#[test]
#[ignore = "requires explicit verified OpenAI Base assets, real Rust companion and bilingual WAVs"]
fn real_pinned_companion_decodes_both_languages_rejects_bad_pin_and_cancels() {
    let model = known_path("KADRS_ASR_QA_MODEL");
    let fixtures = known_path("KADRS_ASR_QA_FIXTURES");
    let wave_duration = |name| (fs::metadata(fixtures.join(name)).unwrap().len() - 44) / 32;
    let cancel = AtomicBool::new(false);
    let en = recognize_local(&model, &fixtures.join("en.wav"), Language::En, &cancel).unwrap();
    let en_text = readable(&en, wave_duration("en.wav"));
    assert!(
        ["bicycle", "bridge", "river"]
            .iter()
            .filter(|w| en_text.contains(**w))
            .count()
            >= 2,
        "{en_text}"
    );
    let ru = recognize_local(
        &model,
        &fixtures.join("natural-ru-leading25.wav"),
        Language::Ru,
        &cancel,
    )
    .unwrap();
    let ru_text = readable(&ru, wave_duration("natural-ru-leading25.wav"));
    assert!(
        ["муравей", "голубка", "напиться", "по-русски", "русском"]
            .iter()
            .filter(|w| ru_text.contains(**w))
            .count()
            >= 4,
        "{ru_text}"
    );
    assert!(
        recognize_local(&model, &fixtures.join("silence.wav"), Language::Ru, &cancel)
            .unwrap()
            .is_empty()
    );
    assert!(
        recognize_local(&model, &fixtures.join("noise.wav"), Language::En, &cancel)
            .unwrap()
            .is_empty()
    );
    eprintln!(
        "Verified {} EN and {} RU native rows; silence and seeded noise empty",
        en.len(),
        ru.len()
    );

    let invalid = tempfile::tempdir().unwrap();
    let mut config = fs::read(model.join("config.json")).unwrap();
    config[0] ^= 1;
    fs::write(invalid.path().join("config.json"), config).unwrap();
    // Sparse regular placeholders preserve expected sizes: the first actual
    // config pin must fail in the companion before either later file is read.
    for name in ["tokenizer.json", "model.safetensors"] {
        let exact_len = fs::metadata(model.join(name)).unwrap().len();
        fs::File::create(invalid.path().join(name))
            .unwrap()
            .set_len(exact_len)
            .unwrap();
    }
    let result = recognize_local(
        invalid.path(),
        &fixtures.join("en.wav"),
        Language::En,
        &cancel,
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("SHA-256"));

    {
        use super::{TEST_CHILD_KILLED_AND_REAPED, TEST_CHILD_STARTED};
        TEST_CHILD_STARTED.store(0, Ordering::Release);
        TEST_CHILD_KILLED_AND_REAPED.store(0, Ordering::Release);
        std::thread::scope(|scope| {
            let handle = scope
                .spawn(|| recognize_local(&model, &fixtures.join("en.wav"), Language::En, &cancel));
            let until = Instant::now() + Duration::from_secs(3);
            let observed = loop {
                let pid = TEST_CHILD_STARTED.load(Ordering::Acquire);
                if pid != 0 {
                    break Some(pid);
                }
                if Instant::now() >= until || handle.is_finished() {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(4));
            };
            let request = Instant::now();
            cancel.store(true, Ordering::Release);
            let error = handle.join().unwrap().unwrap_err().to_string();
            let pid = observed.expect("observed actual Candle Command spawn before cancellation");
            let reaped = TEST_CHILD_KILLED_AND_REAPED.load(Ordering::Acquire);
            assert!(error.contains("отменено"), "{error}");
            assert_eq!(
                reaped, pid,
                "the actual spawned worker was not killed and reaped"
            );
            assert!(
                request.elapsed() < Duration::from_secs(1),
                "slow cancellation"
            );
            eprintln!(
                "Actual ASR child canceled and reaped in {:?}",
                request.elapsed()
            );
        });
    }
}
