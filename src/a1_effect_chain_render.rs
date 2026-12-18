//! One private 48 kHz stereo F32 stage for an active Bell EQ → compressor
//! chain. A single checked PCM16 source trim enters the two processors in
//! order. The composer still owns the clip gain, placement and mix.

use crate::{
    a1_bell_eq::{A1BellEq, MAX_A1_BELL_SAMPLES},
    a1_bell_render::{A1PcmEffect, A1PcmPreparation, A1PcmPrepared},
    a1_compressor::{A1Compressor, MAX_A1_COMPRESSOR_SAMPLES},
    a1_effect_chain::BellThenCompressorStereo,
    media::MediaTools,
};
use anyhow::{ensure, Result};
use std::{path::Path, sync::atomic::AtomicBool};

/// Seals the completed private WAV and its held, read-only original.
#[derive(Debug)]
pub struct A1EffectChainPrepared(A1PcmPrepared);

impl A1EffectChainPrepared {
    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// Physical stereo pairs in the exclusive source interval [IN, OUT).
    pub fn samples(&self) -> u64 {
        self.0.samples()
    }

    /// Recheck both live files without rereading PCM. The compositor calls
    /// this before using the stage and again before publishing the output.
    pub fn revalidate(&self) -> Result<()> {
        self.0.revalidate()
    }
}

/// Prepare both active effects in one pass over the original PCM. Both
/// processors start with zero state at IN; no preroll or tail is written.
/// The destination is an absent name inside the caller's private directory.
/// Inactive effects must use the existing single-stage or dry path instead.
#[allow(clippy::too_many_arguments)]
pub fn prepare_a1_effect_chain_audio(
    tools: &MediaTools,
    path: &Path,
    in_sample: u64,
    out_sample: u64,
    bell: &A1BellEq,
    compressor: &A1Compressor,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<A1EffectChainPrepared> {
    let stage = A1PcmPreparation::new(A1PcmEffect::BellThenCompressor, cancel)?;
    bell.validate()?;
    compressor.validate()?;
    ensure!(
        bell.clip_id == compressor.clip_id && bell.visible_samples == compressor.visible_samples,
        "Bell EQ и компрессор A1 требуют один клип и один физический интервал"
    );
    let span = stage.check_span(
        in_sample..out_sample,
        bell.is_active() && compressor.is_active(),
        bell.visible_samples,
        MAX_A1_BELL_SAMPLES.min(MAX_A1_COMPRESSOR_SAMPLES),
    )?;
    stage
        .prepare(tools, path, span, destination, || {
            let mut chain = BellThenCompressorStereo::new(bell, compressor)?;
            Ok(move |pair| chain.process_pair(pair))
        })
        .map(A1EffectChainPrepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::command;
    use std::{f64::consts::TAU, fs};

    fn settings(visible_samples: u64) -> (A1BellEq, A1Compressor) {
        (
            A1BellEq {
                clip_id: 7,
                visible_samples,
                center_hz: 1200,
                q_milli: 1350,
                gain_cdb: 1200,
                enabled: true,
            },
            A1Compressor {
                clip_id: 7,
                visible_samples,
                threshold_cdb: -1800,
                ratio_milli: 4000,
                attack_ms: 10,
                release_ms: 100,
                enabled: true,
            },
        )
    }

    fn wave(path: &Path, pcm: &[[i16; 2]]) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.extend_from_slice(&[16, 0, 0, 0, 1, 0, 2, 0]);
        bytes.extend_from_slice(&48_000u32.to_le_bytes());
        bytes.extend_from_slice(&192_000u32.to_le_bytes());
        bytes.extend_from_slice(&[4, 0, 16, 0]);
        bytes.extend_from_slice(b"JUNK\x03\0\0\0abc\0data");
        bytes.extend_from_slice(&(pcm.len() as u32 * 4).to_le_bytes());
        for pair in pcm {
            for word in pair {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
        }
        let len = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        fs::write(path, &bytes).unwrap();
        bytes
    }

    // Direct form I from the difference equation. Own x/y histories instead
    // of the actual engine's transposed direct form II accumulators.
    #[derive(Default)]
    struct BellOracle {
        x1: [f64; 2],
        x2: [f64; 2],
        y1: [f64; 2],
        y2: [f64; 2],
    }

    impl BellOracle {
        fn take(&mut self, pair: [f32; 2]) -> [f32; 2] {
            let w = TAU * 1200.0 / 48_000.0;
            let a = 10f64.powf(12.0 / 40.0);
            let alpha = w.sin() / 2.70;
            let m = -2.0 * w.cos();
            let mut result = [0f32; 2];
            for ch in 0..2 {
                let x = f64::from(pair[ch]);
                let y = ((1.0 + alpha * a) * x + m * self.x1[ch] + (1.0 - alpha * a) * self.x2[ch]
                    - m * self.y1[ch]
                    - (1.0 - alpha / a) * self.y2[ch])
                    / (1.0 + alpha / a);
                self.x2[ch] = self.x1[ch];
                self.y2[ch] = self.y1[ch];
                self.x1[ch] = x;
                self.y1[ch] = y;
                result[ch] = y as f32;
            }
            result
        }
    }

    fn dynamics(pair: [f32; 2], state: &mut f64) -> [f32; 2] {
        let peak = f64::from(pair[0].abs().max(pair[1].abs()));
        let target = if peak == 0.0 {
            0.0
        } else {
            (20.0 * peak.log10() + 18.0).max(0.0) * 0.75
        };
        let tau = if target > *state { 480.0 } else { 4800.0 };
        *state = target + (*state - target) * (-1.0f64 / tau).exp();
        let gain = 10f64.powf(-*state * 0.05);
        pair.map(|x| (f64::from(x) * gain) as f32)
    }

    #[test]
    fn actual_stage_is_ordered_quantized_and_exactly_trimmed() {
        let tools = MediaTools::discover().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Исходник.wav");
        let out = tmp.path().join("stage.wav");
        let first = 137;
        let count = 16321;
        let mut pcm = vec![[32767i16, -32768i16]; first];
        for i in 0..count {
            let t = i as f64;
            let l = (TAU * t / 40.0).sin();
            let r = (TAU * t / 41.0 + 0.4).sin();
            let (l, r) = match i {
                0..=3800 => (0.54 * l, 0.16 * r - 0.10),
                3801..=5800 => (-0.015, 0.021),
                5801..=11800 => (0.13 * l - 0.09, 0.55 * r),
                _ => (0.0, 0.0),
            };
            pcm.push([(l * 32768.0) as i16, (r * 32768.0) as i16]);
        }
        pcm.extend([[32767, -32768]; 3]); // no sample at OUT may enter
        let frozen = wave(&path, &pcm);
        let (bell, comp) = settings(count as u64);
        let cancel = AtomicBool::new(false);
        let prepared = prepare_a1_effect_chain_audio(
            &tools,
            &path,
            first as u64,
            (first + count) as u64,
            &bell,
            &comp,
            &out,
            &cancel,
        )
        .unwrap();
        assert_eq!(prepared.samples(), count as u64);
        assert_eq!(prepared.path(), out);
        let wav = fs::read(prepared.path()).unwrap();
        assert_eq!(wav.len(), 58 + count * 8);
        assert_eq!(&wav[20..24], &[3, 0, 2, 0]);
        assert_eq!(&wav[24..28], &48000u32.to_le_bytes());
        assert_eq!(&wav[46..50], &(count as u32).to_le_bytes());
        let real = command(tools.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(prepared.path())
            .args([
                "-map",
                "0:a:0",
                "-c:a",
                "pcm_f32le",
                "-f",
                "f32le",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(real.status.success(), "{:?}", real.stderr);
        assert_eq!(real.stdout, wav[58..]);

        let mut direct = BellOracle::default();
        let mut reversed = BellOracle::default();
        let (mut d, mut d_reversed) = (0.0, 0.0);
        let (mut max_error, mut wrong_count, mut wrong_max) = (0f32, 0, 0f32);
        for (position, pair) in pcm[first..first + count].iter().enumerate() {
            let input = pair.map(|word| f32::from(word) / 32768.0);
            let expect = dynamics(direct.take(input), &mut d);
            let wrong = reversed.take(dynamics(input, &mut d_reversed));
            for ch in 0..2 {
                let n = position * 8 + ch * 4;
                let actual = f32::from_le_bytes(real.stdout[n..n + 4].try_into().unwrap());
                max_error = max_error.max((actual - expect[ch]).abs());
                let reversed_error = (actual - wrong[ch]).abs();
                wrong_max = wrong_max.max(reversed_error);
                wrong_count += u32::from(reversed_error > 0.02);
            }
        }
        assert!(max_error <= 1.2e-7, "{max_error}");
        assert!(
            wrong_count >= 3000 && wrong_max >= 0.12,
            "{wrong_count}, {wrong_max}"
        );
        eprintln!(
            "{} stereo F32 pairs matched independent DF-I+gain, max err {max_error}; wrong order differed >.02 on {wrong_count} values, max {wrong_max}",
            count
        );
        assert_eq!(fs::read(&path).unwrap(), frozen);
        prepared.revalidate().unwrap();
        drop(prepared);
        assert!(!out.exists());
    }

    #[test]
    fn physical_stale_and_occupied_stage_are_refused_and_dry_never_stages() {
        let tools = MediaTools::discover().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("original.wav");
        let out = tmp.path().join("stage.wav");
        let saved = tmp.path().join("saved.wav");
        let kept = tmp.path().join("kept-stage.wav");
        let short = tmp.path().join("short.wav");
        let cancel = AtomicBool::new(false);
        let stopped = AtomicBool::new(true);
        let frozen = wave(&path, &[[16834, -12601]; 64]);
        fs::write(&short, &frozen[..frozen.len() - 1]).unwrap();
        let (bell, comp) = settings(48);
        let prepare = |wav: &Path, finish, stop, b: &A1BellEq, c: &A1Compressor| {
            prepare_a1_effect_chain_audio(&tools, wav, 11, finish, b, c, &out, stop)
        };
        assert!(prepare(&path, 59, &stopped, &bell, &comp).is_err());
        assert!(prepare(&short, 59, &cancel, &bell, &comp).is_err());
        assert!(prepare(&path, 67, &cancel, &settings(56).0, &settings(56).1).is_err());
        assert!(prepare(
            &path,
            59,
            &cancel,
            &A1BellEq {
                gain_cdb: 0,
                ..bell
            },
            &comp
        )
        .is_err());
        assert!(prepare(
            &path,
            59,
            &cancel,
            &bell,
            &A1Compressor {
                ratio_milli: 1000,
                ..comp
            }
        )
        .is_err());
        assert!(prepare(
            &path,
            59,
            &cancel,
            &bell,
            &A1Compressor { clip_id: 8, ..comp }
        )
        .is_err());
        assert!(prepare(
            &path,
            59,
            &cancel,
            &bell,
            &A1Compressor {
                visible_samples: 47,
                ..comp
            }
        )
        .is_err());
        assert!(!out.exists());
        fs::write(&out, b"keep this").unwrap();
        assert!(prepare(&path, 59, &cancel, &bell, &comp).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"keep this");
        fs::remove_file(&out).unwrap();

        let stage = prepare(&path, 59, &cancel, &bell, &comp).unwrap();
        fs::rename(&out, &kept).unwrap();
        fs::copy(&kept, &out).unwrap();
        assert!(stage.revalidate().is_err());
        drop(stage);
        assert_eq!(fs::read(&out).unwrap(), fs::read(&kept).unwrap());
        fs::remove_file(&out).unwrap();

        let stage = prepare(&path, 59, &cancel, &bell, &comp).unwrap();
        fs::rename(&path, &saved).unwrap();
        fs::copy(&saved, &path).unwrap();
        assert!(stage.revalidate().is_err());
        drop(stage);
        assert!(!out.exists());
        assert_eq!(fs::read(&path).unwrap(), frozen);
        assert_eq!(fs::read(&saved).unwrap(), frozen);
    }
}
