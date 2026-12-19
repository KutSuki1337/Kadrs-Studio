//! Independent original integer PCM score for the exact silent-gap veto.
//! Corpus SHA and per-case bytes were fixed before analyzer execution.

// Compiled as an ordinary module (without cfg(test)) by the separate pinned
// #17 runner. Candidate-only diagnostics below never enter that witness.
#[allow(dead_code)]
pub(crate) mod corpus {
    pub const RATE: usize = 48_000;
    const SEED: u32 = 0x5ab1_c066;
    const IRREGULAR: &[usize] = &[
        117, 369, 971, 1288, 2213, 2508, 2633, 3481, 3947, 4819, 5134, 5371, 5659, 6428, 7117,
        7657, 8509, 8785, 9468, 10071, 10590, 10713, 11747, 11895, 12634, 13226, 13875, 14907,
    ];
    const JITTER: [isize; 10] = [-312, 217, 0, 179, -221, 288, -161, 0, 108, -134];

    #[derive(Copy, Clone, PartialEq, Eq, Debug)]
    enum Bed {
        None,
        Lsb1,
        Lsb2,
        Right,
        Fade,
        Brief,
        Noise,
        Irregular,
        Silent,
    }

    #[derive(Copy, Clone, Debug)]
    pub struct Score {
        pub id: &'static str,
        pub bpm: usize,
        pub beats: usize,
        pub phase: usize,
        pub missing: &'static [usize],
        bed: Bed,
        ornaments: bool,
        pub pcm_sha: &'static str,
    }

    pub const SCORES: &[Score] = &[
        // Manifest generated outside the software under test before the run.
        Score {
            id: "black90",
            bpm: 90,
            beats: 20,
            phase: 12703,
            missing: &[8, 9],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "698b604bdd9c7cb50e1f2f4953700c12c7fd3e80e0c876b33550050a16560f2a",
        },
        Score {
            id: "black96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[9, 10],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "c9cb4f267a94ba5a9b7e58d3a10fa5e48d5a4d8fe682313555900c8c47729e97",
        },
        Score {
            id: "black120",
            bpm: 120,
            beats: 25,
            phase: 7139,
            missing: &[10, 11],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "c37e7a33b2d7c71429b7ec4e6ec63487e45a4089b0f4256ebbbe9ec7b975d42f",
        },
        Score {
            id: "earliest120",
            bpm: 120,
            beats: 27,
            phase: 10547,
            missing: &[7, 8, 17, 18],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "fa6041c4367da6899c836ad0d7bfc887d65890873aea8472ea915d0cb7d86613",
        },
        Score {
            id: "quiet_limit96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[9, 10],
            bed: Bed::Lsb1,
            ornaments: false,
            pcm_sha: "2761ae1e3f5e98c3e2a555de88192f0cf1b5642cddbcc032c29b22e0e2b00de0",
        },
        Score {
            id: "quiet_above96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[9, 10],
            bed: Bed::Lsb2,
            ornaments: false,
            pcm_sha: "d0f70788a1ab8357c40fd828c3116c965eea75e6ae7965ec5fbdb92835aac8ae",
        },
        Score {
            id: "right_bed96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[9, 10],
            bed: Bed::Right,
            ornaments: false,
            pcm_sha: "456b79bd18c1725054c26aec207cabf19599f8e223c4972947eb4debd60b6fe0",
        },
        Score {
            id: "fade96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[9, 10],
            bed: Bed::Fade,
            ornaments: false,
            pcm_sha: "9cb2bcf67a2a9631a79f6e344c824fca97ff186edc58b00ce734d166a7b22945",
        },
        Score {
            id: "short_breath96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[9, 10],
            bed: Bed::Brief,
            ornaments: false,
            pcm_sha: "b728111e64f75645f933f396ebbcaf0c7262e2b9c31104eec351343f7ab1410f",
        },
        Score {
            id: "skip_one120",
            bpm: 120,
            beats: 25,
            phase: 7139,
            missing: &[10],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "3cff37445362515fba8ef0062ece028ade0113a411332656936342b6c0d24615",
        },
        Score {
            id: "steady90",
            bpm: 90,
            beats: 20,
            phase: 12703,
            missing: &[],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "7dc1afd7af464c7ee4cf3425429ff77610dae22ceaaac52ccd6c33ab91105cc7",
        },
        Score {
            id: "steady96",
            bpm: 96,
            beats: 22,
            phase: 9381,
            missing: &[],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "99c9e8ead7b6e2526d86d30a83df94cae2a3058d5e6e17b353aad2f89024f57d",
        },
        Score {
            id: "steady120",
            bpm: 120,
            beats: 25,
            phase: 7139,
            missing: &[],
            bed: Bed::None,
            ornaments: false,
            pcm_sha: "82ddf7587fe595b386e75a79a2d4e893d1e43fc43794700e816e2ffe03758a6d",
        },
        Score {
            id: "noisy_offbeat96",
            bpm: 96,
            beats: 22,
            phase: 9781,
            missing: &[],
            bed: Bed::Noise,
            ornaments: true,
            pcm_sha: "491b43087252edcf016aba14c8933027f6b5903f38bb1cc3e79024375189a69e",
        },
        Score {
            id: "irregular",
            bpm: 0,
            beats: 0,
            phase: 0,
            missing: &[],
            bed: Bed::Irregular,
            ornaments: false,
            pcm_sha: "087d1b10e0eb54314aa2c358391b86aa427b0615b87b9127b616594fad4b4829",
        },
        Score {
            id: "silent",
            bpm: 0,
            beats: 0,
            phase: 0,
            missing: &[],
            bed: Bed::Silent,
            ornaments: false,
            pcm_sha: "1b97524801d8c93d65973ee64c84ce13cf8ab979672b2666f225f8591f02a5b3",
        },
    ];

    impl Score {
        pub fn period(self) -> usize {
            if self.bpm == 0 {
                0
            } else {
                RATE * 60 / self.bpm
            }
        }

        pub fn at(self, ordinal: usize) -> usize {
            self.phase + self.period() * ordinal
        }

        pub fn authored(self, ordinal: usize) -> usize {
            if self.ornaments {
                self.at(ordinal)
                    .checked_add_signed(JITTER[ordinal % JITTER.len()])
                    .unwrap()
            } else {
                self.at(ordinal)
            }
        }

        pub fn samples(self) -> usize {
            if self.period() != 0 {
                (self.at(self.beats - 1) + 2 * self.period() / 3).div_ceil(48) * 48
            } else {
                15 * RATE
            }
        }

        pub fn raw(self) -> Vec<[i16; 2]> {
            let n = self.samples();
            let mut raw = vec![[0_i16; 2]; n];
            if !matches!(self.bed, Bed::None | Bed::Irregular | Bed::Silent) {
                for (i, sample) in raw.iter_mut().enumerate() {
                    *sample = self.bed_at(i);
                }
            }
            if self.period() != 0 {
                for beat in 0..self.beats {
                    if !self.missing.contains(&beat) {
                        strike(&mut raw, self.authored(beat), beat, false);
                    }
                    if self.ornaments && beat % 3 != 1 {
                        strike(
                            &mut raw,
                            self.at(beat) + self.period() / 2 + 211 - 8 * beat,
                            beat,
                            true,
                        );
                    }
                }
            } else if self.bed == Bed::Irregular {
                for (i, &ms) in IRREGULAR.iter().enumerate() {
                    strike(&mut raw, ms * 48, i, false);
                }
            }
            raw
        }

        fn bed_at(self, n: usize) -> [i16; 2] {
            let sign = if n / 192 % 2 == 0 { 1 } else { -1 };
            match self.bed {
                Bed::Lsb1 => [sign, -sign],
                Bed::Lsb2 => [2 * sign, -2 * sign],
                Bed::Right => [0, 32 * sign],
                Bed::Fade => {
                    let period = self.period();
                    let center = self.at(self.missing[0]) + period / 2;
                    let level =
                        (2 + 158 * n.abs_diff(center).min(3 * period) / (3 * period)) as i16;
                    [level * sign, -level * sign]
                }
                Bed::Brief => {
                    let start = self.at(self.missing[0]) - self.period() / 8;
                    if (start..start + 33).contains(&n) {
                        [9 * sign, -9 * sign]
                    } else {
                        [0, 0]
                    }
                }
                Bed::Noise => {
                    let h = noise(SEED ^ (n as u32).wrapping_mul(0x85eb_ca6b));
                    let a = (h & 15) as i16 - 7;
                    [a, (-a * 3) / 4]
                }
                _ => [0, 0],
            }
        }
    }

    pub fn score(id: &str) -> Score {
        *SCORES.iter().find(|score| score.id == id).unwrap()
    }

    fn noise(mut r: u32) -> u32 {
        r ^= r << 13;
        r ^= r >> 17;
        r ^ (r << 5)
    }

    fn triangle(i: usize, period: usize) -> i64 {
        32_767 - ((period / 2).abs_diff(i % period) * 131_068 / period) as i64
    }

    fn strike(raw: &mut [[i16; 2]], start: usize, ordinal: usize, hat: bool) {
        let size = if hat { 1_536 } else { 4_704 };
        let amp = if hat {
            4_096
        } else {
            25_344 - (ordinal % 3) as i64 * 1_152
        };
        let mut rand = SEED
            ^ (ordinal as u32).wrapping_mul(0x9e37_79b9)
            ^ if hat { 0x4ab4_31c9 } else { 0x8359_0273 };
        for (i, frame) in raw[start..].iter_mut().take(size).enumerate() {
            rand = noise(rand);
            let upper = i64::from(rand & 65_535) - 32_768;
            let wave = if hat {
                (3 * upper + triangle(i, 28)) / 4
            } else {
                (4 * triangle(i, 408 + ordinal % 3 * 48) + 2 * upper + triangle(i, 92)) / 7
            };
            let left = (size - i) as i64;
            let size = size as i64;
            let s = wave * amp * i.min(48) as i64 * left * left / (32_768 * 48 * size * size);
            let (l, r) = if ordinal % 2 == 0 {
                (231, 202)
            } else {
                (197, 226)
            };
            frame[0] += (s * l / 256) as i16;
            frame[1] += (s * r / 256) as i16;
        }
    }

    pub fn pcm(raw: &[[i16; 2]]) -> Vec<[f32; 2]> {
        raw.iter()
            .map(|s| s.map(|x| f32::from(x) / 32768.0))
            .collect()
    }

    pub fn hash_pcm(raw: &[[i16; 2]]) -> String {
        use kadrs::catalog_assets::Sha256;
        let mut hash = Sha256::new();
        let mut buf = [0; 4096];
        for frames in raw.chunks(1024) {
            for (p, bytes) in frames.iter().zip(buf.chunks_exact_mut(4)) {
                bytes[..2].copy_from_slice(&p[0].to_le_bytes());
                bytes[2..].copy_from_slice(&p[1].to_le_bytes());
            }
            hash.update(&buf[..frames.len() * 4]);
        }
        hash.finish_hex()
    }
}

#[cfg(test)]
mod assertions {
    use super::corpus::{self, score, SCORES};
    use anyhow::Result;
    use kadrs::{
        catalog_assets::Sha256,
        rhythm::{analyze_rhythm, RhythmAnalysis, RhythmGrid},
    };
    use std::sync::atomic::AtomicBool;

    // The pinned old observation uses the same x86_64 GNU/Linux Rust/libm
    // backend as the independent differential. The source and score are
    // bit-defined everywhere, but fit math need not be bit-defined across OSes.
    pub(super) const EXACT_LEGACY_BITS: bool = cfg!(all(
        target_arch = "x86_64",
        target_os = "linux",
        target_env = "gnu"
    ));

    struct Legacy {
        id: &'static str,
        onset_count: usize,
        onset_sha: &'static str,
        // Signature covers exact BPM, period, confidence, phase and all grid samples.
        grid_sha: Option<&'static str>,
        rejected_pair: Option<[u64; 2]>,
    }

    // Measured via the exact #17 rlib after sealing every PCM hash, before
    // running #18: roster SHA a635d859556d7fc77146e457efad085e9eb87ac2ccbaf2e3bb3c9e307e79a64e.
    const LEGACY: &[Legacy] = &[
        Legacy {
            id: "black90",
            onset_count: 18,
            onset_sha: "a18799c12634193b159bd96663b049cecc372ff4922c34d3320c615c38e7c527",
            grid_sha: Some("754e91132981a33d68529f07bc7ad75c6caee99ff2fe79da4507662a20f62c17"),
            rejected_pair: Some([268714, 300714]),
        },
        Legacy {
            id: "black96",
            onset_count: 20,
            onset_sha: "6499b9769e5c8eb7da18d4e1099511299d2b812f339fe9ebf17b0ca519819cd6",
            grid_sha: Some("77b5ea5788716e9301df51f16d112513ef7992bb3fbd1dc4f24d55e712205c86"),
            rejected_pair: Some([279388, 309388]),
        },
        Legacy {
            id: "black120",
            onset_count: 23,
            onset_sha: "873a75064a9f3f2e4b8a7373a9dbf5ed43cdb8fb83ebe03d6e8cda3043a7597d",
            grid_sha: Some("462bab4ac452320bb5cc6f6423925dc2bf18e9474d71d8ec870e8d90f59da476"),
            rejected_pair: Some([247144, 271144]),
        },
        Legacy {
            id: "earliest120",
            onset_count: 23,
            onset_sha: "acd05ab843adbfcebf6a6e0cfbf85cf24b2642dae3212d6ee55ced7b0d03a5bc",
            grid_sha: Some("b0c1960a3c56b90e5de4d9ab2dd428967f8434b2798e40172919612ef9ccfe0c"),
            rejected_pair: Some([178560, 202560]),
        },
        Legacy {
            id: "quiet_limit96",
            onset_count: 20,
            onset_sha: "11be2d38f062b7fbb1a31e9843c9f7a524673104243cf4f0fee5ceb85ada50a0",
            grid_sha: Some("4cfe360002798541c4d015978fe30a40dd4306a5bcb34c678d3f7057ee01034e"),
            rejected_pair: Some([279388, 309388]),
        },
        Legacy {
            id: "quiet_above96",
            onset_count: 20,
            onset_sha: "45c1a77fa90b3cf42588a15926c695b351bc4a9477b5afd737a33776044a80f6",
            grid_sha: Some("c1ff2a6ad90729b65f5213f3387309627c4f8cb68cf5b27d5296f6c336190a2c"),
            rejected_pair: None,
        },
        Legacy {
            id: "right_bed96",
            onset_count: 20,
            onset_sha: "fa0bd2ab1f0b47fc03a6f52a0be6498d80f36bc826ccada423fd778fccea27e4",
            grid_sha: Some("f02f9980abf2487daa451af43587d427e1a7df69b9d8dd0bf729a0f6a97153f4"),
            rejected_pair: None,
        },
        Legacy {
            id: "fade96",
            onset_count: 20,
            onset_sha: "d0919f75e68a73b71c81e7e7a16fd4047a34621daa4c22ce49513c446d4d64ad",
            grid_sha: Some("7d8e929d3d59aa755cde9455ee05693a898062e67a396a4f6b8aadf4a6314139"),
            rejected_pair: None,
        },
        Legacy {
            id: "short_breath96",
            onset_count: 20,
            onset_sha: "6499b9769e5c8eb7da18d4e1099511299d2b812f339fe9ebf17b0ca519819cd6",
            grid_sha: Some("77b5ea5788716e9301df51f16d112513ef7992bb3fbd1dc4f24d55e712205c86"),
            rejected_pair: None,
        },
        Legacy {
            id: "skip_one120",
            onset_count: 24,
            onset_sha: "b4f015cec4524ccf5fd0a9152222794102adfaf44bf360c32eef2abe78c96b85",
            grid_sha: Some("eab72b07523dab7d7862c99a5b5a4e9c542a92f982fe89bd8caa9e335b18ff1e"),
            rejected_pair: None,
        },
        Legacy {
            id: "steady90",
            onset_count: 20,
            onset_sha: "2180d4768fa8dae26b1ea5f4c7dbd2ffce51dc7582f00fdb0ecf4eb5a165afc0",
            grid_sha: Some("77acf70fc814b178e395c41b035d88bdc965c97d410992e0e11244bfcc96a0e6"),
            rejected_pair: None,
        },
        Legacy {
            id: "steady96",
            onset_count: 22,
            onset_sha: "1a8be0d379b3b10e63e37c5621aea16de7079f766840d1013d64f1fbae4e71f9",
            grid_sha: Some("567241d4c42e4204a3fcfd1575339d40d35252881d650abe8b0045fdfe5a133a"),
            rejected_pair: None,
        },
        Legacy {
            id: "steady120",
            onset_count: 25,
            onset_sha: "6b54d04773b4198ca185c4080f29c5272b521300c1c0f4c268fed1593484c918",
            grid_sha: Some("b987f13622c35fe32fe1e69b02cb2eb7a681aa074a1fbe7c3f5ef600cbf4dfac"),
            rejected_pair: None,
        },
        Legacy {
            id: "noisy_offbeat96",
            onset_count: 37,
            onset_sha: "6c67c9548c70c412fdfe0098bf170b93bbee57bc50eb2c10728787f606657134",
            grid_sha: Some("788e6e115759d70e56018d7dc5b9db2eb77c8c9cb9ea448b242dddfba09d82c7"),
            rejected_pair: None,
        },
        Legacy {
            id: "irregular",
            onset_count: 28,
            onset_sha: "3b81b410f246d63dacc93cede888382ef4958fe078fcb1c5f2f9766555a98206",
            grid_sha: None,
            rejected_pair: None,
        },
        Legacy {
            id: "silent",
            onset_count: 0,
            onset_sha: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            grid_sha: None,
            rejected_pair: None,
        },
    ];

    fn hash_onsets(result: &RhythmAnalysis) -> String {
        let mut hash = Sha256::new();
        for onset in &result.onsets {
            hash.update(&onset.sample.to_le_bytes());
            hash.update(&onset.strength.to_bits().to_le_bytes());
        }
        hash.finish_hex()
    }

    fn hash_grid(grid: &RhythmGrid) -> String {
        let mut hash = Sha256::new();
        hash.update(&grid.bpm.to_bits().to_le_bytes());
        hash.update(&grid.period_samples.to_bits().to_le_bytes());
        hash.update(&grid.confidence.to_bits().to_le_bytes());
        hash.update(&grid.phase_sample.to_le_bytes());
        for beat in &grid.beats {
            hash.update(&beat.to_le_bytes());
        }
        hash.finish_hex()
    }

    #[test]
    fn blind_pcm_all_legacy_attacks_exact_and_only_bounded_quiet_pairs_vetoed() -> Result<()> {
        let stop = AtomicBool::new(false);
        assert_eq!(SCORES.len(), LEGACY.len());
        for (&score, old) in SCORES.iter().zip(LEGACY) {
            assert_eq!(score.id, old.id);
            let raw = score.raw();
            assert_eq!(
                corpus::hash_pcm(&raw),
                score.pcm_sha,
                "{} changed before analysis",
                score.id
            );
            let result = analyze_rhythm(&corpus::pcm(&raw), &stop)?;
            assert_eq!(
                result.onsets.len(),
                old.onset_count,
                "{} onset count",
                score.id
            );
            assert!(result.onsets.windows(2).all(|p| p[0].sample < p[1].sample));
            assert!(result
                .onsets
                .iter()
                .all(|onset| onset.sample < raw.len() as u64
                    && (0.0..=1.0).contains(&onset.strength)));
            if EXACT_LEGACY_BITS {
                assert_eq!(
                    hash_onsets(&result),
                    old.onset_sha,
                    "{} every old onset sample/salience bit",
                    score.id
                );
            }
            if let Some([a, b]) = old.rejected_pair {
                assert!(old.grid_sha.is_some(), "sealed #17 supplied a grid");
                assert!(
                    result.grid.is_none(),
                    "{} must not return any partial/authorable grid",
                    score.id
                );
                let diag = result
                    .silent_gap
                    .as_ref()
                    .unwrap_or_else(|| panic!("{} missing silent diagnostic", score.id));
                if EXACT_LEGACY_BITS {
                    assert_eq!(
                        [diag.first_missing_sample, diag.second_missing_sample],
                        [a, b],
                        "{} exact old rendered grid coordinates",
                        score.id
                    );
                }
                assert!(diag.first_missing_sample < diag.second_missing_sample);
                assert!(
                    diag.first_missing_sample
                        .abs_diff(score.at(score.missing[0]) as u64)
                        < 96
                );
                assert!(
                    diag.second_missing_sample
                        .abs_diff(score.at(score.missing[1]) as u64)
                        < 96
                );
                let [left, right] = [score.missing[0] - 1, score.missing[1] + 1];
                for ordinal in [left, right] {
                    let physical = score.authored(ordinal) as u64;
                    assert!(
                        result
                            .onsets
                            .iter()
                            .any(|q| q.sample.abs_diff(physical) < 720),
                        "{} attack missing at authored ordinal {ordinal}",
                        score.id
                    );
                }
                assert!(a.abs_diff(score.at(score.missing[0]) as u64) < 96);
                assert!(b.abs_diff(score.at(score.missing[1]) as u64) < 96);
                assert!(
                    !result
                        .onsets
                        .iter()
                        .any(|q| q.sample.abs_diff(a) < 1800 || q.sample.abs_diff(b) < 1800),
                    "{} these are unplayed positions",
                    score.id
                );
            } else {
                assert!(
                    result.silent_gap.is_none(),
                    "{} false quiet-break diagnostic",
                    score.id
                );
                assert_eq!(
                    result.grid.is_some(),
                    old.grid_sha.is_some(),
                    "{} legacy accepted/refused character",
                    score.id
                );
                if EXACT_LEGACY_BITS {
                    assert_eq!(
                        result.grid.as_ref().map(hash_grid).as_deref(),
                        old.grid_sha,
                        "{} old grid bits and all sample positions",
                        score.id
                    );
                }
                if let Some(grid) = &result.grid {
                    assert_eq!(
                        grid.beats.len(),
                        score.beats,
                        "{} no new or deleted beats",
                        score.id
                    );
                    assert!(
                        (grid.bpm - score.bpm as f64).abs() < 0.06,
                        "{} this clip's authored score",
                        score.id
                    );
                    for (n, &pos) in grid.beats.iter().enumerate() {
                        assert!(
                            pos.abs_diff(score.at(n) as u64) < 480,
                            "{} wrong score phase {n}",
                            score.id
                        );
                    }
                }
            }
            println!(
                "{}: authored BPM={}, beats={}, onsets={}, old_grid={}, veto={:?}",
                score.id,
                score.bpm,
                score.beats,
                old.onset_count,
                old.grid_sha.is_some(),
                result
                    .silent_gap
                    .as_ref()
                    .map(|g| [g.first_missing_sample, g.second_missing_sample])
            );
        }
        Ok(())
    }

    #[test]
    fn independent_quiet_interval_evidence_distinguishes_channel_threshold_and_fade_controls() {
        // Guard margins relative to hand-authored coordinates, widened by
        // 96 samples for the <96-sample observed grid/score displacement.
        // No fitted periods are used to generate or label this ground truth.
        let gap = |id| {
            let s = score(id);
            let start = s.at(s.missing[0]) - s.period() / 5 - 96;
            let end = s.at(s.missing[1]) + s.period() / 5 + 97;
            s.raw()[start..end].to_vec()
        };
        let quiet = |f: &[i16; 2]| f.iter().all(|v| v.unsigned_abs() <= 1);
        for id in ["black90", "black96", "black120", "earliest120"] {
            assert!(gap(id).iter().all(|f| f == &[0, 0]));
        }
        assert!(gap("quiet_limit96")
            .iter()
            .all(|f| f.iter().all(|v| v.unsigned_abs() == 1)));
        assert!(gap("quiet_above96")
            .iter()
            .all(|f| f.iter().all(|v| v.unsigned_abs() == 2)));
        assert!(gap("right_bed96")
            .iter()
            .all(|f| f[0] == 0 && f[1].unsigned_abs() == 32));
        let faded = gap("fade96");
        assert!(faded.iter().all(|f| !quiet(f)));
        assert_eq!(faded.iter().map(|f| f[0].unsigned_abs()).min(), Some(2));
        assert!(
            faded.first().unwrap()[0].unsigned_abs() > 25
                && faded.last().unwrap()[0].unsigned_abs() > 25
        );
        assert_eq!(
            gap("short_breath96").iter().filter(|f| !quiet(f)).count(),
            33
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod actual_media {
    use super::{
        assertions::EXACT_LEGACY_BITS,
        corpus::{self, score, Score},
    };
    use anyhow::Result;
    use kadrs::{
        autocut_grid::{analyze_audio_grid, confirm_project_markers},
        impact::ImpactPreset,
        impact_v2::{plan_impact_from_beats, ImpactBeatRequest, ImpactPresetFx},
        media::MediaTools,
        rhythm::{analyze_rhythm, BeatMarker},
        rhythm_decode::decode_rhythm_audio,
        timeline::{AudioClip, Timeline},
    };
    use std::{
        fs::File,
        io::{BufWriter, Write},
        path::Path,
        sync::atomic::AtomicBool,
    };

    // Deliberately non-aligned to the decoder's 200-ms input-seek grid.
    const MEDIA_IN: u64 = 2_537;
    const A1_TRIM: u64 = 1_493;
    const A1_START: u64 = 1_891;
    const SOURCE_TAIL: u64 = 373;
    const PICK: u64 = A1_START + MEDIA_IN - A1_TRIM;
    const AUDIO: u64 = 414;

    fn save_wave(path: &Path, selected: &[[i16; 2]]) -> Result<()> {
        let prefix = MEDIA_IN as usize * 48;
        let suffix = SOURCE_TAIL as usize * 48;
        let data = u32::try_from((prefix + selected.len() + suffix) * 4)?;
        let mut w = BufWriter::new(File::create(path)?);
        w.write_all(b"RIFF")?;
        w.write_all(&(36 + data).to_le_bytes())?;
        w.write_all(b"WAVEfmt ")?;
        w.write_all(&16_u32.to_le_bytes())?;
        w.write_all(&1_u16.to_le_bytes())?; // signed little-endian PCM
        w.write_all(&2_u16.to_le_bytes())?;
        w.write_all(&48_000_u32.to_le_bytes())?;
        w.write_all(&192_000_u32.to_le_bytes())?;
        w.write_all(&4_u16.to_le_bytes())?;
        w.write_all(&16_u16.to_le_bytes())?;
        w.write_all(b"data")?;
        w.write_all(&data.to_le_bytes())?;
        for i in 0..prefix + selected.len() + suffix {
            let s = if (prefix..prefix + selected.len()).contains(&i) {
                selected[i - prefix]
            } else if i < prefix {
                [301 + (i % 23) as i16, -601 - (i % 47) as i16]
            } else {
                [714 + (i % 59) as i16, 173 + (i % 17) as i16]
            };
            w.write_all(&s[0].to_le_bytes())?;
            w.write_all(&s[1].to_le_bytes())?;
        }
        w.flush()?;
        Ok(())
    }

    fn audio_cut(path: &Path, score: Score) -> Timeline {
        let mut cut = Timeline::default();
        cut.base.fps = 60;
        cut.audio.push(AudioClip {
            id: AUDIO,
            path: path.to_owned(),
            source_duration_ms: MEDIA_IN + score.samples() as u64 / 48 + SOURCE_TAIL,
            in_ms: A1_TRIM,
            out_ms: MEDIA_IN + score.samples() as u64 / 48 + 11,
            start_ms: A1_START,
            gain: 0.71, // analysis is original PCM, not project lane gain
            track: 0,
        });
        cut
    }

    #[test]
    fn real_pcm_trim_and_program_offset_do_not_turn_a_diagnosis_into_markers() -> Result<()> {
        let tools = MediaTools::discover()?;
        let stop = AtomicBool::new(false);
        let dir = tempfile::tempdir()?;
        for id in ["black96", "quiet_above96"] {
            let score = score(id);
            let raw = score.raw();
            let path = dir.path().join(format!("{id} exact trim.wav"));
            save_wave(&path, &raw)?;
            let len = raw.len() as u64 / 48;
            let decoded = decode_rhythm_audio(&tools, &path, MEDIA_IN, MEDIA_IN + len, &stop)?;
            assert_eq!(
                decoded,
                corpus::pcm(&raw),
                "{id} raw 48k stereo after nonzero seek"
            );
            let relative = analyze_rhythm(&decoded, &stop)?;
            let mut cut = audio_cut(&path, score);
            if id == "black96" {
                // Reviewed legacy project markers at independently authored
                // beats are still usable, even while the raw auto proposal is refused.
                let markers = (0..6)
                    .map(|i| BeatMarker {
                        id: 700 + i as u64,
                        sample: PICK * 48 + score.at(i) as u64,
                    })
                    .collect::<Vec<_>>();
                cut.set_beat_markers(markers.clone())?;
                let unchanged = serde_json::to_vec(&cut)?;
                let err =
                    analyze_audio_grid(&tools, &cut, AUDIO, PICK, PICK + len, &stop).unwrap_err();
                let message = format!("{err:#}").to_lowercase();
                assert!(
                    message.contains("silent")
                        || message.contains("silence")
                        || message.contains("тишин"),
                    "not the useful near-digital-silence refusal: {message}"
                );
                assert_eq!(serde_json::to_vec(&cut)?, unchanged);
                let gap = relative
                    .silent_gap
                    .expect("real decoded negative must diagnose the gap");
                if EXACT_LEGACY_BITS {
                    assert_eq!(
                        [gap.first_missing_sample, gap.second_missing_sample],
                        [279388, 309388]
                    );
                }
                assert!(gap.first_missing_sample.abs_diff(score.at(9) as u64) < 96);
                assert!(gap.second_missing_sample.abs_diff(score.at(10) as u64) < 96);
                let manual = confirm_project_markers(&cut, AUDIO, PICK, PICK + len)?;
                assert_eq!(manual.confidence, None);
                assert_eq!(
                    manual.samples,
                    markers.iter().map(|m| m.sample).collect::<Vec<_>>()
                );
                assert_eq!(cut.beat_markers, markers);
                continue;
            }
            let before = serde_json::to_vec(&cut)?;
            let proposal = analyze_audio_grid(&tools, &cut, AUDIO, PICK, PICK + len, &stop)?;
            let grid = relative
                .grid
                .expect("audible one-LSB-above-threshold control stays accepted");
            let expected = grid
                .beats
                .iter()
                .map(|sample| PICK * 48 + sample)
                .collect::<Vec<_>>();
            assert_eq!(proposal.samples, expected);
            assert_eq!(
                proposal.confidence.map(f32::to_bits),
                Some(grid.confidence.to_bits())
            );
            assert_eq!(serde_json::to_vec(&cut)?, before); // an analysis is not an edit
            assert!(plan_impact_from_beats(&cut, impact_request(len)).is_err());
            let confirmed = expected
                .iter()
                .enumerate()
                .map(|(i, &sample)| BeatMarker {
                    id: 800 + i as u64,
                    sample,
                })
                .collect::<Vec<_>>();
            cut.set_beat_markers(confirmed.clone())?; // explicit user-side confirmation
            let saved = serde_json::to_vec(&cut)?;
            let draft = plan_impact_from_beats(&cut, impact_request(len))?;
            let peaks = expected.iter().step_by(2).copied().collect::<Vec<_>>();
            assert_eq!(draft.picked_peaks, peaks);
            let copy = draft.preview_timeline(&cut)?;
            assert_eq!(serde_json::to_vec(&cut)?, saved);
            assert_eq!(copy.beat_markers, confirmed);
            assert_eq!(
                copy.impact_pulses
                    .iter()
                    .map(|p| p.peak_sample)
                    .collect::<Vec<_>>(),
                peaks
            );
            assert_eq!(draft.apply(&mut cut)?, peaks.len());
            assert_eq!(cut, copy);
        }
        Ok(())
    }

    fn impact_request(length_ms: u64) -> ImpactBeatRequest {
        ImpactBeatRequest {
            start_sample: PICK * 48,
            end_sample: (PICK + length_ms) * 48,
            stride: 2,
            preset: ImpactPresetFx {
                shape: ImpactPreset {
                    attack_samples: 480,
                    hold_samples: 480,
                    decay_samples: 960,
                    intensity: 0.65,
                    flash: 0.36,
                    duck: 0.0,
                },
                chroma: None,
            },
        }
    }
}
