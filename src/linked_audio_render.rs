//! Signed sample coordinates for an extracted V1 audio lane.
//! The unchanged lane inherits the old frame-quantized PCM window. Edits
//! are precise millisecond deltas on that same 48 kHz sample clock.

use crate::linked_audio::DetachedAudioLink;
use crate::timeline::AudioClip;
use anyhow::{ensure, Context, Result};

const SAMPLES_PER_MS: i128 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Window {
    pub(super) start: u64,
    pub(super) length: u64,
    pub(super) skip: u64,
}

pub(super) fn linked_window(
    legacy_start: u64,
    legacy_end: u64,
    legacy_length_ms: u64,
    audio: &AudioClip,
    link: &DetachedAudioLink,
    canvas_samples: u64,
) -> Result<Option<Window>> {
    ensure!(legacy_start <= legacy_end, "Invalid extracted audio anchor");
    let start = i128::from(legacy_start)
        + (i128::from(audio.start_ms) - i128::from(link.anchor_start_ms)) * SAMPLES_PER_MS;
    let length = i128::from(legacy_end - legacy_start)
        + (i128::from(audio.duration_ms()) - i128::from(legacy_length_ms)) * SAMPLES_PER_MS;
    let first = start.max(0);
    let last = (start + length).min(i128::from(canvas_samples));
    if first >= last {
        return Ok(None);
    }
    Ok(Some(Window {
        start: u64::try_from(first).context("Extracted audio start exceeds the sample clock")?,
        length: u64::try_from(last - first)
            .context("Extracted audio duration exceeds the sample clock")?,
        skip: u64::try_from(first - start)
            .context("Extracted audio lead-in exceeds the sample clock")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn lane() -> AudioClip {
        AudioClip {
            id: 2,
            path: PathBuf::from("fixture.mp4"),
            source_duration_ms: 10_000,
            in_ms: 2_731,
            out_ms: 3_731,
            start_ms: 35,
            gain: 0.8,
            track: 1,
        }
    }

    fn link() -> DetachedAudioLink {
        DetachedAudioLink {
            video_id: 1,
            stream_index: 2,
            anchor_start_ms: 35,
            anchor_end_ms: 1_035,
        }
    }

    #[test]
    fn exact_original_window_and_precise_signed_edit_deltas() {
        let mut audio = lane();
        let link = link();
        let legacy = (1_600, 49_601); // not round(frame length to ms) * 48
        assert_eq!(
            linked_window(legacy.0, legacy.1, 1_000, &audio, &link, 90_000).unwrap(),
            Some(Window {
                start: 1_600,
                length: 48_001,
                skip: 0
            })
        );
        audio.start_ms += 137;
        audio.in_ms += 23;
        audio.out_ms += 11;
        assert_eq!(
            linked_window(legacy.0, legacy.1, 1_000, &audio, &link, 90_000).unwrap(),
            Some(Window {
                start: 8_176,
                length: 47_425,
                skip: 0
            })
        );
    }

    #[test]
    fn leading_rounding_crosses_zero_by_consuming_the_same_source_samples() {
        let mut audio = lane();
        audio.start_ms = 0;
        assert_eq!(
            linked_window(1_600, 49_601, 1_000, &audio, &link(), 90_000).unwrap(),
            Some(Window {
                start: 0,
                length: 47_921,
                skip: 80
            })
        );
        assert_eq!(
            linked_window(1_600, 49_601, 1_000, &audio, &link(), 10_000).unwrap(),
            Some(Window {
                start: 0,
                length: 10_000,
                skip: 80
            })
        );
        audio.start_ms = u64::MAX;
        assert!(linked_window(1_600, 49_601, 1_000, &audio, &link(), 90_000)
            .unwrap()
            .is_none());
    }
}
