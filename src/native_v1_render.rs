//! Exact decoded ordinal and 48 kHz sample trim for native V1 projects.
//! Nothing in this path takes a source trim from the legacy ms shadow.

use crate::foundation::clock::FrameRate;
use crate::media::MediaTools;
use crate::native_v1::{supports_native_rate, MAX_NATIVE_CLIPS, MAX_NATIVE_PREFIX_FRAMES};
use crate::precision_probe::{authenticate_cached, VerifiedCfrSource};
use crate::timeline::Timeline;
use anyhow::{ensure, Context, Result};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

const RATE: u64 = super::RATE;

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) start: u64,
    pub(super) end: u64,
    source_in: u64,
    source_out: u64,
}

pub(super) struct Plan {
    pub(super) windows: Vec<Window>,
    fps: u32,
}

impl Plan {
    pub(super) fn new(timeline: &Timeline) -> Result<Option<Self>> {
        let Some(native) = &timeline.native_v1 else {
            return Ok(None);
        };
        let fps = timeline.base.fps;
        ensure!(
            supports_native_rate(fps),
            "Native-frame rendering requires 24, 30, 60 or 120 FPS"
        );
        let spans = native.spans()?;
        ensure!(
            spans.len() <= MAX_NATIVE_CLIPS && spans.len() == timeline.base.clips.len(),
            "Native-frame rendering accepts at most {MAX_NATIVE_CLIPS} matching V1 clips"
        );
        let mut windows = Vec::with_capacity(spans.len());
        let mut prefix = 0u64;
        let mut last_end = 0;
        for (span, clip) in spans.into_iter().zip(&timeline.base.clips) {
            ensure!(
                span.id == clip.id
                    && last_end <= span.start
                    && span.start < span.end
                    && span.source_in < span.source_out
                    && span.end - span.start == span.source_out - span.source_in,
                "Invalid native frame placement for V1 clip {}",
                clip.id
            );
            // With these rates a validated ceiling-ms video duration maps
            // to exactly one original frame count, never to its successor.
            // Thus an authored frame window cannot exceed the proven media
            // even if its model metadata was altered.
            let authenticatable_frames =
                u128::from(clip.media.duration_ms) * u128::from(fps) / 1000;
            ensure!(
                u128::from(span.source_out) <= authenticatable_frames,
                "Native V1 trim exceeds the original frame count in clip {}",
                clip.id
            );
            prefix = prefix
                .checked_add(span.source_out)
                .context("Native decode work overflow")?;
            ensure!(
                prefix <= MAX_NATIVE_PREFIX_FRAMES,
                "Native-frame rendering decodes at most {MAX_NATIVE_PREFIX_FRAMES} prefix frames across V1; choose earlier source ranges or split the project"
            );
            last_end = span.end;
            windows.push(Window {
                start: span.start,
                end: span.end,
                source_in: span.source_in,
                source_out: span.source_out,
            });
        }
        Ok(Some(Self { windows, fps }))
    }

    /// The proof cache is only a performance optimization. Keep witnesses
    /// for the particular originals verified for this job, rather than
    /// accepting a different correctly timed file at the same path later.
    pub(super) fn prove_originals(
        &self,
        tools: &MediaTools,
        timeline: &Timeline,
        lut_witness: Option<(u64, &VerifiedCfrSource)>,
        cancel: &AtomicBool,
    ) -> Result<Vec<VerifiedCfrSource>> {
        let rate = FrameRate::new(self.fps, 1)?;
        let mut witnesses = Vec::with_capacity(self.windows.len());
        for clip in &timeline.base.clips {
            super::check_cancel(cancel)?;
            let proof = if let Some((_, source)) = lut_witness.filter(|(id, _)| *id == clip.id) {
                // SDR certification includes all Native CFR predicates plus
                // stricter raster/codec/color checks. Reuse the exact
                // source-version witness for audio and the LUT prepass.
                source.revalidate_native_lut(&clip.media, rate)?;
                source.clone()
            } else {
                authenticate_cached(tools, &clip.media, rate, cancel)
                    .with_context(|| format!("Cannot prove native V1 original #{}", clip.id))?
            };
            witnesses.push(proof);
        }
        Ok(witnesses)
    }
}

/// Use the same strict, local MP4/MOV domain as the native source proof,
/// and open the original at zero, not at a millisecond approximation.
pub(super) fn input(process: &mut Command, path: &Path, next_input: &mut usize) -> usize {
    let index = *next_input;
    *next_input += 1;
    process
        .args([
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-enable_drefs",
            "0",
            "-use_absolute_path",
            "0",
            "-threads",
            "1",
            "-max_pixels",
            "8294400",
            "-ss",
            "0",
            "-i",
        ])
        .arg(path);
    index
}

impl Window {
    pub(super) fn video_filter(self, stream: u32) -> String {
        format!(
            "[0:{stream}]trim=start_frame={}:end_frame={}",
            self.source_in, self.source_out
        )
    }

    pub(super) fn append_audio(
        self,
        graph: &mut Vec<String>,
        mixes: &mut Vec<String>,
        input: usize,
        stream: u32,
        fps: u32,
        gain: f32,
    ) -> Result<()> {
        let index = mixes.len();
        let start = exact_samples(self.source_in, fps)?;
        let end = exact_samples(self.source_out, fps)?;
        let length = end - start;
        let delay = exact_samples(self.start, fps)?;
        let fill = super::silence(length);
        graph.push(format!("{fill}[fill{index}]"));
        // Decode and normalize the original audio from its proven zero
        // origin before trimming. In particular this keeps resampling
        // phase and AAC priming independent of each edit's in point.
        graph.push(format!(
            "[{input}:{stream}]aresample={RATE}:async=1:first_pts=0,\
             aformat=sample_fmts=fltp:sample_rates={RATE}:channel_layouts=stereo,\
             atrim=start_sample={start}:end_sample={end},asettb=expr=1/{RATE},asetpts=N,\
             volume={gain}[source{index}]"
        ));
        let origin = format!(
            "[fill{index}][source{index}]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,asettb=expr=1/{RATE},asetpts=N"
        );
        if delay != 0 {
            graph.push(format!("{origin}[sound{index}]"));
            let silence = super::silence(delay);
            graph.push(format!("{silence}[delay{index}]"));
            graph.push(format!(
                "[delay{index}][sound{index}]concat=n=2:v=0:a=1,asettb=expr=1/{RATE},asetpts=N[mix{index}]"
            ));
        } else {
            graph.push(format!("{origin}[mix{index}]"));
        }
        mixes.push(format!("[mix{index}]"));
        Ok(())
    }
}

pub(super) fn exact_samples(frame: u64, fps: u32) -> Result<u64> {
    ensure!(
        fps != 0 && RATE % u64::from(fps) == 0,
        "Invalid native frame / sample clock"
    );
    frame
        .checked_mul(RATE / u64::from(fps))
        .context("Native audio sample position overflow")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::command;

    fn run(cmd: &mut Command) -> Vec<u8> {
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn actual_ffmpeg_half_open_native_ordinals_and_zero_origin_44k1_audio() {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for native trim tests");
        let window = Window {
            start: 3,
            end: 10,
            source_in: 5,
            source_out: 12,
        };
        let fps = 120;
        let clock = super::super::video_clock(fps);
        let filter = format!("{},{clock}[v]", window.video_filter(0));
        let video = run(command(tools.ffmpeg()).args([
            "-nostdin",
            "-v",
            "error",
            "-filter_complex_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=32x18:r=120:d=0.2,geq=lum=16+8*N:cb=128:cr=128",
            "-filter_complex",
            &filter,
            "-map",
            "[v]",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]));
        let ids = video
            .chunks_exact(32 * 18 * 3 / 2)
            .map(|frame| (frame[0] - 16) / 8)
            .collect::<Vec<_>>();
        assert_eq!(ids, [5, 6, 7, 8, 9, 10, 11]);

        let lavfi = "aevalsrc=0.19*sin(2*PI*(349*t+210*t*t))|0.17*cos(2*PI*817*t):s=44100:d=0.2";
        let input = |f: &str| {
            let mut cmd = command(tools.ffmpeg());
            cmd.args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-filter_complex_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                f,
            ]);
            cmd
        };
        let audio_flags = ["-c:a", "pcm_f32le", "-f", "f32le", "pipe:1"];
        let full = run(input(lavfi).args([
            "-af", "aresample=48000:async=1:first_pts=0,aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo",
        ]).args(audio_flags));
        let mut graph = Vec::new();
        let mut mixes = Vec::new();
        window
            .append_audio(&mut graph, &mut mixes, 0, 0, fps, 1.0)
            .unwrap();
        assert_eq!(mixes, ["[mix0]"]);
        let content = run(input(lavfi)
            .args(["-filter_complex", &graph.join(";"), "-map", "[mix0]"])
            .args(audio_flags));
        // At 120 FPS the non-integer-ms source interval 5..12 means
        // samples [2000,4800), preceded by exactly 1200 program samples.
        assert_eq!(content.len(), 4000 * 8);
        assert!(content[..1200 * 8].iter().all(|&b| b == 0));
        assert_eq!(&content[1200 * 8..], &full[2000 * 8..4800 * 8]);
    }
}
