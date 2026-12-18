//! Prepare one independent A1 compressor trim as an exact physical 48 kHz
//! stereo F32 WAV. This private stage is upstream of clip gain and placement;
//! the compositor decides whether to take the unchanged bypass path.

use crate::{
    a1_bell_render::{A1PcmEffect, A1PcmEffectSource, A1PcmPreparation, A1PcmPrepared},
    a1_compressor::{
        A1Compressor, CompressorStereo, A1_COMPRESSOR_SAMPLE_RATE, MAX_A1_COMPRESSOR_SAMPLES,
    },
    media::MediaTools,
};
use anyhow::Result;
use std::{path::Path, sync::atomic::AtomicBool};

// Both admitted processors share precisely the same physical WAV clock.
const _: () = assert!(A1_COMPRESSOR_SAMPLE_RATE == crate::a1_bell_eq::A1_BELL_SAMPLE_RATE);

/// Held, read-only original WAV witness; never included in project data.
#[derive(Debug)]
pub struct A1CompressorSourceWitness(A1PcmEffectSource);

impl A1CompressorSourceWitness {
    /// Physical count of stereo PCM pairs (exclusive valid OUT bound).
    pub fn samples(&self) -> u64 {
        self.0.samples()
    }

    pub fn revalidate(&self) -> Result<()> {
        self.0.revalidate()
    }
}

/// Admit only the same local, ordinary stereo PCM S16LE WAV that the
/// preparation can actually read from its RIFF data chunk.
pub fn prove_a1_compressor_source(
    tools: &MediaTools,
    path: &Path,
    cancel: &AtomicBool,
) -> Result<A1CompressorSourceWitness> {
    A1PcmEffectSource::prove(A1PcmEffect::Compressor, tools, path, cancel)
        .map(A1CompressorSourceWitness)
}

/// Owns the temporary stage and its live original. Closes/removes the stage
/// when dropped, without ever modifying the original or a substituted path.
#[derive(Debug)]
pub struct A1CompressorPrepared(A1PcmPrepared);

impl A1CompressorPrepared {
    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn samples(&self) -> u64 {
        self.0.samples()
    }

    /// Recheck both live original and temporary WAV without rereading audio.
    pub fn revalidate(&self) -> Result<()> {
        self.0.revalidate()
    }
}

/// Process exactly [IN, OUT) with fresh stereo-linked state at IN. No extra
/// samples enter and no tail is written. The caller supplies an absent name
/// inside its private staging directory and must bypass this for inactive DSP.
pub fn prepare_a1_compressor_audio(
    tools: &MediaTools,
    path: &Path,
    in_sample: u64,
    out_sample: u64,
    settings: &A1Compressor,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<A1CompressorPrepared> {
    let stage = A1PcmPreparation::new(A1PcmEffect::Compressor, cancel)?;
    settings.validate()?;
    let span = stage.check_span(
        in_sample..out_sample,
        settings.is_active(),
        settings.visible_samples,
        MAX_A1_COMPRESSOR_SAMPLES,
    )?;
    stage
        .prepare(tools, path, span, destination, || {
            let mut compressor = CompressorStereo::new(settings)?;
            Ok(move |pair| compressor.process_pair(pair))
        })
        .map(A1CompressorPrepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::command;
    use std::fs;

    fn compressor(visible_samples: u64) -> A1Compressor {
        A1Compressor {
            clip_id: 3,
            visible_samples,
            threshold_cdb: -1800,
            ratio_milli: 4000,
            attack_ms: 10,
            release_ms: 100,
            enabled: true,
        }
    }

    fn source_wav(path: &Path, pcm: &[[i16; 2]]) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.extend_from_slice(&[16, 0, 0, 0, 1, 0, 2, 0]);
        bytes.extend_from_slice(&48_000u32.to_le_bytes());
        bytes.extend_from_slice(&192_000u32.to_le_bytes());
        bytes.extend_from_slice(&[4, 0, 16, 0]);
        bytes.extend_from_slice(b"JUNK\x05\0\0\0abcde\0data"); // real data offset 58
        bytes.extend_from_slice(&(pcm.len() as u32 * 4).to_le_bytes());
        for stereo in pcm {
            for sample in stereo {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
        let riff = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&riff.to_le_bytes());
        fs::write(path, &bytes).unwrap();
        bytes
    }

    #[test]
    fn actual_pcm_nonzero_trim_attack_release_and_linked_channels() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("звук PCM.wav");
        let stage = root.path().join("stage.wav");
        let cancel = AtomicBool::new(false);
        // Known rectangular plateaux; sample signs vary but physical peak is
        // constant in each plateau. The dominant channel switches twice.
        let runs = [
            (4321, [29760i16, -6259]),
            (6001, [-2579, 2048]),
            (5205, [1728, -26400]),
            (600, [0, 0]),
        ];
        let first = 137;
        let mut pairs = vec![[32767, -32768]; first];
        for (n, base) in runs {
            pairs.extend((0..n).map(|i| if i % 2 == 0 { base } else { base.map(|v| -v) }));
        }
        let last = pairs.len();
        pairs.push([-32768, 32767]); // explicitly not mixed into the stage
        let original = source_wav(&source, &pairs);
        let settings = compressor((last - first) as u64);
        let witness = prove_a1_compressor_source(&tools, &source, &cancel).unwrap();
        assert_eq!(witness.samples(), pairs.len() as u64);
        witness.revalidate().unwrap();
        let prepared = prepare_a1_compressor_audio(
            &tools,
            &source,
            first as u64,
            last as u64,
            &settings,
            &stage,
            &cancel,
        )
        .unwrap();
        assert_eq!(prepared.samples(), (last - first) as u64);
        assert_eq!(prepared.path(), &stage);
        let tag = fs::read(&stage).unwrap();
        assert_eq!(tag.len(), 58 + (last - first) * 8);
        assert_eq!(&tag[20..24], &[3, 0, 2, 0]);
        assert_eq!(&tag[24..28], &48_000u32.to_le_bytes());
        assert_eq!(&tag[38..46], b"fact\x04\0\0\0");
        assert_eq!(&tag[46..50], &((last - first) as u32).to_le_bytes());
        let decoded = command(tools.ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&stage)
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
        assert!(decoded.status.success(), "{:?}", decoded.stderr);
        assert_eq!(decoded.stdout, tag[58..]);

        // Independent closed-form finite-duration exponential of each constant
        // target (no production coefficient/accumulator reused).
        let mut reduction = 0.0f64;
        let mut n = 0;
        for (len, anchor) in runs {
            let peak = f64::from(anchor[0].unsigned_abs().max(anchor[1].unsigned_abs())) / 32768.0;
            let want = if peak == 0.0 {
                0.0
            } else {
                (20.0 * peak.log10() + 18.0).max(0.0) * 0.75
            };
            let interval = if want > reduction { 480.0 } else { 4800.0 };
            for j in 0..len {
                let state = want + (reduction - want) * (-((j + 1) as f64) / interval).exp();
                let gain = 10f64.powf(-state / 20.0);
                for channel in 0..2 {
                    let position = (n + j) * 8 + channel * 4;
                    let observed = f32::from_le_bytes(
                        decoded.stdout[position..position + 4].try_into().unwrap(),
                    );
                    let expected =
                        (f64::from(pairs[first + n + j][channel]) / 32768.0 * gain) as f32;
                    assert!(
                        (observed - expected).abs() <= 6e-8,
                        "pair {}, channel {channel}: {observed:?} != {expected:?}",
                        n + j
                    );
                }
            }
            reduction = want + (reduction - want) * (-(len as f64) / interval).exp();
            n += len;
        }
        assert_eq!(n, last - first);
        assert_eq!(fs::read(&source).unwrap(), original);
        prepared.revalidate().unwrap();
        drop(prepared);
        assert!(!stage.exists());
    }

    #[test]
    fn proof_then_replaced_identity_no_clobber_and_invalid_extent_are_refused() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("old.wav");
        let stage = root.path().join("stage.wav");
        let saved = root.path().join("old-kept.wav");
        let kept = root.path().join("stage-kept.wav");
        let frozen = source_wav(&source, &[[1234, -1456]; 15]);
        let cancel = AtomicBool::new(false);
        let stopped = AtomicBool::new(true);
        let mut unity = compressor(15);
        unity.ratio_milli = 1000;
        let prepare = |end, settings: &A1Compressor, stop| {
            prepare_a1_compressor_audio(&tools, &source, 0, end, settings, &stage, stop)
        };
        assert!(prepare(15, &compressor(15), &stopped).is_err());
        assert!(prepare(16, &compressor(16), &cancel).is_err());
        assert!(prepare(15, &compressor(14), &cancel).is_err());
        assert!(prepare(15, &unity, &cancel).is_err());
        assert!(!stage.exists());
        fs::write(&stage, b"do not clobber").unwrap();
        assert!(prepare(15, &compressor(15), &cancel).is_err());
        assert_eq!(fs::read(&stage).unwrap(), b"do not clobber");
        fs::remove_file(&stage).unwrap();

        let proof = prove_a1_compressor_source(&tools, &source, &cancel).unwrap();
        let original_stage = prepare(15, &compressor(15), &cancel).unwrap();
        fs::rename(&stage, &kept).unwrap();
        fs::copy(&kept, &stage).unwrap();
        assert!(original_stage.revalidate().is_err());
        drop(original_stage);
        assert_eq!(fs::read(&stage).unwrap(), fs::read(&kept).unwrap());
        fs::remove_file(&stage).unwrap();
        let original_source = prepare(15, &compressor(15), &cancel).unwrap();
        fs::rename(&source, &saved).unwrap();
        fs::copy(&saved, &source).unwrap(); // same bytes, different inode
        assert!(proof.revalidate().is_err());
        assert!(original_source.revalidate().is_err());
        drop(original_source);
        assert!(!stage.exists());
        assert_eq!(fs::read(&source).unwrap(), frozen);
        assert_eq!(fs::read(&saved).unwrap(), frozen);

        let truncated = root.path().join("bad.wav");
        fs::write(&truncated, &frozen[..frozen.len() - 1]).unwrap();
        assert!(prove_a1_compressor_source(&tools, &truncated, &cancel).is_err());
        #[cfg(unix)]
        {
            let alias = root.path().join("aliased.wav");
            std::os::unix::fs::symlink(&source, &alias).unwrap();
            assert!(prove_a1_compressor_source(&tools, &alias, &cancel).is_err());
        }
    }
}
