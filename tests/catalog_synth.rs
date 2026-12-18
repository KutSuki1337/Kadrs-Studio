use kadrs::catalog_synth::{sound_info, wav_bytes, SoundId, SOUNDS};

type Frame = [i16; 2];

fn u16_le(data: &[u8]) -> u16 {
    u16::from_le_bytes(data.try_into().unwrap())
}

fn u32_le(data: &[u8]) -> u32 {
    u32::from_le_bytes(data.try_into().unwrap())
}

// Independent RIFF header / flat PCM parser. There is deliberately no
// dependency on the synthesis helpers to decide whether these files play.
fn pcm(wav: &[u8]) -> Vec<Frame> {
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(u32_le(&wav[4..8]) as usize + 8, wav.len());
    assert_eq!(&wav[8..16], b"WAVEfmt ");
    assert_eq!(u32_le(&wav[16..20]), 16);
    assert_eq!(u16_le(&wav[20..22]), 1);
    assert_eq!(u16_le(&wav[22..24]), 2);
    assert_eq!(u32_le(&wav[24..28]), 48_000);
    assert_eq!(u32_le(&wav[28..32]), 192_000);
    assert_eq!(u16_le(&wav[32..34]), 4);
    assert_eq!(u16_le(&wav[34..36]), 16);
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(u32_le(&wav[40..44]) as usize, wav.len() - 44);
    assert_eq!(wav[44..].len() % 4, 0);
    wav[44..]
        .chunks_exact(4)
        .map(|p| {
            [
                i16::from_le_bytes(p[..2].try_into().unwrap()),
                i16::from_le_bytes(p[2..].try_into().unwrap()),
            ]
        })
        .collect()
}

fn wave(id: SoundId) -> Vec<Frame> {
    pcm(&wav_bytes(id).unwrap())
}

fn rms(samples: &[Frame]) -> f64 {
    let square: f64 = samples
        .iter()
        .flat_map(|frame| frame.iter())
        .map(|&x| f64::from(x).powi(2))
        .sum();
    (square / (2 * samples.len()) as f64).sqrt()
}

fn side_rms(samples: &[Frame]) -> f64 {
    let square: f64 = samples
        .iter()
        .map(|&[l, r]| (f64::from(l) - f64::from(r)).powi(2))
        .sum();
    (square / samples.len() as f64).sqrt()
}

fn relative_roughness(samples: &[Frame]) -> f64 {
    let energy: f64 = samples
        .windows(2)
        .map(|w| {
            (f64::from(w[0][0]) - f64::from(w[1][0])).powi(2)
                + (f64::from(w[0][1]) - f64::from(w[1][1])).powi(2)
        })
        .sum();
    (energy / (2 * (samples.len() - 1)) as f64).sqrt() / rms(samples)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[test]
fn wav_headers_frozen_bytes_ids_and_bounds_are_exact() {
    let expected = [
        (
            SoundId::Signal,
            "signal",
            "signal",
            750,
            0x171c_562f_b362_308a,
        ),
        (
            SoundId::PulseLoop,
            "pulse-loop",
            "pulse_loop",
            4_000,
            0x3719_94d2_9271_39c5,
        ),
        (
            SoundId::AirRise,
            "air-rise",
            "air_rise",
            1_800,
            0x9cd9_9c65_6be2_4f83,
        ),
    ];
    assert_eq!(SoundId::ALL, expected.map(|item| item.0));
    for (i, (id, slug, serde_name, duration, fingerprint)) in expected.into_iter().enumerate() {
        let info = sound_info(id);
        assert_eq!(*info, SOUNDS[i]);
        assert_eq!(info.id, id);
        assert_eq!(info.slug, slug);
        assert_eq!(info.filename, format!("kadrs-originals-v1-{slug}.wav"));
        assert!(info.seed != 0 && !info.recipe.trim().is_empty());
        assert_eq!(info.duration_ms, duration);
        let bytes = wav_bytes(id).unwrap();
        assert_eq!(bytes, wav_bytes(id).unwrap(), "second synthesis of {id:?}");
        assert_eq!(bytes.len(), 44 + (duration * 192) as usize);
        assert!(bytes.len() < 1_000_000);
        assert_eq!(
            fnv1a64(&bytes),
            fingerprint,
            "recipe v1 fingerprint for {id:?}"
        );
        assert_eq!(pcm(&bytes).len(), (duration * 48) as usize);
        let encoded = serde_json::to_string(&id).unwrap();
        assert_eq!(encoded, format!("\"{serde_name}\""));
        assert_eq!(serde_json::from_str::<SoundId>(&encoded).unwrap(), id);
    }
}

#[test]
fn sounds_are_audible_stereo_with_headroom_and_zero_boundaries() {
    for id in SoundId::ALL {
        let samples = wave(id);
        assert_eq!(samples[0], [0, 0], "{id:?}");
        assert_eq!(samples[samples.len() - 1], [0, 0], "{id:?}");
        let peak = samples
            .iter()
            .flat_map(|frame| frame.iter())
            .map(|&x| x.unsigned_abs())
            .max()
            .unwrap();
        assert!((5_000..16_384).contains(&peak), "{id:?} peak {peak}");
        assert!(rms(&samples) > 1_000.0, "{id:?} must be audible");
        assert!(
            side_rms(&samples) > 90.0,
            "{id:?} unexpectedly collapsed to mono"
        );
        assert!(
            samples[1].iter().all(|x| x.unsigned_abs() < 20),
            "{id:?} entry step"
        );
        assert!(
            samples[samples.len() - 2]
                .iter()
                .all(|x| x.unsigned_abs() < 20),
            "{id:?} exit step"
        );
    }
}

#[test]
fn pulse_is_eight_regular_120_bpm_hits_with_silent_seam_and_offbeat_texture() {
    let samples = wave(SoundId::PulseLoop);
    assert_eq!(samples.len(), 8 * 24_000);
    for (i, beat) in samples.chunks_exact(24_000).enumerate() {
        assert!(rms(&beat[0..4_000]) > 4_000.0, "missing 120 BPM attack {i}");
        assert!(
            rms(&beat[12_000..14_000]) > 200.0,
            "missing offbeat hat {i}"
        );
        assert!(
            beat[22_000..].iter().all(|&p| p == [0, 0]),
            "unexpected tail at beat {i}"
        );
    }
    assert!(samples[samples.len() - 2_000..]
        .iter()
        .all(|&p| p == [0, 0]));
    assert_eq!(
        samples.last(),
        samples.first(),
        "click-free repeat boundary"
    );
}

#[test]
fn chime_decays_but_riser_brightens_and_builds_before_its_tail() {
    let bell = wave(SoundId::Signal);
    let air = wave(SoundId::AirRise);
    let quarters = |s: &[Frame]| {
        let q = s.len() / 4;
        [
            rms(&s[..q]),
            rms(&s[q..q * 2]),
            rms(&s[q * 2..q * 3]),
            rms(&s[q * 3..]),
        ]
    };
    let bell_rms = quarters(&bell);
    let air_rms = quarters(&air);
    assert!(bell_rms.windows(2).all(|p| p[0] > p[1]));
    assert!(air_rms.windows(2).all(|p| p[0] < p[1]));
    assert!(bell_rms[0] > 15.0 * bell_rms[3]);
    assert!(air_rms[3] > 20.0 * air_rms[0]);
    assert!(relative_roughness(&air[64_800..]) > 5.0 * relative_roughness(&air[..21_600]));
    assert!(relative_roughness(&bell[..9_000]) < 0.15);
}
