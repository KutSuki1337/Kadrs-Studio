//! One immutable physical outgoing-A picture for the rectangle Hold.
//! The ordinary Graph is composed first; this branch is video-only.

use super::video_clock;
use crate::media::{canvas_filter, checked_output_with_cancel, command, MediaTools};
use crate::precision_probe::MAX_SOURCE_PIXELS;
use crate::transition_hold::{HoldPlan, HoldWitness, MAX_CANVAS_HEIGHT, MAX_CANVAS_WIDTH};
use anyhow::{ensure, Context, Result};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DONOR_FILE: &str = "transition-hold-a.yuv";
const DONOR_TIMEOUT: Duration = Duration::from_secs(12);
const LABEL: &str = "canvas_hold";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PreparedHold {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    fps: u32,
    start: u64,
    frames: u64,
    bytes: usize,
}

impl PreparedHold {
    fn new(plan: &HoldPlan, width: u32, height: u32, fps: u32) -> Result<Self> {
        ensure!(
            matches!(fps, 24 | 60 | 120)
                && width <= MAX_CANVAS_WIDTH
                && height <= MAX_CANVAS_HEIGHT
                && (4..=64).contains(&plan.frames),
            "Удержание первого кадра A требует точный стык 4–64 кадра при 24/60/120 кадр/с и холст до 1280×720"
        );
        let [x, y, x1, y1] = plan.rect.pixel_bounds(width, height)?;
        let (width, height) = (x1 - x, y1 - y);
        // Even rectangle coordinates: each U/V sample is copied with its
        // own 2×2 luma cell. No hidden resize or chroma-edge blending.
        let bytes = (width * height * 3 / 2) as usize;
        let start = plan
            .start
            .checked_add(1)
            .context("Переполнение начала удержания A")?;
        start
            .checked_add(plan.frames - 2)
            .context("Переполнение конца удержания A")?;
        Ok(Self {
            x,
            y,
            width,
            height,
            fps,
            start,
            frames: plan.frames - 2,
            bytes,
        })
    }

    pub(super) fn append(
        self,
        process: &mut Command,
        graph: &mut Vec<String>,
        background: &str,
        next_input: &mut usize,
    ) -> &'static str {
        let input = *next_input;
        *next_input += 1;
        process.args([
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "rawvideo",
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            &format!("{}x{}", self.width, self.height),
            "-framerate",
            &self.fps.to_string(),
            "-i",
            DONOR_FILE,
        ]);
        // Only the verified plate is repeated, exactly to the end of the
        // interior. Both inputs have the same rational time base. Framesync
        // supplies no replacement before this first PTS or after its EOF.
        graph.push(format!(
            "[{input}:v:0]setsar=1,\
             setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709,\
             tpad=stop_mode=clone:stop={},settb=expr=1/{},setpts=N+{}[hold_plate]",
            self.frames - 1,
            self.fps,
            self.start
        ));
        graph.push(format!(
            "[{background}][hold_plate]overlay=x={}:y={}:format=yuv420:eof_action=pass:repeatlast=0,{}[{LABEL}]",
            self.x, self.y, video_clock(self.fps)
        ));
        LABEL
    }
}

pub(super) fn prepare(
    tools: &MediaTools,
    workspace: &Path,
    plan: &HoldPlan,
    witness: &HoldWitness,
    width: u32,
    height: u32,
    fps: u32,
    cancel: &AtomicBool,
) -> Result<PreparedHold> {
    let prepared = PreparedHold::new(plan, width, height, fps)?;
    witness.revalidate()?;
    let original = witness.left();
    let end = plan
        .donor
        .checked_add(1)
        .context("Переполнение номера кадра A")?;
    let filter = format!(
        "[0:{}]trim=start_frame={}:end_frame={end},{},format=yuv444p,format=yuv420p,crop={}:{}:{}:{}:exact=1[hold_raw]",
        original.streams().0, plan.donor, canvas_filter(width, height),
        prepared.width, prepared.height, prepared.x, prepared.y
    );
    // Select the actual decoded presentation ordinal from zero. Never seek
    // by a rounded Program timestamp, resample fps, or pad a missing donor.
    let mut decoder = command(tools.ffmpeg());
    decoder
        .current_dir(workspace)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-xerror",
            "-filter_complex_threads",
            "1",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-enable_drefs",
            "0",
            "-use_absolute_path",
            "0",
            "-ignore_editlist",
            "0",
            "-advanced_editlist",
            "1",
            "-max_alloc",
            "67108864",
            "-max_pixels",
            &MAX_SOURCE_PIXELS.to_string(),
            "-max_streams",
            "32",
            "-threads",
            "1",
            "-err_detect",
            "explode",
            "-noautorotate",
            "-i",
        ])
        .arg(original.path())
        .args([
            "-filter_complex",
            &filter,
            "-map",
            "[hold_raw]",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-frames:v",
            "1",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
    let raw = checked_output_with_cancel(
        decoder,
        "Декодирование исходного кадра удержания A",
        prepared.bytes,
        DONOR_TIMEOUT,
        Some(cancel),
    )?;
    ensure!(
        raw.len() == prepared.bytes,
        "Не получен ровно один физический кадр удержания A"
    );
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Удержание первого кадра A отменено"
    );
    witness.revalidate()?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(workspace.join(DONOR_FILE))?
        .write_all(&raw)
        .context("Не удалось записать временный кадр удержания A")?;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::HoldRect;

    fn plan() -> HoldPlan {
        HoldPlan {
            after_id: 1,
            left_id: 1,
            right_id: 2,
            start: 4,
            frames: 6,
            donor: 8,
            rect: HoldRect {
                x0: 1875,
                y0: 2223,
                x1: 4375,
                y1: 5556,
            },
        }
    }

    #[test]
    fn exact_plate_budget_and_half_open_chroma_geometry() {
        let p = PreparedHold::new(&plan(), 32, 18, 120).unwrap();
        assert_eq!(
            (p.x, p.y, p.width, p.height, p.start, p.frames, p.bytes),
            (6, 4, 8, 6, 5, 4, 72)
        );
        assert!(PreparedHold::new(&plan(), 32, 19, 120).is_err());
        assert!(PreparedHold::new(&plan(), 32, 18, 29).is_err());
        assert!(PreparedHold::new(&plan(), 1282, 720, 24).is_err());
        assert!(PreparedHold::new(&plan(), 2, 2, 24).is_err());
        assert!(PreparedHold::new(
            &HoldPlan {
                frames: 3,
                ..plan()
            },
            32,
            18,
            24
        )
        .is_err());
    }

    #[test]
    fn real_rectangle_filter_keeps_every_exterior_chroma_cell_and_guard_frame() -> Result<()> {
        let tools = MediaTools::discover()?;
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let plate = PreparedHold::new(&plan(), 32, 18, fps)?;
            // Distinct Y/U/V under the rectangle and a genuinely moving
            // main plane. Exercise the exact production raw-file path.
            let mut raw = vec![171; 48];
            raw.extend([178; 12]);
            raw.extend([91; 12]);
            std::fs::write(dir.path().join(DONOR_FILE), raw)?;

            let run = |held: bool| -> Result<Vec<u8>> {
                let mut process = command(tools.ffmpeg());
                process.current_dir(dir.path()).args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_complex_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("nullsrc=s=32x18:r={fps},format=yuv420p,geq=lum=80+N:cb=121:cr=136"),
                ]);
                let mut graph = vec![format!("[0:v]{}[canvas]", video_clock(fps))];
                let output = if held {
                    plate.append(&mut process, &mut graph, "canvas", &mut 1)
                } else {
                    "canvas"
                };
                process.args([
                    "-filter_complex",
                    &graph.join(";"),
                    "-map",
                    &format!("[{output}]"),
                    "-frames:v",
                    "12",
                    "-fps_mode",
                    "passthrough",
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ]);
                checked_output_with_cancel(
                    process,
                    "Проверка точного окна удержания A",
                    12 * 864,
                    Duration::from_secs(8),
                    None,
                )
            };
            let old = run(false)?;
            let new = run(true)?;
            assert_eq!(old.len(), 12 * 864);
            assert_eq!(old.len(), new.len());
            for n in 0..12 {
                for (offset, w, h, x, y, rw, rh, replacement) in [
                    (0, 32, 18, 6, 4, 8, 6, 171),
                    (576, 16, 9, 3, 2, 4, 3, 178),
                    (720, 16, 9, 3, 2, 4, 3, 91),
                ] {
                    for j in 0..w * h {
                        let at = n * 864 + offset + j;
                        let inside = (5..9).contains(&n)
                            && (x..x + rw).contains(&(j % w))
                            && (y..y + rh).contains(&(j / w));
                        assert_eq!(
                            new[at],
                            if inside { replacement } else { old[at] },
                            "{fps} FPS at frame {n}, byte {at}"
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
