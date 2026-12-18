use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};

const PROJECT_VERSION: u32 = 1;
const MAX_DIMENSION: u32 = 8192;
const MAX_FPS: u32 = 240;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Media {
    pub path: PathBuf,
    pub duration_ms: u64,
    pub has_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: u64,
    pub media: Media,
    pub in_ms: u64,
    pub out_ms: u64,
    pub blur_frames: u8,
    pub volume: f32,
}

impl Clip {
    /// Duration of the half-open source range [in_ms, out_ms).
    pub fn duration_ms(&self) -> u64 {
        // Fields are public; keep previews safe even before validate() is called.
        self.out_ms.saturating_sub(self.in_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub clips: Vec<Clip>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Default for Project {
    fn default() -> Self {
        Self {
            clips: Vec::new(),
            width: 1920,
            height: 1080,
            fps: 30,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct ProjectFile<P> {
    version: u32,
    project: P,
}

impl Project {
    pub fn duration_ms(&self) -> u64 {
        self.clips.iter().fold(0_u64, |total, clip| {
            total.saturating_add(clip.duration_ms())
        })
    }

    /// Convert a timeline position to a clip index and an offset in its source media.
    pub fn locate(&self, position_ms: u64) -> Option<(usize, u64)> {
        let mut offset = position_ms;
        for (index, clip) in self.clips.iter().enumerate() {
            let duration = clip.duration_ms();
            if offset < duration {
                return Some((index, clip.in_ms.checked_add(offset)?));
            }
            offset -= duration;
        }
        None
    }

    /// Append the entire media file. In-memory media paths must be absolute.
    pub fn append(&mut self, media: Media) -> Result<u64> {
        validate_media(&media)?;
        self.checked_duration()?
            .checked_add(media.duration_ms)
            .context("Timeline duration exceeds u64 milliseconds")?;
        let id = self.next_id()?;
        self.clips.push(Clip {
            id,
            in_ms: 0,
            out_ms: media.duration_ms,
            media,
            blur_frames: 0,
            volume: 1.0,
        });
        Ok(id)
    }

    pub fn trim(&mut self, index: usize, in_ms: u64, out_ms: u64) -> Result<()> {
        let clip = self.clip(index)?;
        validate_trim(&clip.media, in_ms, out_ms)?;
        self.checked_duration()?
            .checked_sub(clip.duration_ms())
            .and_then(|remaining| remaining.checked_add(out_ms - in_ms))
            .context("Timeline duration exceeds u64 milliseconds")?;
        let clip = &mut self.clips[index];
        clip.in_ms = in_ms;
        clip.out_ms = out_ms;
        Ok(())
    }

    /// Split strictly inside a clip at a source timestamp. Returns the new right clip's ID.
    pub fn split(&mut self, index: usize, source_ms: u64) -> Result<u64> {
        let clip = self.clip(index)?;
        ensure!(
            clip.in_ms < source_ms && source_ms < clip.out_ms,
            "Split position must be strictly inside the clip's source range ({}..{} ms)",
            clip.in_ms,
            clip.out_ms
        );
        let id = self.next_id()?;
        let right = Clip {
            id,
            in_ms: source_ms,
            ..clip.clone()
        };
        self.clips[index].out_ms = source_ms;
        self.clips.insert(index + 1, right);
        Ok(id)
    }

    /// The destination is the final zero-based index after the move.
    pub fn move_clip(&mut self, from: usize, to: usize) -> Result<()> {
        self.clip(from)?;
        self.clip(to)?;
        if from != to {
            let clip = self.clips.remove(from);
            self.clips.insert(to, clip);
        }
        Ok(())
    }

    pub fn remove(&mut self, index: usize) -> Result<()> {
        self.clip(index)?;
        self.clips.remove(index);
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (2..=MAX_DIMENSION).contains(&self.width) && self.width % 2 == 0,
            "Output width must be even and between 2 and {MAX_DIMENSION} pixels"
        );
        ensure!(
            (2..=MAX_DIMENSION).contains(&self.height) && self.height % 2 == 0,
            "Output height must be even and between 2 and {MAX_DIMENSION} pixels"
        );
        ensure!(
            (1..=MAX_FPS).contains(&self.fps),
            "Output FPS must be between 1 and {MAX_FPS}"
        );

        let mut ids = HashSet::with_capacity(self.clips.len());
        for (index, clip) in self.clips.iter().enumerate() {
            ensure!(clip.id != 0, "Clip {} has ID zero", index + 1);
            ensure!(
                ids.insert(clip.id),
                "Clip {} repeats ID {}",
                index + 1,
                clip.id
            );
            validate_media(&clip.media)
                .and_then(|()| validate_trim(&clip.media, clip.in_ms, clip.out_ms))
                .with_context(|| format!("Invalid media or trim in clip {}", index + 1))?;
            ensure!(
                clip.blur_frames == 0 || (2..=12).contains(&clip.blur_frames),
                "Clip {} needs motion blur disabled or set to 2–12 frames",
                index + 1
            );
            ensure!(
                (0.0..=2.0).contains(&clip.volume),
                "Clip {} needs a finite volume between 0 and 2",
                index + 1
            );
        }
        self.checked_duration()?;
        Ok(())
    }

    /// Write only project metadata, then atomically replace the previous project file.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let path = absolute_project_path(path)?;
        let parent = path
            .parent()
            .context("Project path has no parent directory")?;
        // Never allow Save As to replace an input video, even under an alias.
        let existing_target = fs::canonicalize(&path).ok();
        for clip in &self.clips {
            let source = &clip.media.path;
            let same_existing_file = existing_target
                .as_ref()
                .is_some_and(|target| fs::canonicalize(source).ok().as_ref() == Some(target));
            ensure!(
                *source != path && !same_existing_file,
                "The project file cannot overwrite source media: {}",
                path.display()
            );
        }
        let mut temp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("Cannot create a temporary project in {}", parent.display())
        })?;
        {
            let mut writer = BufWriter::new(temp.as_file_mut());
            serde_json::to_writer_pretty(
                &mut writer,
                &ProjectFile {
                    version: PROJECT_VERSION,
                    project: self,
                },
            )
            .context("Cannot serialize project")?;
            writer
                .write_all(b"\n")
                .context("Cannot finish project JSON")?;
            writer.flush().context("Cannot flush project JSON")?;
        }
        temp.as_file()
            .sync_all()
            .context("Cannot sync project file")?;
        temp.persist(&path)
            .with_context(|| format!("Cannot save project to {}", path.display()))?;
        Ok(())
    }

    /// Relative paths in JSON are resolved against the project directory.
    /// Missing media is allowed: opening the project does not probe media.
    pub fn load(path: &Path) -> Result<Self> {
        let path = absolute_project_path(path)?;
        let file =
            File::open(&path).with_context(|| format!("Cannot open project {}", path.display()))?;
        let ProjectFile { version, project } =
            serde_json::from_reader::<_, ProjectFile<serde_json::Value>>(BufReader::new(file))
                .with_context(|| format!("Invalid project JSON in {}", path.display()))?;
        if version != PROJECT_VERSION {
            bail!(
                "Unsupported project version {version}; this application supports version {PROJECT_VERSION}"
            );
        }
        let mut project: Self =
            serde_json::from_value(project).context("Invalid version 1 project data")?;
        let parent = path
            .parent()
            .context("Project path has no parent directory")?;
        for clip in &mut project.clips {
            let source = &mut clip.media.path;
            if !source.is_absolute() {
                validate_path_name(source)?;
                ensure!(
                    !source.has_root()
                        && !matches!(source.components().next(), Some(Component::Prefix(_))),
                    "Media path is neither absolute nor project-relative: {}",
                    source.display()
                );
                *source = parent.join(&*source);
            }
        }
        project
            .validate()
            .with_context(|| format!("Invalid project {}", path.display()))?;
        Ok(project)
    }

    fn clip(&self, index: usize) -> Result<&Clip> {
        self.clips
            .get(index)
            .with_context(|| format!("Clip index {index} is out of range"))
    }

    fn next_id(&self) -> Result<u64> {
        self.clips
            .iter()
            .map(|clip| clip.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("No more clip IDs are available")
    }

    fn checked_duration(&self) -> Result<u64> {
        self.clips
            .iter()
            .try_fold(0_u64, |total, clip| total.checked_add(clip.duration_ms()))
            .context("Timeline duration exceeds u64 milliseconds")
    }
}

fn absolute_project_path(path: &Path) -> Result<PathBuf> {
    ensure!(path.file_name().is_some(), "Project path must name a file");
    std::path::absolute(path).with_context(|| format!("Invalid project path {}", path.display()))
}

fn validate_path_name(path: &Path) -> Result<()> {
    let path_text = path.to_str().context("Media path is not valid UTF-8")?;
    ensure!(
        path.file_name().is_some() && !path_text.contains('\0'),
        "Media path must name a file and cannot contain NUL"
    );
    Ok(())
}

fn validate_media(media: &Media) -> Result<()> {
    validate_path_name(&media.path)?;
    ensure!(
        media.path.is_absolute(),
        "Media path must be absolute: {}",
        media.path.display()
    );
    ensure!(media.duration_ms > 0, "Media duration must be positive");
    Ok(())
}

fn validate_trim(media: &Media, in_ms: u64, out_ms: u64) -> Result<()> {
    ensure!(
        in_ms < out_ms && out_ms <= media.duration_ms,
        "Expected 0 ≤ in < out ≤ {} ms, got {in_ms}..{out_ms} ms",
        media.duration_ms
    );
    Ok(())
}
