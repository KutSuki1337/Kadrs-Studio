//! Disposable, lower-resolution AutoCut playback using the real compositor.
//! No audio proxy, resampling of the timeline clock, raw-frame retention, or
//! changes to the editable candidate are made here.

use crate::compose;
use crate::export_settings::{ExportSettings, VideoRate};
use crate::media::MediaTools;
use crate::model::Media;
use crate::timeline::{Timeline, TrackKind};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

pub const MAX_AUTOCUT_PREVIEW_MS: u64 = 45_000;
pub const MAX_AUTOCUT_PREVIEW_ITEMS: usize = 40;
const MAX_DRAFT_BYTES: u64 = 24 * 1024 * 1024;
const DRAFT_VIDEO_KBPS: u32 = 2_500;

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
}

impl AutoCutPreview {
    /// Confirm the same authored source paths still resolve to the original
    /// regular files before applying the reviewed AutoCut candidate. This is
    /// an identity/metadata guard, not a full content hash or a filesystem
    /// lock. The caller also checks that the authored candidate is unchanged.
    pub fn matches_sources(&self, candidate: &Timeline) -> Result<()> {
        self.sources.matches(candidate, None)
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
    on_progress(1.0);
    Ok(AutoCutPreview {
        media,
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
        _lease: lease,
        sources,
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
struct SourceSeals(BTreeMap<PathBuf, SourceIdentity>);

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
            map.insert(path.to_path_buf(), SourceIdentity::capture(path)?);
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
            let original = &self.0[path];
            let fresh = SourceIdentity::capture(path)
                .context("An AutoCut original is no longer available")?;
            ensure!(
                original == &fresh,
                "AutoCut original {} changed; render the preview again",
                path.display()
            );
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SourceIdentity {
    path: PathBuf,
    file: Handle,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    change_time: (i64, i64),
}

impl SourceIdentity {
    fn capture(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "AutoCut original path must be local and absolute"
        );
        let lexical = fs::symlink_metadata(path)
            .with_context(|| format!("Cannot inspect original {}", path.display()))?;
        ensure!(
            lexical.is_file(),
            "AutoCut original must be a regular file, not a link"
        );
        let canonical = fs::canonicalize(path)
            .with_context(|| format!("Cannot resolve original {}", path.display()))?;
        let file = File::open(&canonical)
            .with_context(|| format!("Cannot open original {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() > 0,
            "AutoCut original must be a nonempty regular file"
        );
        let modified = meta.modified()?;
        let file = Handle::from_file(file)?;
        // Bind the handle to the name used by the renderer instead of trusting
        // a single pre-open metadata observation.
        ensure!(
            fs::symlink_metadata(path)?.is_file()
                && fs::canonicalize(path)? == canonical
                && Handle::from_path(&canonical)? == file,
            "AutoCut original changed while opening"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            path: canonical,
            file,
            size: meta.len(),
            modified,
            #[cfg(unix)]
            change_time: (meta.ctime(), meta.ctime_nsec()),
        })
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
