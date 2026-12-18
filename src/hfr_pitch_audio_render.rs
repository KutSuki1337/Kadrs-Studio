//! Streaming pitch-down for a proved zero-origin source presentation.
//! Position and clip volume remain the common mixer's responsibility.

use crate::hfr_pitch_audio::HfrPitchAudioClock;

/// Reinterpret physical stereo samples at 20 kHz (144→60) or 12 kHz
/// (240→60), then resample to the common 48 kHz mix. For admitted whole
/// source seconds the rational length is integral; this adds no delay,
/// padding, truncation, or pitch-preserving tempo stage of its own.
pub fn pitch_filter(clock: HfrPitchAudioClock) -> String {
    format!(
        "aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo,\
         asettb=expr=1/48000,asetpts=N,asetrate={},\
         aresample=48000:async=0:filter_size=32:phase_shift=10:linear_interp=0:exact_rational=1:osf=fltp,\
         asettb=expr=1/48000,asetpts=N",
        clock.interpreted_rate()
    )
}

/// Drop only the decoder's proved terminal AAC-LC padding, before changing
/// sample rate. The packet/atom/decoder proof, not silence or duration
/// metadata by itself, authorizes passing exactly this presented interval.
pub(crate) fn pitch_filter_aac(clock: HfrPitchAudioClock) -> String {
    format!(
        "atrim=end_sample={},{}",
        clock.source_samples(),
        pitch_filter(clock)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proved_aac_window_precedes_reinterpretation() {
        for (rate, seconds, n) in [(144, 1, 48_000), (240, 2, 96_000), (144, 8, 384_000)] {
            let c = HfrPitchAudioClock::new(rate, u64::from(rate) * seconds, 9).unwrap();
            assert_eq!(
                pitch_filter_aac(c),
                format!("atrim=end_sample={n},{}", pitch_filter(c))
            );
        }
    }

    #[test]
    fn graph_rate_is_exact_and_does_not_trim_or_change_tempo() {
        for (fps, audio_hz) in [(144, 20_000), (240, 12_000)] {
            let graph = pitch_filter(HfrPitchAudioClock::new(fps, fps.into(), 9).unwrap());
            assert!(graph.contains(&format!("asetrate={audio_hz},aresample")));
            assert!(graph.ends_with("asettb=expr=1/48000,asetpts=N"));
            assert!(!graph.contains("atempo"));
            assert!(!graph.contains("atrim"));
        }
    }
}
