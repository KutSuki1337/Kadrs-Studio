//! Disposable, lower-resolution AutoCut playback using the real compositor.
//! No audio proxy, resampling of the timeline clock, raw-frame retention, or
//! changes to the editable candidate are made here.

use crate::autocut_grid::ReviewedAutoCutGrid;
use crate::branches::{BranchStore, Revision};
use crate::catalog_assets::Sha256;
use crate::compose;
use crate::export_settings::{ExportSettings, VideoRate};
use crate::media::MediaTools;
use crate::media_source_witness::MediaSourceWitness;
use crate::model::Media;
use crate::timeline::{Timeline, TrackKind};
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_AUTOCUT_PREVIEW_MS: u64 = 45_000;
pub const MAX_AUTOCUT_PREVIEW_ITEMS: usize = 40;
const MAX_DRAFT_BYTES: u64 = 24 * 1024 * 1024;
const DRAFT_VIDEO_KBPS: u32 = 2_500;
// A branch revision itself is limited to 4 MiB including its envelope.
const MAX_REVIEWED_CANDIDATE_BYTES: usize = 4 * 1024 * 1024;

/// Keep this lease alive as long as a worker reads the rendered draft.
/// Dropping the last owner removes its private directory and MP4.
#[derive(Debug)]
pub struct AutoCutPreview {
    pub media: Media,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    _lease: tempfile::TempDir,
    sources: SourceSeals,
    reviewed: Option<ReviewedDraft>,
}

#[derive(Debug)]
struct ReviewedDraft {
    analysis: ReviewedAutoCutGrid,
    candidate: String,
}

impl AutoCutPreview {
    /// Confirm the same authored source paths still resolve to the original
    /// regular files before applying the reviewed AutoCut candidate. This is
    /// an identity/metadata guard, not a full content hash or a filesystem
    /// lock. The caller also checks that the authored candidate is unchanged.
    pub fn matches_sources(&self, candidate: &Timeline) -> Result<()> {
        if let Some(reviewed) = &self.reviewed {
            reviewed.analysis.revalidate()?;
        }
        let matches = self.sources.matches(candidate, None);
        if matches.is_err() {
            if let Some(reviewed) = &self.reviewed {
                // Prefer the typed analyzed-source failure if that was what
                // invalidated the ordinary set of original files.
                reviewed.analysis.revalidate()?;
            }
        }
        matches
    }

    /// Save exactly the reviewed candidate. Manual marker previews retain
    /// the preexisting source check + plain snapshot; only analyzed previews
    /// carry a distinct measurement authority through atomic publication.
    pub fn save_branch(
        &self,
        store: &BranchStore,
        name: &str,
        candidate: &Timeline,
    ) -> Result<Revision> {
        self.matches_sources(candidate)?;
        let Some(reviewed) = &self.reviewed else {
            return store.snapshot(name, candidate);
        };
        ensure!(
            reviewed.candidate == reviewed_candidate(candidate)?,
            "Монтаж изменился после предпросмотра. Создайте предпросмотр заново."
        );
        store.snapshot_reviewed_autocut(name, candidate, || self.matches_sources(candidate))
    }
}

/// Render once, then let the ordinary bounded player decode from this lease.
/// Progress has one final 100% only after the output and originals are checked.
pub fn render_autocut_preview(
    tools: &MediaTools,
    candidate: &Timeline,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(f32),
) -> Result<AutoCutPreview> {
    let preview = render_preview(tools, candidate, cancel, &mut on_progress)?;
    on_progress(1.0);
    Ok(preview)
}

/// Review a candidate with the sole ordinary soundtrack measured by `analysis`.
/// The freshly planned clip ID need not equal the original authored clip ID.
pub fn render_reviewed_autocut_preview(
    tools: &MediaTools,
    candidate: &Timeline,
    analysis: &ReviewedAutoCutGrid,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(f32),
) -> Result<AutoCutPreview> {
    check_cancel(cancel)?;
    let [soundtrack] = candidate.audio.as_slice() else {
        anyhow::bail!("Для проверенного предпросмотра нужен один исходный звук AutoCut.");
    };
    ensure!(
        soundtrack.gain > 0.0
            && candidate.is_track_enabled(TrackKind::Audio, soundtrack.track)
            && !candidate.detached_audio.contains_key(&soundtrack.id),
        "Для проверенного предпросмотра нужен включённый исходный звук AutoCut."
    );
    analysis.revalidate_at(&soundtrack.path)?;
    let digest = reviewed_candidate(candidate)?;
    // The existing compositor selects an audio stream through its normal
    // cache. Give this one measured review an empty private audio cache so a
    // prior same-size/mtime replacement cannot affect stream selection.
    let isolated = tools.isolated_audio_probe_cache();
    let rendered = render_preview(&isolated, candidate, cancel, &mut on_progress);
    check_cancel(cancel)?;
    let mut preview = match rendered {
        Ok(preview) => preview,
        Err(error) => {
            analysis.revalidate()?;
            return Err(error);
        }
    };
    preview.reviewed = Some(ReviewedDraft {
        analysis: analysis.clone(),
        candidate: digest,
    });
    preview.matches_sources(candidate)?;
    check_cancel(cancel)?;
    tools.evict_audio_probe_for_canonical(analysis.canonical_path());
    on_progress(1.0);
    Ok(preview)
}

fn reviewed_candidate(candidate: &Timeline) -> Result<String> {
    // Seal the bounded authored model, never the source file contents. The
    // deterministic serializer also distinguishes actual authored float bits
    // like signed zero, which typed PartialEq alone would not detect.
    struct DraftDigest(Sha256, usize);
    impl Write for DraftDigest {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.1 = self
                .1
                .checked_sub(data.len())
                .ok_or_else(|| io::Error::other("Черновик AutoCut превышает 4 МиБ"))?;
            self.0.update(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    check_item_budget(candidate)?;
    let mut digest = DraftDigest(Sha256::new(), MAX_REVIEWED_CANDIDATE_BYTES);
    digest.0.update(b"kadrs.autocut.reviewed-draft.v1\0");
    serde_json::to_writer(&mut digest, candidate)
        .context("Не удалось закрепить черновик AutoCut перед предпросмотром")?;
    Ok(digest.0.finish_hex())
}

fn render_preview(
    tools: &MediaTools,
    candidate: &Timeline,
    cancel: &AtomicBool,
    on_progress: &mut impl FnMut(f32),
) -> Result<AutoCutPreview> {
    check_cancel(cancel)?;
    let settings = draft_settings(candidate)?;
    let sources = SourceSeals::capture(candidate, Some(cancel))?;
    check_cancel(cancel)?;

    let mut builder = tempfile::Builder::new();
    builder.prefix("kadrs-autocut-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let lease = builder
        .tempdir()
        .context("Cannot reserve a private AutoCut preview")?;
    let path = lease.path().join("autocut-preview.mp4");
    compose::render_with_settings_cancelable(tools, candidate, &path, &settings, cancel, |value| {
        on_progress(value * 0.97);
    })
    .context("Cannot render the AutoCut preview from its original media")?;
    check_cancel(cancel)?;
    let output = fs::symlink_metadata(&path).context("Cannot inspect the AutoCut preview")?;
    ensure!(
        output.is_file() && (1..=MAX_DRAFT_BYTES).contains(&output.len()),
        "AutoCut preview exceeds the 24 MiB temporary file budget"
    );
    let media = tools
        .probe(&path)
        .context("Cannot open the rendered AutoCut preview")?;
    ensure!(
        media.has_audio,
        "AutoCut preview is missing the mixed audio stream"
    );
    // Authored duration is capped before work. Allow only the final CFR
    // rounding of the output video/metadata quantization.
    let margin_ms = 1_000_u64.div_ceil(u64::from(settings.fps)) + 1;
    ensure!(
        (1..=MAX_AUTOCUT_PREVIEW_MS + margin_ms).contains(&media.duration_ms),
        "AutoCut preview exceeds its 45-second output budget"
    );
    sources.matches(candidate, Some(cancel))?;
    check_cancel(cancel)?;
    Ok(AutoCutPreview {
        media,
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
        _lease: lease,
        sources,
        reviewed: None,
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "AutoCut preview canceled");
    Ok(())
}

fn draft_settings(candidate: &Timeline) -> Result<ExportSettings> {
    check_item_budget(candidate)?;
    ensure!(
        !candidate.base.clips.is_empty(),
        "Choose at least one original video clip for AutoCut preview"
    );
    ensure!(
        candidate.audio.iter().any(|clip| {
            clip.gain > 0.0
                && candidate.is_track_enabled(TrackKind::Audio, clip.track)
                && !candidate.detached_audio.contains_key(&clip.id)
        }),
        "Choose an enabled soundtrack with nonzero gain for AutoCut preview"
    );
    candidate
        .validate()
        .context("Invalid AutoCut preview candidate")?;
    ensure!(
        (1..=MAX_AUTOCUT_PREVIEW_MS).contains(&candidate.duration_ms()),
        "AutoCut preview is limited to 45 seconds"
    );
    let mut settings = ExportSettings::from_timeline(candidate);
    (settings.width, settings.height) = draft_canvas(settings.width, settings.height);
    // Constrained VBR (same established encoder as ordinary compose) bounds
    // likely staging work. Keep the legacy AAC selection exactly unchanged.
    settings.video_rate = VideoRate::TargetKbps(DRAFT_VIDEO_KBPS);
    settings.validate()?;
    Ok(settings)
}

fn check_item_budget(candidate: &Timeline) -> Result<()> {
    let count = [
        candidate.base.clips.len(),
        candidate.audio.len(),
        candidate.overlays.len(),
        candidate.titles.len(),
        candidate.captions.len(),
    ]
    .into_iter()
    .fold(0_usize, usize::saturating_add);
    ensure!(
        count <= MAX_AUTOCUT_PREVIEW_ITEMS,
        "AutoCut preview supports at most {MAX_AUTOCUT_PREVIEW_ITEMS} timeline items"
    );
    Ok(())
}

fn draft_canvas(width: u32, height: u32) -> (u32, u32) {
    // At most a one-pixel error per axis for ordinary geometry, rounded to
    // the nearest legal even pixel without stretching or changing the FPS.
    // Avoid upscaling small source canvases.
    let short = u64::from(width.min(height));
    let long = u64::from(width.max(height));
    let (num, den) = [(1_u64, 1_u64), (360, short), (640, long)]
        .into_iter()
        .reduce(|(n, d), (next_n, next_d)| {
            if n * next_d <= next_n * d {
                (n, d)
            } else {
                (next_n, next_d)
            }
        })
        .expect("at least one scale");
    let even = |axis| {
        let v = u64::from(axis);
        (((v * num + den) / (2 * den) * 2).max(2).min(v)) as u32
    };
    (even(width), even(height))
}

#[derive(Debug)]
struct SourceSeals(BTreeMap<PathBuf, MediaSourceWitness>);

fn original_paths(candidate: &Timeline) -> Result<BTreeSet<&Path>> {
    check_item_budget(candidate)?;
    Ok(candidate
        .base
        .clips
        .iter()
        .map(|clip| clip.media.path.as_path())
        .chain(candidate.audio.iter().map(|clip| clip.path.as_path()))
        .chain(
            candidate
                .overlays
                .iter()
                .map(|clip| clip.media.path.as_path()),
        )
        .collect())
}

impl SourceSeals {
    fn capture(candidate: &Timeline, cancel: Option<&AtomicBool>) -> Result<Self> {
        let paths = original_paths(candidate)?;
        let mut map = BTreeMap::new();
        for path in paths {
            if let Some(cancel) = cancel {
                check_cancel(cancel)?;
            }
            let original = MediaSourceWitness::capture(path)
                .with_context(|| format!("Cannot open AutoCut original {}", path.display()))?;
            map.insert(path.to_path_buf(), original);
        }
        Ok(Self(map))
    }

    fn matches(&self, candidate: &Timeline, cancel: Option<&AtomicBool>) -> Result<()> {
        let paths = original_paths(candidate)?;
        ensure!(
            paths.len() == self.0.len() && paths.iter().all(|path| self.0.contains_key(*path)),
            "AutoCut original media paths changed; render the preview again"
        );
        for path in paths {
            if let Some(cancel) = cancel {
                check_cancel(cancel)?;
            }
            self.0[path].revalidate().with_context(|| {
                format!(
                    "AutoCut original {} changed; render the preview again",
                    path.display()
                )
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_caps_both_axes_and_leaves_small_geometry_alone() {
        for (original, expected) in [
            ((2_560, 1_440), (640, 360)),
            ((1_080, 1_920), (360, 640)),
            ((1_440, 1_440), (360, 360)),
            ((3_840, 1_080), (640, 180)),
            ((352, 198), (352, 198)),
        ] {
            assert_eq!(draft_canvas(original.0, original.1), expected);
        }
    }

    #[test]
    fn invalid_preview_preflight_rejects_missing_sources_and_excess_items() {
        let mut candidate = Timeline::default();
        assert!(draft_settings(&candidate)
            .unwrap_err()
            .to_string()
            .contains("video clip"));
        candidate.base.clips = (0..=MAX_AUTOCUT_PREVIEW_ITEMS)
            .map(|id| crate::model::Clip {
                id: id as u64,
                media: Media {
                    path: PathBuf::from("not probed"),
                    duration_ms: 10_000,
                    has_audio: false,
                },
                in_ms: 0,
                out_ms: 10_000,
                blur_frames: 0,
                volume: 0.0,
            })
            .collect();
        assert!(draft_settings(&candidate)
            .unwrap_err()
            .to_string()
            .contains("timeline items"));
    }
}
