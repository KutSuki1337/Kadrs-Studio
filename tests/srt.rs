use kadrs::caption_model::{CaptionText, MAX_CAPTION_CUES, MAX_CAPTION_TEXT_BYTES};
use kadrs::srt::{self, MAX_SRT_BYTES, MAX_SRT_CUE_LINES, MAX_SRT_LINES};
use std::fs;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

fn cue(start_ms: u64, end_ms: u64, text: &str) -> CaptionText {
    CaptionText {
        start_ms,
        end_ms,
        text: text.to_owned(),
    }
}

#[test]
fn utf8_bom_crlf_lf_cyrillic_ascii_spaces_tabs_and_literal_tags() {
    let source = concat!(
        "\u{feff}0007\r\n",
        "  00:01:02,003 \t-->\t00:01:05,456  \r\n",
        "  Привет, мир! \t  \r\n",
        "\t  \r\n",
        "<b>literal</b> {\\an8} \\\\N [x] \"quote\" 'single'; \t\n",
        "\n",
        "88\n",
        "00:01:05,456 --> 00:01:05,457\n",
        "  works!  ",
    );
    let cues = srt::parse(source.as_bytes()).unwrap();
    assert_eq!(
        cues,
        [
            cue(62_003, 65_456, "  Привет, мир! \t  \n\t  \n<b>literal</b> {\\an8} \\\\N [x] \"quote\" 'single'; \t"),
            cue(65_456, 65_457, "  works!  "),
        ]
    );
    let canonical = srt::format(&cues).unwrap();
    assert!(!canonical.starts_with('\u{feff}') && !canonical.contains('\r'));
    assert!(canonical.starts_with("1\n00:01:02,003 --> 00:01:05,456\n"));
    assert!(canonical.contains("\n2\n00:01:05,456 --> 00:01:05,457\n  works!  \n\n"));
    assert_eq!(srt::parse(canonical.as_bytes()).unwrap(), cues);
    assert_eq!(srt::parse(b"").unwrap(), []);
    assert_eq!(srt::format(&[]).unwrap(), "");
}

#[test]
fn gaps_reused_numbers_duplicate_cues_and_overlaps_are_not_discarded() {
    let source = concat!(
        "999\n00:00:03,001 --> 00:00:04,999\nlater\n\n",
        "17\n00:00:01,050 --> 00:00:03,002\nfirst tied\n\n",
        "17\n00:00:01,050 --> 00:00:02,900\nsecond tied\n\n",
        "666\n00:00:01,050 --> 00:00:02,900\nsecond tied\n\n",
    );
    let parsed = srt::parse(source.as_bytes()).unwrap();
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].start_ms, 3001);
    assert_eq!(parsed[2], parsed[3]);
    let formatted = srt::format(&parsed).unwrap();
    let sorted = srt::parse(formatted.as_bytes()).unwrap();
    assert_eq!(
        sorted,
        [
            parsed[1].clone(),
            parsed[2].clone(),
            parsed[3].clone(),
            parsed[0].clone()
        ]
    );
    assert!(formatted.contains("\n4\n00:00:03,001 --> 00:00:04,999\nlater"));
}

#[test]
fn exact_milliseconds_survive_up_to_the_supported_long_hour_range() {
    let long = cue(360_000_001, 360_001_337, "после 100 часов");
    let rendered = srt::format(&[long.clone()]).unwrap();
    assert!(rendered.contains("100:00:00,001 --> 100:00:01,337"));
    assert_eq!(srt::parse(rendered.as_bytes()).unwrap(), [long]);
    for (start, end) in [
        (0, 1),
        (999, 1000),
        (59_999, 60_001),
        (3599_999, 3600_000),
        (86_400_000, 86_400_001),
    ] {
        let c = cue(start, end, "x");
        assert_eq!(
            srt::parse(srt::format(&[c.clone()]).unwrap().as_bytes()).unwrap(),
            [c]
        );
    }
}

#[test]
fn malformed_input_has_context_and_never_partially_succeeds() {
    let samples: Vec<(&[u8], &str)> = vec![
        (b"WEBVTT\n", "WebVTT"),
        (b"zero\n00:00:01,000 --> 00:00:02,000\ntext", "line 1"),
        (b"1\n00:00:01.000 --> 00:00:02,000\ntext", "line 2"),
        (b"1\n00:00:61,998 --> 00:01:04,008\ntext", "00–59"),
        (b"1\n00:00:02,000 --> 00:00:01,000\ntext", "strictly after"),
        (b"1\n0:00:01,000 --> 00:00:02,000\ntext", "HH:MM:SS,mmm"),
        (b"1\n00:00:01,000 --> 00:00:01,000\ntext", "strictly after"),
        (
            b"1\n00:00:01,000 --> 00:00:02,000 X1:20\ntext",
            "end timestamp",
        ),
        (b"1\n00:00:01,000 --> 00:00:02,000\n\n", "no text"),
        (b"1\n00:00:01,000 --> 00:00:02,000\nok\nbad\0", "line 4"),
        (b"1\n00:00:01,000 --> 00:00:02,000\nbad\r", "U+000D"),
        (
            b"1\n00:00:01,000 --> 00:00:02,000\nbad\xff",
            "line 3: invalid UTF-8",
        ),
        (
            b"1\n00:00:01,000 --> 00:00:02,000\nok\n\n2\nnot a timestamp\nbad",
            "line 6",
        ),
    ];
    for (data, error_contains) in samples {
        let error = srt::parse(data).unwrap_err();
        assert!(
            format!("{error:#}").contains(error_contains),
            "actual error: {error:#}"
        );
    }
    let cases = ["a\n\nb", "\na", "a\n", "a\0b", "a\rb"];
    for text in cases {
        assert!(srt::format(&[cue(0, 1000, text)]).is_err(), "{text:?}");
    }
    let c1 = cue(0, 1000, "привет\r\n\tмор ");
    assert_eq!(
        srt::parse(srt::format(&[c1]).unwrap().as_bytes()).unwrap(),
        [cue(0, 1000, "привет\n\tмор ")]
    );
}

#[test]
fn byte_cue_and_line_limits_are_checked_before_large_allocations() {
    assert!(srt::parse(&vec![b'\n'; MAX_SRT_BYTES + 1]).is_err());
    let many_lines = vec![b'\n'; MAX_SRT_LINES + 1];
    let error = srt::parse(&many_lines).unwrap_err();
    assert!(format!("{error:#}").contains("lines"));
    let one = "1\n00:00:00,000 --> 00:00:00,500\nok\n\n";
    assert!(srt::parse(one.repeat(MAX_CAPTION_CUES + 1).as_bytes()).is_err());
    let before_text = "1\n00:00:00,000 --> 00:00:00,500\n";
    let many_lines = format!("{before_text}{}", "x\n".repeat(MAX_SRT_CUE_LINES + 1));
    let long_text = format!(
        "{before_text}{}",
        "а".repeat(MAX_CAPTION_TEXT_BYTES / 2 + 1)
    );
    assert!(srt::parse(many_lines.as_bytes()).is_err());
    assert!(srt::parse(long_text.as_bytes()).is_err());
    assert!(srt::format(&vec![cue(0, 100, "x"); MAX_CAPTION_CUES + 1]).is_err());

    let dir = tempdir().unwrap();
    let huge = dir.path().join("huge.srt");
    let file = fs::File::create(&huge).unwrap();
    file.set_len(MAX_SRT_BYTES as u64 + 1).unwrap();
    assert!(srt::read(&huge).is_err());
    assert!(srt::read(dir.path()).is_err());
}

#[test]
fn write_new_preserves_source_and_works_when_destination_is_new() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("подписи.srt");
    let original = cue(16, 29, "test");
    srt::write_new(&path, &[original.clone()]).unwrap();
    assert_eq!(srt::read(&path).unwrap(), [original]);
    let bytes = fs::read(&path).unwrap();
    let error = srt::write_new(&path, &[cue(100, 300, "overwrite")]).unwrap_err();
    assert!(error.to_string().contains("already exists"));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn concurrent_publication_to_same_name_has_one_winner_without_partial_files() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("race.srt");
    let go = Arc::new(Barrier::new(2));
    let f = |text| {
        let path = path.clone();
        let go = Arc::clone(&go);
        std::thread::spawn(move || {
            go.wait();
            srt::write_new(&path, &[cue(1, 200, text)])
        })
    };
    let a = f("server A");
    let b = f("server B");
    let result = [a.join().unwrap().is_ok(), b.join().unwrap().is_ok()];
    assert_eq!(result.iter().filter(|&&success| success).count(), 1);
    let parsed = srt::read(&path).unwrap();
    assert_eq!(
        parsed,
        [cue(1, 200, if result[0] { "server A" } else { "server B" })]
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn symlink_destination_is_never_followed_or_replaced_even_if_dangling() {
    use std::os::unix::fs::symlink;
    let dir = tempdir().unwrap();
    let existing = dir.path().join("target.srt");
    let missing = dir.path().join("missing.srt");
    fs::write(&existing, b"do not replace").unwrap();
    for (index, address) in [&existing, &missing].into_iter().enumerate() {
        let link = dir.path().join(format!("link{index}.srt"));
        symlink(address, &link).unwrap();
        assert!(srt::write_new(&link, &[cue(1, 2, "x")]).is_err());
        assert_eq!(fs::read_link(link).unwrap(), *address);
    }
    assert_eq!(fs::read(existing).unwrap(), b"do not replace");
    assert!(!missing.exists());
}
