//! Continuous source-local speed curves. All editor/export mappings share a
//! single monotonic integral plan; clocks are in milliseconds unless noted.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const MIN_SPEED: f32 = 0.5;
pub const MAX_SPEED: f32 = 2.0;
pub const MAX_SPEED_KEYS: usize = 16;
pub const MAX_CURVE_SOURCE_MS: u64 = 120_000;
const SMOOTH_SUBSPANS: usize = 24;
const MAX_AUDIO_WINDOWS: u64 = 4_000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeedCurve {
    pub keys: Vec<SpeedKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpeedKey {
    pub source_ms: u64,
    pub speed: f32,
    /// Interpolation from this source knot toward the next one.
    #[serde(default)]
    pub ease: CurveEase,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CurveEase {
    Hold,
    #[default]
    Linear,
    Smooth,
}

impl Default for SpeedKey {
    fn default() -> Self {
        Self {
            source_ms: 0,
            speed: 1.0,
            ease: CurveEase::Linear,
        }
    }
}

impl SpeedKey {
    fn validate(&self) -> Result<()> {
        ensure!(
            (MIN_SPEED..=MAX_SPEED).contains(&self.speed),
            "Speed key {} ms must have a finite source/output rate from {MIN_SPEED} to {MAX_SPEED}",
            self.source_ms
        );
        Ok(())
    }
}

impl SpeedCurve {
    pub fn is_identity(&self) -> bool {
        self.keys.iter().all(|key| key.speed == 1.0)
    }

    pub fn validate(&self, source_duration_ms: u64) -> Result<()> {
        ensure!(
            source_duration_ms > 0,
            "A speed curve needs a nonempty source clip"
        );
        ensure!(
            self.keys.len() <= MAX_SPEED_KEYS,
            "A speed curve supports at most {MAX_SPEED_KEYS} keys"
        );
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].source_ms < pair[1].source_ms),
            "Speed key times must be sorted and unique"
        );
        for key in &self.keys {
            ensure!(
                key.source_ms <= source_duration_ms,
                "Speed key {} ms lies outside the {source_duration_ms} ms source clip",
                key.source_ms
            );
            key.validate()?;
        }
        ensure!(
            self.is_identity() || source_duration_ms <= MAX_CURVE_SOURCE_MS,
            "A non-identity speed curve is limited to {MAX_CURVE_SOURCE_MS} ms of source media"
        );
        Ok(())
    }

    /// Keep a stable order and the latest duplicate; discard keys past the
    /// edited source end. Values still undergo validation after repair.
    pub fn normalize(&mut self, source_duration_ms: u64) {
        self.keys.retain(|key| key.source_ms <= source_duration_ms);
        self.keys.sort_by_key(|key| key.source_ms);
        self.keys.dedup_by(|later, earlier| {
            if later.source_ms == earlier.source_ms {
                *earlier = *later;
                true
            } else {
                false
            }
        });
    }

    pub fn set_key(&mut self, key: SpeedKey) -> Result<()> {
        key.validate()?;
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].source_ms < pair[1].source_ms),
            "Speed key times must be sorted and unique"
        );
        match self
            .keys
            .binary_search_by_key(&key.source_ms, |item| item.source_ms)
        {
            Ok(index) => self.keys[index] = key,
            Err(index) => {
                ensure!(
                    self.keys.len() < MAX_SPEED_KEYS,
                    "A speed curve supports at most {MAX_SPEED_KEYS} keys"
                );
                self.keys.insert(index, key);
            }
        }
        Ok(())
    }

    /// Build the shared source→output map. It integrates 1/speed, rather than
    /// dividing source time by the instantaneous rate (which can go backward).
    /// Smoothstep rates use 24 continuously connected linear subspans per key
    /// interval; Hold and Linear are integrated analytically.
    pub fn plan(&self, source_duration_ms: u64) -> Result<CurvePlan> {
        self.validate(source_duration_ms)?;
        let end = source_duration_ms as f64;
        let mut spans = Vec::new();
        let terminal_speed;
        if self.is_identity() {
            append_span(&mut spans, 0.0, end, 1.0, 1.0);
            terminal_speed = 1.0;
        } else {
            let first = self.keys[0];
            let first_speed = f64::from(first.speed);
            append_span(
                &mut spans,
                0.0,
                first.source_ms as f64,
                first_speed,
                first_speed,
            );
            for pair in self.keys.windows(2) {
                let left = pair[0];
                let right = pair[1];
                let a = left.source_ms as f64;
                let b = right.source_ms as f64;
                let speed_a = f64::from(left.speed);
                let speed_b = f64::from(right.speed);
                match left.ease {
                    CurveEase::Hold => append_span(&mut spans, a, b, speed_a, speed_a),
                    CurveEase::Linear => append_span(&mut spans, a, b, speed_a, speed_b),
                    CurveEase::Smooth => {
                        let mut x0 = a;
                        let mut v0 = speed_a;
                        for index in 1..=SMOOTH_SUBSPANS {
                            let t = index as f64 / SMOOTH_SUBSPANS as f64;
                            let (x1, v1) = if index == SMOOTH_SUBSPANS {
                                (b, speed_b)
                            } else {
                                let u = smoothstep(t);
                                (a + (b - a) * t, speed_a + (speed_b - speed_a) * u)
                            };
                            append_span(&mut spans, x0, x1, v0, v1);
                            x0 = x1;
                            v0 = v1;
                        }
                    }
                }
            }
            let last = self.keys[self.keys.len() - 1];
            terminal_speed = f64::from(last.speed);
            append_span(
                &mut spans,
                last.source_ms as f64,
                end,
                terminal_speed,
                terminal_speed,
            );
        }
        // Positive source duration and bounded positive speed guarantee at
        // least one nonzero span, even when keys exist only at endpoints.
        let output_end_ms = spans.last().expect("nonempty source speed plan").out_end;
        Ok(CurvePlan {
            spans,
            source_duration_ms,
            output_end_ms,
            terminal_speed,
            identity: self.is_identity(),
        })
    }

    /// Rounded timeline display duration; invalid data uses source length as a
    /// safe display fallback and is still rejected by validate/plan.
    pub fn duration_ms(&self, source_duration_ms: u64) -> u64 {
        self.plan(source_duration_ms)
            .map_or_else(|_| source_duration_ms.max(1), |plan| plan.duration_ms())
    }
}

#[derive(Debug, Clone)]
pub struct CurvePlan {
    spans: Vec<RateSpan>,
    source_duration_ms: u64,
    output_end_ms: f64,
    terminal_speed: f64,
    identity: bool,
}

impl CurvePlan {
    pub fn is_identity(&self) -> bool {
        self.identity
    }

    pub fn source_duration_ms(&self) -> u64 {
        self.source_duration_ms
    }

    pub fn output_duration_ms_exact(&self) -> f64 {
        self.output_end_ms
    }

    pub fn duration_ms(&self) -> u64 {
        if self.identity {
            self.source_duration_ms
        } else {
            (self.output_end_ms.round() as u64).max(1)
        }
    }

    /// Constant speed over the open source interval (an endpoint key can still
    /// set a different instantaneous value at the exact final time).
    pub fn constant_speed(&self) -> Option<f64> {
        match self.spans.as_slice() {
            [span] if span.rate0 == span.rate1 => Some(span.rate0),
            _ => None,
        }
    }

    pub fn output_at(&self, source_ms: f64) -> f64 {
        let source = clamped(source_ms, self.source_duration_ms as f64);
        if source >= self.source_duration_ms as f64 {
            return self.output_end_ms;
        }
        let span = &self.spans[self.spans.partition_point(|span| span.src_end <= source)];
        span.out_start + span.integral(source - span.src_start)
    }

    pub fn source_at(&self, output_ms: f64) -> f64 {
        let output = clamped(output_ms, self.output_end_ms);
        if output >= self.output_end_ms {
            return self.source_duration_ms as f64;
        }
        let span = &self.spans[self.spans.partition_point(|span| span.out_end <= output)];
        (span.src_start + span.inverse(output - span.out_start)).clamp(span.src_start, span.src_end)
    }

    pub fn speed_at(&self, source_ms: f64) -> f64 {
        let source = clamped(source_ms, self.source_duration_ms as f64);
        if source >= self.source_duration_ms as f64 {
            return self.terminal_speed;
        }
        let span = &self.spans[self.spans.partition_point(|span| span.src_end <= source)];
        span.rate0 + (span.rate1 - span.rate0) * (source - span.src_start) / span.len()
    }

    /// Build a balanced FFmpeg expression returning output seconds. The
    /// caller supplies trusted internal arithmetic yielding source-local
    /// milliseconds. A negative decoder preroll extrapolates the first rate;
    /// the video renderer can keep/drop it as needed before CFR sampling.
    pub fn video_pts_expr(&self, source_time_ms_expr: &str) -> String {
        let time = format!("({source_time_ms_expr})");
        let first = self.spans[0];
        let curve = video_intervals(&self.spans, &time);
        format!(
            "if(lt({time},0),{time}/{},if(gte({time},{}),{},{curve}))",
            decimal(1_000.0 * first.rate0),
            self.source_duration_ms,
            decimal(self.output_end_ms / 1_000.0),
        )
    }

    /// Deterministic source-local FFmpeg atempo command windows. Each command
    /// is (source ms, integral-equivalent average tempo until the next point).
    /// Exact Hold jumps become extra boundaries; windows for ramps remain an
    /// approximation of continuously varying audio tempo.
    pub fn audio_commands(&self, step_ms: u64) -> Vec<(u64, f64)> {
        if let Some(speed) = self.constant_speed() {
            return vec![(0, speed)];
        }
        let end = self.source_duration_ms;
        let step = step_ms.max(1).max(end.div_ceil(MAX_AUDIO_WINDOWS));
        let mut boundaries = vec![0, end];
        let mut position = step;
        while position < end {
            boundaries.push(position);
            position = position.saturating_add(step);
        }
        for pair in self.spans.windows(2) {
            if pair[0].rate1 != pair[1].rate0 {
                // True jumps only occur at user's integral source knots.
                let at = pair[1].src_start.round() as u64;
                if at > 0 && at < end {
                    boundaries.push(at);
                }
            }
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        boundaries
            .windows(2)
            .map(|pair| {
                let a = pair[0] as f64;
                let b = pair[1] as f64;
                let rate = (b - a) / (self.output_at(b) - self.output_at(a));
                (
                    pair[0],
                    rate.clamp(f64::from(MIN_SPEED), f64::from(MAX_SPEED)),
                )
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy)]
struct RateSpan {
    src_start: f64,
    src_end: f64,
    out_start: f64,
    out_end: f64,
    rate0: f64,
    rate1: f64,
}

impl RateSpan {
    fn len(self) -> f64 {
        self.src_end - self.src_start
    }

    fn slope(self) -> f64 {
        (self.rate1 - self.rate0) / self.len()
    }

    fn integral(self, dx: f64) -> f64 {
        let slope = self.slope();
        if slope == 0.0 || dx == 0.0 {
            dx / self.rate0
        } else {
            ((slope * dx) / self.rate0).ln_1p() / slope
        }
    }

    fn inverse(self, dy: f64) -> f64 {
        let slope = self.slope();
        if slope == 0.0 || dy == 0.0 {
            dy * self.rate0
        } else {
            (slope * dy).exp_m1() * self.rate0 / slope
        }
    }

    fn video_expr(self, time: &str) -> String {
        let dx = format!("({time}-{})", decimal(self.src_start));
        let slope = self.slope();
        let relative = (self.rate1 - self.rate0) / self.rate0;
        let integral = if slope == 0.0 {
            format!("{dx}/{}", decimal(1_000.0 * self.rate0))
        } else {
            let z = format!("({dx}*({}))", decimal(slope / self.rate0));
            if relative.abs() < 0.0001 {
                // AVExpr has log but not log1p. Its Taylor form preserves
                // precision when the change in normalized rate is tiny.
                format!("{dx}/{}*(1-{z}/2+{z}*{z}/3)", decimal(1_000.0 * self.rate0))
            } else {
                format!("({})*log(1+{z})", decimal(1.0 / (1_000.0 * slope)))
            }
        };
        format!("({}+({integral}))", decimal(self.out_start / 1_000.0))
    }
}

fn append_span(spans: &mut Vec<RateSpan>, a: f64, b: f64, rate0: f64, rate1: f64) {
    if b <= a {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.rate0 == last.rate1 && last.rate1 == rate0 && rate0 == rate1 {
            last.src_end = b;
            last.out_end = last.out_start + last.integral(last.len());
            return;
        }
    }
    let out_start = spans.last().map_or(0.0, |span| span.out_end);
    let mut span = RateSpan {
        src_start: a,
        src_end: b,
        out_start,
        out_end: 0.0,
        rate0,
        rate1,
    };
    span.out_end = out_start + span.integral(span.len());
    spans.push(span);
}

fn video_intervals(spans: &[RateSpan], time: &str) -> String {
    if spans.len() == 1 {
        return spans[0].video_expr(time);
    }
    let middle = spans.len() / 2;
    let left = video_intervals(&spans[..middle], time);
    let right = video_intervals(&spans[middle..], time);
    format!(
        "if(lt({time},{}),{left},{right})",
        decimal(spans[middle].src_start)
    )
}

fn smoothstep(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

fn clamped(value: f64, end: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, end)
    }
}

fn decimal(value: f64) -> String {
    if value == 0.0 {
        "0".into()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn verify_ffmpeg_timestamps(plan: &CurvePlan) {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for speed tests");
        let map = plan.video_pts_expr("PTS*TB*1000");
        let graph = format!("settb=AVTB,setpts=PTS-250000,setpts='({map})/TB',showinfo");
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "info",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=16x16:r=4:d=1.5",
                "-vf",
                &graph,
                "-fps_mode",
                "passthrough",
                "-f",
                "null",
                "pipe:1",
            ])
            .output()
            .expect("start FFmpeg");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "FFmpeg timestamp expression: {log}"
        );
        let frames: Vec<f64> = log
            .lines()
            .filter_map(|line| line.split_once(" pts_time:"))
            .filter_map(|(_, text)| text.split_ascii_whitespace().next()?.parse().ok())
            .collect();
        assert_eq!(frames.len(), 6, "{log}");
        for (frame, time) in frames.into_iter().enumerate() {
            let source_ms = frame as f64 * 250.0 - 250.0;
            let expected = if source_ms < 0.0 {
                source_ms / plan.speed_at(0.0)
            } else {
                plan.output_at(source_ms)
            };
            assert!(
                (time * 1_000.0 - expected).abs() < 0.02,
                "frame {frame}: {time} sec vs {expected} ms"
            );
        }
    }

    #[test]
    fn ffmpeg_setpts_matches_smooth_linear_and_preroll_map() {
        let curve = SpeedCurve {
            keys: vec![
                SpeedKey {
                    source_ms: 0,
                    speed: 0.75,
                    ease: CurveEase::Smooth,
                },
                SpeedKey {
                    source_ms: 500,
                    speed: 1.5,
                    ease: CurveEase::Linear,
                },
                SpeedKey {
                    source_ms: 1000,
                    speed: 0.5,
                    ease: CurveEase::Hold,
                },
            ],
        };
        verify_ffmpeg_timestamps(&curve.plan(1000).unwrap());
    }

    #[test]
    fn ffmpeg_parses_full_balanced_curve_and_near_constant_intervals() {
        let curve = SpeedCurve {
            keys: (0..MAX_SPEED_KEYS)
                .map(|index| SpeedKey {
                    source_ms: index as u64 * 80,
                    speed: match index % 4 {
                        0 => 1.0,
                        1 => 1.000_001,
                        2 => 0.5,
                        _ => 2.0,
                    },
                    ease: CurveEase::Smooth,
                })
                .collect(),
        };
        let plan = curve.plan(1200).unwrap();
        let expr = plan.video_pts_expr("PTS*TB*1000");
        let mut stack = 0;
        let mut max_stack = 0;
        for byte in expr.bytes() {
            match byte {
                b'(' => {
                    stack += 1;
                    max_stack = max_stack.max(stack);
                }
                b')' => stack -= 1,
                _ => {}
            }
        }
        assert_eq!(stack, 0);
        assert!(max_stack < 28);
        verify_ffmpeg_timestamps(&plan);
    }
}
