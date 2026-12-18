//! Bounded physical-original preflight for an already reviewed Insert plan.
//! This does not read an additional Source still or mutate the live timeline.

use crate::{media::MediaTools, three_point_insert::InsertPlan, three_point_source::SourceProof};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug)]
pub struct InsertProof {
    pub incoming: SourceProof,
    pub left: SourceProof,
    pub right: SourceProof,
}

impl InsertProof {
    pub fn verify(
        tools: &MediaTools,
        plan: &InsertPlan,
        incoming: &SourceProof,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        check_cancel(cancel)?;
        let fps = plan.fps();
        ensure!(
            incoming.fps() == fps && plan.source_range().end <= incoming.frame_count(),
            "Для Insert нужна проверенная исходная шкала с той же частотой и всеми кадрами Source IN/OUT"
        );
        let check_incoming = || {
            incoming
                .revalidate(plan.incoming_media())
                .context("Проверенный Source для Insert изменился; откройте исходник заново")
        };
        check_incoming()?;

        // Use the same bounded original- and selected-stream proof as
        // Native V1 render. Never reopen the incoming original as a new
        // proof after it has already been shown to the editor.
        let left = SourceProof::verify(tools, plan.left_media(), fps, cancel)
            .context("Левый сосед Insert не прошёл проверку исходных кадров")?;
        check_cancel(cancel)?;
        check_incoming()?;
        ensure!(
            !incoming.same_file(&left)?,
            "Для Insert нужен другой исходный файл, а не ссылка на оригинал левого клипа"
        );

        // Distinct clips can validly use separate trims of one identical
        // Media record. An alternate path is separately authenticated.
        let right = if plan.right_media() == plan.left_media() {
            left.clone()
        } else {
            SourceProof::verify(tools, plan.right_media(), fps, cancel)
                .context("Правый сосед Insert не прошёл проверку исходных кадров")?
        };
        check_cancel(cancel)?;
        check_incoming()?;
        ensure!(
            !incoming.same_file(&right)?,
            "Для Insert нужен другой исходный файл, а не ссылка на оригинал правого клипа"
        );

        // A late change to either neighbor during another probe cannot
        // yield a usable review receipt. Apply repeats the guards.
        left.revalidate(plan.left_media())?;
        right.revalidate(plan.right_media())?;
        check_incoming()?;
        check_cancel(cancel)?;
        Ok(Self {
            incoming: incoming.clone(),
            left,
            right,
        })
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Проверка Insert отменена");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Media,
        native_v1::{NativeClip, NativeV1},
        timeline::Timeline,
    };
    use std::{fs, path::Path, process::Command};

    fn fixture(tools: &MediaTools, path: &Path, fps: u32, vfr: bool) -> Result<Media> {
        let mut ff = Command::new(tools.ffmpeg());
        ff.args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s=96x54:r={fps}:d=1"),
            "-threads:v",
            "1",
            "-c:v",
            "libx264",
            "-x264-params",
            "keyint=250:min-keyint=250:scenecut=0:bframes=3",
            "-video_track_timescale",
            &(fps * 1000).to_string(),
        ]);
        if vfr {
            ff.args(["-vf", "select='not(eq(n,5))'", "-fps_mode", "passthrough"]);
        }
        let result = ff.arg(path).output()?;
        ensure!(
            result.status.success(),
            "Could not make local Insert original: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        tools.probe(path)
    }

    fn two_clips(left: Media, right: Media, fps: u32) -> Result<(Timeline, u64)> {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        let left = cut.base.append(left)?;
        let right = cut.base.append(right)?;
        let native = NativeV1 {
            fps,
            clips: vec![
                NativeClip {
                    id: left,
                    gap: 0,
                    source_in: 3,
                    source_out: 9,
                },
                NativeClip {
                    id: right,
                    gap: 0,
                    source_in: 4,
                    source_out: 17,
                },
            ],
        };
        native.apply_projection(&mut cut)?;
        cut.native_v1 = Some(native);
        cut.validate()?;
        Ok((cut, right))
    }

    #[test]
    fn native_shared_neighbors_can_insert_one_frame_at_verified_original_eof() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            let neighbor = fixture(
                &tools,
                &temp.path().join(format!("neighbor-{fps}.mp4")),
                fps,
                false,
            )?;
            let media = fixture(
                &tools,
                &temp.path().join(format!("incoming-{fps}.mp4")),
                fps,
                false,
            )?;
            let (cut, right) = two_clips(neighbor.clone(), neighbor, fps)?;
            let baseline = cut.clone();
            let incoming = SourceProof::verify(&tools, &media, fps, &cancel)?;
            let count = u64::from(fps);
            assert_eq!(incoming.frame_count(), count);
            let plan = InsertPlan::new(&cut, right, &media, count - 1, count, 6)?;
            let verified = InsertProof::verify(&tools, &plan, &incoming, &cancel)?;
            assert!(verified.left.same_file(&verified.right)?);
            assert!(verified.incoming.same_file(&incoming)?);
            assert!(!verified.incoming.same_file(&verified.left)?);
            assert_eq!(
                verified
                    .incoming
                    .read_frame(&tools, count - 1, &cancel)?
                    .pts,
                (count as i64 - 1) * 1000
            );
            assert_eq!(plan.program_range(), 6..7);
            assert_eq!(cut, baseline);
        }
        Ok(())
    }

    #[test]
    fn insert_refuses_both_incoming_hard_link_aliases_and_vfr_neighbor() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        let media = fixture(&tools, &temp.path().join("incoming.mp4"), 24, false)?;
        let ordinary = fixture(&tools, &temp.path().join("ordinary.mp4"), 24, false)?;
        let unusual = fixture(&tools, &temp.path().join("vfr.mp4"), 24, true)?;

        // Make an alias before opening the proof; hard-link creation can
        // update the target inode change timestamp.
        let alias = temp.path().join("incoming-alias.mp4");
        fs::hard_link(&media.path, &alias)?;
        let alias = tools.probe(&alias)?;
        let incoming = SourceProof::verify(&tools, &media, 24, &cancel)?;
        for (left, right, message) in [
            (alias.clone(), ordinary.clone(), "оригинал левого клипа"),
            (ordinary.clone(), alias, "оригинал правого клипа"),
            (ordinary, unusual, "Правый сосед Insert"),
        ] {
            let (cut, right_id) = two_clips(left, right, 24)?;
            let plan = InsertPlan::new(&cut, right_id, &media, 1, 4, 6)?;
            let error = InsertProof::verify(&tools, &plan, &incoming, &cancel).unwrap_err();
            assert!(error.to_string().contains(message), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn stale_incoming_and_cancellation_stop_before_neighbor_decode() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        let media = fixture(&tools, &temp.path().join("incoming.mp4"), 24, false)?;
        let unused = Media {
            path: temp.path().join("intentionally-no-file.mp4"),
            duration_ms: 1000,
            has_audio: false,
        };
        let (cut, right) = two_clips(unused.clone(), unused, 24)?;
        let plan = InsertPlan::new(&cut, right, &media, 0, 1, 6)?;
        let incoming = SourceProof::verify(&tools, &media, 24, &cancel)?;
        let cancelled =
            InsertProof::verify(&tools, &plan, &incoming, &AtomicBool::new(true)).unwrap_err();
        assert!(cancelled.to_string().contains("отменена"), "{cancelled:#}");
        fs::write(&media.path, b"not the verified original")?;
        let stale = InsertProof::verify(&tools, &plan, &incoming, &cancel).unwrap_err();
        assert!(
            stale.to_string().contains("Source для Insert изменился"),
            "{stale:#}"
        );
        Ok(())
    }
}
