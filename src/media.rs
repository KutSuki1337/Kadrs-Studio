use crate::model::{Clip, Media};
use crate::program_clock::ProgramClock;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// Standalone video containers only. In particular, do not interpret a file as an
/// HLS playlist or a concat script (even if it references only local files).
pub(crate) const INPUT_FORMATS: &str =
    "mov,matroska,webm,avi,flv,mpegts,mpeg,mpegvideo,asf,ogg,mxf,hevc,h264,av1,ivf";

/// Standalone video/audio containers accepted when importing a media file as audio.
pub(crate) const AUDIO_INPUT_FORMATS: &str = "mov,matroska,webm,avi,flv,mpegts,mpeg,mpegvideo,asf,ogg,mxf,hevc,h264,av1,ivf,wav,mp3,flac,aac,aiff,w64,amr,au,caf,ape,tta,wv,ac3,eac3,dts,ac4";

const MAX_DECODE_PIXELS: u64 = 8192 * 8192;
const MAX_PREVIEW_PIXELS: u64 = 3840 * 2160;
const MAX_DURATION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const STDERR_LIMIT: usize = 16 * 1024;
const PROBE_FIELDS: &str = concat!(
    "stream=index,codec_type,codec_name,width,height,channels,start_time,duration,duration_ts,time_base,",
    "pix_fmt,bits_per_raw_sample,color_range,color_space,color_primaries,color_transfer:",
    "stream_disposition=default,attached_pic,timed_thumbnails,still_image:",
    "stream_tags=DURATION:format=duration,start_time",
);

const BAKED_PROBE_FIELDS: &str = concat!(
    "stream=index,codec_type,codec_name,width,height,channels,start_pts,duration_ts,time_base,avg_frame_rate,nb_frames,",
    "pix_fmt,bits_per_raw_sample,color_range,color_space,color_primaries,color_transfer:",
    "stream_disposition=default,attached_pic,timed_thumbnails,still_image:",
    "format=format_name,start_time:format_tags=major_brand",
);

#[derive(Debug, Clone)]
pub struct MediaTools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    ffplay: Option<PathBuf>,
    audio_cache: Arc<Mutex<HashMap<PathBuf, CachedAudioProbe>>>,
    cache: Arc<Mutex<HashMap<PathBuf, CachedProbe>>>,
    matte_zscale: Arc<OnceLock<bool>>,
    pub(crate) exact_cfr_cache:
        Arc<Mutex<std::collections::VecDeque<crate::precision_probe::VerifiedCfrSource>>>,
}

#[derive(Debug, Clone, Copy)]
struct Probe {
    video: u32,
    audio: Option<u32>,
    duration_ms: u64,
    matte_signal: MatteSignal,
}

/// The initial Track Matte renderer supports a deliberately narrow set of
/// reported signals; this is stream-header admission, not frame-by-frame
/// proof or an HDR/color-management pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackMatteInput {
    Primary,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatteSignal {
    Unspecified,
    Bt709,
    Smpte170m,
    Rgb,
    UnsupportedMatrix,
    UnsupportedRange,
    UnsupportedSdrTags,
    UnsupportedPixelFormat,
}

impl MatteSignal {
    fn check(self, role: TrackMatteInput) -> Result<()> {
        match (self, role) {
            (Self::Unspecified | Self::Bt709 | Self::Smpte170m, _)
            | (Self::Rgb, TrackMatteInput::Overlay) => Ok(()),
            (Self::UnsupportedMatrix | Self::Rgb, TrackMatteInput::Primary) => {
                bail!("Яркостная маска поддерживает на V1 только незаданную цветовую матрицу, BT.709 или SMPTE 170M")
            }
            (Self::UnsupportedMatrix, TrackMatteInput::Overlay) => {
                bail!("Яркостная маска поддерживает на слоях только незаданную цветовую матрицу, BT.709, SMPTE 170M или обычный RGB")
            }
            (Self::UnsupportedRange, _) => {
                bail!("Яркостная маска не поддерживает указанный цветовой диапазон")
            }
            (Self::UnsupportedSdrTags, _) => {
                bail!("Яркостная маска поддерживает только проверенные SDR-теги, без HDR и широкого охвата")
            }
            (Self::UnsupportedPixelFormat, _) => {
                bail!("Яркостная маска требует поддерживаемый 8-битный формат видео")
            }
        }
    }
}

/// A checked instance of the same selected video stream the compositor
/// uses. Do not retain it across jobs; recheck it before publication so a
/// moved/replaced original cannot silently bypass the header preflight.
#[derive(Debug, Clone)]
pub(crate) struct TrackMatteSource {
    authored: PathBuf,
    canonical: PathBuf,
    stamp: BakedProgramStamp,
    streams: (u32, Option<u32>),
}

impl TrackMatteSource {
    pub(crate) fn streams(&self) -> (u32, Option<u32>) {
        self.streams
    }

    pub(crate) fn revalidate(&self) -> Result<()> {
        let (current, info) = local_file(&self.authored).with_context(|| {
            format!(
                "Недоступен исходник яркостной маски: {}",
                self.authored.display()
            )
        })?;
        ensure!(
            current == self.canonical && BakedProgramStamp::new(&info)? == self.stamp,
            "Исходник яркостной маски изменился: {}. Проверьте медиа и повторите рендер",
            self.authored.display()
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedProbe {
    size: u64,
    modified: SystemTime,
    matte_stamp: Option<BakedProgramStamp>,
    probe: Probe,
    baked: Option<CachedBakedProgram>,
}

#[derive(Debug, Clone, Copy)]
struct CachedBakedProgram {
    stamp: BakedProgramStamp,
    probe: Probe,
    clock: ProgramClock,
}

/// One metadata observation of the app-owned immutable bake, not source
/// certification. Linux/Unix also match file identity and change time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BakedProgramStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    created: u64,
}

impl BakedProgramStamp {
    fn new(info: &Metadata) -> Result<Self> {
        ensure!(
            info.is_file() && info.len() > 0,
            "Baked program must be a non-empty local regular MP4 file"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Ok(Self {
            size: info.len(),
            modified: info
                .modified()
                .context("Cannot read baked program modification time")?,
            #[cfg(unix)]
            identity: (info.dev(), info.ino()),
            #[cfg(unix)]
            changed: (info.ctime(), info.ctime_nsec()),
            #[cfg(windows)]
            created: info.creation_time(),
        })
    }

    fn from_path(path: &Path) -> Result<Self> {
        Self::new(&fs::symlink_metadata(path)?)
    }

    fn verify(self, path: &Path) -> Result<()> {
        ensure!(
            Self::from_path(path)? == self,
            "Baked program changed on disk; regenerate the program preview"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct AudioProbe {
    index: u32,
    duration_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct CachedAudioProbe {
    size: u64,
    modified: SystemTime,
    probe: AudioProbe,
}

/// Hide the console of FFmpeg/FFprobe when this Windows GUI launches them.
pub fn command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command.env_remove("FFREPORT");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

impl MediaTools {
    pub fn discover() -> Result<Self> {
        if let Some(directory) = env::var_os("FFMPEG_DIR") {
            ensure!(!directory.is_empty(), "FFMPEG_DIR is set but is empty");
            let directory = PathBuf::from(directory);
            return Self::from_paths(
                directory.join(bin("ffmpeg")),
                directory.join(bin("ffprobe")),
            )
            .with_context(|| {
                format!(
                    "FFMPEG_DIR ({}) must contain working FFmpeg and FFprobe executables",
                    directory.display()
                )
            });
        }
        let mut last_error = None;
        if let Ok(exe) = env::current_exe() {
            if let Some(directory) = exe.parent() {
                let (ffmpeg, ffprobe) = (
                    directory.join(bin("ffmpeg")),
                    directory.join(bin("ffprobe")),
                );
                if ffmpeg.is_file() || ffprobe.is_file() {
                    match Self::from_paths(ffmpeg, ffprobe) {
                        Ok(tools) => return Ok(tools),
                        Err(error) => last_error = Some(error),
                    }
                }
            }
        }
        let mut ffmpegs = Vec::new();
        let mut ffprobes = Vec::new();
        if let Some(path) = env::var_os("PATH") {
            for directory in
                env::split_paths(&path).filter(|directory| !directory.as_os_str().is_empty())
            {
                let (ffmpeg, ffprobe) = (
                    directory.join(bin("ffmpeg")),
                    directory.join(bin("ffprobe")),
                );
                if ffmpeg.is_file() && ffprobe.is_file() {
                    match Self::from_paths(ffmpeg.clone(), ffprobe.clone()) {
                        Ok(tools) => return Ok(tools),
                        Err(error) => last_error = Some(error),
                    }
                }
                if ffmpeg.is_file() {
                    ffmpegs.push(ffmpeg);
                }
                if ffprobe.is_file() {
                    ffprobes.push(ffprobe);
                }
            }
        }
        // A PATH can legitimately provide each executable from a different directory.
        let find_working = |candidates: Vec<PathBuf>, name| {
            candidates
                .into_iter()
                .find_map(|path| verify_binary(path, name).ok())
        };
        if let (Some(ffmpeg), Some(ffprobe)) = (
            find_working(ffmpegs, "ffmpeg"),
            find_working(ffprobes, "ffprobe"),
        ) {
            return Ok(Self::with_verified_paths(ffmpeg, ffprobe));
        }
        let message = "FFmpeg and FFprobe are required. Put both executables beside the app, add them to PATH, or set FFMPEG_DIR to their directory.";
        match last_error {
            Some(error) => Err(error.context(message)),
            None => bail!("{message}"),
        }
    }

    fn from_paths(ffmpeg: PathBuf, ffprobe: PathBuf) -> Result<Self> {
        Ok(Self::with_verified_paths(
            verify_binary(ffmpeg, "ffmpeg")?,
            verify_binary(ffprobe, "ffprobe")?,
        ))
    }

    fn with_verified_paths(ffmpeg: PathBuf, ffprobe: PathBuf) -> Self {
        let ffplay = discover_ffplay(&ffmpeg, &ffprobe);
        Self {
            ffmpeg,
            ffprobe,
            ffplay,
            audio_cache: Arc::new(Mutex::new(HashMap::new())),
            cache: Arc::new(Mutex::new(HashMap::new())),
            matte_zscale: Arc::new(OnceLock::new()),
            exact_cfr_cache: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        }
    }

    pub fn ffmpeg(&self) -> &Path {
        &self.ffmpeg
    }

    pub(crate) fn ffprobe(&self) -> &Path {
        &self.ffprobe
    }

    pub fn probe(&self, path: &Path) -> Result<Media> {
        let (path, metadata) = local_file(path)?;
        let probe = self.probe_local(&path, &metadata, false)?;
        Ok(Media {
            path,
            duration_ms: probe.duration_ms,
            has_audio: probe.audio.is_some(),
        })
    }

    /// Read the actual frame count of an app-owned, immutable programme
    /// bake. This checks local MP4 header metadata, not imported media CFR
    /// or all presentation timestamps. The programme compositor owns that
    /// CFR invariant; never use this to certify an arbitrary source.
    pub fn probe_baked_program(&self, path: &Path, fps: u32) -> Result<(Media, ProgramClock)> {
        ProgramClock::new(fps, 1)?;
        let (path, stamp) = baked_program_file(path)?;
        let baked = self.baked_program_local(&path, stamp, fps)?;
        Ok((
            Media {
                path,
                duration_ms: baked.probe.duration_ms,
                has_audio: baked.probe.audio.is_some(),
            },
            baked.clock,
        ))
    }

    fn baked_program_local(
        &self,
        path: &Path,
        stamp: BakedProgramStamp,
        fps: u32,
    ) -> Result<CachedBakedProgram> {
        let match_bake = |cached: CachedBakedProgram| -> Result<_> {
            ensure!(
                cached.stamp == stamp,
                "Baked program changed on disk; regenerate the program preview"
            );
            ensure!(
                cached.clock.fps() == fps,
                "Baked program video rate does not match the requested project clock"
            );
            Ok(cached)
        };
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .and_then(|entry| entry.baked)
        {
            return match_bake(cached);
        }

        let mut process = command(&self.ffprobe);
        process
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov",
                "-enable_drefs",
                "0",
                "-use_absolute_path",
                "0",
                "-max_pixels",
                &MAX_DECODE_PIXELS.to_string(),
                "-show_entries",
                BAKED_PROBE_FIELDS,
                "-of",
                "json",
                "-i",
            ])
            .arg(path);
        let (probe, clock) = checked_output(
            process,
            "FFprobe baked program header",
            512 * 1024,
            Duration::from_secs(8),
        )
        .and_then(|bytes| parse_baked_program(&bytes, fps))
        .with_context(|| format!("Cannot verify baked program {}", path.display()))?;
        stamp.verify(path)?;

        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.get(path).and_then(|entry| entry.baked) {
            // Another reader finished the same cold probe while unlocked.
            return match_bake(cached);
        }
        let baked = CachedBakedProgram {
            stamp,
            probe,
            clock,
        };
        if cache.len() >= 512 && !cache.contains_key(path) {
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            CachedProbe {
                size: stamp.size,
                modified: stamp.modified,
                matte_stamp: Some(stamp),
                probe,
                baked: Some(baked),
            },
        );
        Ok(baked)
    }

    /// Reuse a current locally probed video stream without starting FFprobe.
    /// A cache miss returns no stream index; the bounded caller chooses a safe
    /// first genuine video stream. The path is checked exactly as for preview.
    pub(crate) fn cached_video_input(&self, path: &Path) -> Result<(PathBuf, Option<u32>)> {
        let (path, metadata) = local_file(path)?;
        let modified = metadata.modified().ok();
        let stream = self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&path)
            .filter(|entry| Some(entry.modified) == modified && entry.size == metadata.len())
            .map(|entry| entry.probe.video);
        Ok((path, stream))
    }

    /// Absolute index of the selected sound in an existing local video.
    /// A video without genuine audio returns `Ok(None)`. Preview and export
    /// use this same stream resolution; an unrelated audio-only file fails.
    pub fn embedded_audio_stream_index(&self, path: &Path) -> Result<Option<u32>> {
        self.stream_indices(path).map(|(_, audio)| audio)
    }

    /// The absolute container stream indices used by both preview and export.
    pub(crate) fn stream_indices(&self, path: &Path) -> Result<(u32, Option<u32>)> {
        let (path, metadata) = local_file(path)?;
        let probe = self.probe_local(&path, &metadata, true)?;
        Ok((probe.video, probe.audio))
    }

    /// Same cached absolute choice as the stock compositor, but the
    /// read-only branch review can cancel a cold ffprobe miss.
    pub(crate) fn stream_indices_cancelable(
        &self,
        path: &Path,
        cancel: &AtomicBool,
    ) -> Result<(u32, Option<u32>)> {
        ensure!(!cancel.load(Ordering::Acquire), "Stream selection cancelled");
        let (path, metadata) = local_file(path)?;
        let probe = self.probe_local_cancelable(&path, &metadata, true, Some(cancel), None)?;
        ensure!(!cancel.load(Ordering::Acquire), "Stream selection cancelled");
        Ok((probe.video, probe.audio))
    }

    /// The alpha-only color boundary requires zscale/libzimg on supported
    /// FFmpeg builds. Absence is an explicit Matte-only failure, never a
    /// silent fallback that could recolor the rest of the programme.
    pub(crate) fn require_track_matte_filters(&self, cancel: &AtomicBool) -> Result<()> {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "Проверка яркостной маски отменена"
        );
        let available = if let Some(&known) = self.matte_zscale.get() {
            known
        } else {
            let mut probe = command(&self.ffmpeg);
            probe.args(["-hide_banner", "-nostdin", "-filters"]);
            let stdout = checked_output_with_cancel(
                probe,
                "FFmpeg filter list for Track Matte",
                256 * 1024,
                Duration::from_secs(6),
                Some(cancel),
            )?;
            ensure!(
                !cancel.load(Ordering::Relaxed),
                "Проверка яркостной маски отменена"
            );
            let found = has_matte_zscale(&stdout)?;
            // Optional Windows/Linux filter availability is a property of the
            // configured tool. Do not retain timeouts, parse errors or cancel.
            let _ = self.matte_zscale.set(found);
            found
        };
        ensure!(
            available,
            "Яркостная маска требует FFmpeg с фильтром zscale (libzimg). Установите такую сборку или сбросьте маску"
        );
        Ok(())
    }

    pub(crate) fn track_matte_source(
        &self,
        authored: &Path,
        role: TrackMatteInput,
        cancel: &AtomicBool,
    ) -> Result<TrackMatteSource> {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "Проверка яркостной маски отменена"
        );
        let (canonical, info) = local_file(authored)?;
        let stamp = BakedProgramStamp::new(&info)?;
        let probe =
            self.probe_local_cancelable(&canonical, &info, true, Some(cancel), Some(stamp))?;
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "Проверка яркостной маски отменена"
        );
        let source = TrackMatteSource {
            authored: authored.to_path_buf(),
            canonical,
            stamp,
            streams: (probe.video, probe.audio),
        };
        source.revalidate()?;
        probe
            .matte_signal
            .check(role)
            .with_context(|| format!("Исходник яркостной маски: {}", authored.display()))?;
        Ok(source)
    }

    fn probe_local(&self, path: &Path, metadata: &Metadata, use_cache: bool) -> Result<Probe> {
        self.probe_local_cancelable(path, metadata, use_cache, None, None)
    }

    fn probe_local_cancelable(
        &self,
        path: &Path,
        metadata: &Metadata,
        use_cache: bool,
        cancel: Option<&AtomicBool>,
        matte_stamp: Option<BakedProgramStamp>,
    ) -> Result<Probe> {
        let modified = metadata.modified().ok();
        if use_cache {
            if let Some(entry) = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(path)
            {
                if Some(entry.modified) == modified
                    && entry.size == metadata.len()
                    && matte_stamp.is_none_or(|stamp| entry.matte_stamp == Some(stamp))
                {
                    return Ok(entry.probe);
                }
            }
        }
        let stamp_before = matte_stamp.or_else(|| BakedProgramStamp::new(metadata).ok());
        let probe = self
            .probe_bytes_cancelable(path, cancel)
            .and_then(|bytes| parse_probe(&bytes))
            .with_context(|| format!("Could not read video {}", path.display()))?;
        // Never allow pre-existing legacy cache entries to certify this
        // new stricter use after a concurrent file replacement.
        let stamp_after = BakedProgramStamp::from_path(path).ok();
        let proved = stamp_before.filter(|stamp| Some(*stamp) == stamp_after);
        ensure!(
            matte_stamp.is_none() || matte_stamp == proved,
            "Исходник яркостной маски изменился во время проверки: {}",
            path.display()
        );
        if let Some(modified) = modified {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let baked = cache.get(path).and_then(|entry| entry.baked);
            if cache.len() >= 512 && !cache.contains_key(path) {
                cache.clear();
            }
            // An ordinary source probe never proves a baked timeline or
            // clears evidence of a changed app-owned bake at this path.
            cache.insert(
                path.to_path_buf(),
                CachedProbe {
                    size: metadata.len(),
                    modified,
                    matte_stamp: proved,
                    probe,
                    baked,
                },
            );
        }
        Ok(probe)
    }

    /// Optional audio-only player. Video editing and exporting do not need it.
    pub fn ffplay(&self) -> Option<&Path> {
        self.ffplay.as_deref()
    }

    /// Probe a standalone file or the first selected audio stream in a container.
    pub fn probe_audio(&self, path: &Path) -> Result<(PathBuf, u64)> {
        let (path, metadata) = local_file(path)?;
        let probe = self.probe_audio_local(&path, &metadata, false)?;
        Ok((path, probe.duration_ms))
    }

    pub(crate) fn audio_index(&self, path: &Path) -> Result<u32> {
        let (path, metadata) = local_file(path)?;
        Ok(self.probe_audio_local(&path, &metadata, true)?.index)
    }

    /// Same fresh/default audio selection as audio_index, with cancellable
    /// FFprobe on a cache miss. The canonical local input and rounded source
    /// end are returned with the absolute stream index.
    pub(crate) fn audio_index_cancelable(
        &self,
        path: &Path,
        cancel: &AtomicBool,
    ) -> Result<(PathBuf, u32, u64)> {
        ensure!(!cancel.load(Ordering::Relaxed), "Audio probe canceled");
        let (path, metadata) = local_file(path)?;
        let probe = self.probe_audio_local_cancelable(&path, &metadata, true, Some(cancel))?;
        ensure!(!cancel.load(Ordering::Relaxed), "Audio probe canceled");
        Ok((path, probe.index, probe.duration_ms))
    }

    /// Guarded authoring must actually probe the current local original.
    /// Never read, replace, or seed the compatibility audio probe cache.
    /// The caller retains and revalidates the live source witness.
    pub(crate) fn audio_index_fresh_cancelable(
        &self,
        path: &Path,
        cancel: &AtomicBool,
    ) -> Result<(PathBuf, u32, u64)> {
        ensure!(!cancel.load(Ordering::Relaxed), "Audio probe canceled");
        let (path, _) = local_file(path)?;
        let probe = self.probe_audio_fresh(&path, Some(cancel))?;
        Ok((path, probe.index, probe.duration_ms))
    }

    /// Measured Preview must not inherit a stream index measured for an
    /// earlier same-size/mtime pathname. Keep other tool state and create
    /// a fresh, isolated compatibility cache for this one preview job.
    pub(crate) fn isolated_audio_probe_cache(&self) -> Self {
        let mut isolated = self.clone();
        isolated.audio_cache = Arc::new(Mutex::new(HashMap::new()));
        isolated
    }

    /// Forget one (already verified canonical) input after a successful
    /// guarded Preview. A later ordinary export will select it anew. This
    /// only removes a key; it does not touch the file or other caches.
    pub(crate) fn evict_audio_probe_for_canonical(&self, canonical: &Path) {
        self.audio_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(canonical);
    }

    fn probe_audio_local(
        &self,
        path: &Path,
        metadata: &Metadata,
        use_cache: bool,
    ) -> Result<AudioProbe> {
        self.probe_audio_local_cancelable(path, metadata, use_cache, None)
    }

    fn probe_audio_local_cancelable(
        &self,
        path: &Path,
        metadata: &Metadata,
        use_cache: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<AudioProbe> {
        let modified = metadata.modified().ok();
        if use_cache {
            if let Some(entry) = self
                .audio_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(path)
            {
                if Some(entry.modified) == modified && entry.size == metadata.len() {
                    return Ok(entry.probe);
                }
            }
        }
        let probe = self.probe_audio_fresh(path, cancel)?;
        if let Some(modified) = modified {
            let mut cache = self.audio_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= 512 {
                cache.clear();
            }
            cache.insert(
                path.to_path_buf(),
                CachedAudioProbe {
                    size: metadata.len(),
                    modified,
                    probe,
                },
            );
        }
        Ok(probe)
    }

    fn probe_audio_fresh(&self, path: &Path, cancel: Option<&AtomicBool>) -> Result<AudioProbe> {
        let probe = self
            .probe_bytes_cancelable(path, cancel)
            .and_then(|bytes| parse_audio(&bytes))
            .with_context(|| format!("Could not read audio {}", path.display()))?;
        ensure!(
            !cancel.is_some_and(|stop| stop.load(Ordering::Relaxed)),
            "Audio probe canceled"
        );
        Ok(probe)
    }

    fn probe_bytes_cancelable(&self, path: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<u8>> {
        let mut process = command(&self.ffprobe);
        process
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                AUDIO_INPUT_FORMATS,
                "-max_pixels",
                &MAX_DECODE_PIXELS.to_string(),
                "-show_entries",
                PROBE_FIELDS,
                "-of",
                "json",
                "-i",
            ])
            .arg(path);
        checked_output_with_cancel(
            process,
            "FFprobe",
            4 * 1024 * 1024,
            Duration::from_secs(25),
            cancel,
        )
    }

    /// Normalized amplitude envelopes, in source order. Short/medium media
    /// uses the entire stream; files over 5 min use up to 32 brief, evenly
    /// spaced samples so a multi-hour source cannot run an unbounded analysis.
    pub fn waveform(&self, path: &Path, max_buckets: usize) -> Result<Vec<f32>> {
        ensure!(max_buckets != 0, "Waveform needs at least one bucket");
        let buckets = max_buckets.min(4096);
        let (path, metadata) = local_file(path)?;
        let audio = self.probe_audio_local(&path, &metadata, true)?;
        let decode = |duration: u64, seek: Option<u64>, timeout: Duration| {
            let mut process = command(&self.ffmpeg);
            process.args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                AUDIO_INPUT_FORMATS,
            ]);
            if let Some(seek) = seek {
                process.args(["-ss", &seconds(seek)]);
            }
            process.arg("-i").arg(&path).args([
                "-map",
                &format!("0:{}", audio.index),
                "-vn",
                "-sn",
                "-dn",
                "-t",
                &seconds(duration),
                "-ar",
                "8000",
                "-ac",
                "2",
                "-c:a",
                "pcm_u8",
                "-f",
                "u8",
                "pipe:1",
            ]);
            let output_cap = (duration as usize * 16).saturating_add(32_768);
            checked_output(process, "FFmpeg waveform", output_cap, timeout)
                .with_context(|| format!("Could not generate waveform for {}", path.display()))
        };
        if audio.duration_ms <= 300_000 {
            let pcm = decode(audio.duration_ms, None, Duration::from_secs(25))?;
            return pcm_envelope(&pcm, buckets);
        }

        let buckets = buckets.min(32);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut out = Vec::with_capacity(buckets);
        for index in 0..buckets {
            let budget = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !budget.is_zero(),
                "Waveform generation timed out for {}",
                path.display()
            );
            let center = audio.duration_ms * (2 * index as u64 + 1) / (2 * buckets as u64);
            let pcm = decode(
                250,
                Some(center.saturating_sub(125)),
                budget.min(Duration::from_secs(5)),
            )?;
            out.push(pcm_level(&pcm));
        }
        Ok(out)
    }

    pub fn preview(
        &self,
        clip: &Clip,
        source_ms: u64,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Vec<u8>> {
        let plan = FramePlan::new(clip, source_ms, width, height, fps)?;
        let (path, metadata) = local_file(&clip.media.path)?;
        let probe = self.probe_local(&path, &metadata, true)?;
        let action = format!("Could not preview {} at {source_ms} ms", path.display());

        for fallback in plan.attempts() {
            let process = self.frame_process(&path, probe.video, &plan, fallback, 1, 1);
            let bytes = checked_output(process, "FFmpeg preview", plan.bytes, FRAME_TIMEOUT)
                .with_context(|| action.clone())?;
            if !bytes.is_empty() {
                ensure!(
                    bytes.len() == plan.bytes,
                    "{action}: expected {} RGBA bytes, received {}",
                    plan.bytes,
                    bytes.len(),
                );
                return Ok(bytes);
            }
        }
        bail!("{action}: no decodable video frame");
    }

    /// Read one exact ordinal from a locally composed, zero-origin native
    /// CFR MP4 (not a general VFR media locator). Seek to an exact whole
    /// second, then count decoded frames within it. FFmpeg may round an
    /// in-between seek to the preceding frame on a 1/FPS track time base.
    pub fn preview_program_frame(
        &self,
        media: &Media,
        frame: u64,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Vec<u8>> {
        ensure!(
            crate::native_v1::supports_native_rate(fps),
            "Unsupported exact program preview rate {fps}"
        );
        let count = u128::from(media.duration_ms) * u128::from(fps) / 1000;
        ensure!(
            u128::from(frame) < count,
            "Exact preview frame {frame} is outside the composed program"
        );
        let bytes = exact_program_rgba_bytes(width, height)?;
        let (path, metadata) = local_file(&media.path)?;
        let video = self.probe_local(&path, &metadata, true)?.video;
        let fps = u64::from(fps);
        self.exact_program_rgba(
            &path,
            video,
            frame,
            (frame / fps, frame % fps),
            (width, height),
            bytes,
        )
    }

    /// Paused programme still for an exact ordinal on the verified bake.
    /// No new resampling clock is created. Warm reads compare current file
    /// metadata with the existing proof and only start the FFmpeg decoder.
    pub fn preview_baked_program_frame(
        &self,
        media: &Media,
        clock: ProgramClock,
        frame: u64,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>> {
        let split = clock.whole_second_offset(frame).with_context(|| {
            format!("Exact preview frame {frame} is outside the composed program")
        })?;
        let bytes = exact_program_rgba_bytes(width, height)?;
        let (path, stamp) = baked_program_file(&media.path)?;
        let baked = self.baked_program_local(&path, stamp, clock.fps())?;
        ensure!(
            baked.clock == clock
                && baked.probe.duration_ms == media.duration_ms
                && baked.probe.audio.is_some() == media.has_audio,
            "Baked program metadata does not match the verified program preview"
        );
        let data = self.exact_program_rgba(
            &path,
            baked.probe.video,
            frame,
            split,
            (width, height),
            bytes,
        )?;
        stamp.verify(&path)?;
        Ok(data)
    }

    fn exact_program_rgba(
        &self,
        path: &Path,
        video: u32,
        frame: u64,
        (whole_second, ordinal): (u64, u64),
        (width, height): (u32, u32),
        bytes: usize,
    ) -> Result<Vec<u8>> {
        let seek = whole_second.to_string();
        let mut process = command(&self.ffmpeg);
        process
            .args([
                "-nostdin",
                "-v",
                "error",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov",
                "-enable_drefs",
                "0",
                "-use_absolute_path",
                "0",
                "-max_pixels",
                &MAX_DECODE_PIXELS.to_string(),
                "-accurate_seek",
                "-ss",
                &seek,
                "-i",
            ])
            .arg(path)
            .args([
                "-map",
                &format!("0:{video}"),
                "-an",
                "-sn",
                "-dn",
                "-fps_mode",
                "passthrough",
                "-vf",
                &format!(
                    "trim=start_frame={ordinal}:end_frame={},scale={width}:{height}:flags=bilinear,setsar=1,format=rgba",
                    ordinal + 1
                ),
                "-frames:v",
                "1",
                "-threads",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
        let data = checked_output(process, "FFmpeg native program frame", bytes, FRAME_TIMEOUT)?;
        ensure!(
            data.len() == bytes,
            "Incomplete native program frame {frame}"
        );
        Ok(data)
    }

    /// Stream one clip as sampled RGBA preview frames. The consumer controls
    /// pacing; return false from the callback or set cancel to release FFmpeg.
    pub fn play_preview(
        &self,
        clip: &Clip,
        source_ms: u64,
        width: u32,
        height: u32,
        fps: u32,
        cancel: &AtomicBool,
        mut on_frame: impl FnMut(u64, Vec<u8>) -> bool,
    ) -> Result<()> {
        let plan = FramePlan::new(clip, source_ms, width, height, fps)?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let (path, metadata) = local_file(&clip.media.path)?;
        let probe = self.probe_local(&path, &metadata, true)?;
        let stride = u64::from(fps).div_ceil(12);
        let sample_count = (plan.total_frames - plan.index).div_ceil(stride);
        for fallback in plan.attempts() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let process =
                self.frame_process(&path, probe.video, &plan, fallback, stride, sample_count);
            let status = stream_output(process, plan.bytes, cancel, |sequence, bytes| {
                let timestamp = if sequence == 0 {
                    source_ms
                } else {
                    let frame = plan.index + sequence * stride;
                    (clip.in_ms + (frame * 1000).div_ceil(u64::from(fps))).min(clip.out_ms - 1)
                };
                on_frame(timestamp, bytes)
            })
            .with_context(|| format!("Could not play {}", path.display()))?;
            match status {
                None => return Ok(()), // canceled by caller
                Some(0) => continue,   // no frames; try the same sparse-source fallback as export
                Some(read) => {
                    ensure!(
                        read == sample_count,
                        "Preview of {} ended after {read} of {sample_count} expected frames",
                        path.display()
                    );
                    return Ok(());
                }
            }
        }
        bail!(
            "Could not play {}: no decodable video frame",
            path.display()
        );
    }

    fn frame_process(
        &self,
        path: &Path,
        video: u32,
        plan: &FramePlan<'_>,
        mode: FrameMode,
        stride: u64,
        count: u64,
    ) -> Command {
        let clip = plan.clip;
        let (seek_ms, start, trim) = match mode {
            FrameMode::Window => (
                clip.in_ms,
                plan.window_start,
                format!(
                    "trim=end={},setpts=PTS-STARTPTS",
                    seconds(clip.duration_ms())
                ),
            ),
            FrameMode::Full => (
                clip.in_ms,
                0,
                format!(
                    "trim=end={},setpts=PTS-STARTPTS",
                    seconds(clip.duration_ms())
                ),
            ),
            FrameMode::Previous => (
                0,
                0,
                format!(
                    "tpad=stop_mode=clone:stop=-1,trim=end={},setpts=PTS-{}/TB",
                    seconds(clip.out_ms),
                    seconds(clip.in_ms)
                ),
            ),
            FrameMode::Next => (
                clip.in_ms,
                0,
                "trim=end_frame=1,setpts=PTS-STARTPTS".to_owned(),
            ),
        };
        // CFR is anchored at the clip start. The only history removed here is
        // older than every possible contributor to the first requested frame.
        let seek = seconds(seek_ms);
        let target = plan.index - start;
        let graph = format!(
            "{trim},fps=fps={fps}:start_time=0:eof_action=pass,trim=start_frame={start},{canvas}{trail},tpad=stop_mode=clone:stop=-1,select=gte(n\\,{target})*not(mod(n-{target}\\,{stride}))",
            fps = plan.fps,
            canvas = canvas_filter(plan.width, plan.height),
            trail = trail_filter(clip.blur_frames),
        );
        let mut process = command(&self.ffmpeg);
        process
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-threads",
                "2",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                INPUT_FORMATS,
                "-max_pixels",
                &MAX_DECODE_PIXELS.to_string(),
                "-ss",
                &seek,
                "-i",
            ])
            .arg(path)
            .args([
                "-map",
                &format!("0:{video}"),
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &graph,
                "-frames:v",
                &count.to_string(),
                "-fps_mode",
                "passthrough",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "rgba",
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
        process
    }
}

const FRAME_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy)]
enum FrameMode {
    Window,
    Full,
    Previous,
    Next,
}

struct FramePlan<'a> {
    clip: &'a Clip,
    width: u32,
    height: u32,
    fps: u32,
    index: u64,
    window_start: u64,
    total_frames: u64,
    bytes: usize,
}

impl<'a> FramePlan<'a> {
    fn new(clip: &'a Clip, source_ms: u64, width: u32, height: u32, fps: u32) -> Result<Self> {
        ensure!(
            (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && width % 2 == 0
                && height % 2 == 0,
            "Preview canvas width and height must be even and between 2 and 8192 pixels"
        );
        let pixels = u64::from(width) * u64::from(height);
        ensure!(
            pixels <= MAX_PREVIEW_PIXELS,
            "Preview canvas exceeds {MAX_PREVIEW_PIXELS} pixels"
        );
        ensure!(
            (1..=240).contains(&fps),
            "Preview FPS must be between 1 and 240"
        );
        ensure!(
            clip.blur_frames == 0 || (2..=12).contains(&clip.blur_frames),
            "Preview motion trail must be off or use 2–12 frames"
        );
        ensure!(
            clip.in_ms < clip.out_ms
                && clip.out_ms <= clip.media.duration_ms
                && clip.out_ms <= MAX_DURATION_MS,
            "Invalid source trim range {}..{} ms",
            clip.in_ms,
            clip.out_ms
        );
        ensure!(
            (clip.in_ms..clip.out_ms).contains(&source_ms),
            "Preview position {source_ms} ms is outside the clip ({}..{} ms)",
            clip.in_ms,
            clip.out_ms
        );
        let index = (source_ms - clip.in_ms) * u64::from(fps) / 1000;
        let window_start = index.saturating_sub(u64::from(clip.blur_frames.saturating_sub(1)));
        let total_frames = (clip.duration_ms() * u64::from(fps)).div_ceil(1000);
        Ok(Self {
            clip,
            width,
            height,
            fps,
            index,
            window_start,
            total_frames,
            bytes: (pixels * 4) as usize,
        })
    }

    fn attempts(&self) -> impl Iterator<Item = FrameMode> {
        // If a container's reported length extends past the video, holding
        // the last frame only works when at least one frame enters the filter.
        // If no frame exists at all inside a tiny trim, use the display frame
        // at the in-point or the first available frame after it.
        [
            Some(FrameMode::Window),
            (self.window_start > 0).then_some(FrameMode::Full),
            (self.clip.in_ms > 0).then_some(FrameMode::Previous),
            Some(FrameMode::Next),
        ]
        .into_iter()
        .flatten()
    }
}

/// Fit to display aspect ratio (including source sample aspect ratio), then
/// letterbox on an opaque black, square-pixel canvas. Keep YUV geometry even.
pub(crate) fn canvas_filter(width: u32, height: u32) -> String {
    format!(
        "scale=w='max(2,trunc(min({width},{height}*dar)/2)*2)':h='max(2,trunc(min({height},{width}/dar)/2)*2)',setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,format=yuv420p"
    )
}

/// RGB24 has code range 0..255 at this boundary. Matrix and range are
/// applied by this scaler, not inferred from a later Program monitor or
/// supplied as a metadata-only retag. Primaries/TRC do not get transformed.
pub(crate) const SDR_LUT_TO_RGB24: &str = concat!(
    "scale=iw:ih:flags=bilinear+accurate_rnd:in_color_matrix=bt709:",
    "in_range=tv:out_range=pc,format=rgb24"
);

/// Same native aspect fit as canvas_filter, but with an explicit BT.709
/// limited-range conversion of the proved full-range RGB branch. Keep this
/// local to the one bound video input; do not relabel the entire programme.
pub(crate) fn sdr_lut_canvas_filter(width: u32, height: u32) -> String {
    format!(
        "scale=w='max(2,trunc(min({width},{height}*dar)/2)*2)':h='max(2,trunc(min({height},{width}/dar)/2)*2)':flags=bilinear+accurate_rnd:in_range=pc:out_color_matrix=bt709:out_range=tv,format=yuv420p,setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709"
    )
}

/// Source stream metadata and decoded frames are both checked by the same
/// selected-stream CFR inspection. yuv420p explicitly establishes 8 bits;
/// an absent optional bit-depth tag is not an inferred color tag.
pub(crate) fn verify_sdr_lut_signal(video: &Value, header: bool) -> Result<()> {
    if header {
        ensure!(
            video["codec_name"].as_str() == Some("h264")
                && video["field_order"].as_str() == Some("progressive"),
            "SDR LUT требует прогрессивный исходный H.264 в MP4/MOV"
        );
        let depth = &video["bits_per_raw_sample"];
        ensure!(
            depth.is_null() || matches!(depth.as_str(), Some("8")) || depth.as_u64() == Some(8),
            "SDR LUT требует 8-битный исходник"
        );
        let rotation = &video["tags"]["rotate"];
        ensure!(
            rotation.is_null() || matches!(rotation.as_str(), Some("0" | "0.000000")),
            "SDR LUT не поддерживает поворот исходника"
        );
    }
    ensure!(
        video["pix_fmt"].as_str() == Some("yuv420p")
            && video["sample_aspect_ratio"].as_str() == Some("1:1"),
        "SDR LUT требует 8-битный YUV420 и явные квадратные пиксели (SAR 1:1)"
    );
    ensure!(
        video["color_space"].as_str() == Some("bt709")
            && video["color_transfer"].as_str() == Some("bt709")
            && video["color_primaries"].as_str() == Some("bt709")
            && video["color_range"].as_str() == Some("tv"),
        "SDR LUT требует явные теги BT.709 (matrix/transfer/primaries) и ограниченный диапазон TV; HDR и неполные теги не поддерживаются"
    );
    if let Some(side_data) = video["side_data_list"].as_array() {
        for field in side_data {
            ensure!(
                field["rotation"].is_null()
                    && matches!(
                        field["side_data_type"].as_str(),
                        Some("H.26[45] User Data Unregistered SEI message" | "GOP timecode" | "S12M timecode" | "A53 Closed Captions")
                    ),
                "SDR LUT не поддерживает матрицу отображения, HDR или неизвестные дополнительные данные исходника"
            );
        }
    }
    Ok(())
}

pub(crate) fn trail_filter(frames: u8) -> String {
    if frames < 2 {
        String::new()
    } else {
        format!(",tmix=frames={frames}:weights=1")
    }
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

fn bin(tool: &str) -> String {
    format!("{tool}{}", env::consts::EXE_SUFFIX)
}

fn discover_ffplay(ffmpeg: &Path, ffprobe: &Path) -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let next_to_app = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let directories = [
        ffmpeg.parent().map(Path::to_path_buf),
        ffprobe.parent().map(Path::to_path_buf),
        next_to_app,
    ];
    let mut found = std::collections::HashSet::new();
    directories
        .into_iter()
        .flatten()
        .chain(env::split_paths(&path))
        .filter(|directory| !directory.as_os_str().is_empty())
        .map(|directory| directory.join(bin("ffplay")))
        .find_map(|candidate| {
            if found.insert(candidate.clone()) && candidate.is_file() {
                verify_binary(candidate, "ffplay").ok()
            } else {
                None
            }
        })
}

fn verify_binary(path: PathBuf, name: &str) -> Result<PathBuf> {
    ensure!(path.is_file(), "{} not found", path.display());
    let path = path
        .canonicalize()
        .with_context(|| format!("Could not resolve {}", path.display()))?;
    let mut process = command(&path);
    process.arg("-version");
    let bytes = checked_output(process, name, 64 * 1024, Duration::from_secs(6))
        .with_context(|| format!("Cannot run {}", path.display()))?;
    let header = format!("{name} version ");
    ensure!(
        bytes.starts_with(header.as_bytes()),
        "{} is not a working {name} executable",
        path.display()
    );
    Ok(path)
}

pub(crate) fn local_file(path: &Path) -> Result<(PathBuf, Metadata)> {
    ensure!(!path.as_os_str().is_empty(), "No source video selected");
    ensure!(
        is_local(path),
        "Only local video files are supported: {}",
        path.display()
    );
    let path = path.canonicalize().with_context(|| {
        format!(
            "Source video does not exist or is not accessible: {}",
            path.display()
        )
    })?;
    ensure!(
        is_local(&path),
        "Only local video files are supported: {}",
        path.display()
    );
    let metadata =
        fs::metadata(&path).with_context(|| format!("Cannot inspect {}", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "Not a non-empty local file: {}",
        path.display()
    );
    Ok((path, metadata))
}

fn baked_program_file(path: &Path) -> Result<(PathBuf, BakedProgramStamp)> {
    ensure!(is_local(path), "Only local baked programs are supported");
    let stamp = BakedProgramStamp::from_path(path)?;
    let (path, metadata) = local_file(path)?;
    ensure!(
        BakedProgramStamp::new(&metadata)? == stamp,
        "Baked program changed on disk; regenerate the program preview"
    );
    Ok((path, stamp))
}

fn exact_program_rgba_bytes(width: u32, height: u32) -> Result<usize> {
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        pixels > 0 && pixels <= MAX_PREVIEW_PIXELS,
        "Exact preview canvas exceeds its pixel budget"
    );
    Ok(usize::try_from(pixels * 4)?)
}

pub(crate) fn is_local(path: &Path) -> bool {
    if path.as_os_str().to_string_lossy().contains("://") {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                return false;
            }
        }
    }
    true
}

fn positive_number(value: &Value) -> Option<f64> {
    finite_number(value).filter(|value| *value > 0.0)
}

fn finite_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|value| value.is_finite())
}

fn unsigned(value: &Value) -> Option<u32> {
    let raw = value.as_u64().or_else(|| value.as_str()?.parse().ok())?;
    u32::try_from(raw).ok()
}

fn tag_duration(value: &Value) -> Option<f64> {
    let mut fields = value.as_str()?.split(':');
    let hours = fields.next()?.parse::<u64>().ok()?;
    let minutes = fields.next()?.parse::<u32>().ok()?;
    let seconds = fields.next()?.parse::<f64>().ok()?;
    if fields.next().is_some() || minutes >= 60 || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    Some(hours as f64 * 3600.0 + f64::from(minutes) * 60.0 + seconds)
}

fn stream_end(stream: &Value, format: &Value) -> Option<f64> {
    let ticks_to_seconds = || {
        let (numerator, denominator) = stream["time_base"].as_str()?.split_once('/')?;
        let (numerator, denominator) = (
            numerator.parse::<u32>().ok()?,
            denominator.parse::<u32>().ok()?,
        );
        if numerator == 0 || denominator == 0 {
            return None;
        }
        Some(
            positive_number(&stream["duration_ts"])? * f64::from(numerator)
                / f64::from(denominator),
        )
    };
    let format_start = finite_number(&format["start_time"]).unwrap_or(0.0);
    let stream_start = finite_number(&stream["start_time"]).unwrap_or(format_start);
    positive_number(&stream["duration"])
        .or_else(ticks_to_seconds)
        .map(|duration| (stream_start - format_start) + duration)
        .or_else(|| tag_duration(&stream["tags"]["DURATION"]).map(|end| end - format_start))
        .filter(|end| end.is_finite() && *end > 0.0)
        .or_else(|| positive_number(&format["duration"]))
}

fn audio_stream(streams: &[Value]) -> Option<(&Value, u32)> {
    streams
        .iter()
        .filter_map(|stream| {
            let codec = stream["codec_name"].as_str()?;
            if stream["codec_type"].as_str() != Some("audio")
                || matches!(codec, "" | "unknown" | "none")
                || unsigned(&stream["channels"]).unwrap_or(0) == 0
            {
                return None;
            }
            Some((stream, unsigned(&stream["index"])?))
        })
        .min_by_key(|(stream, index)| {
            (
                unsigned(&stream["disposition"]["default"]).unwrap_or(0) == 0,
                *index,
            )
        })
}

fn parse_audio(bytes: &[u8]) -> Result<AudioProbe> {
    let data: Value = serde_json::from_slice(bytes).context("FFprobe returned invalid JSON")?;
    let streams = data["streams"]
        .as_array()
        .context("FFprobe did not report media streams")?;
    let (stream, index) = audio_stream(streams).context("No usable audio stream found")?;
    let duration = stream_end(stream, &data["format"])
        .context("The audio does not report a positive duration")?;
    let duration_ms = ((duration * 1000.0 - 1e-6).ceil() as u64).max(1);
    ensure!(
        duration_ms <= MAX_DURATION_MS,
        "Audio duration exceeds seven days"
    );
    Ok(AudioProbe { index, duration_ms })
}

fn pcm_level(pcm: &[u8]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0f64;
    let mut peak = 0u8;
    for &sample in pcm {
        let amplitude = sample.abs_diff(128);
        peak = peak.max(amplitude);
        let a = f64::from(amplitude) / 128.0;
        sum += a * a;
    }
    let rms = (sum / pcm.len() as f64).sqrt();
    (rms * 0.65 + f64::from(peak) / 128.0 * 0.35) as f32
}

fn pcm_envelope(pcm: &[u8], buckets: usize) -> Result<Vec<f32>> {
    ensure!(
        pcm.len() >= 2 && pcm.len() % 2 == 0,
        "FFmpeg returned no complete audio samples"
    );
    let samples = pcm.len() / 2;
    let count = buckets.min(samples);
    Ok((0..count)
        .map(|bucket| {
            let start = bucket * samples / count;
            let end = (bucket + 1) * samples / count;
            pcm_level(&pcm[start * 2..end * 2])
        })
        .collect())
}

/// Share the compositor's selected streams with exact-clock validation.
pub(crate) fn selected_streams_from_probe(bytes: &[u8]) -> Result<(u32, Option<u32>)> {
    let probe = parse_probe(bytes)?;
    Ok((probe.video, probe.audio))
}

fn parse_probe(bytes: &[u8]) -> Result<Probe> {
    let data: Value = serde_json::from_slice(bytes).context("FFprobe returned invalid JSON")?;
    let streams = data["streams"]
        .as_array()
        .context("FFprobe did not report media streams")?;
    let stream = selected_video_stream(streams)?;
    let duration = stream_end(stream, &data["format"])
        .context("The video does not report a positive duration")?;
    // ffprobe durations typically have six decimals. Round only to avoid
    // discarding a genuine sub-ms tail; the tolerance absorbs float noise.
    let duration_ms = ((duration * 1000.0 - 1e-6).ceil() as u64).max(1);
    ensure!(
        duration_ms <= MAX_DURATION_MS,
        "Video duration exceeds seven days"
    );

    let audio = audio_stream(streams).map(|(_, index)| index);
    Ok(Probe {
        video: unsigned(&stream["index"]).context("Invalid video stream index")?,
        audio,
        duration_ms,
        matte_signal: parse_matte_signal(stream),
    })
}

fn has_matte_zscale(stdout: &[u8]) -> Result<bool> {
    let list = std::str::from_utf8(stdout).context("FFmpeg filter list is not UTF-8")?;
    ensure!(
        list.lines().any(|line| line.trim() == "Filters:"),
        "FFmpeg returned no recognizable filter list"
    );
    Ok(list.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace();
        let Some(flags) = fields.next() else {
            return false;
        };
        flags.len() == 3
            && flags
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'.' || b == b"TSC"[i])
            && fields.next() == Some("zscale")
            && fields.next() == Some("V->V")
    }))
}

fn parse_matte_signal(stream: &Value) -> MatteSignal {
    let pix_fmt = stream["pix_fmt"].as_str().unwrap_or_default();
    let rgb = matches!(
        pix_fmt,
        "rgb24"
            | "bgr24"
            | "rgba"
            | "bgra"
            | "argb"
            | "abgr"
            | "gbrp"
            | "gbrap"
            | "rgb0"
            | "bgr0"
            | "0rgb"
            | "0bgr"
    );
    let standard_yuv_or_gray = matches!(
        pix_fmt,
        "yuv420p"
            | "yuv422p"
            | "yuv444p"
            | "yuvj420p"
            | "yuvj422p"
            | "yuvj444p"
            | "yuva420p"
            | "yuva422p"
            | "yuva444p"
            | "nv12"
            | "nv21"
            | "gray"
    );
    let depth = &stream["bits_per_raw_sample"];
    let unknown_depth = depth.is_null() || depth.as_str() == Some("N/A");
    if !(rgb || standard_yuv_or_gray)
        || !(unknown_depth || matches!(strict_header_integer(depth), Some(0 | 8)))
    {
        return MatteSignal::UnsupportedPixelFormat;
    }

    fn tag(value: &Value) -> &str {
        match value {
            Value::Null => "unknown",
            Value::String(s) if matches!(s.as_str(), "unspecified" | "N/A") => "unknown",
            Value::String(s) => s,
            _ => "invalid",
        }
    }

    if !matches!(tag(&stream["color_range"]), "unknown" | "pc" | "tv") {
        return MatteSignal::UnsupportedRange;
    }
    if !matches!(
        tag(&stream["color_primaries"]),
        "unknown" | "bt709" | "smpte170m" | "bt470bg"
    ) || !matches!(
        tag(&stream["color_transfer"]),
        "unknown" | "bt709" | "smpte170m" | "gamma22" | "gamma28" | "iec61966-2-1"
    ) {
        return MatteSignal::UnsupportedSdrTags;
    }
    match tag(&stream["color_space"]) {
        "unknown" => MatteSignal::Unspecified,
        "bt709" => MatteSignal::Bt709,
        "smpte170m" => MatteSignal::Smpte170m,
        "gbr" if rgb => MatteSignal::Rgb,
        _ => MatteSignal::UnsupportedMatrix,
    }
}

fn selected_video_stream(streams: &[Value]) -> Result<&Value> {
    let has_codec = |stream: &Value| {
        stream["codec_name"]
            .as_str()
            .is_some_and(|codec| !matches!(codec, "" | "unknown" | "none"))
    };
    let flag =
        |stream: &Value, name: &str| unsigned(&stream["disposition"][name]).unwrap_or(0) != 0;
    let dimensions = |stream: &Value| {
        let (width, height) = (unsigned(&stream["width"])?, unsigned(&stream["height"])?);
        if width == 0
            || height == 0
            || width > 16384
            || height > 16384
            || u64::from(width) * u64::from(height) > MAX_DECODE_PIXELS
        {
            return None;
        }
        Some(())
    };

    streams
        .iter()
        .filter(|stream| {
            stream["codec_type"].as_str() == Some("video")
                && has_codec(stream)
                && unsigned(&stream["index"]).is_some()
                && dimensions(stream).is_some()
                && !flag(stream, "attached_pic")
                && !flag(stream, "timed_thumbnails")
                && !flag(stream, "still_image")
        })
        .min_by_key(|stream| (!flag(stream, "default"), unsigned(&stream["index"])))
        .context(
            "No usable video stream found (audio-only files and cover pictures are not videos)",
        )
}

fn strict_header_integer(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let digits = value.as_str()?;
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    })
}

fn strict_header_rate(value: &Value) -> Option<(u32, u32)> {
    let (numerator, denominator) = value.as_str()?.split_once('/')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(numerator) || !digits(denominator) {
        return None;
    }
    let numerator: u32 = numerator.parse().ok()?;
    let denominator: u32 = denominator.parse().ok()?;
    (numerator > 0 && denominator > 0).then_some((numerator, denominator))
}

fn strict_zero_origin(value: &Value) -> bool {
    if value.as_u64() == Some(0) {
        return true;
    }
    value.as_str().is_some_and(|s| {
        s == "0"
            || s.strip_prefix("0.")
                .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b == b'0'))
    })
}

fn parse_baked_program(bytes: &[u8], fps: u32) -> Result<(Probe, ProgramClock)> {
    ProgramClock::new(fps, 1)?;
    let data: Value =
        serde_json::from_slice(bytes).context("FFprobe returned invalid program JSON")?;
    let format = &data["format"];
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|name| name.split(',').any(|part| part == "mp4"))
            && matches!(
                format["tags"]["major_brand"].as_str(),
                Some(
                    "isom"
                        | "iso2"
                        | "iso3"
                        | "iso4"
                        | "iso5"
                        | "iso6"
                        | "iso7"
                        | "iso8"
                        | "iso9"
                        | "mp41"
                        | "mp42"
                        | "avc1"
                )
            ),
        "Expected an app-owned MP4 program bake"
    );
    // FFmpeg input -ss is relative to the file's presentation origin,
    // so the container and the selected video both have to start at zero.
    ensure!(
        strict_zero_origin(&format["start_time"]),
        "Baked MP4 must have a known zero container origin"
    );
    let streams = data["streams"]
        .as_array()
        .context("FFprobe did not report program media streams")?;
    let video = selected_video_stream(streams)?;
    ensure!(
        strict_header_integer(&video["start_pts"]) == Some(0),
        "Baked program video must have a known zero presentation origin"
    );
    ensure!(
        strict_header_rate(&video["time_base"]) == Some((1, fps)),
        "Baked program video time base must be exactly 1/{fps}"
    );
    let (num, den) = strict_header_rate(&video["avg_frame_rate"])
        .context("Baked program video is missing its exact average rate")?;
    ensure!(
        u64::from(num) == u64::from(fps) * u64::from(den),
        "Baked program video average rate must match {fps} fps"
    );
    let frames = strict_header_integer(&video["duration_ts"])
        .context("Baked program video is missing its exact track duration")?;
    let clock = ProgramClock::new(fps, frames)?;
    if let Some(reported) = video.get("nb_frames").filter(|v| v.as_str() != Some("N/A")) {
        ensure!(
            strict_header_integer(reported) == Some(frames),
            "Baked program video frame count does not match its exact track duration"
        );
    }
    // Only the chosen video track controls programme length; an AAC
    // tail or the container's rounded duration must not invent frames.
    let duration_ms = (u128::from(frames) * 1_000).div_ceil(u128::from(fps));
    ensure!(
        duration_ms <= u128::from(MAX_DURATION_MS),
        "Baked program video duration exceeds seven days"
    );
    Ok((
        Probe {
            video: unsigned(&video["index"]).context("Invalid program video stream index")?,
            audio: audio_stream(streams).map(|(_, index)| index),
            duration_ms: duration_ms as u64,
            matte_signal: parse_matte_signal(video),
        },
        clock,
    ))
}

struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

fn capture(mut pipe: impl Read, cap: usize) -> io::Result<Capture> {
    let mut bytes = Vec::with_capacity(cap.min(64 * 1024));
    let mut buffer = [0; 8192];
    let mut truncated = false;
    loop {
        let n = match pipe.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        let keep = n.min(cap - bytes.len());
        bytes.extend_from_slice(&buffer[..keep]);
        truncated |= keep < n;
    }
    Ok(Capture { bytes, truncated })
}

fn stream_output(
    mut process: Command,
    frame_len: usize,
    cancel: &AtomicBool,
    mut on_frame: impl FnMut(u64, Vec<u8>) -> bool,
) -> Result<Option<u64>> {
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start FFmpeg playback")?;
    let mut stdout = child.stdout.take().context("Missing playback stdout")?;
    let stderr = child.stderr.take().context("Missing playback stderr")?;
    let (sender, receiver) = mpsc::sync_channel(2);
    thread::scope(|scope| {
        let reader = scope.spawn(move || -> io::Result<()> {
            loop {
                let mut frame = vec![0; frame_len];
                match stdout.read(&mut frame) {
                    Ok(0) => return Ok(()),
                    Ok(n) => stdout.read_exact(&mut frame[n..])?,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
                if sender.send(frame).is_err() {
                    return Ok(());
                }
            }
        });
        let diagnostics = scope.spawn(|| capture(stderr, STDERR_LIMIT));
        // Release the channel and FFmpeg before resuming a consumer panic.
        // Otherwise unwinding through thread::scope could wait on a full pipe.
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Option<u64>> {
                let mut frame_count = 0;
                let mut deadline = Instant::now() + FRAME_TIMEOUT;
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    match receiver.recv_timeout(Duration::from_millis(20)) {
                        Ok(frame) => {
                            if !on_frame(frame_count, frame) {
                                return Ok(None);
                            }
                            frame_count += 1;
                            deadline = Instant::now() + FRAME_TIMEOUT;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(Some(frame_count)),
                        Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                            bail!(
                                "FFmpeg playback did not produce a frame for {} seconds",
                                FRAME_TIMEOUT.as_secs()
                            )
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            }));
        drop(receiver);
        let status = if matches!(result, Ok(Ok(Some(_)))) {
            wait_bounded(&mut child, "FFmpeg playback", Duration::from_secs(5))
        } else {
            let _ = child.kill();
            child
                .wait()
                .context("Cannot wait for the stopped preview process")
        };
        let read = reader.join();
        let stderr = diagnostics.join();
        let outcome = match result {
            Ok(outcome) => outcome?,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        match outcome {
            None => Ok(None),
            Some(frames) => {
                let stderr = stderr.map_err(|_| anyhow!("Could not collect playback errors"))??;
                ensure_success(status?, &stderr, "FFmpeg playback")?;
                read.map_err(|_| anyhow!("Could not collect playback frames"))??;
                Ok(Some(frames))
            }
        }
    })
}

fn wait_bounded(
    child: &mut std::process::Child,
    label: &str,
    timeout: Duration,
) -> Result<ExitStatus> {
    wait_bounded_with_cancel(child, label, timeout, None)
}

pub(crate) fn wait_bounded_with_cancel(
    child: &mut Child,
    label: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{label} canceled");
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(6)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{label} timed out after {} seconds", timeout.as_secs());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("Could not wait for subprocess");
            }
        }
    }
}

fn ensure_success(status: ExitStatus, stderr: &Capture, label: &str) -> Result<()> {
    if !status.success() {
        let diagnostic = String::from_utf8_lossy(&stderr.bytes);
        let diagnostic = diagnostic.trim();
        if diagnostic.is_empty() {
            bail!("{label} exited unsuccessfully ({status})");
        }
        let suffix = if stderr.truncated { " …" } else { "" };
        bail!("{label} exited unsuccessfully ({status}): {diagnostic}{suffix}");
    }
    Ok(())
}

fn checked_output(process: Command, label: &str, cap: usize, timeout: Duration) -> Result<Vec<u8>> {
    checked_output_with_cancel(process, label, cap, timeout, None)
}

pub(crate) fn checked_output_with_cancel(
    mut process: Command,
    label: &str,
    cap: usize,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>> {
    ensure!(
        !cancel.is_some_and(|stop| stop.load(Ordering::Relaxed)),
        "{label} canceled"
    );
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Could not start {label}"))?;
    let stdout = child.stdout.take().context("Missing subprocess stdout")?;
    let stderr = child.stderr.take().context("Missing subprocess stderr")?;
    let (status, stdout, stderr) = thread::scope(|scope| {
        let output = scope.spawn(|| capture(stdout, cap));
        let error = scope.spawn(|| capture(stderr, STDERR_LIMIT));
        let status = wait_bounded_with_cancel(&mut child, label, timeout, cancel);
        (status, output.join(), error.join())
    });
    let status = status?;
    let stdout = stdout.map_err(|_| anyhow!("Could not collect {label} output"))??;
    let stderr = stderr.map_err(|_| anyhow!("Could not collect {label} errors"))??;
    ensure_success(status, &stderr, label)?;
    ensure!(!stdout.truncated, "{label} returned more than {cap} bytes");
    Ok(stdout.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Result<Probe> {
        parse_probe(&serde_json::to_vec(&value)?)
    }

    #[test]
    fn reviewed_job_isolates_audio_cache_and_targets_only_the_verified_eviction() -> Result<()> {
        let tools = MediaTools::discover()?;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("guarded original.wav");
        let other = dir.path().join("other original.wav");
        let old = CachedAudioProbe {
            size: 1234,
            modified: SystemTime::UNIX_EPOCH,
            probe: AudioProbe {
                index: 1,
                duration_ms: 311,
            },
        };
        {
            let mut shared = tools.audio_cache.lock().unwrap();
            shared.insert(target.clone(), old);
            shared.insert(other.clone(), old);
        }
        let branch = tools.isolated_audio_probe_cache();
        assert_eq!(branch.ffmpeg(), tools.ffmpeg());
        assert_eq!(branch.ffprobe(), tools.ffprobe());
        assert!(Arc::ptr_eq(&branch.cache, &tools.cache));
        assert!(Arc::ptr_eq(&branch.exact_cfr_cache, &tools.exact_cfr_cache));
        assert!(!Arc::ptr_eq(&branch.audio_cache, &tools.audio_cache));
        assert!(branch.audio_cache.lock().unwrap().is_empty());
        let refreshed = CachedAudioProbe {
            probe: AudioProbe {
                index: 2,
                duration_ms: 714,
            },
            ..old
        };
        branch
            .audio_cache
            .lock()
            .unwrap()
            .insert(target.clone(), refreshed);
        assert_eq!(tools.audio_cache.lock().unwrap()[&target].probe.index, 1);
        tools.evict_audio_probe_for_canonical(&target);
        let shared = tools.audio_cache.lock().unwrap();
        assert!(!shared.contains_key(&target));
        assert!(shared.contains_key(&other));
        assert_eq!(branch.audio_cache.lock().unwrap()[&target].probe.index, 2);
        Ok(())
    }

    #[test]
    fn primary_video_prefers_default_and_skips_covers_and_unusable_streams() {
        let probe = parse(json!({
            "streams": [
                {"index": 0, "codec_type": "audio", "codec_name": "aac", "channels": 2},
                {"index": 1, "codec_type": "video", "codec_name": "mjpeg", "width": 500, "height": 500, "disposition": {"attached_pic": 1}},
                {"index": 2, "codec_type": "video", "codec_name": "h264", "width": 0, "height": 720, "disposition": {"default": 1}},
                {"index": 3, "codec_type": "video", "codec_name": "vp9", "width": 1280, "height": 720},
                {"index": 4, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080, "disposition": {"default": 1}, "start_time": "1.5", "duration": "3.120"}
            ],
            "format": {"duration": "24.0", "start_time": "1.0"}
        })).unwrap();
        assert_eq!(
            (probe.video, probe.audio, probe.duration_ms),
            (4, Some(0), 3620)
        );
    }

    #[test]
    fn matte_admission_is_strict_and_uses_the_same_default_video_stream() {
        let signal = |pix, range, matrix, primaries, transfer, depth| {
            parse_matte_signal(&json!({
                "pix_fmt": pix, "color_range": range, "color_space": matrix,
                "color_primaries": primaries, "color_transfer": transfer, "bits_per_raw_sample": depth,
            }))
        };
        use MatteSignal::*;
        assert_eq!(
            parse_matte_signal(&json!({"pix_fmt":"yuv420p"})),
            Unspecified
        );
        assert_eq!(
            signal("yuvj420p", "pc", "N/A", "unknown", "unknown", "8"),
            Unspecified
        );
        assert_eq!(
            signal("yuv420p", "tv", "bt709", "bt709", "bt709", "8"),
            Bt709
        );
        assert_eq!(
            signal("argb", "pc", "gbr", "bt709", "iec61966-2-1", "8"),
            Rgb
        );
        assert_eq!(
            signal("yuv420p", "tv", "gbr", "bt709", "bt709", "8"),
            UnsupportedMatrix
        );
        assert_eq!(
            signal("yuv420p", "tv", "smpte170m", "smpte170m", "bt709", "8"),
            Smpte170m
        );
        assert_eq!(
            signal("yuv420p10le", "tv", "bt709", "bt709", "bt709", "N/A"),
            UnsupportedPixelFormat
        );
        assert_eq!(
            signal("yuv420p", "tv", "bt709", "bt709", "bt709", "10"),
            UnsupportedPixelFormat
        );
        assert_eq!(
            signal("yuva420p", "typo", "unknown", "unknown", "unknown", "0"),
            UnsupportedRange
        );
        assert_eq!(
            signal("yuv420p", "tv", "unknown", "bt2020", "bt709", "8"),
            UnsupportedSdrTags
        );
        assert_eq!(
            signal("yuv420p", "tv", "unknown", "bt709", "smpte2084", "8"),
            UnsupportedSdrTags
        );
        assert_eq!(
            signal("yuv420p", "tv", "unknown", "bt709", "arib-std-b67", "8"),
            UnsupportedSdrTags
        );
        assert!(Bt709.check(TrackMatteInput::Primary).is_ok());
        assert!(Smpte170m.check(TrackMatteInput::Primary).is_ok());
        assert!(Smpte170m.check(TrackMatteInput::Overlay).is_ok());
        assert!(Rgb.check(TrackMatteInput::Primary).is_err());
        assert!(UnsupportedMatrix.check(TrackMatteInput::Primary).is_err());
        assert!(Bt709.check(TrackMatteInput::Overlay).is_ok());
        assert!(Rgb.check(TrackMatteInput::Overlay).is_ok());
        assert!(Unspecified.check(TrackMatteInput::Primary).is_ok());

        let probe = parse(json!({
            "streams": [
                {"index":0,"codec_type":"video","codec_name":"h264","width":320,"height":180,"pix_fmt":"yuv420p"},
                {"index":1,"codec_type":"video","codec_name":"h264","width":320,"height":180,
                 "disposition":{"default":1},"pix_fmt":"yuv420p","color_range":"tv",
                 "color_space":"bt709","color_primaries":"bt709","color_transfer":"bt709"},
                {"index":2,"codec_type":"audio","codec_name":"aac","channels":2}
            ],
            "format":{"duration":"3.5"}
        })).unwrap();
        assert_eq!(
            (probe.video, probe.audio, probe.matte_signal),
            (1, Some(2), Bt709)
        );
    }

    #[test]
    fn real_matte_header_reuses_cached_selected_stream_and_detects_replaced_source() -> Result<()> {
        let mut tools = MediaTools::discover()?;
        let root = tempfile::tempdir()?;
        let input = root.path().join("two-legitimate-video-streams.mkv");
        let out = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x48:r=24:d=0.25",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x48:r=24:d=0.25",
                "-map",
                "0:v:0",
                "-map",
                "1:v:0",
                "-c:v",
                "ffv1",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-disposition:v:0",
                "0",
                "-disposition:v:1",
                "default",
                "-color_range:v:1",
                "tv",
                "-colorspace:v:1",
                "bt709",
                "-color_primaries:v:1",
                "bt709",
                "-color_trc:v:1",
                "bt709",
            ])
            .arg(&input)
            .output()?;
        ensure!(
            out.status.success(),
            "Fixture creation: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Warm the ordinary selected-stream cache; subsequent matte admission
        // must reuse its observed header without starting a second FFprobe.
        assert_eq!(tools.stream_indices(&input)?, (1, None));
        tools.ffprobe = root.path().join("not-an-executable");
        let cancel = AtomicBool::new(false);
        let source = tools.track_matte_source(&input, TrackMatteInput::Overlay, &cancel)?;
        assert_eq!(source.streams(), (1, None));
        source.revalidate()?;
        assert_eq!(
            tools
                .track_matte_source(&input, TrackMatteInput::Primary, &cancel)?
                .streams(),
            (1, None)
        );
        let stopped = AtomicBool::new(true);
        assert!(tools
            .track_matte_source(&input, TrackMatteInput::Overlay, &stopped)
            .is_err());

        #[cfg(unix)]
        {
            // Same path, byte count and restored mtime are insufficient:
            // this replaced inode must never receive the old approval.
            let modified = fs::metadata(&input)?.modified()?;
            let witness = root.path().join("replacement.mkv");
            fs::copy(&input, &witness)?;
            fs::File::options()
                .write(true)
                .open(&witness)?
                .set_times(fs::FileTimes::new().set_modified(modified))?;
            fs::rename(witness, &input)?;
            assert_eq!(fs::metadata(&input)?.modified()?, modified);
            assert!(source.revalidate().is_err());
            assert!(tools
                .track_matte_source(&input, TrackMatteInput::Overlay, &cancel)
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn matte_filter_list_probe_is_bounded_and_only_successful_observation_is_cached() -> Result<()>
    {
        assert!(has_matte_zscale(
            b"Filters:\n .SC zscale V->V Scale and resample colors.\n"
        )?);
        assert!(!has_matte_zscale(
            b"Filters:\n ... scale V->V zscale alternative\n"
        )?);
        assert!(!has_matte_zscale(
            b"Filters:\n ... zscale A->A Not the video filter\n"
        )?);
        assert!(has_matte_zscale(b"unrecognized output mentioning zscale").is_err());

        let mut tools = MediaTools::discover()?;
        let root = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        let stopped = AtomicBool::new(true);
        assert!(tools.require_track_matte_filters(&stopped).is_err());
        assert!(tools.matte_zscale.get().is_none());

        let binary = tools.ffmpeg.clone();
        tools.ffmpeg = root.path().join("not-an-executable");
        assert!(tools.require_track_matte_filters(&cancel).is_err());
        assert!(tools.matte_zscale.get().is_none());
        tools.ffmpeg = binary;
        let native = command(&tools.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-filters"])
            .output()?;
        ensure!(
            native.status.success(),
            "Cannot read native FFmpeg capability list"
        );
        let expected = has_matte_zscale(&native.stdout)?;
        assert_eq!(tools.require_track_matte_filters(&cancel).is_ok(), expected);
        assert_eq!(tools.matte_zscale.get().copied(), Some(expected));
        tools.ffmpeg = root.path().join("not-an-executable");
        assert_eq!(tools.require_track_matte_filters(&cancel).is_ok(), expected);
        Ok(())
    }

    #[test]
    fn rejects_audio_only_or_cover_art() {
        assert!(parse(json!({
            "streams": [
                {"index": 0, "codec_type": "audio", "codec_name": "opus", "channels": 2},
                {"index": 1, "codec_type": "video", "codec_name": "png", "width": 1280, "height": 720, "disposition": {"attached_pic": 1}}
            ],
            "format": {"duration": "24.0"}
        })).unwrap_err().to_string().contains("No usable video"));
    }

    #[test]
    fn reads_duration_from_ticks_then_tags_then_container() {
        for (fields, expected) in [
            (json!({"duration_ts": 3, "time_base": "1/2"}), 1500),
            (json!({"tags": {"DURATION": "00:00:02.011000000"}}), 2011),
            (
                json!({"duration": "N/A", "duration_ts": 12, "time_base": "1/0"}),
                4210,
            ),
        ] {
            let mut stream = json!({"index": 2, "codec_type": "video", "codec_name": "ffv1", "width": 1920, "height": 1080});
            stream
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let probe =
                parse(json!({"streams": [stream], "format": {"duration": "4.21"}})).unwrap();
            assert_eq!(probe.duration_ms, expected);
            assert_eq!(probe.audio, None);
        }
    }

    #[test]
    fn rejects_missing_or_infinite_duration_and_remote_urls() {
        let stream = json!({"index": 2, "codec_type": "video", "codec_name": "h264", "width": 10, "height": 10});
        assert!(parse(json!({"streams": [stream.clone()]})).is_err());
        assert!(parse(json!({"streams": [stream], "format": {"duration": "inf"}})).is_err());
        assert!(!is_local(Path::new("https://example.net/test.mp4")));
        assert!(is_local(Path::new("not a url.mp4")));
    }

    fn program_header() -> Value {
        json!({
            "streams": [
                {"index": 0, "codec_type": "audio", "codec_name": "aac", "channels": 2, "duration": "99.99"},
                {"index": 1, "codec_type": "video", "codec_name": "mjpeg", "width": 640, "height": 480,
                 "disposition": {"default": 1, "attached_pic": 1}},
                {"index": 2, "codec_type": "video", "codec_name": "h264", "width": 640, "height": 480,
                 "start_pts": 0, "duration_ts": "133", "time_base": "1/120", "avg_frame_rate": "120/1",
                 "nb_frames": "133", "duration": "999.0"}
            ],
            "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "start_time": "0.000000",
                       "duration": "987.0", "tags": {"major_brand": "isom"}}
        })
    }

    fn program(value: &Value, fps: u32) -> Result<(Probe, ProgramClock)> {
        parse_baked_program(&serde_json::to_vec(value)?, fps)
    }

    #[test]
    fn baked_header_uses_only_exact_selected_video_track_for_count() {
        let mut header = program_header();
        let (p, clock) = program(&header, 120).unwrap();
        assert_eq!((p.video, p.audio, p.duration_ms), (2, Some(0), 1109));
        assert_eq!((clock.fps(), clock.frames()), (120, 133));
        assert!(program(&header, 60).is_err());
        assert!(program(&header, 0).is_err());
        assert!(program(&header, 241).is_err());

        header["streams"][2]
            .as_object_mut()
            .unwrap()
            .remove("nb_frames");
        assert_eq!(program(&header, 120).unwrap().1.frames(), 133);
        header["streams"][2]["nb_frames"] = json!("N/A");
        assert_eq!(program(&header, 120).unwrap().1.frames(), 133);
        header["streams"][2]
            .as_object_mut()
            .unwrap()
            .remove("duration_ts");
        assert!(
            program(&header, 120).is_err(),
            "never infer count from rounded media duration"
        );
    }

    #[test]
    fn baked_header_rejects_foreign_nonzero_mismatched_and_overflowing_tracks() {
        for (field, invalid) in [
            ("time_base", json!("1/240")),
            ("time_base", json!("2/240")),
            ("time_base", json!("1/0")),
            ("avg_frame_rate", json!("30000/1001")),
            ("avg_frame_rate", json!("120/0")),
            ("start_pts", json!(-1)),
            ("start_pts", json!("1")),
            ("start_pts", json!(null)),
            ("duration_ts", json!(0)),
            ("duration_ts", json!(u64::MAX)),
            ("duration_ts", json!("18446744073709551616")),
            ("duration_ts", json!("133.0")),
            ("nb_frames", json!("132")),
            ("nb_frames", json!(null)),
            ("nb_frames", json!("oops")),
        ] {
            let mut header = program_header();
            header["streams"][2][field] = invalid;
            assert!(
                program(&header, 120).is_err(),
                "accepted invalid {field}: {header}"
            );
        }
        let mut header = program_header();
        header["format"]["start_time"] = json!("-0.000001");
        assert!(program(&header, 120).is_err());
        header["format"]["start_time"] = json!("0.000000");
        header["format"]["format_name"] = json!("matroska,webm");
        assert!(program(&header, 120).is_err());
        header["format"]["format_name"] = json!("mov,mp4,m4a,3gp,3g2,mj2");
        header["format"]["tags"]["major_brand"] = json!("qt  ");
        assert!(program(&header, 120).is_err());
    }

    #[test]
    fn bounded_capture_keeps_prefix_and_drains_excess() {
        let bytes = capture(&b"abcdefghij"[..], 4).unwrap();
        assert_eq!(bytes.bytes, b"abcd");
        assert!(bytes.truncated);
        assert!(!capture(&b"1234"[..], 4).unwrap().truncated);
    }
}

#[cfg(test)]
mod native_exact_still_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn native_stills_keep_adjacent_ordinals_and_the_fractional_last_frame() -> Result<()> {
        let tools = MediaTools::discover()?;
        let dir = tempfile::tempdir()?;
        const W: u32 = 96;
        const H: u32 = 64;
        const FRAMES: usize = 133;
        let rgba_bytes = (W * H * 4) as usize;
        for (fps, coarse) in [
            (24, false),
            (24, true),
            (29, true),
            (60, false),
            (60, true),
            (120, false),
            (120, true),
        ] {
            let scale = if coarse { fps } else { 12_000 };
            let path = dir.path().join(format!("{fps}-{scale}.mp4"));
            let mut encoder = command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgb24",
                    "-s",
                    "96x64",
                    "-framerate",
                    &fps.to_string(),
                    "-i",
                    "pipe:0",
                    "-threads",
                    "1",
                    "-c:v",
                    "libx264",
                    "-g",
                    "12",
                    "-bf",
                    "3",
                    "-preset",
                    "medium",
                    "-crf",
                    "8",
                    "-pix_fmt",
                    "yuv420p",
                    "-video_track_timescale",
                    &scale.to_string(),
                ])
                .arg(&path)
                .stdin(Stdio::piped())
                .spawn()?;
            {
                let mut pipe = encoder.stdin.take().context("missing RGB encoder pipe")?;
                for frame in 0..FRAMES {
                    let color = [
                        32 + (frame % 64) as u8 * 3,
                        40 + (frame / 64) as u8 * 65,
                        80,
                    ];
                    pipe.write_all(&color.repeat((W * H) as usize))?;
                }
            }
            ensure!(
                encoder.wait()?.success(),
                "Cannot generate native still fixture"
            );
            let baked = if coarse {
                let (baked_media, clock) = tools.probe_baked_program(&path, fps)?;
                assert_eq!((clock.fps(), clock.frames()), (fps, FRAMES as u64));
                assert_eq!(
                    baked_media.duration_ms,
                    (FRAMES as u64 * 1000).div_ceil(u64::from(fps))
                );
                Some((baked_media, clock))
            } else {
                assert!(tools.probe_baked_program(&path, fps).is_err());
                None
            };
            // The legacy ordinary probe must not replace the strict proof.
            let media = tools.probe(&path)?;
            let mut with_no_probe = tools.clone();
            with_no_probe.ffprobe = dir.path().join("absent-ffprobe");
            let mut sequential = command(tools.ffmpeg());
            sequential
                .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
                .arg(&path)
                .args([
                    "-map",
                    "0:v:0",
                    "-an",
                    "-filter_threads",
                    "1",
                    "-vf",
                    "scale=96:64:flags=bilinear,setsar=1,format=rgba",
                    "-c:v",
                    "rawvideo",
                    "-threads",
                    "1",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ]);
            let known = checked_output(
                sequential,
                "Sequential native fixture decode",
                FRAMES * rgba_bytes,
                FRAME_TIMEOUT,
            )?;
            assert_eq!(known.len(), FRAMES * rgba_bytes);
            let ordinals = known.chunks_exact(rgba_bytes).collect::<Vec<_>>();
            assert!(ordinals.windows(2).all(|pair| pair[0] != pair[1]));
            for frame in [
                0,
                1,
                2,
                11,
                12,
                13,
                fps as usize - 1,
                fps as usize,
                fps as usize + 1,
                FRAMES - 2,
                FRAMES - 1,
            ] {
                if crate::native_v1::supports_native_rate(fps) {
                    assert_eq!(
                        tools.preview_program_frame(&media, frame as u64, W, H, fps)?,
                        ordinals[frame],
                        "wrong legacy exact still at {fps} fps, frame {frame}",
                    );
                }
                if let Some((baked_media, clock)) = &baked {
                    assert_eq!(
                        with_no_probe.preview_baked_program_frame(
                            baked_media,
                            *clock,
                            frame as u64,
                            W,
                            H
                        )?,
                        ordinals[frame],
                        "wrong strict warm still at {fps} fps, frame {frame}",
                    );
                }
            }
            assert!(tools
                .preview_program_frame(&media, FRAMES as u64, W, H, fps)
                .is_err());

            if let Some((baked_media, clock)) = baked {
                assert_eq!(with_no_probe.probe_baked_program(&path, fps)?.1, clock);
                assert!(with_no_probe
                    .preview_baked_program_frame(&baked_media, clock, FRAMES as u64, W, H)
                    .is_err());
                assert!(with_no_probe
                    .preview_baked_program_frame(
                        &baked_media,
                        ProgramClock::new(fps, FRAMES as u64 + 1)?,
                        0,
                        W,
                        H
                    )
                    .is_err());

                // Append a legal empty 'free' atom: FFprobe can still
                // read the movie, but the cached app-owned bake changed.
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"\0\0\0\x08free")?;
                assert!(tools.probe(&path).is_ok());
                let err = tools
                    .preview_baked_program_frame(&baked_media, clock, 0, W, H)
                    .unwrap_err();
                assert!(err.to_string().contains("changed on disk"), "{err}");
            }
        }
        Ok(())
    }
}
