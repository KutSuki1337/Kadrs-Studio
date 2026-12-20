//! Shared packet-level evidence for two narrow AAC-LC source paths.
//! All timestamps/durations here must already use the verified 1/48,000
//! time base. A valid window is only a prerequisite: the source verifier
//! separately checks the edit atom, stream headers and decoded PCM.

use crate::hfr_pitch_audio::{HFR_PITCH_SAMPLE_RATE, MAX_HFR_PITCH_SOURCE_SECONDS};
use anyhow::{ensure, Result};

pub const AAC_BLOCK_SAMPLES: u64 = 1024;
const SAMPLE_RATE: u64 = HFR_PITCH_SAMPLE_RATE as u64;
const MAX_LOGICAL_SAMPLES: u64 = SAMPLE_RATE * MAX_HFR_PITCH_SOURCE_SECONDS;
pub(crate) const MAX_BRANCH_AAC_LOGICAL_SAMPLES: u64 = SAMPLE_RATE * 6;
pub const MAX_AAC_SOURCE_PACKETS: usize =
    (1 + MAX_LOGICAL_SAMPLES.div_ceil(AAC_BLOCK_SAMPLES)) as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacPacket {
    pub pts: i64,
    pub dts: i64,
    pub duration: u32,
    pub bytes: u32,
    pub sha256: [u8; 32],
    pub skip: Option<AacSkip>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacSkip {
    pub leading: u32,
    pub discard: u32,
    pub reason_skip: u8,
    pub reason_discard: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacWindow {
    /// Exclusive end of the zero-origin presented signal for rendering.
    pub logical_samples: u64,
    /// Physical leading decoded samples not present in the edited stream.
    pub priming: u64,
    /// Actual AAC block coverage with the edit list, including the tail.
    pub presented_decoded_samples: u64,
    /// Actual block coverage ignoring the edit list, including priming.
    pub physical_decoded_samples: u64,
    /// Service tail after the logical end. Its contents need not be zero.
    pub padding: u64,
}

const EXPECTED_SKIP: AacSkip = AacSkip {
    leading: AAC_BLOCK_SAMPLES as u32,
    discard: 0,
    reason_skip: 0,
    reason_discard: 0,
};

/// Check packet correspondence in demux order, without allocating or
/// sorting. Each slice is a presentation of the *same* physical packets.
/// The source gate still needs to prove the decoded window directly;
/// packet durations describe the logical end, not a PCM trim.
pub fn prove_aac_packet_clock(
    logical_samples: u64,
    shown: &[AacPacket],
    raw: &[AacPacket],
) -> Result<AacWindow> {
    ensure!(
        (SAMPLE_RATE..=MAX_LOGICAL_SAMPLES).contains(&logical_samples)
            && logical_samples % SAMPLE_RATE == 0,
        "Звук AAC HFR требует 1–{MAX_HFR_PITCH_SOURCE_SECONDS} целых секунд при 48 кГц"
    );
    prove_validated_packet_clock(logical_samples, shown, raw)
}

/// The flat ordinary-CFR branch proof derives N from real video ordinals,
/// not a whole-second shadow. It retains the same single priming dialect.
pub(crate) fn prove_branch_aac_packet_clock(
    logical_samples: u64,
    shown: &[AacPacket],
    raw: &[AacPacket],
) -> Result<AacWindow> {
    ensure!(
        (1..=MAX_BRANCH_AAC_LOGICAL_SAMPLES).contains(&logical_samples),
        "Звук AAC для A/B ограничен шестью секундами исходника при 48 кГц"
    );
    prove_validated_packet_clock(logical_samples, shown, raw)
}

fn prove_validated_packet_clock(
    logical_samples: u64,
    shown: &[AacPacket],
    raw: &[AacPacket],
) -> Result<AacWindow> {
    let blocks = logical_samples.div_ceil(AAC_BLOCK_SAMPLES);
    let packet_count = (1 + blocks) as usize;
    ensure!(
        shown.len() == packet_count && raw.len() == packet_count,
        "AAC HFR: ожидалось {packet_count} физических пакетов в каждом окне, найдено {} и {}",
        shown.len(),
        raw.len()
    );

    // Positions below stay within at most 564 packets; compute the
    // expected timeline instead of summing any untrusted duration or
    // subtracting two potentially hostile signed timestamps.
    let last_duration = logical_samples - (blocks - 1) * AAC_BLOCK_SAMPLES;
    for (i, (shown, raw)) in shown.iter().zip(raw).enumerate() {
        let raw_pts = (i as i64) * (AAC_BLOCK_SAMPLES as i64);
        let shown_pts = raw_pts - AAC_BLOCK_SAMPLES as i64;
        ensure!(
            raw.pts == raw_pts
                && raw.dts == raw_pts
                && shown.pts == shown_pts
                && shown.dts == shown_pts,
            "AAC HFR: пакет {i} нарушает точную непрерывную шкалу PTS/DTS"
        );
        let duration = if i + 1 == packet_count {
            last_duration
        } else {
            AAC_BLOCK_SAMPLES
        } as u32;
        ensure!(
            raw.duration == duration && shown.duration == duration,
            "AAC HFR: пакет {i} имеет неверную длительность, ожидалось {duration}"
        );
        ensure!(
            raw.bytes != 0 && raw.bytes == shown.bytes && raw.sha256 == shown.sha256,
            "AAC HFR: физические данные пакета {i} различаются между окнами"
        );
        let expected_skip = (i == 0).then_some(EXPECTED_SKIP);
        ensure!(
            raw.skip.is_none() && shown.skip == expected_skip,
            "AAC HFR: пакет {i} имеет неподдерживаемые сведения о пропуске отсчётов"
        );
    }

    let presented_decoded_samples = blocks * AAC_BLOCK_SAMPLES;
    Ok(AacWindow {
        logical_samples,
        priming: AAC_BLOCK_SAMPLES,
        presented_decoded_samples,
        physical_decoded_samples: presented_decoded_samples + AAC_BLOCK_SAMPLES,
        padding: presented_decoded_samples - logical_samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_packets(seconds: u64) -> (Vec<AacPacket>, Vec<AacPacket>) {
        packets_for_samples(seconds * 48_000)
    }

    fn packets_for_samples(logical: u64) -> (Vec<AacPacket>, Vec<AacPacket>) {
        // Construct the test input as two packet windows from a logical
        // interval, not by calling any policy implementation helper.
        let mut raw = Vec::new();
        let mut pts = 0i64;
        let end = logical as i64 + 1_024;
        while pts < end {
            let mut sha256 = [0x39; 32];
            sha256[..8].copy_from_slice(&pts.to_be_bytes());
            let duration = ((pts + 1_024).min(end) - pts) as u32;
            raw.push(AacPacket {
                pts,
                dts: pts,
                duration,
                bytes: 337 + (pts % 143) as u32,
                sha256,
                skip: None,
            });
            pts += i64::from(duration);
        }
        let mut shown = raw
            .iter()
            .map(|p| AacPacket {
                pts: p.pts - 1_024,
                dts: p.dts - 1_024,
                ..*p
            })
            .collect::<Vec<_>>();
        shown[0].skip = Some(AacSkip {
            leading: 1_024,
            discard: 0,
            reason_skip: 0,
            reason_discard: 0,
        });
        (shown, raw)
    }

    #[test]
    fn independent_receipt_has_exact_distinct_clock_extents_for_every_source_second() -> Result<()>
    {
        // From 48000 = 46*1024 + 896, padding advances 128 samples
        // per whole second cyclically; when aligned it is zero.
        let pads = [128, 256, 384, 512, 640, 768, 896, 0, 128, 256, 384, 512];
        for (i, padding) in pads.into_iter().enumerate() {
            let seconds = (i + 1) as u64;
            let logical_samples = seconds * 48_000;
            let (shown, raw) = probe_packets(seconds);
            let window = prove_aac_packet_clock(logical_samples, &shown, &raw)?;
            let presented_decoded_samples = logical_samples + padding;
            assert_eq!(
                window,
                AacWindow {
                    logical_samples,
                    priming: 1_024,
                    presented_decoded_samples,
                    physical_decoded_samples: 1_024 + presented_decoded_samples,
                    padding,
                }
            );
            assert_eq!(
                (raw.last().unwrap().pts + i64::from(raw.last().unwrap().duration)) as u64,
                logical_samples + 1_024
            );
            assert_eq!(raw.last().unwrap().duration, 1_024 - padding as u32);
            assert_eq!(raw.len() as u64 * 1_024, window.physical_decoded_samples);
            if seconds == 12 {
                assert_eq!(raw.len(), MAX_AAC_SOURCE_PACKETS);
                assert_eq!(raw.len(), 564);
            }
        }
        Ok(())
    }

    #[test]
    fn ordinary_frame_extents_do_not_relax_legacy_hfr_or_infer_zero_from_padding() -> Result<()> {
        for (logical, padded, tail) in [
            (86_000, 86_016, 16),
            (87_200, 88_064, 864),
            (86_800, 87_040, 240),
            (288_000, 288_768, 768),
        ] {
            let (shown, raw) = packets_for_samples(logical);
            let proved = prove_branch_aac_packet_clock(logical, &shown, &raw)?;
            assert_eq!(
                proved,
                AacWindow {
                    logical_samples: logical,
                    priming: 1_024,
                    presented_decoded_samples: padded,
                    physical_decoded_samples: padded + 1_024,
                    padding: tail,
                }
            );
            assert_eq!(raw.last().unwrap().duration, 1_024 - tail as u32);
            if logical != 288_000 {
                assert!(prove_aac_packet_clock(logical, &shown, &raw).is_err());
            }
            // Rounded movie/edit ends are not inferred from the decoded tail.
            assert!(prove_branch_aac_packet_clock(logical - 1, &shown, &raw).is_err());
        }
        let (shown, raw) = packets_for_samples(288_001);
        assert!(prove_branch_aac_packet_clock(288_001, &shown, &raw).is_err());
        assert!(prove_branch_aac_packet_clock(0, &[], &[]).is_err());
        Ok(())
    }

    #[test]
    fn partial_stamps_and_excess_packets_refuse_without_recovery_or_trim() {
        let (shown, raw) = probe_packets(1);
        for invalid in [0, 1, 47_999, 48_001, 576_001, 624_000, u64::MAX] {
            assert!(prove_aac_packet_clock(invalid, &shown, &raw).is_err());
        }
        assert!(prove_aac_packet_clock(48_000, &[], &[]).is_err());
        assert!(prove_aac_packet_clock(48_000, &shown[1..], &raw).is_err());
        assert!(prove_aac_packet_clock(48_000, &shown, &raw[..raw.len() - 1]).is_err());
        let mut extra = shown.clone();
        extra.push(*extra.last().unwrap());
        assert!(prove_aac_packet_clock(48_000, &extra, &raw).is_err());
        let mut extra = raw.clone();
        extra.push(*extra.last().unwrap());
        assert!(prove_aac_packet_clock(48_000, &shown, &extra).is_err());
    }

    #[test]
    fn ambiguous_reordering_pts_dts_and_declared_tail_refuse_in_either_window() {
        let (shown, raw) = probe_packets(2);
        // Include tampering both windows identically or preserving total
        // duration: correspondence alone is not sufficient evidence.
        let mut x = shown.clone();
        let mut y = raw.clone();
        x.swap(20, 21);
        y.swap(20, 21);
        assert!(prove_aac_packet_clock(96_000, &x, &y).is_err());
        let last = raw.len() - 1;
        for index in [0, 1, last - 1, last] {
            let mut x = shown.clone();
            x[index].pts = i64::MIN;
            assert!(prove_aac_packet_clock(96_000, &x, &raw).is_err());
            let mut x = shown.clone();
            x[index].dts += 1;
            assert!(prove_aac_packet_clock(96_000, &x, &raw).is_err());
            let mut y = raw.clone();
            y[index].pts = i64::MAX;
            assert!(prove_aac_packet_clock(96_000, &shown, &y).is_err());
            let mut y = raw.clone();
            y[index].dts -= 1;
            assert!(prove_aac_packet_clock(96_000, &shown, &y).is_err());
        }

        let mut x = shown.clone();
        let mut y = raw.clone();
        x[1].duration -= 1;
        x[last].duration += 1;
        y[1].duration -= 1;
        y[last].duration += 1;
        assert!(prove_aac_packet_clock(96_000, &x, &y).is_err());
        for wrong_tail in [0, 767, 769, 1_024, 1_025, u32::MAX] {
            let mut x = shown.clone();
            let mut y = raw.clone();
            x[last].duration = wrong_tail;
            y[last].duration = wrong_tail;
            assert!(prove_aac_packet_clock(96_000, &x, &y).is_err());
        }
    }

    #[test]
    fn verifies_payload_bytes_digest_and_exact_sole_leading_skip() {
        let (shown, raw) = probe_packets(1);
        let last = raw.len() - 1;
        for index in [0, 1, last] {
            let mut x = shown.clone();
            x[index].bytes += 1;
            assert!(prove_aac_packet_clock(48_000, &x, &raw).is_err());
            let mut x = shown.clone();
            x[index].sha256[31] ^= 1;
            assert!(prove_aac_packet_clock(48_000, &x, &raw).is_err());
            let mut x = shown.clone();
            let mut y = raw.clone();
            x[index].bytes = 0;
            y[index].bytes = 0;
            assert!(prove_aac_packet_clock(48_000, &x, &y).is_err());
            let mut y = raw.clone();
            y[index].skip = shown[0].skip;
            assert!(prove_aac_packet_clock(48_000, &shown, &y).is_err());
        }
        let zero = AacSkip {
            leading: 0,
            discard: 0,
            reason_skip: 0,
            reason_discard: 0,
        };
        for skip in [
            None,
            Some(zero),
            Some(AacSkip {
                leading: 1_023,
                ..zero
            }),
            Some(AacSkip {
                leading: 1_025,
                ..zero
            }),
            Some(AacSkip {
                leading: 1_024,
                discard: 1,
                ..zero
            }),
            Some(AacSkip {
                leading: 1_024,
                reason_skip: 1,
                ..zero
            }),
            Some(AacSkip {
                leading: 1_024,
                reason_discard: 1,
                ..zero
            }),
        ] {
            let mut x = shown.clone();
            x[0].skip = skip;
            assert!(prove_aac_packet_clock(48_000, &x, &raw).is_err());
        }
        for index in [1, last] {
            let mut x = shown.clone();
            x[index].skip = Some(zero);
            assert!(prove_aac_packet_clock(48_000, &x, &raw).is_err());
        }
    }
}
