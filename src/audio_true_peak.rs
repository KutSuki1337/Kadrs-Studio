//! Streaming 4× sample-domain true-peak estimate for 48 kHz stereo.
//! Interpolation is internal to the meter; no resampled audio is exposed.

const PHASE_COUNT: usize = 4;
const PHASE_TAPS: usize = 12;
// See ITU-R BS.1770-5 (2023), Annex 2 §3, printed p. 18:
// https://www.itu.int/rec/R-REC-BS.1770-5-202311-I
// Exact Q13 numerators of the recommended 48-tap FIR. Rows run from
// earliest to latest impulse response coefficients; columns are 4× phases.
const ANNEX2_Q13: [[i16; PHASE_COUNT]; PHASE_TAPS] = [
    [14, -239, -155, -68],
    [90, 240, 271, 122],
    [-161, -424, -477, -218],
    [272, 730, 832, 390],
    [-487, -1364, -1641, -838],
    [1125, 3810, 6388, 7964],
    [7964, 6388, 3810, 1125],
    [-838, -1641, -1364, -487],
    [390, 832, 730, 272],
    [-218, -477, -424, -161],
    [122, 271, 240, 90],
    [-68, -155, -239, 14],
];

const fn oldest_first_phases() -> [[f64; PHASE_TAPS]; PHASE_COUNT] {
    let mut phases = [[0.0; PHASE_TAPS]; PHASE_COUNT];
    let mut phase = 0;
    while phase < PHASE_COUNT {
        let mut tap = 0;
        while tap < PHASE_TAPS {
            // The ring is oldest to newest, whereas h[p + 4*k] weights
            // the current sample first, followed by samples further back.
            phases[phase][tap] = ANNEX2_Q13[PHASE_TAPS - 1 - tap][phase] as f64 / 8192.0;
            tap += 1;
        }
        phase += 1;
    }
    phases
}

const PHASES: [[f64; PHASE_TAPS]; PHASE_COUNT] = oldest_first_phases();
const TRIM_DELAY_GROUPS: usize = 6; // ceil(23.5 quarter-ticks) / 4

/// The caller checks finite input and bounds the selected range. Only the
/// selected stereo frames enter the meter; its initial state and its
/// post-OUT interpolation state are both zero. No output is clipped and
/// original sample peaks are not substituted for the interpolated result.
pub(crate) struct TruePeakMeter {
    // Mirroring the 12-frame ring makes every dot product contiguous
    // without per-tap wrapping or copying the whole history on push.
    ring: [[f64; 2]; PHASE_TAPS * 2],
    cursor: usize,
    skip_groups: usize,
    peak: [f64; 2],
}

impl TruePeakMeter {
    pub(crate) fn new() -> Self {
        Self {
            ring: [[0.0; 2]; PHASE_TAPS * 2],
            cursor: 0,
            skip_groups: TRIM_DELAY_GROUPS,
            peak: [0.0; 2],
        }
    }

    #[inline]
    pub(crate) fn push_stereo(&mut self, l: f32, r: f32) {
        self.push_frame([f64::from(l), f64::from(r)]);
    }

    pub(crate) fn finish(mut self) -> [f64; 2] {
        // With N input frames, the causal FIR produces groups n=0..N-1
        // during input and n=N..N+5 here. Dropping groups n<6 leaves exactly
        // outputs [24, 4*N+24), even for a shorter-than-delay selection.
        for _ in 0..TRIM_DELAY_GROUPS {
            self.push_frame([0.0; 2]);
        }
        self.peak
    }

    #[inline]
    fn push_frame(&mut self, frame: [f64; 2]) {
        self.ring[self.cursor] = frame;
        self.ring[self.cursor + PHASE_TAPS] = frame;
        self.cursor += 1;
        if self.cursor == PHASE_TAPS {
            self.cursor = 0;
        }
        if self.skip_groups != 0 {
            self.skip_groups -= 1;
            return;
        }

        let window: &[[f64; 2]; PHASE_TAPS] = self.ring[self.cursor..self.cursor + PHASE_TAPS]
            .try_into()
            .expect("fixed mirrored FIR window");
        for phase in &PHASES {
            let [left, right] = apply_phase(window, phase);
            self.peak[0] = self.peak[0].max(left.abs());
            self.peak[1] = self.peak[1].max(right.abs());
        }
    }
}

#[inline]
fn apply_phase(window: &[[f64; 2]; PHASE_TAPS], weights: &[f64; PHASE_TAPS]) -> [f64; 2] {
    let mut left = 0.0;
    let mut right = 0.0;
    for (&[l, r], &coefficient) in window.iter().zip(weights.iter()) {
        left += l * coefficient;
        right += r * coefficient;
    }
    [left, right]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(input: &[[f32; 2]]) -> [f64; 2] {
        let mut meter = TruePeakMeter::new();
        for &[l, r] in input {
            meter.push_stereo(l, r);
        }
        meter.finish()
    }

    #[test]
    fn annex2_exact_impulse_symmetry_and_phase_order() {
        let table: Vec<_> = ANNEX2_Q13.iter().flatten().copied().collect();
        assert_eq!(table.len(), 48);
        assert!(table.iter().eq(table.iter().rev()));
        assert_eq!(table[23..25], [7964, 7964]);
        for phase in 0..4 {
            let mut probe = [[0.0, 0.0]; PHASE_TAPS];
            for tap in 0..12 {
                probe[11 - tap] = [1.0, -2.0];
                assert_eq!(
                    apply_phase(&probe, &PHASES[phase]),
                    [
                        f64::from(table[tap * 4 + phase]) / 8192.0,
                        -f64::from(table[tap * 4 + phase]) / 4096.0,
                    ],
                );
                probe[11 - tap] = [0.0, 0.0];
            }
        }
    }

    #[test]
    fn one_sample_reports_fir_not_sample_peak_and_last_impulse_is_seen() {
        let central_tap = 7964.0 / 8192.0;
        assert_eq!(measure(&[]), [0.0, 0.0]);
        assert_eq!(measure(&[[0.0; 2]; 13]), [0.0, 0.0]);
        assert_eq!(measure(&[[1.0, -0.5]]), [central_tap, central_tap / 2.0]);
        let mut last = [[0.0; 2]; 29];
        last[28] = [2.0, -0.25];
        assert_eq!(measure(&last), [central_tap * 2.0, central_tap / 4.0]);
        // The large finite codec overs must also remain a finite meter value.
        let big = measure(&[[f32::MAX, -f32::MAX]]);
        assert_eq!(big, [f64::from(f32::MAX) * central_tap; 2]);
    }

    #[test]
    fn excluded_pre_in_impulse_response_cannot_pollute_result() {
        // The largest value of the full untrimmed convolution is at
        // tick 23, immediately outside the declared [24,32) interval.
        // Tick 24 instead sets the retained left peak, with right silent.
        let input = [[-1.0, 0.0], [0.5, 0.0]];
        let output = measure(&input);
        assert_eq!(output, [0.903_503_417_968_75, 0.0]);
    }

    #[test]
    fn annex2_recovers_off_grid_12khz_overs_without_crossing_channels() {
        // Fade both isolated edges so the plateau, not a cut transient,
        // witnesses the off-grid peaks. At 48 kHz this tone samples
        // phases 45°,135°,225°,315°, yielding a <1.0 sample peak.
        let input: Vec<_> = (0..4096)
            .map(|idx| {
                let ramp = (idx.min(4095 - idx) as f64 / 96.0).min(1.0);
                let tone = if idx % 4 < 2 { 1.0 } else { -1.0 };
                let l = (tone * ramp * 1.025 * std::f64::consts::FRAC_1_SQRT_2) as f32;
                [l, -l * 0.25]
            })
            .collect();
        let sample_peak = input.iter().map(|row| row[0].abs()).fold(0.0, f32::max);
        assert!(sample_peak < 0.73);
        let [l, r] = measure(&input);
        assert!(l > 1.0);
        assert!((20.0 * (l / 1.025).log10()).abs() < 0.1);
        assert_eq!(r, l * 0.25);
    }
}
