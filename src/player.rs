//! Low-resolution composed draft playback. Video frames come from the draft
//! file; if available, FFplay emits its audio and acts as the master clock.

use crate::media::{command, MediaTools, AUDIO_INPUT_FORMATS};
use crate::model::{Clip, Media};
use anyhow::{ensure, Context, Result};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const AUDIO_START_LIMIT: Duration = Duration::from_millis(1600);
const AUDIO_STALL_LIMIT: Duration = Duration::from_millis(1100);
const CLOCK_STEP: Duration = Duration::from_millis(8);
const MAX_FRAME_LATENESS_MS: u64 = 160;

#[derive(Debug, Clone, Default)]
pub struct PlaybackReport {
    pub audio_synchronized: bool,
    pub audio_warning: Option<String>,
}

/// Plays a rendered CFR draft from an absolute draft position. Run on a worker
/// thread: the callback is paced, may omit late frames, and should not sleep.
/// Return false or set the cancellation token to stop both subprocesses.
pub fn play_draft(
    tools: &MediaTools,
    draft: &Media,
    start_ms: u64,
    width: u32,
    height: u32,
    fps: u32,
    cancel: &AtomicBool,
    mut on_frame: impl FnMut(u64, Vec<u8>) -> bool,
) -> Result<PlaybackReport> {
    ensure!(
        start_ms < draft.duration_ms,
        "Playback position is outside the draft"
    );
    let clip = Clip {
        id: 0,
        media: draft.clone(),
        in_ms: start_ms,
        out_ms: draft.duration_ms,
        blur_frames: 0,
        volume: 1.0,
    };
    let mut clock: Option<PlaybackClock> = None;
    let mut stopped = false;

    tools.play_preview(&clip, start_ms, width, height, fps, cancel, |at, rgba| {
        if cancel.load(Ordering::Relaxed) {
            stopped = true;
            return false;
        }
        let deliver = if let Some(clock) = clock.as_mut() {
            if let Some(actual) = clock.wait_for(at, cancel, None) {
                actual <= at.saturating_add(MAX_FRAME_LATENESS_MS)
                    || at.saturating_add(200) >= draft.duration_ms
            } else {
                stopped = true;
                return false;
            }
        } else {
            // Start the soundtrack only once the first image is decoded.
            clock = Some(PlaybackClock::start(tools.ffplay(), draft, start_ms));
            true
        };
        if deliver && !on_frame(at, rgba) {
            stopped = true;
            return false;
        }
        true
    })?;

    if let Some(mut clock) = clock {
        if !stopped && !cancel.load(Ordering::Relaxed) {
            // The final sampled video frame precedes the audio boundary. Keep
            // the soundtrack alive through the tail, but don't wait indefinitely
            // if the device disappears during the last samples.
            let last = clock.current().unwrap_or(start_ms);
            let remaining = draft.duration_ms.saturating_sub(last);
            let deadline = Instant::now() + Duration::from_millis(remaining.min(1000) + 600);
            let _ = clock.wait_for(draft.duration_ms, cancel, Some(deadline));
        }
        Ok(clock.report.clone())
    } else {
        Ok(PlaybackReport::default())
    }
}

struct PlaybackClock {
    audio: Option<AudioProcess>,
    wall: (u64, Instant),
    start: u64,
    end: u64,
    report: PlaybackReport,
}

impl PlaybackClock {
    fn start(ffplay: Option<&Path>, draft: &Media, start: u64) -> Self {
        let mut report = PlaybackReport::default();
        let audio = if !draft.has_audio {
            None
        } else if let Some(ffplay) = ffplay {
            match AudioProcess::start(ffplay, &draft.path, start) {
                Ok(audio) => Some(audio),
                Err(error) => {
                    report.audio_warning = Some(format!("Audio playback unavailable: {error:#}"));
                    None
                }
            }
        } else {
            report.audio_warning = Some(
                "Audio playback needs FFplay beside the app or on PATH; the draft and export still contain the mix."
                    .to_owned(),
            );
            None
        };
        Self {
            audio,
            wall: (start, Instant::now()),
            start,
            end: draft.duration_ms,
            report,
        }
    }

    fn current(&mut self) -> Option<u64> {
        if let Some(audio) = self.audio.as_ref() {
            let progress = audio
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let now = Instant::now();
            let sample = progress.sample;
            if sample.is_some() {
                self.report.audio_synchronized = true;
            }
            let stalled = if let Some(sample) = sample {
                now.duration_since(sample.observed_at) > AUDIO_STALL_LIMIT
            } else {
                now.duration_since(audio.launched_at) > AUDIO_START_LIMIT
            };
            if !progress.ended && !stalled {
                return sample.map(|sample| {
                    // FFplay reports the audio clock about every 30 ms. Only
                    // interpolate across that interval; never free-run a stalled clock.
                    let since = now.duration_since(sample.observed_at).as_millis().min(35) as u64;
                    sample.ms.saturating_add(since).max(self.start)
                });
            }

            let last = sample.map_or(self.start, |sample| sample.ms.max(self.start));
            if sample.is_none() || self.end.saturating_sub(last) > 160 {
                self.report.audio_warning = Some(progress.diagnostic.map_or_else(
                    || "The audio device did not provide a continuing clock; remaining preview is silent.".to_owned(),
                    |message| format!("Audio playback stopped: {message}"),
                ));
            }
            self.audio = None;
            self.wall = (last, now);
        }
        let elapsed = self.wall.1.elapsed().as_millis() as u64;
        Some(self.wall.0.saturating_add(elapsed))
    }

    fn wait_for(
        &mut self,
        target: u64,
        cancel: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Option<u64> {
        loop {
            if cancel.load(Ordering::Relaxed)
                || deadline.is_some_and(|limit| Instant::now() >= limit)
            {
                return None;
            }
            if let Some(now) = self.current() {
                if now >= target {
                    return Some(now);
                }
            }
            thread::sleep(CLOCK_STEP);
        }
    }
}

#[derive(Clone, Copy)]
struct AudioSample {
    ms: u64,
    observed_at: Instant,
}

#[derive(Clone, Default)]
struct AudioProgress {
    sample: Option<AudioSample>,
    diagnostic: Option<String>,
    ended: bool,
}

struct AudioProcess {
    child: Child,
    progress: Arc<Mutex<AudioProgress>>,
    log_reader: Option<JoinHandle<()>>,
    launched_at: Instant,
}

impl AudioProcess {
    fn start(ffplay: &Path, path: &Path, start_ms: u64) -> Result<Self> {
        let seek = format!("{}.{:03}", start_ms / 1000, start_ms % 1000);
        let child = command(ffplay)
            .args([
                "-hide_banner",
                "-loglevel",
                "warning",
                "-stats",
                "-nodisp",
                "-autoexit",
                "-vn",
                "-sn",
                "-sync",
                "audio",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                AUDIO_INPUT_FORMATS,
                "-ss",
                &seek,
                "-i",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start FFplay")?;
        let progress = Arc::new(Mutex::new(AudioProgress::default()));
        let mut handle = Self {
            launched_at: Instant::now(),
            progress: Arc::clone(&progress),
            log_reader: None,
            child,
        };
        let stderr = handle
            .child
            .stderr
            .take()
            .context("missing FFplay status pipe")?;
        handle.log_reader = Some(
            thread::Builder::new()
                .name("kadrs-audio-clock".into())
                .spawn(move || {
                    consume_status(stderr, &progress);
                    progress.lock().unwrap_or_else(|e| e.into_inner()).ended = true;
                })
                .context("could not start the audio clock reader")?,
        );
        Ok(handle)
    }
}

impl Drop for AudioProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.log_reader.take() {
            let _ = reader.join();
        }
    }
}

fn consume_status(mut pipe: impl Read, progress: &Mutex<AudioProgress>) {
    let mut line = Vec::with_capacity(256);
    let mut chunk = [0; 512];
    loop {
        let n = match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for &byte in &chunk[..n] {
            if matches!(byte, b'\r' | b'\n') {
                if !line.is_empty() {
                    accept_status(&line, progress);
                    line.clear();
                }
            } else if line.len() < 1024 {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        accept_status(&line, progress);
    }
}

fn accept_status(line: &[u8], progress: &Mutex<AudioProgress>) {
    let line = String::from_utf8_lossy(line);
    if let Some(ms) = parse_audio_clock(&line) {
        let mut progress = progress.lock().unwrap_or_else(|e| e.into_inner());
        if progress.sample.is_none_or(|old| ms > old.ms) {
            progress.sample = Some(AudioSample {
                ms,
                observed_at: Instant::now(),
            });
        }
    } else {
        let diagnostic = line.trim();
        if !diagnostic.is_empty() && !diagnostic.contains(" fd=") {
            progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .diagnostic = Some(diagnostic.chars().take(360).collect());
        }
    }
}

fn parse_audio_clock(record: &str) -> Option<u64> {
    let mut fields = record.split_ascii_whitespace();
    let seconds = fields.next()?.parse::<f64>().ok()?;
    if fields.next()? != "M-A:" || !record.contains(" fd=") || !seconds.is_finite() {
        return None;
    }
    Some((seconds.max(0.0) * 1000.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_ffplay_master_audio_records() {
        assert_eq!(
            parse_audio_clock("  12.35 M-A: -0.000 fd= 0 aq= 18KB"),
            Some(12_350)
        );
        assert_eq!(parse_audio_clock("    nan M-A:   nan fd= 0 aq= 18KB"), None);
        assert_eq!(
            parse_audio_clock("   -0.05 M-A: 0.000 fd= 0 aq= 18KB"),
            Some(0)
        );
        assert_eq!(
            parse_audio_clock("  12.35 M-V:  0.000 fd= 0 vq= 18KB"),
            None
        );
        assert_eq!(parse_audio_clock("  12.35 M-A: buffering"), None);
    }

    #[test]
    fn parser_reads_return_delimited_status_and_preserves_latest_timestamp() {
        let progress = Mutex::new(AudioProgress::default());
        let status = b" 0.65 M-A: 0.0 fd= 0\r 0.70 M-A: 0.0 fd= 0\r 0.69 M-A: 0.0 fd= 0\nALSA device unavailable";
        consume_status(&status[..], &progress);
        let progress = progress.into_inner().unwrap();
        assert_eq!(progress.sample.unwrap().ms, 700);
        assert_eq!(
            progress.diagnostic.as_deref(),
            Some("ALSA device unavailable")
        );
    }
}
