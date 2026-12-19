//! A finite signed horizontal Impact schedule for the zero-based Program
//! picture. The donor at every pixel is in this same physical frame.

use crate::impact::{ImpactPulse, IMPACT_SAMPLE_RATE};
use crate::impact_x_displacement::ImpactXDisplacement;
use anyhow::{ensure, Result};
use std::fmt::Write as _;

const MAX_AXIS: u32 = 1280;
const MIN_AXIS: u32 = 64;
const MAX_PIXELS: u64 = 921_600;
const MAX_SECONDS: u64 = 8;
const LABEL: &str = "impact_x_video";

#[derive(Debug)]
pub(crate) struct Plan {
    width: u32,
    height: u32,
    border: u32,
    strongest: u64,
    crop_x: String,
    // Preserve the compiler's exact integer schedule for sibling review.
    // The filter text and the real render use these same run boundaries.
    runs: Vec<(u64, i32)>,
    frames: u64,
}

impl Plan {
    /// Consume the one bound marker's ordinary (unshifted) envelope.
    /// Callers must also gate on authored marker activity and prove the
    /// real source/raster for any nonempty result, not for dormant data.
    pub(crate) fn new(
        binding: ImpactXDisplacement,
        pulse: ImpactPulse,
        width: u32,
        height: u32,
        fps: u32,
        total_frames: u64,
    ) -> Result<Option<Self>> {
        ensure!(
            binding.pulse_id() == pulse.id,
            "Смещение X относится к другой метке Impact"
        );
        pulse.validate()?;
        ensure!(fps != 0, "Нулевая частота кадров смещения X Impact");
        if pulse.intensity == 0.0
            || u128::from(pulse.peak_sample) * u128::from(fps)
                >= u128::from(total_frames) * u128::from(IMPACT_SAMPLE_RATE)
        {
            return Ok(None);
        }
        ensure!(
            matches!(fps, 24 | 60 | 120) && total_frames <= MAX_SECONDS * u64::from(fps),
            "Смещение X Impact требует не более 8 секунд при 24, 60 или 120 кадрах/с"
        );
        ensure!(
            (MIN_AXIS..=MAX_AXIS).contains(&width)
                && (MIN_AXIS..=MAX_AXIS).contains(&height)
                && width % 2 == 0 && height % 2 == 0
                && u64::from(width) * u64::from(height) <= MAX_PIXELS,
            "Смещение X Impact требует чётный холст со сторонами 64–1280 и не более 921600 пикселей"
        );

        let Some(scale) = Scale::new(pulse.intensity, binding.permille(), width) else {
            return Ok(None);
        };
        // All admitted rates divide 48000 exactly. No display-ms or
        // nearest-marker approximation enters the physical schedule.
        let step = u64::from(IMPACT_SAMPLE_RATE / fps);
        let mut runs = Vec::new();
        let mut strongest = 0;
        let mut border = 0;
        for n in 0..total_frames {
            let shift = scale.at(phase(pulse, n * step));
            if runs.last().is_none_or(|&(_, old)| shift != old) {
                runs.push((n, shift));
            }
            if shift.unsigned_abs() > border {
                strongest = n;
                border = shift.unsigned_abs();
            }
        }
        if border == 0 {
            return Ok(None);
        }

        // A single monotone attack then monotone decay visits each even
        // magnitude at most twice. At 1280 and 100‰, |shift| <= 128,
        // so <=129 runs (including zero). A balanced numeric decision
        // tree also bounds parser depth and per-frame evaluation cost.
        ensure!(
            runs.len() <= 129,
            "Нарушен предел интервалов смещения X Impact"
        );
        let mut crop_x = format!("if(lt(n,{total_frames}),");
        emit_crop_x(&mut crop_x, &runs, border as i32);
        write!(&mut crop_x, ",{border})").expect("writing to String");
        Ok(Some(Self {
            width,
            height,
            border,
            strongest,
            crop_x,
            runs,
            frames: total_frames,
        }))
    }

    /// Earliest physical frame with the largest nonzero lattice shift.
    pub(crate) fn strongest_frame(&self) -> u64 {
        self.strongest
    }

    /// Input is the common post-Flash/Chroma YUV420p picture. No change
    /// to time base, frame count, SAR, range/tagging or the audio graph.
    pub(crate) fn append(&self, graph: &mut Vec<String>, input: &str) -> String {
        let (w, h, b) = (self.width, self.height, self.border);
        graph.push(format!(
            "[{input}]format=yuv420p,pad=w={padded}:h={h}:x={b}:y=0,\
             fillborders=left={b}:right={b}:mode=smear,crop=w={w}:h={h}:x='{x}':y=0:exact=1[{LABEL}]",
            padded = w + b * 2,
            x = self.crop_x,
        ));
        LABEL.to_owned()
    }
}

/// Earliest physical frame of greatest absolute A/B shift difference.
/// A missing plan is the ordinary zero-shift route on the same raster.
/// Return None deliberately for two identical quantized schedules.
pub(crate) fn strongest_difference_frame(
    before: Option<&Plan>,
    after: Option<&Plan>,
    frames: u64,
) -> Result<Option<u64>> {
    ensure!(
        (1..=MAX_SECONDS * 120).contains(&frames)
            && [before, after]
                .into_iter()
                .flatten()
                .all(|p| p.frames == frames),
        "Кадровые планы сравнения смещения X расходятся"
    );
    if let (Some(a), Some(b)) = (before, after) {
        ensure!(
            (a.width, a.height) == (b.width, b.height),
            "Размеры растра сравнения смещения X расходятся"
        );
    }

    let shift = |p: Option<&Plan>, n| match p {
        None => 0,
        Some(p) => p.runs[p.runs.partition_point(|&(start, _)| start <= n) - 1].1,
    };
    let mut largest = 0;
    let mut earliest = None;
    for n in 0..frames {
        let delta = shift(before, n).abs_diff(shift(after, n));
        if delta > largest {
            largest = delta;
            earliest = Some(n);
        }
    }
    Ok(earliest)
}

fn emit_crop_x(expr: &mut String, runs: &[(u64, i32)], border: i32) {
    if let [(_, shift)] = runs {
        write!(expr, "{}", border - shift).expect("writing to String");
        return;
    }
    let mid = runs.len() / 2;
    write!(expr, "if(lt(n,{}),", runs[mid].0).expect("writing to String");
    emit_crop_x(expr, &runs[..mid], border);
    expr.push(',');
    emit_crop_x(expr, &runs[mid..], border);
    expr.push(')');
}

/// Same attack/hold/decay as Impact's ordinary unshifted envelope. The
/// result is its exact dimensionless fraction; peak and hold-end are one,
/// attack-start and decay-end are zero.
fn phase(p: ImpactPulse, sample: u64) -> (u64, u64) {
    let hold_end = p.peak_sample + u64::from(p.hold_samples);
    if sample < p.peak_sample {
        let attack = u64::from(p.attack_samples);
        let until_peak = p.peak_sample - sample;
        if until_peak < attack {
            (attack - until_peak, attack)
        } else {
            (0, 1)
        }
    } else if sample <= hold_end {
        (1, 1)
    } else {
        let decay = u64::from(p.decay_samples);
        let since_hold = sample - hold_end;
        if since_hold < decay {
            (decay - since_hold, decay)
        } else {
            (0, 1)
        }
    }
}

struct Scale {
    num: u128,
    den: u128,
    sign: i32,
}

impl Scale {
    fn new(gain: f32, permille: i16, width: u32) -> Option<Self> {
        // Even at the maximum width * amount, gain < 1/128 would
        // produce < 1 pixel and hence zero everywhere. The remaining
        // binary f32 fractions fit exactly in a small u128 rational.
        if gain < 1.0 / 128.0 {
            return None;
        }
        let bits = gain.to_bits();
        let exponent = (bits >> 23) & 255;
        let mantissa = (1 << 23) | (bits & ((1 << 23) - 1));
        Some(Self {
            num: u128::from(mantissa) * u128::from(width) * u128::from(permille.unsigned_abs()),
            den: (1u128 << (150 - exponent)) * 1_000,
            sign: i32::from(permille.signum()),
        })
    }

    fn at(&self, (weight, parts): (u64, u64)) -> i32 {
        let num = self.num * u128::from(weight);
        let den = self.den * u128::from(parts);
        // Quantize the magnitude once: floor((x + 1)/2) * 2. At x=1,
        // 3, 5… the tie rounds away from zero with either sign, even
        // when individual factors are not representable as f64 ratios.
        ((num + den) / (den * 2)) as i32 * 2 * self.sign
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn pulse(step: u64) -> ImpactPulse {
        ImpactPulse {
            id: 17,
            peak_sample: 2 * step,
            attack_samples: (2 * step) as u32,
            hold_samples: step as u32,
            decay_samples: (2 * step) as u32,
            intensity: 0.9375,
            flash: 0.0,
            duck: 0.0,
        }
    }

    #[test]
    fn rational_lattice_rounds_exact_half_away_for_both_signs() {
        for permille in [100_i16, -100] {
            let sign = i32::from(permille.signum());
            // Width 64 * .9375 * 100‰ = 6 luma pixels. An exact
            // third of a half (non-terminating binary fraction) is a
            // one-luma-pixel tie, and half gives the next odd tie.
            let scale = Scale::new(0.9375, permille, 64).unwrap();
            for ((num, den), expected) in [
                ((0, 1), 0),
                ((166_666, 1_000_000), 0),
                ((1, 6), 2),
                ((166_667, 1_000_000), 2),
                ((4999, 10000), 2),
                ((1, 2), 4),
                ((5, 6), 6),
                ((1, 1), 6),
            ] {
                assert_eq!(scale.at((num, den)), expected * sign, "phase = {num}/{den}");
            }
            assert_eq!(
                Scale::new(1.0 / 128.0, permille, 1280).unwrap().at((1, 1)),
                2 * sign
            );
            let below = f32::from_bits((1.0f32 / 128.0).to_bits() - 1);
            assert!(Scale::new(below, permille, 1280).is_none());
        }
    }

    #[test]
    fn validates_scope_preserves_ordinary_envelope_and_omits_dormant_filter() -> Result<()> {
        let p = pulse(400);
        let bound = ImpactXDisplacement::new(p.id, 100)?;
        for rate in [24, 60, 120] {
            let step = u64::from(IMPACT_SAMPLE_RATE / rate);
            let p = pulse(step);
            for f in 0..7 {
                let (num, den) = phase(p, f * step);
                assert!(
                    ((num as f64 / den as f64) - p.weight_at_sample((f * step) as f64)).abs()
                        < 1e-14
                );
            }
        }
        let plan = Plan::new(bound, p, 64, 64, 120, 7)?.unwrap();
        assert_eq!((plan.strongest_frame(), plan.border), (2, 6));
        let earlier = ImpactPulse {
            peak_sample: 3200,
            attack_samples: 3200,
            ..p
        };
        // Frame 7 rounds to the same maximum as the later authored peak.
        assert_eq!(
            Plan::new(bound, earlier, 64, 64, 120, 12)?
                .unwrap()
                .strongest_frame(),
            7
        );

        for dormant in [
            ImpactPulse {
                intensity: 0.0,
                ..p
            },
            ImpactPulse {
                peak_sample: 2800,
                attack_samples: 2800,
                ..p
            }, // authored peak at physical EOF
            ImpactPulse {
                peak_sample: 1,
                attack_samples: 0,
                hold_samples: 0,
                decay_samples: 1,
                ..p
            },
        ] {
            assert!(Plan::new(bound, dormant, 64, 64, 120, 7)?.is_none());
        }
        assert!(Plan::new(ImpactXDisplacement::new(p.id, 1)?, p, 64, 64, 120, 7)?.is_none());
        assert!(Plan::new(bound, p, 64, 64, 120, 0)?.is_none());
        assert!(Plan::new(bound, p, 64, 64, 120, 961).is_err());
        assert!(Plan::new(bound, p, 64, 64, 29, 30).is_err());
        assert!(Plan::new(bound, p, 62, 64, 120, 7).is_err());
        assert!(Plan::new(bound, p, 64, 65, 120, 7).is_err());
        assert!(Plan::new(bound, p, 1280, 1280, 120, 7).is_err());
        assert!(Plan::new(ImpactXDisplacement::new(p.id + 1, 100)?, p, 64, 64, 120, 7).is_err());
        Ok(())
    }

    #[test]
    fn stock_filters_match_all_physical_yuv_samples_with_both_signs_and_keep_pts_color(
    ) -> Result<()> {
        let tools = MediaTools::discover()?;
        let dir = tempfile::tempdir()?;
        let raw = dir.path().join("Local physical planes.yuv");
        let (w, h) = (64, 64);
        let planes = [(w, h), (w / 2, h / 2), (w / 2, h / 2)];
        let frame_bytes = w * h * 3 / 2;
        let mut given = Vec::new();
        for n in 0..7 {
            for (p, (pw, ph)) in planes.into_iter().enumerate() {
                // Every frame and plane differs; the two natural edges
                // are distinct from their neighbors and each other.
                for y in 0..ph {
                    for x in 0..pw {
                        given.push(
                            (20 + (x * (7 + p) + y * (11 + 2 * p) + n * (3 + p) + 17 * p) % 211)
                                as u8,
                        );
                    }
                }
            }
        }
        std::fs::write(&raw, &given)?;
        for fps in [24, 60, 120] {
            let p = pulse(u64::from(IMPACT_SAMPLE_RATE / fps));
            for amount in [100, -100] {
                let b = ImpactXDisplacement::new(p.id, amount)?;
                let plan = Plan::new(b, p, w as u32, h as u32, fps, 7)?.unwrap();
                let mut graph = vec!["[0:v]setsar=1,setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709[input]".to_owned()];
                let last = plan.append(&mut graph, "input");
                graph.push(format!("[{last}]showinfo[v]"));
                let result = command(tools.ffmpeg())
                    .args([
                        "-nostdin",
                        "-v",
                        "info",
                        "-filter_complex_threads",
                        "1",
                        "-f",
                        "rawvideo",
                        "-pixel_format",
                        "yuv420p",
                        "-video_size",
                        "64x64",
                        "-framerate",
                        &fps.to_string(),
                        "-i",
                    ])
                    .arg(&raw)
                    .args([
                        "-filter_complex",
                        &graph.join(";"),
                        "-map",
                        "[v]",
                        "-an",
                        "-c:v",
                        "rawvideo",
                        "-threads:v",
                        "1",
                        "-pix_fmt",
                        "yuv420p",
                        "-fps_mode",
                        "passthrough",
                        "-f",
                        "rawvideo",
                        "pipe:1",
                    ])
                    .output()?;
                assert!(
                    result.status.success(),
                    "{graph:?}: {}",
                    String::from_utf8_lossy(&result.stderr)
                );
                assert_eq!(result.stdout.len(), given.len());
                let details = String::from_utf8_lossy(&result.stderr);
                let ticks = details
                    .lines()
                    .filter_map(|s| s.split_once(" pts:"))
                    .map(|(_, r)| {
                        r.split_whitespace()
                            .next()
                            .unwrap()
                            .parse::<usize>()
                            .unwrap()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(ticks, (0..7).collect::<Vec<_>>());
                assert_eq!(details.matches("color_range:tv color_space:bt709 color_primaries:bt709 color_trc:bt709").count(),7);
                assert_eq!(
                    details
                        .lines()
                        .filter(|s| s.contains("fmt:yuv420p ") && s.contains("sar:1/1 s:64x64 "))
                        .count(),
                    7
                );
                for (n, delta) in [0, 4, 6, 6, 4, 0, 0].into_iter().enumerate() {
                    let mut off = n * frame_bytes;
                    for (i, (pw, ph)) in planes.into_iter().enumerate() {
                        let d = if i == 0 { delta } else { delta / 2 } * i32::from(amount.signum());
                        for y in 0..ph {
                            for x in 0..pw {
                                let donor = (x as i32 - d).clamp(0, pw as i32 - 1) as usize;
                                assert_eq!(
                                    result.stdout[off + y * pw + x],
                                    given[off + y * pw + donor],
                                    "{fps} FPS at n={n}, plane {i}, (x,y)=({x},{y}), delta={d}"
                                );
                            }
                        }
                        off += pw * ph;
                    }
                }
            }
        }
        Ok(())
    }
}
