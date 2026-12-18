//! Proof of the two currently named originals for one reviewed sibling
//! Weight Combine edit. Branch metadata has no historical media digest:
//! this holds only live file identity and the observed full bytes.

use crate::{
    branches_weight_mode::WeightModeReview,
    media_relink_source::{measure_relink_source, RelinkWitness},
};
use anyhow::{ensure, Context, Result};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub struct WeightModeSourceWitness {
    review: WeightModeReview,
    left: RelinkWitness,
    // The exact same declared locator only needs one verified descriptor.
    right: Option<RelinkWitness>,
}

impl WeightModeSourceWitness {
    /// Check this exact immutable review and both named originals again
    /// before publication. No further media-byte reads, and no historical
    /// or simultaneous filesystem-transaction claim.
    pub fn revalidate(&self, review: &WeightModeReview) -> Result<()> {
        let [left, right] = review.source_paths();
        let [held_left, held_right] = self.review.source_paths();
        ensure!(
            &self.review == review
                && same_locator(held_left, left)
                && same_locator(held_right, right),
            "Проверка исходников относится к другому сравнению двух масок"
        );
        self.left
            .revalidate()
            .context("Изменился левый оригинал стыка двух масок")?;
        if let Some(other) = &self.right {
            other
                .revalidate()
                .context("Изменился правый оригинал стыка двух масок")?;
        }
        Ok(())
    }
}

/// Stream the whole physical byte extent of each selected named regular
/// original under the existing RelinkWitness per-file caps. No decoding,
/// alternate media resolution, render, project or filesystem write.
pub fn verify_weight_mode_sources(
    review: &WeightModeReview,
    cancel: &AtomicBool,
) -> Result<WeightModeSourceWitness> {
    verify_with(review, cancel, measure_relink_source)
}

fn verify_with(
    review: &WeightModeReview,
    cancel: &AtomicBool,
    mut measure: impl FnMut(&Path, &AtomicBool) -> Result<RelinkWitness>,
) -> Result<WeightModeSourceWitness> {
    check_cancel(cancel)?;
    let [left, right] = review.source_paths();
    let a = measure(left, cancel).context("Не подтверждён левый локальный оригинал стыка")?;
    check_cancel(cancel)?;
    let b = if same_locator(left, right) {
        None
    } else {
        Some(measure(right, cancel).context("Не подтверждён правый локальный оригинал стыка")?)
    };
    check_cancel(cancel)?;
    let witness = WeightModeSourceWitness {
        review: review.clone(),
        left: a,
        right: b,
    };
    // The first original must still be current after measuring the second.
    witness.revalidate(review)?;
    check_cancel(cancel)?;
    Ok(witness)
}

fn same_locator(a: &Path, b: &Path) -> bool {
    a.as_os_str() == b.as_os_str()
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходников стыка двух масок отменена"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        branches_weight_mode::WeightModeChoice,
        catalog_assets::sha256_hex,
        foundation::graph::{GraphNodeKind, TransitionPreset, WeightCombineOp},
        media::{command, MediaTools},
        model::Media,
        timeline::Timeline,
    };
    use std::{cell::Cell, fs};

    fn make_video(tools: &MediaTools, path: &Path, color: &str) -> Media {
        let source = format!("color=c={color}:s=96x64:r=24:d=1.5");
        let output = command(tools.ffmpeg())
            .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i", &source])
            .args([
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-threads",
                "1",
                "-video_track_timescale",
                "24000",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        tools.probe(path).unwrap()
    }

    fn drafts(a: Media, b: Media) -> (u64, Timeline, Timeline) {
        let mut base = Timeline::default();
        base.base.width = 96;
        base.base.height = 64;
        base.base.fps = 24;
        let left = base.append_video(a).unwrap();
        base.append_video(b).unwrap();
        let min = TransitionPreset::weight_combine(WeightCombineOp::Min);
        base.set_transition_graph(left, 500, min.clone()).unwrap();
        let mut max = min;
        let GraphNodeKind::WeightCombine { op, .. } = &mut max.graph.nodes.last_mut().unwrap().kind
        else {
            panic!("typed fixture Weight Combine");
        };
        *op = WeightCombineOp::Max;
        let mut incoming = base.clone();
        incoming.set_transition_graph(left, 500, max).unwrap();
        (left, base, incoming)
    }

    #[test]
    fn hashes_two_real_sources_and_rejects_another_whole_review_with_same_seam() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = make_video(&tools, &root.path().join("Левая ветка.mp4"), "0x486075");
        let b = make_video(&tools, &root.path().join("Правая ветка.mp4"), "0xcaac82");
        let (left, base, incoming) = drafts(a.clone(), b.clone());
        let review = WeightModeReview::new(&base, &base, &incoming, left).unwrap();
        let go = AtomicBool::new(false);
        let witness = verify_weight_mode_sources(&review, &go).unwrap();
        assert_eq!(
            witness.left.fingerprint().sha256,
            sha256_hex(&fs::read(&a.path).unwrap())
        );
        assert_eq!(
            witness.right.as_ref().unwrap().fingerprint().sha256,
            sha256_hex(&fs::read(&b.path).unwrap())
        );
        witness.revalidate(&review.clone()).unwrap();

        let mut renamed_scope = base.clone();
        renamed_scope.base.width += 2;
        let mut incoming_scope = incoming.clone();
        incoming_scope.base.width += 2;
        let different =
            WeightModeReview::new(&renamed_scope, &renamed_scope, &incoming_scope, left).unwrap();
        assert_eq!(review.source_paths(), different.source_paths());
        assert_eq!(review.modes(), different.modes());
        assert!(witness.revalidate(&different).is_err());

        fs::write(
            root.path().join("not-a-seam-source.mp4"),
            b"ordinary unrelated bytes",
        )
        .unwrap();
        witness.revalidate(&review).unwrap();
        assert!(review
            .stage(&base, WeightModeChoice::KeepCurrent)
            .unwrap()
            .is_none());
        let changed = review
            .stage(&base, WeightModeChoice::TakeIncoming)
            .unwrap()
            .unwrap();
        assert_eq!(changed.video_spans(), base.video_spans());
        assert_eq!(changed, incoming);
    }

    #[test]
    fn same_declared_file_is_measured_once_and_cancel_prevents_more_reads() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = make_video(&tools, &root.path().join("Shared.mp4"), "0x67454a");
        let (left, base, incoming) = drafts(a.clone(), a);
        let review = WeightModeReview::new(&base, &base, &incoming, left).unwrap();
        let count = Cell::new(0);
        let go = AtomicBool::new(false);
        let proof = verify_with(&review, &go, |name, stop| {
            count.set(count.get() + 1);
            measure_relink_source(name, stop)
        })
        .unwrap();
        assert_eq!(count.get(), 1);
        assert!(proof.right.is_none());
        proof.revalidate(&review).unwrap();

        let canceled = AtomicBool::new(true);
        assert!(verify_with(&review, &canceled, |_, _| {
            panic!("pre-canceled verification must not open media")
        })
        .is_err());

        let b = make_video(&tools, &root.path().join("Other.mp4"), "0x5987b1");
        let a = base.base.clips[0].media.clone();
        let (left, base, incoming) = drafts(a, b);
        let review = WeightModeReview::new(&base, &base, &incoming, left).unwrap();
        count.set(0);
        assert!(verify_with(&review, &go, |name, stop| {
            count.set(count.get() + 1);
            let first = measure_relink_source(name, stop)?;
            go.store(true, Ordering::Relaxed);
            Ok(first)
        })
        .is_err());
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn one_source_swapped_while_reading_other_or_before_apply_never_certifies_old_handle() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = make_video(&tools, &root.path().join("A.mp4"), "0x012b77");
        let b = make_video(&tools, &root.path().join("B.mp4"), "0xa9c5e0");
        let (left, base, incoming) = drafts(a.clone(), b.clone());
        let review = WeightModeReview::new(&base, &base, &incoming, left).unwrap();
        let go = AtomicBool::new(false);
        let original = fs::read(&a.path).unwrap();
        let restored_time = fs::metadata(&a.path).unwrap().modified().unwrap();
        let copied = root.path().join("lookalike.mp4");
        fs::copy(&a.path, &copied).unwrap();
        let foiled = verify_with(&review, &go, |name, cancel| {
            let measured = measure_relink_source(name, cancel)?;
            if name == b.path {
                fs::rename(&copied, &a.path).unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&a.path)
                    .unwrap()
                    .set_modified(restored_time)
                    .unwrap();
            }
            Ok(measured)
        })
        .unwrap_err();
        assert!(foiled.to_string().contains("левый оригинал"), "{foiled:#}");
        assert_eq!(fs::read(&a.path).unwrap(), original);
        assert_eq!(
            fs::metadata(&a.path).unwrap().modified().unwrap(),
            restored_time
        );

        let proof = verify_weight_mode_sources(&review, &go).unwrap(); // current, not historical
        let moved = root.path().join("B-moved.mp4");
        fs::rename(&b.path, &moved).unwrap();
        assert!(proof.revalidate(&review).is_err());
        assert!(verify_weight_mode_sources(&review, &go).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(moved, &b.path).unwrap();
            assert!(verify_weight_mode_sources(&review, &go).is_err());
        }
    }
}
