#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod design;
mod liquid_glass_backdrop;
mod liquid_glass_layout;
mod liquid_glass_motion;
mod liquid_glass_view;
mod studio03;
mod studio04;
mod studio05;
mod studio06;
mod studio07;
mod studio08;
mod studio10;
mod studio11;
mod studio12;
mod studio13;
mod studio14;
mod studio15;
mod studio16;
mod studio17;
mod studio18;
mod studio19;
mod studio20;
mod studio21;
mod studio22;
mod studio24;
mod studio25;
mod studio28;
mod studio_a1_bell_eq;
mod studio_a1_compressor;
mod studio_a1_gain;
mod studio_audio_range;
mod studio_high_rate;
mod studio_killfeed;
mod studio_matte;
mod studio_media_relink;
mod studio_motion_roi;
mod studio_motion_stabilize;
mod studio_pip_chroma;
mod studio_program_scope;
mod studio_recovery;
mod studio_sdr_lut;
mod studio_three_point;
use anyhow::{bail, Context, Result};
use eframe::egui::{self, Align2, Color32 as C, FontId, Rect, RichText as Rich, Sense, Stroke};
use kadrs::{
    caption_model::{CaptionCue, CaptionText, TitleStyle},
    compose,
    export_settings::ExportSettings,
    high_rate_source::HighRateSource,
    media::MediaTools,
    model::{Clip, Media},
    player::{self, PlaybackReport},
    program_clock::ProgramClock,
    projection_settings::TransitionProjection,
    proxy_cache::ProxyEntry,
    scene3d::SceneClip,
    timeline::{AudioClip, Overlay, Timeline, Title, TransitionKind},
    track_locks::{authorize_edit, Lane as EditLane},
};
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
const BG: C = design::BACKGROUND;
const MON: C = design::MONITOR;
const PANEL: C = design::PANEL;
const BORDER: C = design::LINE;
const BLUE: C = design::MINT;
const SOFT: C = design::MUTED;
const WHITE: C = design::TEXT;
const GOLD: C = design::TITLE;
const VIOLET: C = design::ALT_TRACK;
const AQUA: C = design::AUDIO;
const NATIVE_V1_LEGACY_HINT: &str =
    "Команда недоступна с точными кадрами V1. Для Ripple, Slip, Slide и Roll откройте «Точный монтаж V1».";
const EDIT_LOCK_HINT: &str =
    "EDIT LOCK: дорожка защищена от правок. Снять защиту можно в настройках дорожек.";
const SYNC_LOCK_HINT: &str =
    "SYNC сохраняет позицию, обрезку и источник звука. Громкость и выключение звука доступны; автоматического сдвига нет.";

#[derive(Default)]
struct Startup {
    import: Vec<PathBuf>,
    project: Option<PathBuf>,
    qa: Option<PathBuf>,
}
fn args(args: impl IntoIterator<Item = OsString>) -> Result<Startup> {
    let mut args = args.into_iter();
    let mut s = Startup::default();
    while let Some(flag) = args.next() {
        let path = PathBuf::from(args.next().context("Expected a file path after flag")?);
        match flag.to_str() {
            Some("--import") => s.import.push(path),
            Some("--project") => s.project = Some(path),
            Some("--qa-dir") if cfg!(debug_assertions) => s.qa = Some(path),
            _ => bail!("Unknown flag {flag:?}; use --project PATH or --import PATH"),
        }
    }
    Ok(s)
}
fn main() -> Result<()> {
    let startup = args(env::args_os().skip(1))?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1536.0, 864.0])
            .with_min_inner_size([900.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Kadrs Studio",
        options,
        Box::new(move |cc| {
            design::configure(&cc.egui_ctx);
            Ok(Box::new(Studio::new(&cc.egui_ctx, startup)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}
#[derive(Clone)]
enum Asset {
    Video(Media),
    Audio(PathBuf, u64),
}
impl Asset {
    fn path(&self) -> &Path {
        match self {
            Self::Video(v) => &v.path,
            Self::Audio(p, _) => p,
        }
    }
    fn len(&self) -> u64 {
        match self {
            Self::Video(v) => v.duration_ms,
            Self::Audio(_, l) => *l,
        }
    }
    fn audio(&self) -> bool {
        match self {
            Self::Video(v) => v.has_audio,
            Self::Audio(..) => true,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection {
    Video(u64),
    Overlay(u64),
    Audio(u64),
    Title(u64),
    Caption(u64),
    Scene(u64),
}
#[derive(Clone)]
enum Edit {
    Video(Clip),
    Overlay(Overlay),
    Audio(AudioClip),
    Title(Title),
    Caption(CaptionCue),
    Scene(SceneClip),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Switch {
    New,
    Open,
    Quit,
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PreviewQuality {
    #[default]
    Draft,
    Full,
}

#[derive(Clone)]
struct Draft {
    _dir: Arc<tempfile::TempDir>,
    media: Media,
    w: u32,
    h: u32,
    clock: ProgramClock,
    native: bool,
    rev: u64,
    proxy_clips: usize,
    proxy_sources: Vec<ProxyEntry>,
    stabilize_source: Option<Arc<kadrs::motion_stabilize_source::StabilizeSourceWitness>>,
    angle_bake_sources: studio_three_point::AngleBakeSources,
}
struct Guard {
    token: Arc<AtomicBool>,
    serial: u64,
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.token.store(true, Ordering::Relaxed);
    }
}
enum Job {
    Imported(Vec<(PathBuf, Result<Asset>)>, bool),
    Wave(PathBuf, Result<Vec<f32>>),
    Draft(u64, Result<Draft>),
    DraftProgress(u64, f32),
    Still {
        key: (u64, u64),
        size: (u32, u32),
        data: Result<Vec<u8>>,
        scope: Option<studio_program_scope::ScopeReceipt>,
        refresh_only: bool,
    },
    Pixels {
        rev: u64,
        serial: u64,
        at: u64,
        w: u32,
        h: u32,
        data: Vec<u8>,
    },
    Finished(u64, Result<PlaybackReport>),
    Progress(f32),
    Exported(PathBuf, Result<()>),
}
struct Studio {
    cut: Timeline,
    saved: Timeline,
    file: Option<PathBuf>,
    history: Vec<Timeline>,
    redo: Vec<Timeline>,
    assets: Vec<Asset>,
    bin_selection: Option<usize>,
    query: String,
    peaks: HashMap<PathBuf, Option<Vec<f32>>>,
    wave_queue: Vec<PathBuf>,
    wave_busy: bool,
    choice: Option<Selection>,
    advanced: studio03::AdvancedUi,
    motion05: studio05::MotionControls,
    curve06: studio06::CurveEditor,
    vector07: studio07::BlurEditor,
    caption10: studio10::CaptionUi,
    branch11: studio11::BranchUi,
    merge18: studio18::BranchMergeUi,
    proxy19: studio19::ProxyUi,
    linked20: studio20::LinkedAudioUi,
    autocut21: studio21::AutoCutUi,
    scene22: studio22::SceneUi,
    catalog24: studio24::CatalogUi,
    precision25: studio25::PrecisionUi,
    auto_caption28: studio28::AutoCaptionUi,
    auto_caption_switch: Option<Switch>,
    media_proof_switch: Option<Switch>,
    proxy_close_requested: bool,
    proxy_checked_at: Instant,
    motion12: studio12::MotionDnaUi,
    motion_stabilize: studio_motion_stabilize::MotionStabilizeUi,
    export13: studio13::ExportUi,
    impact14: studio14::ImpactUi,
    rhythm15: studio15::RhythmUi,
    temporal16: studio16::TemporalUi,
    transition17: studio17::TransitionLabUi,
    recovery15: studio_recovery::RecoveryUi,
    matte47: studio_matte::MatteUi,
    audio48: studio_audio_range::AudioRangeUi,
    a1_bell_eq: studio_a1_bell_eq::A1BellEqUi,
    a1_compressor: studio_a1_compressor::A1CompressorUi,
    a1_gain: studio_a1_gain::A1GainUi,
    high_rate: studio_high_rate::HighRateUi,
    media_relink: studio_media_relink::RelinkUi,
    killfeed: studio_killfeed::KillfeedUi,
    three_point: studio_three_point::ThreePointUi,
    program_scope: studio_program_scope::ScopeUi,
    sdr_lut: studio_sdr_lut::SdrLutUi,
    pip_chroma_ui: studio_pip_chroma::PipChromaUi,
    title_style10: TitleStyle,
    glass_view: liquid_glass_view::GlassView,
    edit: Option<Edit>,
    kind: TransitionKind,
    projection08: TransitionProjection,
    overlap: u64,
    primary_gap_ms: u64,
    primary_start_ms: u64,
    at: u64,
    zoom: f32,
    texture: Option<egui::TextureHandle>,
    visible_rev: u64,
    visible_serial: Option<u64>,
    rev: u64,
    changed: Instant,
    draft: Option<Draft>,
    preview_quality: PreviewQuality,
    draft_cancel: Option<Arc<AtomicBool>>,
    draft_error: Option<String>,
    draft_progress: f32,
    still_busy: bool,
    // These are the last accepted paused pixels, not merely a queued request.
    // The Guide and Transition Lab consume this same verified revision + ordinal.
    still_requested: Option<(u64, u64)>,
    still_failed: Option<((u64, u64), String)>,
    stream: Option<Guard>,
    serial: u64,
    players: usize,
    autoplay: bool,
    audio_warning: Option<String>,
    importing: bool,
    progress: Option<f32>,
    export_cancel: Option<Arc<AtomicBool>>,
    render_gate: Arc<Mutex<()>>,
    note: (String, bool),
    pending: Option<Switch>,
    closing: bool,
    exiting: bool,
    qa: Option<PathBuf>,
    tools: Result<MediaTools>,
    tx: mpsc::Sender<Job>,
    rx: mpsc::Receiver<Job>,
}
impl Studio {
    fn new(ctx: &egui::Context, s: Startup) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            cut: Timeline::default(),
            saved: Timeline::default(),
            file: None,
            history: vec![],
            redo: vec![],
            assets: vec![],
            bin_selection: None,
            query: String::new(),
            peaks: HashMap::new(),
            wave_queue: vec![],
            wave_busy: false,
            choice: None,
            advanced: studio03::AdvancedUi::default(),
            motion05: studio05::MotionControls::default(),
            curve06: studio06::CurveEditor::default(),
            vector07: studio07::BlurEditor::default(),
            caption10: studio10::CaptionUi::default(),
            branch11: studio11::BranchUi::default(),
            merge18: studio18::BranchMergeUi::default(),
            proxy19: studio19::ProxyUi::default(),
            linked20: studio20::LinkedAudioUi::default(),
            autocut21: studio21::AutoCutUi::default(),
            scene22: studio22::SceneUi::default(),
            catalog24: studio24::CatalogUi::default(),
            precision25: studio25::PrecisionUi::default(),
            auto_caption28: studio28::AutoCaptionUi::default(),
            auto_caption_switch: None,
            media_proof_switch: None,
            proxy_close_requested: false,
            proxy_checked_at: Instant::now(),
            motion12: studio12::MotionDnaUi::default(),
            motion_stabilize: studio_motion_stabilize::MotionStabilizeUi::default(),
            export13: studio13::ExportUi::default(),
            impact14: studio14::ImpactUi::default(),
            rhythm15: studio15::RhythmUi::default(),
            temporal16: studio16::TemporalUi::default(),
            transition17: studio17::TransitionLabUi::default(),
            recovery15: studio_recovery::RecoveryUi::default(),
            matte47: studio_matte::MatteUi::default(),
            audio48: studio_audio_range::AudioRangeUi::default(),
            a1_bell_eq: studio_a1_bell_eq::A1BellEqUi::default(),
            a1_compressor: studio_a1_compressor::A1CompressorUi::default(),
            a1_gain: studio_a1_gain::A1GainUi::default(),
            high_rate: studio_high_rate::HighRateUi::default(),
            media_relink: studio_media_relink::RelinkUi::default(),
            killfeed: studio_killfeed::KillfeedUi::default(),
            three_point: studio_three_point::ThreePointUi::default(),
            program_scope: studio_program_scope::ScopeUi::default(),
            sdr_lut: studio_sdr_lut::SdrLutUi::default(),
            pip_chroma_ui: studio_pip_chroma::PipChromaUi::default(),
            title_style10: TitleStyle::default(),
            glass_view: liquid_glass_view::GlassView::default(),
            edit: None,
            kind: TransitionKind::Dissolve,
            projection08: TransitionProjection::default(),
            overlap: 350,
            primary_gap_ms: 0,
            primary_start_ms: 0,
            at: 0,
            zoom: 1.0,
            texture: None,
            visible_rev: 0,
            visible_serial: None,
            rev: 1,
            changed: Instant::now(),
            draft: None,
            preview_quality: PreviewQuality::Draft,
            draft_cancel: None,
            draft_error: None,
            draft_progress: 0.0,
            still_busy: false,
            still_requested: None,
            still_failed: None,
            stream: None,
            serial: 0,
            players: 0,
            autoplay: false,
            audio_warning: None,
            importing: false,
            progress: None,
            export_cancel: None,
            render_gate: Arc::new(Mutex::new(())),
            note: (
                "Import files to your media bin, then add them to a track.".into(),
                false,
            ),
            pending: None,
            closing: false,
            exiting: false,
            qa: s.qa,
            tools: MediaTools::discover(),
            tx,
            rx,
        };
        if let Some(path) = s.project {
            app.load(path);
        }
        if !s.import.is_empty() {
            app.import(ctx, s.import, true);
        }
        app
    }
    fn tools(&self) -> Result<MediaTools> {
        self.tools
            .as_ref()
            .cloned()
            .map_err(|e| anyhow::anyhow!("{e:#}"))
    }
    fn len(&self) -> u64 {
        self.cut.duration_ms()
    }
    fn dirty(&self) -> bool {
        self.cut != self.saved
    }
    fn note(&mut self, s: impl Into<String>) {
        self.note = (s.into(), false);
    }
    fn err(&mut self, s: impl Into<String>) {
        self.note = (s.into(), true);
    }
    fn stop(&mut self) {
        self.stream = None;
        self.autoplay = false;
        self.program_scope_sync();
    }
    fn program_draft(&self) -> Option<&Draft> {
        self.draft.as_ref().filter(|draft| draft.rev == self.rev)
    }
    fn paused_goal(&self) -> Option<(u64, u64)> {
        self.program_draft().map(|d| (d.rev, still_at(d, self.at)))
    }
    fn paused_error(&self) -> Option<&str> {
        let (key, error) = self.still_failed.as_ref()?;
        (self.stream.is_none() && !self.autoplay && self.paused_goal() == Some(*key))
            .then_some(error.as_str())
    }
    fn program_texture(&self) -> Option<&egui::TextureHandle> {
        let texture = self.texture.as_ref()?;
        if self.len() == 0 || self.visible_rev != self.rev {
            return None;
        }
        let current = if let Some(stream) = &self.stream {
            self.visible_serial == Some(stream.serial)
        } else {
            !self.autoplay
                && self.visible_serial.is_none()
                && self
                    .paused_goal()
                    .is_some_and(|key| self.still_requested == Some(key))
        };
        current.then_some(texture)
    }
    fn seek(&mut self, t: u64) {
        self.stop();
        self.at = t.min(self.len());
        // Multiple ruler positions can represent the same ordinal. Preserve
        // reusable pixels, while a different target clears a previous failure.
        if self
            .still_failed
            .as_ref()
            .is_some_and(|(key, _)| Some(*key) != self.paused_goal())
        {
            self.still_failed = None;
        }
        // A fast away-and-back seek retires a scope ticket even within one UI tick.
        self.program_scope_sync();
    }
    fn step_program(&mut self, delta: i64) {
        if let Some(clock) = self.program_draft().map(|draft| draft.clock) {
            let frame = clock.frame_at_ms(self.at);
            let next = clock.step(frame, delta);
            if next != frame {
                self.seek(clock.ms_for_frame(next));
            } else {
                // In particular, keep the raw programme end when already at
                // the last frame: live Play at EOF still restarts as before.
                self.stop();
            }
        }
    }
    fn invalidate(&mut self) {
        self.stop();
        if let Some(t) = &self.draft_cancel {
            t.store(true, Ordering::Relaxed);
        }
        self.rev = self.rev.wrapping_add(1);
        self.still_requested = None;
        self.still_failed = None;
        self.changed = Instant::now();
        self.at = self.at.min(self.len());
        self.draft_error = None;
        self.draft_progress = 0.0;
        self.program_scope_sync();
        self.sdr_lut_sync();
    }
    fn mutate<T>(&mut self, f: impl FnOnce(&mut Timeline) -> Result<T>) -> Option<T> {
        let prev = self.cut.clone();
        let result = f(&mut self.cut).and_then(|v| {
            // Check the original authority both before any repair can conceal an
            // attempted edit and after repair has produced the real candidate.
            authorize_edit(&prev, &self.cut)?;
            self.cut.repair_tracks_fx();
            self.cut.repair_transitions();
            self.cut.validate()?;
            authorize_edit(&prev, &self.cut)?;
            Ok(v)
        });
        match result {
            Ok(v) => {
                if prev != self.cut {
                    push(&mut self.history, prev);
                    self.redo.clear();
                    self.invalidate();
                }
                Some(v)
            }
            Err(e) => {
                self.cut = prev;
                self.err(format!("{e:#}"));
                None
            }
        }
    }
    /// Only the explicit reviewed, exact-byte workflow may bypass the generic
    /// edit hook's pinned-locator guard. Prepare and check a private clone;
    /// publication is exactly one history entry and changes only one path.
    fn commit_media_relink(
        &mut self,
        clip_id: u64,
        expected_old: &Path,
        proof: &kadrs::media_relink_source::RelinkWitness,
    ) -> Result<()> {
        use kadrs::media_relink_source::require_missing_original;
        anyhow::ensure!(
            self.file.is_some()
                && self.cut.source_relink_pin.is_some()
                && self.cut.source_relink_pin == self.saved.source_relink_pin,
            "Сначала сохраните проект с отпечатком исходника"
        );
        anyhow::ensure!(
            matches!(self.choice, Some(Selection::Video(id)) if id == clip_id)
                && self.pending.is_none()
                && self.media_proof_switch.is_none()
                && !self.closing
                && !self.exiting
                && !self.importing
                && self.progress.is_none()
                && !self.branch_busy()
                && !self.autocut_write_busy()
                && !self.recovery_blocks_editor(),
            "Проект или выбранный клип изменился, повторите проверку исходника"
        );

        require_missing_original(expected_old)?;
        proof.revalidate()?;
        let mut after = self.cut.clone();
        after.apply_source_relink(
            clip_id,
            expected_old,
            proof.fingerprint(),
            proof.path().to_owned(),
        )?;
        after.validate()?;
        let mut only_path = self.cut.clone();
        let original = only_path
            .base
            .clips
            .iter_mut()
            .find(|clip| clip.id == clip_id)
            .context("Не найден исходный клип V1")?;
        anyhow::ensure!(
            original.media.path.as_os_str() == expected_old.as_os_str()
                && proof.path().as_os_str() != expected_old.as_os_str(),
            "Путь источника изменился после проверки"
        );
        original.media.path = proof.path().to_owned();
        anyhow::ensure!(
            after == only_path,
            "Восстановление исходника изменило бы другие свойства проекта"
        );
        require_missing_original(expected_old)?;
        proof.revalidate()?;
        let prev = std::mem::replace(&mut self.cut, after);
        push(&mut self.history, prev);
        self.redo.clear();
        self.invalidate();
        self.sync_edit();
        Ok(())
    }
    /// One reviewed full group, one history entry. Never route this through a
    /// generic edit or mutate any live clip until the private comparison passes.
    fn commit_media_relink_group(
        &mut self,
        expected_old: &Path,
        ids: &[u64],
        proof: &kadrs::media_relink_source::RelinkWitness,
    ) -> Result<()> {
        use kadrs::media_relink_source::require_missing_original;
        let anchor = match self.choice {
            Some(Selection::Video(id)) if ids.contains(&id) => id,
            _ => bail!("Выбранный клип больше не входит в проверенную группу V1"),
        };
        anyhow::ensure!(
            self.file.is_some()
                && self.cut.source_relink_group_pin.is_some()
                && self.cut.source_relink_group_pin == self.saved.source_relink_group_pin,
            "Сначала сохраните проект с групповым отпечатком исходника"
        );
        anyhow::ensure!(
            self.pending.is_none()
                && self.media_proof_switch.is_none()
                && !self.closing
                && !self.exiting
                && !self.importing
                && self.progress.is_none()
                && !self.branch_busy()
                && !self.autocut_write_busy()
                && !self.recovery_blocks_editor(),
            "Проект занят или меняется, выполните проверку группы заново"
        );
        let (old, members) = self.cut.source_relink_group_targets(anchor)?;
        anyhow::ensure!(
            old.as_os_str() == expected_old.as_os_str() && members == ids,
            "Состав группы или исходный путь изменился после проверки"
        );
        require_missing_original(expected_old)?;
        proof.revalidate()?;

        let mut after = self.cut.clone();
        after.apply_source_relink_group(
            expected_old,
            ids,
            proof.fingerprint(),
            proof.path().to_owned(),
        )?;
        after.validate()?;
        let mut only_paths = self.cut.clone();
        let mut seen = 0usize;
        for clip in &mut only_paths.base.clips {
            if ids.contains(&clip.id) {
                anyhow::ensure!(
                    clip.media.path.as_os_str() == expected_old.as_os_str(),
                    "В группе найден другой путь исходника"
                );
                clip.media.path = proof.path().to_owned();
                seen += 1;
            }
        }
        anyhow::ensure!(
            seen == ids.len()
                && proof.path().as_os_str() != expected_old.as_os_str()
                && after == only_paths,
            "Восстановление группы изменило бы другие свойства проекта"
        );

        require_missing_original(expected_old)?;
        proof.revalidate()?;
        let prev = std::mem::replace(&mut self.cut, after);
        push(&mut self.history, prev);
        self.redo.clear();
        self.invalidate();
        self.sync_edit();
        Ok(())
    }
    fn undo(&mut self, again: bool) {
        let s = if again {
            self.redo.pop()
        } else {
            self.history.pop()
        };
        if let Some(t) = s {
            let previous = std::mem::replace(&mut self.cut, t);
            if again {
                push(&mut self.history, previous)
            } else {
                push(&mut self.redo, previous);
            }
            self.invalidate();
            self.sync_edit();
            self.note(if again { "Redid edit." } else { "Undid edit." });
        }
    }
    fn remember(&mut self, a: Asset) -> usize {
        if let Some(i) = self.assets.iter().position(|v| v.path() == a.path()) {
            return i;
        }
        let path = a.path().to_path_buf();
        if a.audio() && !self.peaks.contains_key(&path) {
            self.peaks.insert(path.clone(), None);
            self.wave_queue.push(path);
        }
        let i = self.assets.len();
        self.assets.push(a);
        i
    }
    fn import(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>, auto: bool) {
        if paths.is_empty() {
            return;
        }
        if self.importing {
            self.err("An import is already running.");
            return;
        }
        let tools = match self.tools() {
            Ok(t) => t,
            Err(e) => {
                self.err(format!("{e:#}"));
                return;
            }
        };
        self.importing = true;
        self.note(format!("Reading {} local file(s)…", paths.len()));
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        thread::spawn(move || {
            let entries = paths
                .into_iter()
                .map(|path| {
                    let result = match tools.probe(&path) {
                        Ok(m) => Ok(Asset::Video(m)),
                        Err(v) => tools
                            .probe_audio(&path)
                            .map(|(p, d)| Asset::Audio(p, d))
                            .with_context(|| format!("Video probe also failed: {v:#}")),
                    };
                    (path, result)
                })
                .collect();
            let _ = tx.send(Job::Imported(entries, auto));
            ctx.request_repaint();
        });
    }
    fn import_picker(&mut self, ctx: &egui::Context) {
        if self.importing {
            return;
        }
        self.stop();
        if let Some(p) = rfd::FileDialog::new()
            .set_title("Import local media")
            .add_filter(
                "Video & audio",
                &[
                    "mp4", "m4v", "mov", "mkv", "webm", "avi", "mpg", "mts", "wav", "mp3", "ogg",
                    "m4a", "aac", "flac", "opus",
                ],
            )
            .add_filter("All files", &["*"])
            .pick_files()
        {
            self.import(ctx, p, false);
        }
    }
    fn reset(&mut self) {
        self.history.clear();
        self.redo.clear();
        self.assets.clear();
        self.bin_selection = None;
        self.peaks.clear();
        self.wave_queue.clear();
        self.query.clear();
        self.edit = None;
        self.choice = None;
        self.at = 0;
        self.zoom = 1.0;
        self.advanced = studio03::AdvancedUi::default();
        self.motion05 = studio05::MotionControls::default();
        self.curve06 = studio06::CurveEditor::default();
        self.caption10 = studio10::CaptionUi::default();
        self.branch11 = studio11::BranchUi::default();
        self.merge18 = studio18::BranchMergeUi::default();
        self.proxy_reset_view();
        self.linked20 = studio20::LinkedAudioUi::default();
        self.autocut_close();
        self.scene_close();
        self.catalog_close();
        self.precision_reset();
        self.auto_caption_close();
        self.auto_caption_switch = None;
        self.motion_dna_reset();
        self.motion_stabilize_close();
        self.export13 = studio13::ExportUi::default();
        self.impact14 = studio14::ImpactUi::default();
        self.rhythm15 = studio15::RhythmUi::default();
        self.temporal_reverse_abort();
        self.media_proof_switch = None;
        self.temporal16 = studio16::TemporalUi::default();
        self.transition_catalog_abort();
        self.transition17 = studio17::TransitionLabUi::default();
        self.recovery_set_anchor(None, false);
        self.matte47 = studio_matte::MatteUi::default();
        self.audio_range_close();
        self.a1_bell_eq_close();
        self.a1_compressor_close();
        self.a1_gain_close();
        self.high_rate_source_close();
        self.killfeed_close();
        self.three_point_close();
        self.program_scope_close();
        self.sdr_lut_close();
        self.pip_chroma_close();
        self.title_style10 = TitleStyle::default();
        self.media_relink_close();
        self.texture = None;
        self.draft = None;
        self.invalidate();
    }
    fn load(&mut self, path: PathBuf) {
        match Timeline::load_with_recovery_anchor(&path) {
            Ok((t, anchor)) => {
                self.cut = t;
                self.saved = self.cut.clone();
                self.file = Some(path.clone());
                self.reset();
                self.recovery_set_anchor(anchor, true);
                let mut a = self
                    .cut
                    .base
                    .clips
                    .iter()
                    .map(|c| Asset::Video(c.media.clone()))
                    .collect::<Vec<_>>();
                a.extend(
                    self.cut
                        .overlays
                        .iter()
                        .map(|o| Asset::Video(o.media.clone())),
                );
                a.extend(
                    self.cut
                        .audio
                        .iter()
                        .map(|c| Asset::Audio(c.path.clone(), c.source_duration_ms)),
                );
                for v in a {
                    self.remember(v);
                }
                self.bin_selection = (!self.assets.is_empty()).then_some(0);
                if let Some(c) = self.cut.base.clips.first() {
                    self.select(Selection::Video(c.id));
                } else if let Some(scene) = self.cut.scene_clips.first() {
                    self.select(Selection::Scene(scene.id));
                } else if let Some(c) = self.cut.captions.first() {
                    self.select(Selection::Caption(c.id));
                }
                self.note(format!("Открыт проект {}", name(&path)));
            }
            Err(e) => self.err(format!("Could not open project: {e:#}")),
        }
    }
    fn save_to(&mut self, path: PathBuf) -> bool {
        match self.cut.save_with_recovery_anchor(&path) {
            Ok(anchor) => {
                if self.file.as_ref() != Some(&path) {
                    self.branch11 = studio11::BranchUi::default();
                    self.merge18 = studio18::BranchMergeUi::default();
                }
                self.file = Some(path.clone());
                self.saved = self.cut.clone();
                self.recovery_set_anchor(anchor, false);
                self.note(format!("Сохранён проект {}", name(&path)));
                true
            }
            Err(e) => {
                self.err(format!("Could not save project: {e:#}"));
                false
            }
        }
    }
    fn save_picker(&mut self, other: bool) -> bool {
        self.stop();
        if !other {
            if let Some(path) = self.file.clone() {
                return self.save_to(path);
            }
        }
        rfd::FileDialog::new()
            .set_title("Save Kadrs project")
            .set_file_name("Untitled.kadrs")
            .add_filter("Kadrs project", &["kadrs"])
            .save_file()
            .is_some_and(|p| self.save_to(ext(p, "kadrs")))
    }
    fn request_switch(&mut self, s: Switch, ctx: &egui::Context) {
        if self.autocut_write_busy() {
            self.err("Дождитесь сохранения ветки автомонтажа.");
            return;
        }
        if self.proxy_busy() {
            if s == Switch::Quit {
                self.proxy_close_requested = true;
                self.proxy_cancel();
                self.note("Завершается создание прокси…");
            } else {
                self.err("Сначала отмените создание прокси или дождитесь завершения.");
            }
            return;
        }
        if self.branch_busy() || self.motion_dna_busy() {
            self.err("Дождитесь завершения записи ветки или анализа движения.");
            return;
        }
        if self.importing || (s == Switch::Quit && self.progress.is_some()) {
            self.err("Finish current import/export first.");
            return;
        }
        self.autocut_close();
        self.scene_close();
        self.catalog_close();
        self.precision_close();
        self.media_relink_close();
        self.a1_bell_eq_close();
        self.a1_compressor_close();
        self.a1_gain_close();
        self.high_rate_source_close();
        self.killfeed_close();
        self.three_point_close();
        self.program_scope_close();
        self.sdr_lut_close();
        self.pip_chroma_close();
        self.motion_stabilize_close();
        self.temporal_reverse_abort();
        self.transition_catalog_abort();
        if self.temporal_reverse_busy()
            || self.transition_catalog_busy()
            || self.pip_chroma_busy()
            || self.motion_stabilize_busy()
        {
            self.media_proof_switch = Some(s);
            ctx.request_repaint();
            self.note("Завершается проверка монтажа…");
            return;
        }
        self.media_proof_switch = None;
        self.auto_caption_close();
        self.auto_caption_switch = None;
        if self.auto_caption_busy() && s != Switch::Quit {
            self.auto_caption_switch = Some(s);
            ctx.request_repaint();
            self.note("Завершается локальное распознавание…");
            return;
        }
        self.stop();
        if self.dirty() {
            self.pending = Some(s);
        } else {
            self.switch(s, ctx);
        }
    }
    fn switch(&mut self, s: Switch, ctx: &egui::Context) {
        match s {
            Switch::New => {
                self.cut = Timeline::default();
                self.saved = self.cut.clone();
                self.file = None;
                self.reset();
                self.note("New project.");
            }
            Switch::Open => {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Open project")
                    .add_filter("Kadrs project", &["kadrs", "json"])
                    .pick_file()
                {
                    self.load(p);
                }
            }
            Switch::Quit => {
                self.stop();
                if let Some(t) = &self.draft_cancel {
                    t.store(true, Ordering::Relaxed);
                }
                if let Some(t) = &self.export_cancel {
                    t.store(true, Ordering::Relaxed);
                }
                if self.busy() {
                    self.closing = true;
                    self.note("Closing after media workers stop…");
                } else {
                    self.exiting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }
    fn busy(&self) -> bool {
        self.recovery_busy()
            || self.matte_preflight_busy()
            || self.audio_range_busy()
            || self.a1_bell_eq_busy()
            || self.a1_compressor_busy()
            || self.a1_gain_busy()
            || self.high_rate_source_busy()
            || self.media_relink_busy()
            || self.killfeed_busy()
            || self.three_point_busy()
            || self.sdr_lut_busy()
            || self.pip_chroma_busy()
            || self.motion_stabilize_busy()
            || self.temporal_reverse_busy()
            || self.transition_catalog_busy()
            || self.autocut_busy()
            || self.scene_busy()
            || self.catalog_busy()
            || self.precision_busy()
            || self.auto_caption_busy()
            || self.branch_busy()
            || self.proxy_busy()
            || self.draft_cancel.is_some()
            || self.export_cancel.is_some()
            || self.still_busy
            || self.wave_busy
            || self.players > 0
    }
    fn export_configured_picker(&mut self, ctx: &egui::Context, settings: ExportSettings) {
        if self.len() == 0 || self.progress.is_some() {
            return;
        }
        if let Err(e) = settings.validate() {
            self.err(format!("Неверные настройки экспорта: {e:#}"));
            return;
        }
        self.stop();
        let stem = self
            .file
            .as_deref()
            .and_then(Path::file_stem)
            .and_then(|s| s.to_str())
            .unwrap_or("Kadrs");
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Сохранить экспорт MP4")
            .set_file_name(format!("{stem}-export.mp4"))
            .add_filter("Видео MP4", &["mp4"])
            .save_file()
        {
            self.export_configured(ctx, ext(path, "mp4"), settings);
        }
    }
    #[cfg(debug_assertions)]
    fn export(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.export_configured(ctx, path, ExportSettings::from_timeline(&self.cut));
    }
    fn export_configured(&mut self, ctx: &egui::Context, path: PathBuf, settings: ExportSettings) {
        if self.len() == 0 || self.progress.is_some() {
            return;
        }
        if let Err(e) = settings.validate() {
            self.err(format!("Неверные настройки экспорта: {e:#}"));
            return;
        }
        let tools = match self.tools() {
            Ok(t) => t,
            Err(e) => {
                self.err(format!("{e:#}"));
                return;
            }
        };
        self.stop();
        if let Some(t) = &self.draft_cancel {
            t.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.export_cancel = Some(cancel.clone());
        self.progress = Some(0.0);
        self.note(format!(
            "Экспорт {} · {}×{} / {} кадр/с…",
            name(&path),
            settings.width,
            settings.height,
            settings.fps
        ));
        let (cut, tx, ctx, gate) = (
            self.cut.clone(),
            self.tx.clone(),
            ctx.clone(),
            self.render_gate.clone(),
        );
        let worker = thread::Builder::new()
            .name("kadrs-export".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = gate
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Не удалось занять ресурс рендера"))?;
                    compose::render_with_settings_cancelable(
                        &tools,
                        &cut,
                        &path,
                        &settings,
                        &cancel,
                        |p| {
                            let _ = tx.send(Job::Progress(p));
                            ctx.request_repaint();
                        },
                    )
                })();
                let _ = tx.send(Job::Exported(path, result));
                ctx.request_repaint();
            });
        if let Err(e) = worker {
            self.progress = None;
            self.export_cancel = None;
            self.err(format!("Не удалось запустить экспорт: {e}"));
        }
    }
    fn select(&mut self, s: Selection) {
        self.choice = Some(s);
        self.sync_edit();
        self.sdr_lut_sync();
    }
    fn sync_edit(&mut self) {
        self.edit = self.choice.and_then(|s| match s {
            Selection::Video(id) => self
                .cut
                .base
                .clips
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .map(Edit::Video),
            Selection::Overlay(id) => self
                .cut
                .overlays
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .map(Edit::Overlay),
            Selection::Audio(id) => self
                .cut
                .audio
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .map(Edit::Audio),
            Selection::Title(id) => self
                .cut
                .titles
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .map(Edit::Title),
            Selection::Caption(id) => self
                .cut
                .captions
                .iter()
                .find(|c| c.id == id)
                .cloned()
                .map(Edit::Caption),
            Selection::Scene(id) => self
                .cut
                .scene_clips
                .iter()
                .find(|c| c.id == id)
                .copied()
                .map(Edit::Scene),
        });
        if self.edit.is_none() {
            self.choice = None;
        }
        self.advanced.read_layer(&self.cut, self.choice);
        self.motion05.read(&self.cut, self.choice);
        self.curve06.read(&self.cut, self.choice);
        self.vector07.read(&self.cut, self.choice);
        self.title_style10 = match self.choice {
            Some(Selection::Title(id)) => self.cut.title_style(id),
            _ => TitleStyle::default(),
        };
        if let Some(Selection::Video(id)) = self.choice {
            self.primary_gap_ms = self.cut.gap_before(id);
            self.primary_start_ms = self
                .cut
                .video_spans()
                .into_iter()
                .find(|s| self.cut.base.clips[s.index].id == id)
                .map_or(0, |s| s.start_ms);
            let t = self.cut.transitions.iter().find(|t| t.after_id == id);
            self.kind = t.map_or(TransitionKind::Dissolve, |t| t.kind);
            self.projection08 = self.cut.transition_projection(id);
            self.overlap = t.map_or(350, |t| t.duration_ms);
        }
    }
    fn selection_edit_lane(&self, selected: Selection) -> Option<EditLane> {
        match selected {
            Selection::Video(_) => Some(EditLane::V1),
            Selection::Overlay(id) => self
                .cut
                .overlays
                .iter()
                .find(|c| c.id == id)
                .map(|_| EditLane::Video(self.cut.overlay_track(id))),
            Selection::Audio(id) => self
                .cut
                .audio
                .iter()
                .find(|c| c.id == id)
                .map(|c| EditLane::Audio(c.track)),
            _ => None,
        }
    }

    fn lane_timing_refusal(&self, lane: EditLane) -> Option<&'static str> {
        if self.cut.track_locks.is_edit_locked(lane) {
            Some(EDIT_LOCK_HINT)
        } else if matches!(lane, EditLane::Audio(id) if self.cut.track_locks.is_sync_locked(id)) {
            Some(SYNC_LOCK_HINT)
        } else {
            None
        }
    }

    fn legacy_v1_refusal(&self) -> Option<&'static str> {
        self.lane_timing_refusal(EditLane::V1).or(self
            .cut
            .native_v1
            .is_some()
            .then_some(NATIVE_V1_LEGACY_HINT))
    }

    fn legacy_v1_allowed(&mut self) -> bool {
        if let Some(reason) = self.legacy_v1_refusal() {
            self.err(reason);
            false
        } else {
            true
        }
    }

    fn video(&mut self, m: Media) {
        if !self.legacy_v1_allowed() {
            return;
        }
        if let Some(id) = self.mutate(|t| t.append_video(m)) {
            self.select(Selection::Video(id));
            self.note("Added video to V1.");
        }
    }
    fn high_rate_conform_refusal(&self, source: &HighRateSource) -> Option<&'static str> {
        if self.pending.is_some() || self.closing || self.exiting || self.recovery_blocks_editor() {
            return Some("Сейчас меняется состояние проекта.");
        }
        if let Some(reason) = self.legacy_v1_refusal() {
            return Some(reason);
        }
        if self.cut.base.fps != 60 {
            return Some(
                "Для этой операции нужен холст 60 кадров/с; настройки не меняются автоматически.",
            );
        }
        if self.cut.track_matte.is_some() {
            return Some("Покадровый вариант пока недоступен с активной яркостной маской.");
        }
        if !self.cut.base.clips.is_empty() || !self.cut.v1_gaps.is_empty() {
            return Some("Первый покадровый вариант добавляется в начало пустой V1.");
        }
        if !matches!(source.fps(), 144 | 240)
            || source.frames() == 0
            || source.frames() % u64::from(source.fps()) != 0
        {
            return Some("Покадровое замедление поддерживает только целый исходник 144/240 CFR с длительностью в целых секундах.");
        }
        None
    }

    fn high_rate_add_to_v1(&mut self, media: Media, source: &HighRateSource) {
        if let Some(reason) = self.high_rate_conform_refusal(source) {
            self.err(reason);
            return;
        }
        if let Err(error) = source.revalidate_media(&media) {
            self.err(format!(
                "Исходник изменился, откройте его заново: {error:#}"
            ));
            return;
        }
        // The size/clock constraints above make this exact integral
        // arithmetic; do not infer a rate from the rounded Media duration.
        let source_seconds = source.frames() / u64::from(source.fps());
        let Some(expected_source_ms) = source_seconds.checked_mul(1000) else {
            return;
        };
        let expected_output_frames = source.frames();
        let speed = 60.0_f32 / source.fps() as f32;
        let rate = source.fps();
        if let Some(id) = self.mutate(|timeline| {
            if media.duration_ms != expected_source_ms {
                bail!("Длительность исходника не совпала с подтверждёнными кадровыми часами.");
            }
            let retime = kadrs::retime::Retime::Forward { speed };
            let output_ms = retime.checked_duration_ms(media.duration_ms)?;
            if u128::from(output_ms) * 60 != u128::from(expected_output_frames) * 1000 {
                bail!("Скорость не даёт целую и полную выходную кадровую сетку.");
            }
            let id = timeline.append_video(media)?;
            // This action is explicitly labelled as picture-only. Mute
            // just this new clip, inside the same validated/undoable edit.
            let added = timeline
                .base
                .clips
                .last_mut()
                .filter(|clip| clip.id == id)
                .context("Добавленный клип V1 не найден")?;
            added.volume = 0.0;
            timeline.set_primary_retime(id, retime)?;
            Ok(id)
        }) {
            self.select(Selection::Video(id));
            self.note(format!(
                "Исходник {rate} кадр/с добавлен на V1 60 кадр/с без собственного звука."
            ));
        }
    }

    fn high_rate_pitch_conform_refusal(&self, source: &HighRateSource) -> Option<&'static str> {
        if let Some(reason) = self.high_rate_conform_refusal(source) {
            return Some(reason);
        }
        if kadrs::hfr_pitch_audio::HfrPitchAudioClock::new(source.fps(), source.frames(), 0)
            .is_err()
        {
            return Some("Вариант со звуком требует целый исходник HFR длиной от 1 до 12 секунд.");
        }
        None
    }

    fn high_rate_add_to_v1_with_pitch_audio(
        &mut self,
        media: Media,
        source: &HighRateSource,
        audio: &kadrs::hfr_pitch_audio_source::HfrPitchAudioSourceProof,
    ) {
        use kadrs::hfr_pitch_audio::{HfrPitchAudio, HfrPitchAudioClock, HfrPitchAudioInput};
        if let Some(reason) = self.high_rate_pitch_conform_refusal(source) {
            self.err(reason);
            return;
        }
        let rate = source.fps();
        let result = (|| -> Result<(HfrPitchAudioClock, u64)> {
            source.revalidate_media(&media)?;
            audio.revalidate_for(&media, source)?;
            let clock = HfrPitchAudioClock::new(rate, source.frames(), 0)?;
            let ms = (source.frames() / u64::from(rate))
                .checked_mul(1000)
                .context("Переполнение целой длительности HFR")?;
            if media.duration_ms != ms || audio.samples() != clock.source_samples() {
                bail!("Исходные часы кадров и звука HFR не совпали.");
            }
            Ok((clock, ms))
        })();
        let input = audio.input();
        let (clock, source_ms) = match result {
            Ok(timing) => timing,
            Err(error) => {
                self.err(format!("Замедленный звук не применён: {error:#}"));
                return;
            }
        };
        if let Some(id) = self.mutate(|timeline| {
            let retime = kadrs::retime::Retime::Forward {
                speed: 60.0 / rate as f32,
            };
            let duration_ms = retime.checked_duration_ms(source_ms)?;
            if u128::from(duration_ms) * 60 != u128::from(clock.decoded_frames()) * 1000 {
                bail!("Программа не даёт целую полную кадровую сетку HFR.");
            }
            let id = timeline.append_video(media)?;
            timeline.set_primary_retime(id, retime)?;
            timeline.set_hfr_pitch_audio(Some(HfrPitchAudio {
                clip_id: id,
                source_rate: rate,
                input,
            }))?;
            Ok(id)
        }) {
            self.select(Selection::Video(id));
            let codec = match input {
                HfrPitchAudioInput::Pcm16 => "",
                HfrPitchAudioInput::AacLc => " (проверенный AAC-LC)",
            };
            self.note(format!(
                "Исходник {rate} кадр/с добавлен на V1 60 кадр/с со звуком более низкого тона{codec}."
            ));
        }
    }

    fn high_rate_switch_to_mute(&mut self, id: u64) {
        if self
            .mutate(|timeline| {
                if !timeline
                    .hfr_pitch_audio
                    .is_some_and(|binding| binding.clip_id == id)
                {
                    bail!("Нужный режим HFR со звуком уже не выбран.");
                }
                timeline.set_hfr_pitch_audio(None)?;
                timeline
                    .base
                    .clips
                    .iter_mut()
                    .find(|clip| clip.id == id)
                    .context("Исходный клип HFR отсутствует")?
                    .volume = 0.0;
                Ok(())
            })
            .is_some()
        {
            self.sync_edit();
            self.note("Сохранено покадровое замедление без исходного звука. Ctrl+Z вернёт звук.");
        }
    }

    fn overlay(&mut self, m: Media, track: u8) {
        if let Some(reason) = self.lane_timing_refusal(EditLane::Video(track)) {
            self.err(reason);
            return;
        }
        let start_ms = self.at;
        if let Some(id) = self.mutate(|t| {
            let id = t.fresh_id()?;
            let out_ms = m
                .duration_ms
                .min(3000)
                .min(t.base.duration_ms().saturating_sub(start_ms).max(1000));
            // Assign the fresh ID explicitly before the guarded setter sees
            // it. The default first track is not a provisional owner.
            t.overlay_tracks.insert(id, track);
            t.overlays.push(Overlay {
                id,
                media: m,
                in_ms: 0,
                out_ms,
                start_ms,
                x: 0.64,
                y: 0.08,
                width: 0.30,
                opacity: 1.0,
            });
            t.set_overlay_track(id, track)?;
            Ok(id)
        }) {
            self.select(Selection::Overlay(id));
            self.note("Added video layer at the playhead.");
        }
    }
    fn audio(&mut self, m: &Asset, track: u8) {
        if let Some(reason) = self.lane_timing_refusal(EditLane::Audio(track)) {
            self.err(reason);
            return;
        }
        let (path, source_duration_ms, start_ms) = (m.path().to_path_buf(), m.len(), self.at);
        if let Some(id) = self.mutate(|t| {
            let id = t.fresh_id()?;
            t.audio.push(AudioClip {
                id,
                path,
                source_duration_ms,
                in_ms: 0,
                out_ms: source_duration_ms,
                start_ms,
                gain: 1.0,
                track,
            });
            Ok(id)
        }) {
            self.select(Selection::Audio(id));
            self.note(format!("Added audio to A{}.", u16::from(track) + 1));
        }
    }
    fn title(&mut self) {
        let start_ms = self.at;
        if let Some(id) = self.mutate(|t| {
            let id = t.fresh_id()?;
            t.titles.push(Title {
                id,
                text: "Your title".into(),
                start_ms,
                end_ms: start_ms.saturating_add(2000),
                x: 0.08,
                y: 0.73,
                size: 0.078,
                color: [235, 247, 255],
            });
            Ok(id)
        }) {
            self.select(Selection::Title(id));
            self.note("Title added. Edit text, color and position in the inspector.");
        }
    }
    fn apply_overlay_mask_only(&mut self, edit: studio03::MaskEdit) {
        if self.choice != Some(Selection::Overlay(edit.id))
            || self.pending.is_some()
            || self.closing
            || self.exiting
            || self.progress.is_some()
            || self.recovery_blocks_editor()
            || self
                .cut
                .track_locks
                .is_edit_locked(EditLane::Video(self.cut.overlay_track(edit.id)))
        {
            return;
        }
        if self
            .mutate(|cut| {
                anyhow::ensure!(
                    cut.overlays.iter().any(|item| item.id == edit.id),
                    "Слой для маски больше не существует."
                );
                let mut fx = cut.visual_fx.get(&edit.id).cloned().unwrap_or_default();
                anyhow::ensure!(
                    fx.mask == edit.before,
                    "Применённая маска изменилась. Откройте слой снова."
                );
                let chroma = cut.pip_chroma.is_some_and(|key| key.clip_id == edit.id);
                studio03::write_overlay_mask(&mut fx, edit.next, chroma)?;
                if fx.keys.is_empty() && fx.mask.is_none() {
                    cut.visual_fx.remove(&edit.id);
                } else {
                    cut.visual_fx.insert(edit.id, fx);
                }
                Ok(())
            })
            .is_some()
        {
            // Do not pull a new draft from the timeline: the current mask
            // editor already has the accepted value; other pending controls
            // must not be erased or accidentally committed here.
            self.note(if edit.next.is_some() {
                "Маска применена отдельно. Проверьте Program. Ctrl+Z отменяет правку."
            } else {
                "Маска снята отдельно. Цветовой ключ не менялся."
            });
        }
    }

    fn apply(&mut self, edit: Edit) {
        if matches!(&edit, Edit::Video(_)) && !self.legacy_v1_allowed() {
            return;
        }
        let overlay_config = self.advanced.layer_config();
        let transform = self.advanced.transform_editor.fx.clone();
        let primary_gap_ms = self.primary_gap_ms;
        let grade = self.motion05.grade;
        let style = self.title_style10.clone();
        let notice = match &edit {
            Edit::Caption(_) => "Subtitle updated.",
            Edit::Title(_) => "Title text and style updated.",
            Edit::Scene(_) => "Размещение клипа S1 обновлено.",
            _ => "Clip settings applied.",
        };
        if self
            .mutate(|t| match edit {
                Edit::Video(c) => {
                    let i = t
                        .base
                        .clips
                        .iter()
                        .position(|o| o.id == c.id)
                        .context("Clip not found")?;
                    if t.gap_before(c.id) != primary_gap_ms {
                        t.set_gap_before(c.id, primary_gap_ms)?;
                    }
                    if (t.base.clips[i].in_ms, t.base.clips[i].out_ms) != (c.in_ms, c.out_ms) {
                        t.trim_video(i, c.in_ms, c.out_ms)?;
                    }
                    t.base.clips[i].blur_frames = c.blur_frames;
                    t.base.clips[i].volume = c.volume;
                    t.set_color_grade(c.id, grade)?;
                    Ok(())
                }
                Edit::Overlay(c) => {
                    let id = c.id;
                    *t.overlays
                        .iter_mut()
                        .find(|o| o.id == id)
                        .context("Overlay not found")? = c;
                    if let Some((track, fx)) = overlay_config {
                        t.set_overlay_track(id, track)?;
                        if fx.keys.is_empty() && fx.mask.is_none() {
                            t.visual_fx.remove(&id);
                        } else {
                            t.visual_fx.insert(id, fx);
                        }
                        if transform.keys.is_empty() {
                            t.transform_fx.remove(&id);
                        } else {
                            t.transform_fx.insert(id, transform);
                        }
                    }
                    t.set_color_grade(id, grade)?;
                    Ok(())
                }
                Edit::Audio(c) => {
                    let id = c.id;
                    if t.detached_audio.contains_key(&id) {
                        let current = t.audio.iter().find(|row| row.id == id).context("Аудиоклип не найден")?;
                        anyhow::ensure!(c.track == current.track, "Связанный звук остаётся на своей A-дорожке. Для переноса верните звук в V1 и отделите заново.");
                        return t.update_detached_audio(id, c.in_ms, c.out_ms, c.start_ms, c.gain);
                    }
                    *t.audio
                        .iter_mut()
                        .find(|o| o.id == id)
                        .context("Audio clip not found")? = c;
                    Ok(())
                }
                Edit::Title(c) => {
                    let id = c.id;
                    *t.titles
                        .iter_mut()
                        .find(|o| o.id == id)
                        .context("Title not found")? = c;
                    t.set_title_style(id, style)
                }
                Edit::Scene(c) => t.edit_scene_clip(c.id, c.start_ms, c.in_ms, c.out_ms),
                Edit::Caption(c) => t.update_caption(
                    c.id,
                    CaptionText {
                        start_ms: c.start_ms,
                        end_ms: c.end_ms,
                        text: c.text,
                    },
                ),
            })
            .is_some()
        {
            self.sync_edit();
            self.note(notice);
        }
    }
    fn delete(&mut self) {
        let Some(sel) = self.choice else {
            return;
        };
        if matches!(sel, Selection::Video(_)) && !self.legacy_v1_allowed() {
            return;
        }
        if let Some(reason) = self
            .selection_edit_lane(sel)
            .and_then(|lane| self.lane_timing_refusal(lane))
        {
            self.err(reason);
            return;
        }
        if self
            .mutate(|t| {
                match sel {
                    Selection::Video(id) => {
                        let i = t
                            .base
                            .clips
                            .iter()
                            .position(|c| c.id == id)
                            .context("Clip not found")?;
                        t.remove_video(i)?;
                    }
                    Selection::Overlay(id) => t.overlays.retain(|c| c.id != id),
                    Selection::Audio(id) => {
                        anyhow::ensure!(
                            !t.detached_audio.contains_key(&id),
                            "Это связанный звук. Для удаления откройте «Монтаж J/L» и явно верните звук в V1."
                        );
                        t.audio.retain(|c| c.id != id);
                    }
                    Selection::Title(id) => {
                        t.titles.retain(|c| c.id != id);
                        t.title_styles.remove(&id);
                    }
                    Selection::Caption(id) => {
                        t.remove_caption(id)?;
                    }
                    Selection::Scene(id) => { t.remove_scene_clip(id)?; }
                }
                Ok(())
            })
            .is_some()
        {
            self.choice = None;
            self.edit = None;
            self.note("Removed from timeline. Source media is unchanged.");
        }
    }
    fn video_index(&self) -> Option<usize> {
        match self.choice {
            Some(Selection::Video(id)) => self.cut.base.clips.iter().position(|c| c.id == id),
            _ => None,
        }
    }
    fn reorder(&mut self, forward: bool) {
        if !self.legacy_v1_allowed() {
            return;
        }
        let Some(i) = self.video_index() else {
            return;
        };
        let j = if forward { i + 1 } else { i.saturating_sub(1) };
        if self.mutate(|t| t.reorder_video(i, j)).is_some() {
            self.sync_edit();
            self.note("Clip reordered.");
        }
    }
    fn split(&mut self) {
        self.split_at(self.at);
    }
    fn split_nearest_beat(&mut self) {
        let Some(at) = self.cut.nearest_beat_ms(self.at, 120) else {
            self.err("Нет бит-маркера в пределах 120 мс от курсора.");
            return;
        };
        if self.split_at(at) {
            self.seek(at);
            self.note("Разрез по бит-маркеру.");
        }
    }
    fn split_at(&mut self, at: u64) -> bool {
        if !self.legacy_v1_allowed() {
            return false;
        }
        let spans = self.cut.video_spans();
        let mut active = spans.iter().filter(|s| s.start_ms < at && at < s.end_ms);
        let Some(s) = active.next() else {
            self.err("Поставьте курсор внутри основного клипа V1.");
            return false;
        };
        if active.next().is_some() {
            self.err("Разрез недоступен внутри перехода.");
            return false;
        }
        let source = self.cut.base.clips[s.index].in_ms + at - s.start_ms;
        if let Some(id) = self.mutate(|t| t.split_video(s.index, source)) {
            self.select(Selection::Video(id));
            self.note("Разрез у курсора.");
            true
        } else {
            false
        }
    }
    fn transition(&mut self, id: u64, on: bool) {
        if !self.legacy_v1_allowed() {
            return;
        }
        let value = on.then_some((self.kind, self.overlap, self.projection08));
        if self
            .mutate(|t| t.set_transition_with_projection(id, value))
            .is_some()
        {
            self.sync_edit();
            self.note(if on {
                "Transition applied."
            } else {
                "Transition removed."
            });
        }
    }
}

impl Studio {
    fn schedule(&mut self, ctx: &egui::Context) {
        if self.closing || self.exiting || self.catalog24.is_open() || self.catalog_busy() {
            return;
        }
        // Keep the live Program idle until the isolated candidate work has
        // returned. Both renderers also share render_gate.
        if self.autocut21.is_open()
            || self.autocut_busy()
            || self.impact14.preview_busy()
            || self.transition17.motion_preview_busy()
            || self.temporal16.follow_busy()
            || self.temporal_reverse_busy()
            || self.transition_catalog_busy()
            || self.scene22.is_open()
            || self.scene_busy()
            || self.precision25.is_open()
            || self.precision_busy()
            || self.pip_chroma_busy()
            || self.motion_stabilize_busy()
        {
            return;
        }
        if !self.wave_busy {
            if let (Ok(tools), Some(path)) = (self.tools(), self.wave_queue.pop()) {
                self.wave_busy = true;
                let (tx, ctx) = (self.tx.clone(), ctx.clone());
                thread::spawn(move || {
                    let data = tools.waveform(&path, 240);
                    let _ = tx.send(Job::Wave(path, data));
                    ctx.request_repaint();
                });
            }
        }
        if self.len() == 0 {
            return;
        }
        let live_proxy_draft = self
            .draft
            .as_ref()
            .filter(|draft| draft.rev == self.rev && !draft.proxy_sources.is_empty());
        if let Some(draft) = live_proxy_draft {
            // Validate actual substitution, once per interval, so a change
            // outside Studio invalidates even an otherwise idle Draft.
            let delay = Duration::from_secs(2);
            if self.proxy_checked_at.elapsed() >= delay {
                self.proxy_checked_at = Instant::now();
                if draft
                    .proxy_sources
                    .iter()
                    .any(|entry| !entry.valid_for(entry.source()))
                {
                    self.invalidate();
                    self.note(
                        "Исходник или прокси изменился. Черновик пересчитывается с оригиналом.",
                    );
                }
            }
            ctx.request_repaint_after(delay);
        }
        let Some(d) = self.draft.clone().filter(|d| d.rev == self.rev) else {
            if self.draft_cancel.is_some() || self.draft_error.is_some() || self.progress.is_some()
            {
                return;
            }
            if let Some(wait) = Duration::from_millis(330).checked_sub(self.changed.elapsed()) {
                ctx.request_repaint_after(wait);
                return;
            }
            let Ok(tools) = self.tools() else {
                return;
            };
            let mut cut = self.cut.clone();
            let stabilized = cut.motion_stabilize.is_some();
            let original_draft_raster = (self.preview_quality == PreviewQuality::Draft
                && cut.native_v1.is_none()
                && !stabilized)
                .then_some((cut.base.width, cut.base.height));
            let (mut w, mut h) = configure_draft_size(&mut cut, self.preview_quality);
            if cut.impact_x_pulse().is_some() && (w < 64 || h < 64) {
                // Very wide or tall canvases may round below the minimum
                // geometry. Keep the effect, using the authored raster.
                (w, h) = (self.cut.base.width, self.cut.base.height);
                (cut.base.width, cut.base.height) = (w, h);
            }
            let original_for_impact_x = cut.impact_x_pulse().is_some()
                && kadrs::impact_preview::impact_x_has_visible_frames(&cut).unwrap_or(true);
            let proxy_entries = if self.preview_quality == PreviewQuality::Draft
                && self.cut.native_v1.is_none()
                && !original_for_impact_x
                && !stabilized
            {
                self.proxy_entries()
            } else {
                Default::default()
            };
            let (tx, ctx, rev) = (self.tx.clone(), ctx.clone(), self.rev);
            let token = Arc::new(AtomicBool::new(false));
            self.draft_cancel = Some(token.clone());
            self.draft_progress = 0.0;
            let gate = self.render_gate.clone();
            thread::spawn(move || {
                let result = (|| {
                    let _guard = gate
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Render worker could not be acquired"))?;
                    let dir = Arc::new(tempfile::Builder::new().prefix("kadrs-draft-").tempdir()?);
                    let path = dir.path().join("draft.mp4");
                    let mut sent = 0.0;
                    let report = |p: f32| {
                        if p >= sent + 0.01 {
                            sent = p;
                            let _ = tx.send(Job::DraftProgress(rev, p));
                            ctx.request_repaint();
                        }
                    };
                    let mut stabilize_source = None;
                    let mut angle_bake_sources =
                        studio_three_point::AngleBakeSources::capture(&cut);
                    let used = if stabilized {
                        stabilize_source = Some(Arc::new(compose::render_stabilized_preview_cancelable(
                            &tools, &cut, &path, &token, report,
                        )?));
                        Vec::new()
                    } else if proxy_entries.is_empty() {
                        if let Some(authored_raster) = original_draft_raster {
                            compose::render_original_draft_cancelable(
                                &tools,
                                &cut,
                                &path,
                                authored_raster,
                                &token,
                                report,
                            )?;
                        } else {
                            compose::render_cancelable(&tools, &cut, &path, &token, report)?;
                        }
                        Vec::new()
                    } else {
                        compose::render_draft_proxies(
                            &tools,
                            &cut,
                            &path,
                            &proxy_entries,
                            &token,
                            report,
                        )?
                    };
                    let mut proxy_sources = Vec::new();
                    for clip in cut.base.clips.iter().filter(|clip| used.contains(&clip.id)) {
                        if let Some(entry) = proxy_entries.get(&clip.media.path) {
                            if !proxy_sources
                                .iter()
                                .any(|other: &ProxyEntry| other.source() == entry.source())
                            {
                                proxy_sources.push(entry.clone());
                            }
                        }
                    }
                    let proxy_clips = used.len();
                    let (media, clock) = tools
                        .probe_baked_program(&path, cut.base.fps)
                        .context("Не удалось проверить точный счёт кадров программы")?;
                    angle_bake_sources.retain_live();
                    Ok(Draft {
                        _dir: dir,
                        media,
                        w,
                        h,
                        clock,
                        native: cut.native_v1.is_some(),
                        rev,
                        proxy_clips,
                        proxy_sources,
                        stabilize_source,
                        angle_bake_sources,
                    })
                })();
                let _ = tx.send(Job::Draft(rev, result));
                ctx.request_repaint();
            });
            return;
        };
        if self.autoplay && self.stream.is_none() {
            self.play(ctx, d);
            return;
        }
        if self.stream.is_some() || self.still_busy {
            return;
        }
        let frame = still_at(&d, self.at);
        let key = (d.rev, frame);
        let refresh_only = self.still_requested == Some(key);

        // Never use a scope attempt to retry a failed Program frame or interfere
        // with an active export. The existing Program retry control is unchanged.
        if self
            .still_failed
            .as_ref()
            .is_some_and(|(failed, _)| *failed == key)
        {
            if let Some(work) = self.program_scope_requested() {
                let reason = self
                    .paused_error()
                    .unwrap_or("Кадр Program не показан.")
                    .to_owned();
                self.program_scope_complete(ctx, work.failure(reason), None);
            }
            return;
        }
        let scope_work = self.program_scope_requested();
        if refresh_only && scope_work.is_none() {
            return;
        }
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                if let Some(work) = scope_work {
                    self.program_scope_complete(ctx, work.failure(format!("{error:#}")), None);
                }
                return;
            }
        };
        let (tx, wake) = (self.tx.clone(), ctx.clone());
        self.still_busy = true;
        // Only one paused worker. The waveform borrows its verified decoded RGBA
        // before presentation; opening on an already presented frame may refresh
        // that ordinal once without blanking it or retaining another RGBA buffer.
        let worker_scope = scope_work.clone();
        if let Err(error) = thread::Builder::new()
            .name("kadrs-program-still".into())
            .spawn(move || {
                let data = tools.preview_baked_program_frame(&d.media, d.clock, frame, d.w, d.h);
                let scope = worker_scope.and_then(|work| work.calculate((d.w, d.h), &data));
                let _ = tx.send(Job::Still {
                    key,
                    size: (d.w, d.h),
                    data,
                    scope,
                    refresh_only,
                });
                wake.request_repaint();
            })
        {
            self.still_busy = false;
            let reason = format!("Не удалось запустить просмотр кадра: {error}");
            if !refresh_only {
                self.still_failed = Some((key, reason.clone()));
            }
            if let Some(work) = scope_work {
                self.program_scope_complete(ctx, work.failure(reason), None);
            }
        }
    }
    fn toggle(&mut self, ctx: &egui::Context) {
        if self.stream.is_some() || self.autoplay {
            self.stop();
            return;
        }
        if self.len() == 0 {
            return;
        }
        if self.at >= self.len() {
            self.seek(0);
        }
        if let Some(d) = self.draft.clone().filter(|d| d.rev == self.rev) {
            self.play(ctx, d);
        } else {
            self.draft_error = None;
            self.autoplay = true;
            self.program_scope_sync();
            self.note("Playback will start when the updated preview is ready.");
        }
    }
    fn play(&mut self, ctx: &egui::Context, d: Draft) {
        self.autoplay = false;
        let Ok(tools) = self.tools() else {
            return;
        };
        let start = playback_start_ms(&d, self.at);
        self.still_requested = None;
        self.still_failed = None;
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        let token = Arc::new(AtomicBool::new(false));
        self.players += 1;
        self.stream = Some(Guard {
            token: token.clone(),
            serial,
        });
        self.program_scope_sync();
        self.audio_warning = tools
            .ffplay()
            .is_none()
            .then(|| "FFplay missing: preview is silent".into());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        thread::spawn(move || {
            let result = player::play_draft(
                &tools,
                &d.media,
                start,
                d.w,
                d.h,
                d.clock.fps(),
                &token,
                |at, frame| {
                    if token.load(Ordering::Relaxed) {
                        return false;
                    }
                    let ok = tx
                        .send(Job::Pixels {
                            rev: d.rev,
                            serial,
                            at,
                            w: d.w,
                            h: d.h,
                            data: frame,
                        })
                        .is_ok();
                    ctx.request_repaint();
                    ok
                },
            );
            let _ = tx.send(Job::Finished(serial, result));
            ctx.request_repaint();
        });
    }
    fn upload_program(&mut self, ctx: &egui::Context, size: (u32, u32), rgba: &[u8]) -> Result<()> {
        let (w, h) = (size.0 as usize, size.1 as usize);
        let count = w.checked_mul(h).and_then(|px| px.checked_mul(4));
        anyhow::ensure!(
            w > 0 && h > 0 && count == Some(rgba.len()),
            "Incomplete video frame"
        );
        let image = egui::ColorImage::from_rgba_unmultiplied([w, h], rgba);
        if let Some(texture) = self.texture.as_mut() {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            self.texture = Some(ctx.load_texture("program", image, egui::TextureOptions::LINEAR));
        }
        Ok(())
    }
    fn events(&mut self, ctx: &egui::Context) {
        while let Ok(job) = self.rx.try_recv() {
            match job {
                Job::Imported(items, auto) => {
                    self.importing = false;
                    let mut failures = Vec::new();
                    let mut count = 0usize;
                    for (path, result) in items {
                        match result {
                            Ok(a) => {
                                count += 1;
                                self.bin_selection = Some(self.remember(a.clone()));
                                if auto {
                                    match a {
                                        Asset::Video(v) => self.video(v),
                                        a => {
                                            if let Some(track) = self.cut.audio_tracks.first() {
                                                self.audio(&a, track.id);
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => failures.push(format!("{}: {e:#}", name(&path))),
                        }
                    }
                    if failures.is_empty() {
                        self.note(format!(
                            "Imported {count} item(s) {}.",
                            if auto {
                                "to the timeline"
                            } else {
                                "to the media bin"
                            }
                        ));
                    } else {
                        self.err(format!("Imported {count}. {}", failures.join(" | ")));
                    }
                }
                Job::Wave(path, result) => {
                    self.wave_busy = false;
                    if let Ok(peaks) = result {
                        if let Some(v) = self.peaks.get_mut(&path) {
                            *v = Some(peaks);
                        }
                    }
                }
                Job::DraftProgress(rev, progress) => {
                    if rev == self.rev && !self.closing && self.progress.is_none() {
                        self.draft_progress = progress.clamp(0.0, 1.0);
                    }
                }
                Job::Draft(rev, result) => {
                    let canceled = self
                        .draft_cancel
                        .take()
                        .is_some_and(|t| t.load(Ordering::Relaxed));
                    self.draft_progress = 0.0;
                    if canceled || rev != self.rev || self.closing {
                        continue;
                    }
                    match result {
                        Ok(mut d) => {
                            d.angle_bake_sources.retain_live();
                            self.draft = Some(d);
                            self.still_requested = None;
                            self.still_failed = None;
                            self.draft_error = None;
                        }
                        Err(e) => {
                            self.draft_error = Some(format!("{e:#}"));
                            self.autoplay = false;
                        }
                    }
                }
                Job::Still {
                    key,
                    size,
                    data,
                    scope,
                    refresh_only,
                } => {
                    self.still_busy = false;
                    self.program_scope_sync();
                    if self.closing
                        || self.exiting
                        || self.autoplay
                        || self.stream.is_some()
                        || self.paused_goal() != Some(key)
                        || (refresh_only
                            && !scope
                                .as_ref()
                                .is_some_and(|receipt| self.program_scope_accepts(receipt)))
                    {
                        continue;
                    }
                    let program_error =
                        match data.and_then(|rgba| self.upload_program(ctx, size, &rgba)) {
                            Ok(()) => {
                                self.visible_rev = key.0;
                                self.visible_serial = None;
                                self.still_requested = Some(key);
                                self.still_failed = None;
                                None
                            }
                            Err(error) => {
                                let reason = format!("Не удалось показать кадр: {error:#}");
                                if !refresh_only {
                                    self.still_failed = Some((key, reason.clone()));
                                }
                                Some(reason)
                            }
                        };
                    if let Some(receipt) = scope {
                        self.program_scope_complete(ctx, receipt, program_error);
                    }
                }
                Job::Pixels {
                    rev,
                    serial,
                    at,
                    w,
                    h,
                    data,
                } => {
                    if self.closing
                        || self.exiting
                        || rev != self.rev
                        || !self
                            .stream
                            .as_ref()
                            .is_some_and(|stream| stream.serial == serial)
                    {
                        continue;
                    }
                    match self.upload_program(ctx, (w, h), &data) {
                        Ok(()) => {
                            self.visible_rev = rev;
                            self.visible_serial = Some(serial);
                            self.still_requested = None;
                            self.at = at.min(self.len());
                        }
                        Err(error) => self.err(format!("Could not display preview: {error:#}")),
                    }
                }
                Job::Finished(serial, result) => {
                    self.players = self.players.saturating_sub(1);
                    if self.stream.as_ref().is_none_or(|s| s.serial != serial) {
                        continue;
                    }
                    self.stream = None;
                    match result {
                        Ok(r) => {
                            self.at = self.len();
                            // Live playback can omit late frames; neither live
                            // mode certifies that its texture is the final still.
                            self.still_requested = None;
                            self.still_failed = None;
                            self.audio_warning = r.audio_warning;
                            if !r.audio_synchronized && self.audio_warning.is_none() {
                                self.audio_warning =
                                    Some("Preview audio was not synchronized.".into());
                            }
                        }
                        Err(e) => self.err(format!("Playback: {e:#}")),
                    }
                }
                Job::Progress(p) => self.progress = Some(p.clamp(0.0, 1.0)),
                Job::Exported(path, result) => {
                    self.progress = None;
                    let canceled = self
                        .export_cancel
                        .take()
                        .is_some_and(|t| t.load(Ordering::Relaxed));
                    match result {
                        Ok(()) => self.note(format!("Экспорт завершён: {}", path.display())),
                        Err(_) if canceled => self.note("Экспорт отменён."),
                        Err(e) => self.err(format!("Ошибка экспорта: {e:#}")),
                    }
                }
            }
        }
    }
    fn shortcuts(&mut self, ctx: &egui::Context) {
        let cmd = |key| {
            ctx.input_mut(|i| {
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, key))
            })
        };
        if cmd(egui::Key::I) {
            self.import_picker(ctx);
        }
        if cmd(egui::Key::O) {
            self.request_switch(Switch::Open, ctx);
        }
        if cmd(egui::Key::S) {
            self.save_picker(false);
        }
        if cmd(egui::Key::Z) {
            self.undo(false);
        }
        if cmd(egui::Key::Y) {
            self.undo(true);
        }
        if ctx.wants_keyboard_input() {
            return;
        }
        if ctx.input_mut(|input| {
            input.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                egui::Key::T,
            ))
        }) {
            self.precision_open(ctx);
            return;
        }
        let press = |key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
        if press(egui::Key::Space) {
            self.toggle(ctx);
        }
        if press(egui::Key::Delete) {
            self.delete();
        }
        // Preserve the actual order of repeated keys even when several arrive
        // in one UI update. No extra decode is queued between these requests.
        ctx.input_mut(|input| {
            input.events.retain(|event| {
                let egui::Event::Key {
                    key,
                    modifiers,
                    pressed: true,
                    ..
                } = event
                else {
                    return true;
                };
                if !modifiers.matches_logically(egui::Modifiers::NONE) {
                    return true;
                }
                match key {
                    egui::Key::ArrowLeft => self.step_program(-1),
                    egui::Key::ArrowRight => self.step_program(1),
                    egui::Key::Home => self.seek(0),
                    egui::Key::End => self.seek(self.len()),
                    _ => return true,
                }
                false
            });
        });
    }
}

impl Studio {
    fn banner(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use design::Icon;
        use liquid_glass_layout::{partition_header, HeaderMeasure, Span};
        let space = ui.available_width();
        let (bar, _) = ui.allocate_exact_size(egui::vec2(space, 36.0), Sense::hover());
        // Measure the visible chrome before constructing any interactive menu.
        // Widths are egui logical points, not another multiplication by DPI.
        let font = egui::TextStyle::Button.resolve(ui.style());
        let text_width = |text: &str, font: FontId| {
            ui.fonts(|fonts| {
                fonts
                    .layout_no_wrap(text.to_owned(), font, C::WHITE)
                    .size()
                    .x
            })
        };
        let buttons = ["Файл", "Правка", "Вид"]
            .into_iter()
            .map(|label| {
                (text_width(label, font.clone()) + 2.0 * ui.spacing().button_padding.x + 2.0)
                    .max(ui.spacing().interact_size.x)
            })
            .sum::<f32>();
        // Fixed controls: two existing 30pt action buttons, 24pt mark,
        // two separators, and measured font/padding under the current style.
        let compact_left = buttons + 60.0 + 24.0 + 16.0 + 9.0 * 4.0;
        let regular_left =
            compact_left + text_width("Kadrs Studio", FontId::proportional(15.0)) + 9.0 * 4.0 + 8.0;
        let export_width =
            (text_width("Экспорт", font) + 2.0 * ui.spacing().button_padding.x + 16.0)
                .max(110.0)
                .ceil();
        let preferred_title = self
            .file
            .as_deref()
            .and_then(Path::file_stem)
            .map(|name| text_width(&name.to_string_lossy(), FontId::proportional(13.0)))
            .unwrap_or(110.0)
            + 90.0;
        let slots = partition_header(
            space,
            HeaderMeasure {
                regular_left,
                compact_left,
                export: export_width,
                title_preferred: preferred_title,
                title_min: 38.0,
            },
        )
        .ok();
        let compact = slots.is_none_or(|slots| slots.compact_brand);
        let stacked = slots.is_none() && space < compact_left + export_width + 8.0;
        let rect = |span: Span| {
            Rect::from_min_max(
                egui::pos2(bar.left() + span.start, bar.top()),
                egui::pos2(bar.left() + span.end, bar.bottom()),
            )
        };
        let left = slots.map(|s| rect(s.left)).unwrap_or_else(|| {
            // Below the desktop width floor, keep each live group and omit
            // the decorative title. If needed Export takes its own row.
            if stacked {
                return bar;
            }
            Rect::from_min_max(
                bar.min,
                egui::pos2(
                    (bar.right() - export_width - 8.0).max(bar.left()),
                    bar.bottom(),
                ),
            )
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(left)
            .layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = if compact { 4.0 } else { 8.0 };
                design::brand(ui, compact);
                ui.separator();
                ui.menu_button("Файл", |ui| {
                    if ui.button("Новый проект").clicked() {
                        ui.close_menu();
                        self.request_switch(Switch::New, ctx);
                    }
                    if ui
                        .button("Новая 3D-сцена")
                        .on_hover_text("Создать редактируемый ресурс, не новый проект")
                        .clicked()
                    {
                        ui.close_menu();
                        self.scene_new(ctx);
                    }
                    if ui
                        .add_enabled(
                            !self.cut.scenes3d.is_empty(),
                            egui::Button::new("3D-сцены проекта…"),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.scene_open_first(ctx);
                    }
                    if ui.button("Открыть…").clicked() {
                        ui.close_menu();
                        self.request_switch(Switch::Open, ctx);
                    }
                    if ui.button("Сохранить").clicked() {
                        ui.close_menu();
                        self.save_picker(false);
                    }
                    if ui.button("Сохранить как…").clicked() {
                        ui.close_menu();
                        self.save_picker(true);
                    }
                    if ui
                        .add_enabled(
                            self.file.is_some(),
                            egui::Button::new("Восстановить автосохранение…"),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.recover_from_autosave();
                    }
                    ui.separator();
                    if ui.button("Библиотека Kadrs…").clicked() {
                        ui.close_menu();
                        self.catalog_open(ctx, false);
                    }
                    if ui.button("Переносимая копия…").clicked() {
                        ui.close_menu();
                        self.catalog_open(ctx, true);
                    }
                    if ui.button("Импорт медиа…").clicked() {
                        ui.close_menu();
                        self.import_picker(ctx);
                    }
                    if ui.button("Субтитры").clicked() {
                        ui.close_menu();
                        self.caption10.open = true;
                    }
                    if ui.button("Закрыть").clicked() {
                        ui.close_menu();
                        self.request_switch(Switch::Quit, ctx);
                    }
                });
                ui.menu_button("Правка", |ui| {
                    let refusal = self.legacy_v1_refusal();
                    let legacy_v1 = refusal.is_none();
                    if ui
                        .add_enabled(
                            !self.history.is_empty(),
                            egui::Button::new("Отменить   Ctrl+Z"),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.undo(false);
                    }
                    if ui
                        .add_enabled(
                            !self.redo.is_empty(),
                            egui::Button::new("Повторить   Ctrl+Y"),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.undo(true);
                    }
                    if ui
                        .add_enabled(
                            matches!(self.choice, Some(Selection::Video(_))),
                            egui::Button::new("Точный монтаж V1…   Ctrl+Shift+T"),
                        )
                        .on_disabled_hover_text("Сначала выберите клип на дорожке V1.")
                        .clicked()
                    {
                        ui.close_menu();
                        self.precision_open(ctx);
                    }
                    if ui
                        .add_enabled(legacy_v1, egui::Button::new("Разрезать у курсора"))
                        .on_disabled_hover_text(refusal.unwrap_or(""))
                        .clicked()
                    {
                        ui.close_menu();
                        self.split();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            legacy_v1 && !self.cut.beat_markers.is_empty(),
                            egui::Button::new("Разрезать по ближайшему биту"),
                        )
                        .on_disabled_hover_text(if legacy_v1 {
                            "Нужны бит-маркеры."
                        } else {
                            refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                        })
                        .clicked()
                    {
                        ui.close_menu();
                        self.split_nearest_beat();
                    }
                    self.branch_button(ui);
                    self.motion_dna_button(ui);
                    self.motion_stabilize_menu(ui);
                    if ui
                        .add_enabled(
                            legacy_v1
                                && self
                                    .cut
                                    .base
                                    .clips
                                    .iter()
                                    .any(|clip| self.cut.max_transition_ms(clip.id).is_some()),
                            egui::Button::new("Transition Lab…"),
                        )
                        .on_disabled_hover_text(if legacy_v1 {
                            "Нужен стык V1."
                        } else {
                            refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                        })
                        .clicked()
                    {
                        ui.close_menu();
                        self.transition_lab_open(ctx);
                    }
                    if ui
                        .add_enabled(
                            legacy_v1 && !self.cut.base.clips.is_empty(),
                            egui::Button::new("Кисть времени…"),
                        )
                        .on_disabled_hover_text(if legacy_v1 {
                            "Нужен клип V1."
                        } else {
                            refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                        })
                        .clicked()
                    {
                        ui.close_menu();
                        if let Some(Selection::Video(id)) = self.choice {
                            self.temporal_open_at(ctx, id);
                        } else {
                            self.temporal_open(ctx);
                        }
                    }
                    let sound_target = match self.choice {
                        _ if !legacy_v1 => None,
                        Some(Selection::Video(id))
                            if self
                                .cut
                                .base
                                .clips
                                .iter()
                                .any(|clip| clip.id == id && clip.media.has_audio) =>
                        {
                            Some((
                                studio20::LinkOpen::Video(id),
                                self.cut.linked_audio_for_video(id).is_some(),
                            ))
                        }
                        Some(Selection::Audio(id))
                            if self.cut.detached_audio.contains_key(&id)
                                && self.selection_edit_lane(Selection::Audio(id)).is_none_or(
                                    |lane| self.lane_timing_refusal(lane).is_none(),
                                ) =>
                        {
                            Some((studio20::LinkOpen::Audio(id), true))
                        }
                        _ => None,
                    };
                    let sound_refusal = self
                        .choice
                        .and_then(|selected| self.selection_edit_lane(selected))
                        .and_then(|lane| self.lane_timing_refusal(lane))
                        .or(refusal);
                    let label = if sound_target.is_some_and(|(_, linked)| linked) {
                        "Монтаж J/L…"
                    } else {
                        "Отделить звук…"
                    };
                    if ui
                        .add_enabled(sound_target.is_some(), egui::Button::new(label))
                        .on_disabled_hover_text(sound_refusal.unwrap_or(
                            "Выберите клип V1 с исходным звуком или уже связанный аудиоклип.",
                        ))
                        .clicked()
                    {
                        if let Some((action, _)) = sound_target {
                            ui.close_menu();
                            self.linked_audio_open(ctx, action);
                        }
                    }
                    if ui
                        .add_enabled(
                            legacy_v1 && self.autocut_has_inputs() && !self.autocut_busy(),
                            egui::Button::new("Автомонтаж по битам…"),
                        )
                        .on_disabled_hover_text(if legacy_v1 {
                            "Нужны включённый обычный аудиоклип и два подходящих клипа V1."
                        } else {
                            refusal.unwrap_or(NATIVE_V1_LEGACY_HINT)
                        })
                        .clicked()
                    {
                        ui.close_menu();
                        self.autocut_open(ctx);
                    }
                    let has_caption_audio = matches!(self.choice, Some(Selection::Audio(id)) if !self.cut.detached_audio.contains_key(&id) && self.cut.audio.iter().any(|clip| clip.id == id));
                    if ui
                        .add_enabled(
                            has_caption_audio && !self.auto_caption_busy(),
                            egui::Button::new("Автосубтитры локально…"),
                        )
                        .on_disabled_hover_text("Выберите независимый клип на аудиодорожке; связанный J/L и видео не поддержаны.")
                        .clicked()
                    {
                        ui.close_menu();
                        self.auto_caption_open(ctx);
                    }
                    if ui
                        .add_enabled(
                            !self.cut.audio.is_empty() || !self.cut.beat_markers.is_empty(),
                            egui::Button::new("Ритм…"),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        if let Some(Selection::Audio(id)) = self.choice {
                            self.rhythm_open_at(ctx, id);
                        } else {
                            self.rhythm_open(ctx);
                        }
                    }
                    if ui
                        .add_enabled(self.len() > 0, egui::Button::new("Impact…"))
                        .clicked()
                    {
                        ui.close_menu();
                        self.impact_open(ctx);
                    }
                });
                ui.menu_button("Вид", |ui| {
                    if ui
                        .add_enabled(self.len() > 0, egui::Button::new("Уровни диапазона…"))
                        .on_hover_text("Измерить L/R текущего звука программы без изменения монтажа")
                        .on_disabled_hover_text("Добавьте материал на таймлайн, чтобы появилась программа.")
                        .clicked()
                    {
                        ui.close_menu();
                        self.audio_range_open(ctx);
                    }
                    self.program_scope_menu(ui);
                    if ui
                        .add_enabled(
                            self.cut.native_v1.is_none()
                                && self
                                    .assets
                                    .iter()
                                    .any(|asset| matches!(asset, Asset::Video(_))),
                            egui::Button::new("Прокси-источники…"),
                        )
                        .on_disabled_hover_text(if self.cut.native_v1.is_some() {
                            "В режиме точных кадров V1 черновик всегда использует оригиналы."
                        } else {
                            "Сначала импортируйте видео."
                        })
                        .clicked()
                    {
                        ui.close_menu();
                        self.proxy_open(ctx);
                    }
                    ui.separator();
                    if ui
                        .selectable_label(
                            self.preview_quality == PreviewQuality::Draft,
                            "Черновой просмотр",
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.set_preview_quality(PreviewQuality::Draft);
                    }
                    if ui
                        .selectable_label(
                            self.preview_quality == PreviewQuality::Full,
                            "Полный просмотр",
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.set_preview_quality(PreviewQuality::Full);
                    }
                    if ui.button("На весь экран").clicked() {
                        ui.close_menu();
                        self.toggle_fullscreen(ctx);
                    }
                });
                ui.separator();
                let undo = !self.history.is_empty();
                let redo = !self.redo.is_empty();
                ui.add_enabled_ui(undo, |ui| {
                    if design::icon_action(ui, Icon::Undo, "Отменить (Ctrl+Z)", true, false)
                        .clicked()
                    {
                        self.undo(false);
                    }
                });
                ui.add_enabled_ui(redo, |ui| {
                    if design::icon_action(ui, Icon::Redo, "Повторить (Ctrl+Y)", true, false)
                        .clicked()
                    {
                        self.undo(true);
                    }
                });
            });
        });
        let name = self
            .file
            .as_deref()
            .and_then(Path::file_stem)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Без названия".into());
        let project = format!(
            "{}{}  •  Монтаж",
            if self.dirty() { "* " } else { "" },
            name
        );
        if let Some(s) = slots {
            let center = rect(s.title);
            ui.scope_builder(
                egui::UiBuilder::new().max_rect(center).layout(
                    egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                ),
                |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(center));
                    ui.add(
                        egui::Label::new(Rich::new(&project).size(13.0).strong().color(WHITE))
                            .truncate(),
                    )
                    .on_hover_text(&project);
                },
            );
        }
        let export_row = if stacked {
            ui.allocate_exact_size(egui::vec2(space, 30.0), Sense::hover())
                .0
        } else {
            bar
        };
        let right = slots.map(|s| rect(s.export)).unwrap_or_else(|| {
            Rect::from_min_max(
                egui::pos2(
                    (export_row.right() - export_width).max(export_row.left()),
                    export_row.top(),
                ),
                export_row.max,
            )
        });
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(right)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                let button = design::primary_button("Экспорт").min_size(egui::vec2(88.0, 24.0));
                let spec = format!(
                    "MP4 · {}×{} / {} кадр/с",
                    self.cut.base.width, self.cut.base.height, self.cut.base.fps
                );
                if ui
                    .add_enabled(self.len() > 0 && self.progress.is_none(), button)
                    .on_hover_text(spec)
                    .clicked()
                {
                    self.export_dialog_open(ctx);
                }
            },
        );
        #[cfg(debug_assertions)]
        if let Some(dir) = self.qa.clone() {
            ui.horizontal(|ui| {
                if ui.button("Save QA project").clicked() {
                    self.save_to(dir.join("gui-v12.kadrs"));
                }
                if ui.button("Export QA MP4").clicked() {
                    self.export(ctx, dir.join("gui-v12.mp4"));
                }
                if ui.button("Import QA SRT").clicked() {
                    self.import_subtitles(dir.join("fixture.srt"));
                }
                if ui.button("Export QA SRT").clicked() {
                    self.export_subtitles(dir.join("gui-v12-export.srt"));
                }
                // Debug paths call the same handlers as native menus. No release controls.
            });
        }
    }

    fn set_preview_quality(&mut self, value: PreviewQuality) {
        if self.preview_quality != value {
            self.preview_quality = value;
            self.invalidate();
            self.note(match value {
                PreviewQuality::Draft => {
                    "Черновой предпросмотр. Экспорт и настройки проекта не изменились."
                }
                PreviewQuality::Full => {
                    "Полный предпросмотр. Экспорт и настройки проекта не изменились."
                }
            });
        }
    }

    fn toggle_fullscreen(&self, ctx: &egui::Context) {
        let on = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!on));
    }

    fn quick_inspector(&mut self, ctx: &egui::Context, group: &'static str) {
        if matches!(group, "transition" | "blur") && !self.legacy_v1_allowed() {
            return;
        }
        if !matches!(self.choice, Some(Selection::Video(_))) {
            if let Some(clip) = self.cut.base.clips.first() {
                self.select(Selection::Video(clip.id));
            } else {
                self.note("Добавьте видеоклип на V1.");
                return;
            }
        }
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("kadrs12.inspector-route"), group));
    }
    fn bin(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use design::Icon;
        let width = ui.available_width();
        let height = ui.available_height();
        let compact = width < 255.0;
        let rail = if compact { 32.0 } else { 66.0 };
        let audio_key = egui::Id::new("kadrs.12.media.audio-filter");
        let mut audio_only = ctx.data(|d| d.get_temp::<bool>(audio_key).unwrap_or_default());
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(rail, height.max(0.0)),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    ui.set_width(rail);
                    ui.add_space(8.0);
                    if design::icon_action(ui, Icon::Media, "Медиа", compact, !audio_only).clicked()
                    {
                        audio_only = false;
                    }
                    if design::icon_action(ui, Icon::Audio, "Аудио", compact, audio_only).clicked()
                    {
                        audio_only = true;
                    }
                    if design::icon_action(ui, Icon::Text, "Текст", compact, false).clicked() {
                        self.title();
                    }
                    if design::icon_action(ui, Icon::Effects, "Эффекты", compact, false).clicked()
                    {
                        self.quick_inspector(ctx, "blur");
                    }
                    if design::icon_action(ui, Icon::Transition, "Переходы", compact, false)
                        .clicked()
                    {
                        self.quick_inspector(ctx, "transition");
                    }
                    if design::icon_action(ui, Icon::Filters, "Фильтры", compact, false).clicked()
                    {
                        self.quick_inspector(ctx, "color");
                    }
                },
            );
            ctx.data_mut(|d| d.insert_temp(audio_key, audio_only));
            ui.separator();
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                ui.add_space(8.0);
                let import = if compact { "Импорт" } else { "Импорт…" };
                let search = if compact { "Поиск" } else { "Поиск медиа…" };
                let gap = ui.spacing().item_spacing.x;
                let measure = |text: &str, style: egui::TextStyle| {
                    ui.fonts(|fonts| {
                        fonts.layout_no_wrap(text.to_owned(), style.resolve(ui.style()), WHITE)
                            .size().x
                    })
                };
                let import_width = (measure(import, egui::TextStyle::Button)
                    + ui.spacing().button_padding.x * 2.0 + 2.0)
                    .max(ui.spacing().interact_size.x).ceil();
                // TextEdit desires its inner span; its normal left/right margins
                // add 8 logical points. Keep the same field and command on resize.
                let search_min = (measure(search, egui::TextStyle::Body) + 10.0).max(42.0);
                let available = ui.available_width();
                let placement = liquid_glass_layout::partition_media_search(
                    available, import_width, search_min, gap,
                ).ok();
                let inline = placement.as_ref().is_some_and(|p| p.inline);
                let outer_search = placement.as_ref().map_or(available, |p| p.search.width());
                let import_enabled = !self.importing;
                let draw_import = |ui: &mut egui::Ui| {
                    ui.add_enabled(import_enabled, egui::Button::new(import))
                        .on_hover_text("Импорт локальных файлов (Ctrl+I)")
                        .clicked()
                };
                let draw_search = |ui: &mut egui::Ui, query: &mut String, search_id: egui::Id| {
                    ui.add(egui::TextEdit::singleline(query)
                        .id(search_id)
                        .hint_text(design::media_search_label(search))
                        .desired_width((outer_search - 8.0).max(24.0)))
                        .on_hover_text(search);
                };
                let clicked = if inline {
                    ui.horizontal(|ui| {
                        let clicked = draw_import(ui);
                        let search_id = ui.next_auto_id();
                        draw_search(ui, &mut self.query, search_id);
                        clicked
                    }).inner
                } else {
                    // Capture the same ID under the Import row and submit the
                    // same field one row below without dropping its keyboard focus.
                    let (clicked, search_id) = ui.horizontal(|ui| {
                        let clicked = draw_import(ui);
                        (clicked, ui.next_auto_id())
                    }).inner;
                    draw_search(ui, &mut self.query, search_id);
                    clicked
                };
                if clicked { self.import_picker(ctx); }
                ui.add_space(design::SPACE);
                let query = self.query.to_lowercase();
                let content = ui.available_width().max(18.0);
                let columns = if content >= 208.0 { 2 } else { 1 };
                let card_w = (content - (columns - 1) as f32 * design::GUTTER) / columns as f32;
                let image_h = (card_w * 9.0 / 16.0).clamp(44.0, 115.0);
                // On the narrower Stage A Media panel the existing labels
                // wrap instead of painting across the panel boundary.
                let narrow_actions = content < 300.0;
                let reserve = if self.cut.native_v1.is_some() && self.bin_selection
                    .and_then(|i| self.assets.get(i))
                    .is_some_and(|asset| matches!(asset, Asset::Video(_)))
                {
                    if narrow_actions { 78.0 } else { 54.0 }
                } else if self.bin_selection.is_some() {
                    if narrow_actions { 54.0 } else { 30.0 }
                } else {
                    6.0
                };
                let wrapped_footer = if !inline && self.bin_selection.is_some() {
                    // On the narrow stack both existing media action labels
                    // may span two text lines, beside the original asset count.
                    // Reserve that live group; the thumbnail list yields first.
                    2.0 * ui.spacing().interact_size.y + ui.spacing().item_spacing.y
                } else { 0.0 };
                let thumbnail_floor = if wrapped_footer > 0.0 { 40.0 } else { 56.0 };
                let list_and_footer_height = ui.available_height();
                let compact_floor = if inline { 56.0 } else { 40.0 };
                let compact_for = |ui: &egui::Ui, count: usize, video: bool, overwrite: bool| {
                    if !(78.0..160.0).contains(&content) {
                        return None;
                    }
                    let galleys = design::media_footer_galleys(ui, content, count, video, overwrite)?;
                    let layout = liquid_glass_layout::partition_media_compact_footer(
                        content, list_and_footer_height, galleys.rows.get(..galleys.len)?,
                        ui.spacing().item_spacing.y, compact_floor,
                    )?;
                    Some((galleys, layout))
                };
                let planned_roles = self.bin_selection.and_then(|i| self.assets.get(i)).map(|asset| {
                    let video = matches!(asset, Asset::Video(_));
                    (video, video && self.cut.native_v1.is_some())
                });
                let compact_plan = planned_roles.and_then(|(video, overwrite)| {
                    compact_for(ui, self.assets.len(), video, overwrite)
                });
                let legacy_scroll_height = (list_and_footer_height - reserve - wrapped_footer)
                    .max(thumbnail_floor);
                let scroll_height = compact_plan.as_ref().map_or(legacy_scroll_height, |(_, plan)| plan.scroll_height);
                let visible: Vec<_> = self
                    .assets
                    .iter()
                    .enumerate()
                    .filter(|(_, asset)| {
                        (!audio_only || !matches!(asset, Asset::Video(_)))
                            && name(asset.path()).to_lowercase().contains(&query)
                    })
                    .map(|(index, _)| index)
                    .collect();
                let all = self.assets.len();
                let media_scroll = egui::ScrollArea::vertical()
                    .id_salt("library")
                    .auto_shrink([false, false])
                    .max_height(scroll_height);
                let media_scroll = if compact_plan.is_some() {
                    media_scroll.min_scrolled_height(compact_floor)
                } else {
                    media_scroll
                };
                media_scroll.show(ui, |ui| {
                        if visible.is_empty() {
                            tip(
                                ui,
                                if all == 0 {
                                    "Нет локальных медиа"
                                } else {
                                    "Ничего не найдено"
                                },
                                if all == 0 {
                                    "Импортируйте или перетащите видео и аудио."
                                } else {
                                    "Измените запрос или выберите «Медиа». "
                                },
                            );
                        }
                        for row in visible.chunks(columns) {
                            ui.horizontal(|ui| {
                                for &i in row {
                                    let asset = self.assets[i].clone();
                                    let title = name(asset.path());
                                    let selected = self.bin_selection == Some(i);
                                    let (r, response) = ui.allocate_exact_size(
                                        egui::vec2(card_w, image_h + 20.0),
                                        Sense::click(),
                                    );
                                    response.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::Button,
                                            ui.is_enabled(),
                                            &title,
                                        )
                                    });
                                    if ui.is_rect_visible(r) {
                                        let p = ui.painter_at(r);
                                        let thumb = Rect::from_min_size(
                                            r.min,
                                            egui::vec2(r.width(), image_h),
                                        );
                                        p.rect_filled(
                                            r,
                                            design::RADIUS,
                                            if selected {
                                                design::MINT_DARK
                                            } else if response.hovered() {
                                                design::SURFACE_HOVER
                                            } else {
                                                BG
                                            },
                                        );
                                        p.rect_filled(thumb, design::RADIUS, MON);
                                        let image = match (self.tools.as_ref().ok(), &asset) {
                                            (Some(tools), Asset::Video(media)) if !self.busy() => {
                                                design::thumbnail(ctx, tools, media)
                                            }
                                            _ => None,
                                        };
                                        if let Some(texture) = image {
                                            p.with_clip_rect(thumb.shrink(1.0)).image(
                                                texture.id(),
                                                thumb.shrink(1.0),
                                                Rect::from_min_max(
                                                    egui::Pos2::ZERO,
                                                    egui::pos2(1.0, 1.0),
                                                ),
                                                C::WHITE,
                                            );
                                        } else {
                                            let icon = if matches!(asset, Asset::Video(_)) {
                                                Icon::Video
                                            } else {
                                                Icon::Audio
                                            };
                                            design::glyph(
                                                &p,
                                                Rect::from_center_size(
                                                    thumb.center(),
                                                    egui::Vec2::splat(22.0),
                                                ),
                                                icon,
                                                design::PREVIEW_MUTED,
                                            );
                                        }
                                        let label = frame_time(asset.len(), self.cut.base.fps);
                                        design::paint_bin_metadata(&p, r, thumb, &title, &label);
                                        if selected || response.has_focus() {
                                            p.rect_stroke(
                                                r,
                                                design::RADIUS,
                                                Stroke::new(1.4_f32, design::MINT),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                    }
                                    let add_hint = if self.legacy_v1_refusal().is_some() && matches!(&asset, Asset::Video(_)) {
                                        "Добавление V1 здесь недоступно. Для наложений используйте меню медиа."
                                    } else {
                                        "Двойной клик добавляет на первую подходящую дорожку."
                                    };
                                    let response = response.on_hover_text(format!("{}\n{add_hint}", asset.path().display()));
                                    if response.clicked() || response.secondary_clicked() {
                                        self.bin_selection = Some(i);
                                    }
                                    if response.double_clicked() {
                                        match &asset {
                                            Asset::Video(media) => self.video(media.clone()),
                                            Asset::Audio(..) => {
                                                if let Some(track) = self.cut.audio_tracks.first() {
                                                    self.audio(&asset, track.id);
                                                }
                                            }
                                        }
                                    }
                                    response.context_menu(|ui| self.add_media_menu(ui, &asset));
                                }
                            });
                        }
                    });
                if let Some(asset) = self.bin_selection.and_then(|i| self.assets.get(i)).cloned() {
                    let video = matches!(&asset, Asset::Video(_));
                    let roles = (video, video && self.cut.native_v1.is_some());
                    // A card can change selection during this very pass. Refit
                    // from the live roles only if the unclaimed height allows
                    // it; otherwise use the stock layout until the next pass.
                    let live_plan = if planned_roles != Some(roles) {
                        compact_for(ui, self.assets.len(), roles.0, roles.1)
                            .filter(|(_, measured)| measured.footer_reserve <= ui.available_height())
                    } else {
                        None
                    };
                    let compact = if planned_roles == Some(roles) {
                        compact_plan.as_ref().map(|(galleys, _)| galleys)
                    } else {
                        live_plan.as_ref().map(|(galleys, _)| galleys)
                    };
                    ui.horizontal_wrapped(|ui| {
                        let padding = ui.spacing().button_padding.x;
                        let menu: egui::WidgetText = compact.map_or_else(|| "На таймлайн…".into(), |galleys| galleys.menu.clone().into());
                        if let Some(galleys) = compact {
                            ui.spacing_mut().button_padding.x = galleys.pad_x;
                            ui.set_row_height(galleys.rows[0].height);
                        }
                        ui.menu_button(menu, |ui| {
                            self.add_media_menu(ui, &asset)
                        });
                        if compact.is_some() {
                            ui.end_row();
                        }
                        if let Asset::Video(media) = &asset {
                            if let Some(galleys) = compact {
                                ui.set_row_height(galleys.rows[1].height);
                            }
                            let label: egui::WidgetText = compact.and_then(|galleys| galleys.draft.clone())
                                .map_or_else(|| "Черновик событий…".into(), Into::into);
                            if ui
                                .small_button(label)
                                .on_hover_text("Найти появление выбранной подсказки HUD в импортированном видео. Монтаж не меняется.")
                                .clicked()
                            {
                                self.program_scope_close();
                                self.killfeed_open(media.clone(), ui.ctx());
                            }
                            if compact.is_some() {
                                ui.end_row();
                            }
                        }
                        let count = self.assets.len();
                        if let Some(galleys) = compact {
                            ui.set_row_height(galleys.rows[if video { 2 } else { 1 }].height);
                            ui.add(egui::Label::new(galleys.count.clone()));
                            ui.spacing_mut().button_padding.x = padding;
                        } else {
                            ui.weak(format!("{count} медиа"));
                        }
                    });
                    if self.cut.native_v1.is_some() {
                        if let Asset::Video(media) = &asset {
                            let padding = ui.spacing().button_padding.x;
                            if let Some(galleys) = compact {
                                ui.spacing_mut().button_padding.x = galleys.pad_x;
                            }
                            self.three_point_media_button(ui, media, false, studio_three_point::Mode::Overwrite,
                                compact.and_then(|galleys| galleys.overwrite.clone()));
                            if compact.is_some() {
                                ui.spacing_mut().button_padding.x = padding;
                            }
                        }
                    }
                }
            });
        });
    }

    fn three_point_media_button(
        &mut self,
        ui: &mut egui::Ui,
        media: &Media,
        in_menu: bool,
        mode: studio_three_point::Mode,
        compact_label: Option<std::sync::Arc<egui::Galley>>,
    ) {
        let refusal = if mode == studio_three_point::Mode::Align {
            self.three_point_alignment_entry_refusal(media)
        } else {
            self.three_point_entry_refusal(media)
        };
        let (label, hint) = match mode {
            studio_three_point::Mode::Overwrite => (
                "Трёхточечная замена…",
                "Выберите независимый источник и существующую цель V1. Фиксируются кадры Source IN/OUT и Program IN.",
            ),
            studio_three_point::Mode::Insert => (
                "Трёхточечная вставка…",
                "Вставить отрезок источника на стыке перед выбранным правым V1, со сдвигом последующих клипов.",
            ),
            studio_three_point::Mode::Angle => (
                "Два ракурса A/B…",
                "Выберите ракурс A на V1 и отдельный B в медиатеке. Сопоставьте показанные кадры вручную; звук A1 останется прежним.",
            ),
            studio_three_point::Mode::Align => (
                "Настроить ракурс A/B…",
                "Уточнить синхропару готовой нарезки A/B/A: изменятся только кадры внутри существующего окна B.",
            ),
        };
        let action = if in_menu {
            egui::Button::new(label)
        } else {
            let text: egui::WidgetText = compact_label.map_or_else(|| label.into(), Into::into);
            egui::Button::new(text).small()
        };
        if ui
            .add_enabled(refusal.is_none(), action)
            .on_hover_text(hint)
            .on_disabled_hover_text(refusal.unwrap_or(""))
            .clicked()
        {
            if in_menu {
                ui.close_menu();
            }
            self.program_scope_close();
            self.three_point_open(media.clone(), mode, ui.ctx());
        }
    }

    fn add_media_menu(&mut self, ui: &mut egui::Ui, asset: &Asset) {
        if let Asset::Video(media) = asset {
            if ui.button("Кадры исходника 144/240…").clicked() {
                ui.close_menu();
                self.program_scope_close();
                self.high_rate_source_open(media.clone(), ui.ctx());
            }
            if ui.button("Черновик событий…").clicked() {
                ui.close_menu();
                self.program_scope_close();
                self.killfeed_open(media.clone(), ui.ctx());
            }
            self.three_point_media_button(ui, media, true, studio_three_point::Mode::Overwrite, None);
            self.three_point_media_button(ui, media, true, studio_three_point::Mode::Insert, None);
            if self.cut.native_v1.is_some() {
                self.three_point_media_button(ui, media, true, studio_three_point::Mode::Angle, None);
            }
            if self.cut.native_v1.as_ref().is_some_and(|native| native.clips.len() == 3) {
                self.three_point_media_button(ui, media, true, studio_three_point::Mode::Align, None);
            }
            ui.separator();
            if ui
                .add_enabled(
                    self.legacy_v1_refusal().is_none(),
                    egui::Button::new("Основное видео (V1)"),
                )
                .on_disabled_hover_text(self.legacy_v1_refusal().unwrap_or(""))
                .clicked()
            {
                ui.close_menu();
                self.video(media.clone());
            }
            let tracks: Vec<_> = self
                .cut
                .video_tracks
                .iter()
                .map(|t| (t.id, t.name.clone()))
                .collect();
            for (id, name) in tracks {
                let no = self.lane_timing_refusal(EditLane::Video(id));
                if ui
                    .add_enabled(
                        no.is_none(),
                        egui::Button::new(format!("Наложение · {name}")),
                    )
                    .on_disabled_hover_text(no.unwrap_or(""))
                    .clicked()
                {
                    ui.close_menu();
                    self.overlay(media.clone(), id);
                }
            }
        }
        if asset.audio() {
            let tracks: Vec<_> = self
                .cut
                .audio_tracks
                .iter()
                .map(|t| (t.id, t.name.clone()))
                .collect();
            for (id, name) in tracks {
                let no = self.lane_timing_refusal(EditLane::Audio(id));
                if ui
                    .add_enabled(no.is_none(), egui::Button::new(format!("Звук · {name}")))
                    .on_disabled_hover_text(no.unwrap_or(""))
                    .clicked()
                {
                    ui.close_menu();
                    self.audio(asset, id);
                }
            }
        }
    }

    fn inspector(&mut self, ui: &mut egui::Ui) {
        let route = ui
            .ctx()
            .data_mut(|d| d.remove_temp::<&'static str>(egui::Id::new("kadrs12.inspector-route")));
        let native_v1 = self.cut.native_v1.is_some();
        let v1_lock = self.cut.track_locks.is_edit_locked(EditLane::V1);
        let selected_lane = self.choice.and_then(|sel| self.selection_edit_lane(sel));
        let edit_locked =
            selected_lane.is_some_and(|lane| self.cut.track_locks.is_edit_locked(lane));
        let sync_protected = matches!(selected_lane, Some(EditLane::Audio(id)) if self.cut.track_locks.is_sync_locked(id));
        let native_selection = native_v1 && matches!(self.choice, Some(Selection::Video(_)));
        let tab = if native_selection {
            studio12::InspectorTab::Video
        } else {
            studio12::inspector_tabs(ui, self.choice, route)
        };
        if native_selection
            || !matches!(
                self.choice,
                Some(Selection::Video(_) | Selection::Overlay(_))
            )
        {
            ui.horizontal(|ui| heading(ui, "03", "Инспектор"));
        }
        if matches!(self.choice, Some(Selection::Audio(id)) if !self.cut.detached_audio.contains_key(&id))
            && ui
                .add_enabled(
                    !self.auto_caption_busy(),
                    egui::Button::new("Автосубтитры локально…"),
                )
                .on_hover_text("Распознать исходный звук выбранного A-клипа. Проект изменится только после применения черновика.")
                .clicked()
        {
            self.auto_caption_open(ui.ctx());
        }
        let mut open_motion = false;
        let mut open_stabilize = None;
        let mut open_matte = false;
        let mut open_precision = false;
        let mut native_volume = None;
        let mut open_linked = None;
        let mut open_a1_bell_eq = None;
        let mut open_a1_compressor = None;
        let mut open_a1_gain = None;
        let mut hfr_mute_switch = None;
        let mut open_media_relink = None;
        let mut open_media_relink_group = None;
        let mut open_scene = None;
        let mut open_transition_lab = None;
        let mut open_sdr_lut = None;
        let mut open_pip_chroma = None;
        let mut standalone_mask = None;
        let mut apply = None;
        let mut fx = None;
        let mut jump = None;
        let mut place_primary = None;
        let mut grade_commit = None;
        let mut playback_commit = None;
        let mut curve_commit = None;
        let mut vector_commit = None;
        let source_at_playhead = match self.choice {
            Some(Selection::Video(id)) => self.cut.primary_source_ms(id, self.at),
            _ => None,
        };
        let video_tracks = self.cut.video_tracks.clone();
        let audio_tracks = self.cut.audio_tracks.clone();
        egui::ScrollArea::vertical()
            .id_salt("inspector")
            .show(ui, |ui| {
                if edit_locked || sync_protected {
                    if edit_locked {
                        ui.colored_label(GOLD, "EDIT LOCK · только просмотр");
                    } else {
                        ui.colored_label(design::MINT, "SYNC · защита синхронизации");
                    }
                    if ui.small_button("Настроить защиту").clicked() {
                        self.open_track_manager(selected_lane);
                    }
                }
                ui.add_enabled_ui(!edit_locked, |ui| {
                match self.edit.as_mut() {
                    Some(Edit::Video(c)) if native_v1 => {
                        section(ui, "V1 / ОСНОВНАЯ ДОРОЖКА", BLUE);
                        item_name(ui, &c.media.path);
                        open_precision = studio25::native_frame_card(ui, &self.cut, c.id);
                        ui.separator();
                        if route == Some("color") {
                            studio12::reveal_grade(ui, c.id);
                        }
                        if self.motion05.grade_form(ui, c.id) {
                            grade_commit = Some(c.id);
                        }
                        if studio_sdr_lut::inspector_entry(ui, &self.cut, c.id) {
                            open_sdr_lut = Some(c.id);
                        }
                        if c.media.has_audio {
                            ui.separator();
                            ui.add(egui::Slider::new(&mut c.volume, 0.0..=2.0).text("Громкость исходника"));
                            if ui.button("Применить громкость").clicked() {
                                native_volume = Some((c.id, c.volume));
                            }
                        }
                    }
                    Some(Edit::Video(c)) => {
                        section(ui, "V1 / ОСНОВНАЯ ДОРОЖКА", BLUE);
                        item_name(ui, &c.media.path);
                        if tab == studio12::InspectorTab::Video
                            && ui.small_button("Исходный файл…")
                                .on_hover_text("Сохранить отпечаток оригинала или найти тот же файл после перемещения.")
                                .clicked()
                        {
                            open_media_relink = Some(c.id);
                        }
                        if tab == studio12::InspectorTab::Video
                            && studio_motion_stabilize::inspector_entry(ui, &self.cut, c.id)
                        {
                            open_stabilize = Some(c.id);
                        }
                        if self.cut.hfr_pitch_audio.is_some_and(|binding| binding.clip_id == c.id) {
                            ui.label(Rich::new("Покадровое HFR · тон звука понижен").small().color(design::MINT));
                            if ui.button("Оставить покадровое видео без звука").clicked() {
                                hfr_mute_switch = Some(c.id);
                            }
                        }
                        let linked = self.cut.linked_audio_for_video(c.id);
                        if let Some(audio_id) = linked {
                            if let Some(audio) = self.cut.audio.iter().find(|audio| audio.id == audio_id) {
                                ui.label(Rich::new(format!("Звук V1 направлен в A{}", u16::from(audio.track) + 1)).small().strong().color(design::MINT));
                            }
                            if ui.small_button("Монтаж J/L…").clicked() {
                                open_linked = Some(studio20::LinkOpen::Video(c.id));
                            }
                        } else if c.media.has_audio && ui.small_button("Отделить звук…").clicked() {
                            open_linked = Some(studio20::LinkOpen::Video(c.id));
                        }
                        if tab == studio12::InspectorTab::Video {
                            let same_locator = self.cut.base.clips.iter().any(|other| {
                                other.id != c.id
                                    && other.media.path.as_os_str() == c.media.path.as_os_str()
                            });
                            let group_here = self.cut.source_relink_group_pin.as_ref()
                                .is_some_and(|pin| pin.clip_ids.contains(&c.id));
                            if (same_locator || group_here)
                                && ui.small_button("Исходник группы V1…")
                                    .on_hover_text("Восстановить все проверенные части одного исходника одной правкой.")
                                    .clicked()
                            {
                                open_media_relink_group = Some(c.id);
                            }
                        }
                        match tab {
                            studio12::InspectorTab::Speed => {
                                if self.cut.speed_curve(c.id).is_some() {
                                    ui.label(Rich::new("Кривая активна. Один режим воспроизведения заменит её.").small().color(GOLD));
                                }
                                if self.motion05.speed_form(ui, c, source_at_playhead) {
                                    playback_commit = Some((c.id, self.motion05.retime()));
                                }
                                if let Some(action) = self.curve06.form(ui, c, source_at_playhead) {
                                    curve_commit = Some((c.id, action));
                                }
                            }
                            _ => {
                                ui.separator();
                                if let Some(action) = self.vector07.form(ui, c.id, self.cut.base.fps, route == Some("blur")) {
                                    vector_commit = Some((c.id, action));
                                }
                                studio12::inspector_section(ui, "Монтаж / стык", c.id, false, route == Some("transition"), |ui| {
                                    number(ui, "Начало исходника, мс", &mut c.in_ms, 0, c.media.duration_ms.saturating_sub(1));
                                    number(ui, "Конец исходника, мс", &mut c.out_ms, 1, c.media.duration_ms);
                                    if c.media.has_audio && linked.is_none() {
                                        ui.add(egui::Slider::new(&mut c.volume, 0.0..=2.0).text("Громкость исходника"));
                                    }
                                    number(ui, "Пауза перед клипом, мс", &mut self.primary_gap_ms, 0, 86_400_000);
                                    ui.weak("Пауза вставляет чёрный участок и сдвигает следующие клипы. Сначала уберите переход от предыдущего клипа, если он есть.");
                                    if ui.button("Применить монтаж").clicked() {
                                        apply = Some(Edit::Video(c.clone()));
                                    }
                                    number(ui, "Позиция V1, мс", &mut self.primary_start_ms, 0, 86_400_000);
                                    if ui.button("Поместить клип").clicked() {
                                        place_primary = Some((c.id, self.primary_start_ms));
                                    }
                                    ui.separator();
                                    section(ui, "ПЕРЕХОД К СЛЕДУЮЩЕМУ КЛИПУ", GOLD);
                                    if let Some(max) = self.cut.max_transition_ms(c.id) {
                                        studio08::form(ui, c.id, &mut self.kind, &mut self.projection08);
                                        if let Some(preset) = self.cut.transition_graph(c.id) {
                                            ui.label(Rich::new(&preset.name).color(design::MINT));
                                        }
                                        if ui.button("Открыть Transition Lab…").clicked() {
                                            open_transition_lab = Some(c.id);
                                        }
                                        number(ui, "Длительность, мс", &mut self.overlap, self.cut.min_transition_ms(), max);
                                        if let Some(midpoint) = transition_middle(&self.cut, c.id) {
                                            if ui.small_button("К середине перехода").clicked() {
                                                jump = Some(midpoint);
                                            }
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            if ui.button("Применить переход").clicked() {
                                                fx = Some((c.id, true));
                                            }
                                            if ui.add_enabled(
                                                self.cut.transitions.iter().any(|t| t.after_id == c.id),
                                                egui::Button::new("Убрать"),
                                            ).clicked() {
                                                fx = Some((c.id, false));
                                            }
                                        });
                                    } else {
                                        ui.weak("Нет соседнего клипа или запаса кадров для перехода.");
                                    }
                                });
                                if route == Some("color") {
                                    studio12::reveal_grade(ui, c.id);
                                }
                                if self.motion05.ordinary_grade_form(ui, c.id) {
                                    grade_commit = Some(c.id);
                                }
                                if studio_sdr_lut::inspector_entry(ui, &self.cut, c.id) {
                                    open_sdr_lut = Some(c.id);
                                }
                                studio12::inspector_section(ui, "След движения", c.id, false, false, |ui| {
                                    ui.weak("Смешивает соседние кадры. Это отдельный эффект, не векторное размытие.");
                                    egui::ComboBox::from_id_salt("motion-trail")
                                        .selected_text(if c.blur_frames == 0 { "Выкл.".into() } else { format!("Кадров: {}", c.blur_frames) })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut c.blur_frames, 0, "Выкл.");
                                            for n in 2..=12 {
                                                ui.selectable_value(&mut c.blur_frames, n, format!("Кадров: {n}"));
                                            }
                                        });
                                    if ui.button("Применить след").clicked() {
                                        apply = Some(Edit::Video(c.clone()));
                                    }
                                });
                            }
                        }
                    }
                    Some(Edit::Overlay(c)) => {
                        section(ui, "V2+ / ВИДЕОСЛОЙ", VIOLET);
                        item_name(ui, &c.media.path);
                        if tab == studio12::InspectorTab::Video {
                            if studio_pip_chroma::inspector_entry(ui, &self.cut, c.id) {
                                open_pip_chroma = Some(c.id);
                            }
                            if ui.small_button("Маска слоя…")
                                .on_hover_text("Открыть отдельную маску слоя на вкладке «Анимация».")
                                .clicked()
                            {
                                ui.ctx().data_mut(|data| data.insert_temp(
                                    egui::Id::new("kadrs12.inspector-route"), "animation",
                                ));
                                ui.ctx().request_repaint();
                            }
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .button("Яркостная маска…")
                                .on_hover_text("Использовать яркость клипа прямо над слоем. Изменения вступят в силу только после применения.")
                                .clicked()
                            {
                                open_matte = true;
                            }
                            if let Some(binding) = &self.cut.track_matte {
                                if binding.donor_id == c.id {
                                    ui.label(Rich::new("Донор маски").small().color(design::MINT));
                                } else if binding.target_id == c.id {
                                    ui.label(Rich::new("Маска подключена").small().color(design::MINT));
                                }
                            }
                        });
                        if tab == studio12::InspectorTab::Animation {
                            ui.separator();
                            section(ui, "ПЕРЕНОС ДВИЖЕНИЯ", design::MINT);
                            if self.cut.motion_binding(c.id).is_some() {
                                ui.label(Rich::new("Профиль Motion DNA привязан").color(design::MINT));
                            }
                            if ui.button("Открыть Motion DNA").clicked() {
                                open_motion = true;
                            }
                            ui.weak("Измеренный сдвиг суммируется с анимацией позиции слоя.");
                            ui.separator();
                            let mask_context = studio03::MaskContext {
                                before: self.cut.visual_fx.get(&c.id).and_then(|fx| fx.mask),
                                chroma: self.cut.pip_chroma.is_some_and(|key| key.clip_id == c.id),
                                visible: self.cut.is_track_enabled(kadrs::timeline::TrackKind::Video, self.cut.overlay_track(c.id)),
                            };
                            let controls = self.advanced.overlay_controls(ui, c, self.at, &video_tracks, mask_context);
                            jump = controls.jump;
                            standalone_mask = controls.mask;
                            if let Some(error) = self.advanced.effect_error() {
                                ui.colored_label(C::LIGHT_RED, error);
                            }
                            if ui.button("Применить маску и ключи").clicked() {
                                apply = Some(Edit::Overlay(c.clone()));
                            }
                            let (transform_jump, commit_transform) = self.advanced.transform_editor.form(ui, c, self.at);
                            jump = transform_jump.or(jump);
                            if commit_transform {
                                apply = Some(Edit::Overlay(c.clone()));
                            }
                        } else {
                            ui.separator();
                            studio12::inspector_section(ui, "Трансформация", c.id, true, false, |ui| {
                                let keyed_position = self.cut.visual_fx.get(&c.id).is_some_and(|fx| !fx.keys.is_empty());
                                if keyed_position {
                                    ui.weak("Позиция и непрозрачность заданы ключами. Измените их на вкладке «Анимация».");
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Позиция");
                                        ui.add(egui::DragValue::new(&mut c.x).range(0.0..=1.0).speed(0.01).fixed_decimals(2).prefix("X "));
                                        ui.add(egui::DragValue::new(&mut c.y).range(0.0..=1.0).speed(0.01).fixed_decimals(2).prefix("Y "));
                                    });
                                    ui.add(egui::Slider::new(&mut c.opacity, 0.0..=1.0).text("Непрозрачность"));
                                }
                                studio12::overlay_affine(ui, &mut self.advanced.transform_editor.fx, false);
                                ui.add(egui::Slider::new(&mut c.width, 0.05..=1.0).text("Ширина слоя"));
                                if ui.button("Применить трансформацию").clicked() {
                                    apply = Some(Edit::Overlay(c.clone()));
                                }
                            });
                            studio12::inspector_section(ui, "Монтаж слоя", c.id, false, route == Some("transition"), |ui| {
                                number(ui, "Начало на таймлайне, мс", &mut c.start_ms, 0, 86_400_000);
                                number(ui, "Начало исходника, мс", &mut c.in_ms, 0, c.media.duration_ms.saturating_sub(1));
                                number(ui, "Конец исходника, мс", &mut c.out_ms, 1, c.media.duration_ms);
                                studio12::overlay_affine(ui, &mut self.advanced.transform_editor.fx, true);
                                if ui.button("Применить монтаж слоя").clicked() {
                                    apply = Some(Edit::Overlay(c.clone()));
                                }
                            });
                            if route == Some("color") {
                                studio12::reveal_grade(ui, c.id);
                            }
                            if self.motion05.grade_form(ui, c.id) {
                                grade_commit = Some(c.id);
                            }
                        }
                    }
                    Some(Edit::Audio(c)) => {
                        section(ui, &format!("A{} / ЗВУК", u16::from(c.track) + 1), AQUA);
                        item_name(ui, &c.path);
                        let linked = studio20::audio_summary(ui, &self.cut, c);
                        if studio_a1_bell_eq::a1_bell_eq_trigger(ui, &self.cut, c.id) {
                            open_a1_bell_eq = Some(c.id);
                        }
                        if studio_a1_compressor::a1_compressor_trigger(ui, &self.cut, c.id) {
                            open_a1_compressor = Some(c.id);
                        }
                        if studio_a1_gain::a1_gain_trigger(ui, &self.cut, c.id) {
                            open_a1_gain = Some(c.id);
                        }
                        if sync_protected {
                            ui.label(format!("Позиция: {} мс · обрезка: {}..{} мс", c.start_ms, c.in_ms, c.out_ms));
                            ui.weak(SYNC_LOCK_HINT);
                            ui.add(egui::Slider::new(&mut c.gain, 0.0..=2.0).text("Громкость"));
                            if ui.button("Применить громкость").clicked() {
                                apply = Some(Edit::Audio(c.clone()));
                            }
                        } else if linked {
                            if ui.button("Монтаж J/L…").clicked() {
                                open_linked = Some(studio20::LinkOpen::Audio(c.id));
                            }
                            if let Some(link) = self.cut.detached_audio.get(&c.id) {
                                if ui.small_button("Выбрать связанный V1").clicked() {
                                    open_linked = Some(studio20::LinkOpen::Picture(link.video_id));
                                }
                            }
                        } else {
                            number(ui, "Начало, мс", &mut c.start_ms, 0, 86_400_000);
                            trim(ui, &mut c.in_ms, &mut c.out_ms, c.source_duration_ms);
                            ui.add(egui::Slider::new(&mut c.gain, 0.0..=2.0).text("Gain"));
                            egui::ComboBox::from_id_salt("audio-lane")
                                .selected_text(format!("A{}", u16::from(c.track) + 1))
                                .show_ui(ui, |ui| {
                                    for track in &audio_tracks {
                                        let lane = EditLane::Audio(track.id);
                                        let available = track.id == c.track || (!self.cut.track_locks.is_edit_locked(lane)
                                            && !self.cut.track_locks.is_sync_locked(track.id));
                                        ui.add_enabled_ui(available, |ui| {
                                            ui.selectable_value(
                                                &mut c.track,
                                                track.id,
                                                format!("A{} · {}", u16::from(track.id) + 1, track.name),
                                            );
                                        });
                                    }
                                });
                            if ui.button("Применить к аудио").clicked() {
                                apply = Some(Edit::Audio(c.clone()));
                            }
                        }
                    }
                    Some(Edit::Scene(c)) => {
                        section(ui, "S1 / 3D-СЦЕНА", studio22::TINT);
                        if let Some(scene) = self.cut.scenes3d.get(&c.scene_id) {
                            let (commit, open) = studio22::clip_form(ui, scene, c);
                            if commit { apply = Some(Edit::Scene(*c)); }
                            if open { open_scene = Some(c.scene_id); }
                        }
                    }
                    Some(Edit::Title(c)) => {
                        section(ui, "T / ТЕКСТ", GOLD);
                        // A short viewport can spend one fewer blank editor row.
                        // This remains the original multiline editor and buffer.
                        let title_rows = if ui.ctx().screen_rect().height() < 530.0 { 2 } else { 3 };
                        ui.add(
                            egui::TextEdit::multiline(&mut c.text)
                                .desired_rows(title_rows)
                                .desired_width(f32::INFINITY),
                        );
                        number(ui, "Начало, мс", &mut c.start_ms, 0, 86_400_000);
                        number(ui, "Конец, мс", &mut c.end_ms, 1, 86_400_000);
                        // This is the same stock Slider triplet, with unchanged rail
                        // width, numeric bounds, auto-ID order and Apply/Edit action.
                        // Shaping only the role caption prevents the compact inspector
                        // from shaving off the Russian label or narrowing the arrow
                        // and DragValue gradient that depends on the inherited rail.
                        let item_spacing = ui.spacing().item_spacing;
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 2.0);
                        let role = |caption: &str| {
                            let min_word = ui.fonts(|fonts| {
                                caption.split_whitespace().map(|word| {
                                    fonts.layout_no_wrap(word.to_owned(), FontId::proportional(11.0), C::WHITE)
                                        .size().x
                                }).fold(0.0_f32, f32::max)
                            });
                            let wrap_width = liquid_glass_layout::inspector_slider_role_budget(
                                ui.available_width(), ui.spacing().slider_width, 56.0,
                                ui.spacing().item_spacing.x, min_word,
                            ).unwrap_or(min_word.ceil());
                            design::title_slider_role(ui, caption, wrap_width)
                        };
                        let x_role = role("X position");
                        let y_role = role("Y position");
                        let size_role = role("Размер текста");
                        ui.add(egui::Slider::new(&mut c.x, 0.0..=0.98).text(x_role));
                        ui.add(egui::Slider::new(&mut c.y, 0.0..=0.98).text(y_role));
                        ui.add(egui::Slider::new(&mut c.size, 0.02..=0.25).text(size_role));
                        ui.spacing_mut().item_spacing = item_spacing;
                        ui.horizontal(|ui| {
                            ui.label("Цвет текста");
                            ui.color_edit_button_srgb(&mut c.color);
                        });
                        studio10::title_style_form(ui, c.id, &mut self.title_style10);
                        if ui.button("Применить титр").clicked() {
                            apply = Some(Edit::Title(c.clone()));
                        }
                    }
                    Some(Edit::Caption(c)) => {
                        if studio10::cue_form(ui, c) {
                            apply = Some(Edit::Caption(c.clone()));
                        }
                    }
                    None => tip(
                        ui,
                        "Выберите клип на таймлайне",
                        "Здесь редактируются клипы, стыки, слои, титры и субтитры.",
                    ),
                }
                });
                ui.separator();
                studio12::inspector_section(ui, "Холст / экспорт", 0, self.choice.is_none(), false, |ui| {
                let (mut width, mut height, mut fps) =
                    (self.cut.base.width, self.cut.base.height, self.cut.base.fps);
                egui::ComboBox::from_id_salt("canvas")
                    .selected_text(format!("{width} × {height}"))
                    .show_ui(ui, |ui| {
                        for (w, h) in [
                            (640, 360),
                            (1280, 720),
                            (1920, 1080),
                            (1080, 1920),
                            (1080, 1080),
                            (2560, 1440),
                            (3840, 2160),
                        ] {
                            if ui
                                .selectable_label((width, height) == (w, h), format!("{w} × {h}"))
                                .clicked()
                            {
                                (width, height) = (w, h);
                            }
                        }
                    });
                if native_v1 || v1_lock {
                    let why = if native_v1 { "нативное время V1" } else { "EDIT LOCK на V1" };
                    ui.label(format!("{fps} кадр/с · фиксировано: {why}"));
                } else {
                    egui::ComboBox::from_id_salt("fps")
                        .selected_text(format!("{fps} fps"))
                        .show_ui(ui, |ui| {
                            for f in [24, 25, 30, 50, 60, 120] {
                                ui.selectable_value(&mut fps, f, format!("{f} fps"));
                            }
                        });
                }
                if (width, height, fps)
                    != (self.cut.base.width, self.cut.base.height, self.cut.base.fps)
                {
                    self.mutate(|t| {
                        (t.base.width, t.base.height, t.base.fps) = (width, height, fps);
                        Ok(())
                    });
                    self.sync_edit();
                }
                ui.label(
                    Rich::new("H.264 + AAC / локальный рендер CPU")
                        .small()
                        .color(SOFT),
                );
                });
            });
        if open_precision {
            self.precision_open(ui.ctx());
        }
        if let Some((id, volume)) = native_volume {
            if self
                .mutate(|t| {
                    let clip = t
                        .base
                        .clips
                        .iter_mut()
                        .find(|c| c.id == id)
                        .context("Не найден клип V1")?;
                    clip.volume = volume;
                    Ok(())
                })
                .is_some()
            {
                self.sync_edit();
                self.note("Громкость исходника V1 обновлена.");
            }
        }
        if let Some(id) = open_scene {
            self.scene_open(ui.ctx(), id);
        }
        if let Some(id) = hfr_mute_switch {
            self.high_rate_switch_to_mute(id);
        }
        if let Some(id) = open_media_relink {
            self.media_relink_open(id);
        }
        if let Some(id) = open_media_relink_group {
            self.media_relink_group_open(id);
        }
        if let Some(id) = open_a1_bell_eq {
            self.a1_bell_eq_open(ui.ctx(), id);
        }
        if let Some(id) = open_a1_compressor {
            self.a1_compressor_open(ui.ctx(), id);
        }
        if let Some(id) = open_a1_gain {
            self.a1_gain_open(ui.ctx(), id);
        }
        if let Some(action) = open_linked {
            self.linked_audio_open(ui.ctx(), action);
        }
        if open_motion {
            self.motion_dna_open();
        }
        if let Some(clip) = open_stabilize {
            self.motion_stabilize_open(clip);
        }
        if open_matte {
            self.matte_open(ui.ctx());
        }
        if let Some(mask) = standalone_mask {
            self.apply_overlay_mask_only(mask);
        } else if let Some(e) = apply {
            self.apply(e);
        }
        if let Some(at) = jump {
            self.seek(at);
        }
        if let Some((id, start)) = place_primary {
            if self.mutate(|t| t.move_primary(id, start)).is_some() {
                self.select(Selection::Video(id));
                self.note(format!("Placed V1 clip at {}.", time(start)));
            }
        }
        if let Some((id, retime)) = playback_commit {
            if self.mutate(|t| t.set_primary_retime(id, retime)).is_some() {
                self.select(Selection::Video(id));
                self.note("Playback mode applied.");
            }
        }
        if let Some((id, action)) = curve_commit {
            let curve = match action {
                studio06::CurveAction::Set(c) => Some(c),
                studio06::CurveAction::Clear => None,
            };
            if self.mutate(|t| t.set_speed_curve(id, curve)).is_some() {
                self.select(Selection::Video(id));
                self.note("Speed curve updated.");
            }
        }
        if let Some((id, action)) = vector_commit {
            let settings = match action {
                studio07::BlurAction::Apply(settings) => Some(settings),
                studio07::BlurAction::Clear => None,
            };
            let on = settings.is_some_and(|settings| settings.is_active());
            if self.mutate(|t| t.set_motion_blur(id, settings)).is_some() {
                self.select(Selection::Video(id));
                self.note(if on {
                    "Vector motion blur applied. Updating authored preview."
                } else {
                    "Vector motion blur disabled."
                });
            }
        }
        if let Some(id) = grade_commit {
            let grade = self.motion05.grade;
            if self.mutate(|t| t.set_color_grade(id, grade)).is_some() {
                self.note("Color correction applied.");
            }
        }
        if let Some((id, on)) = fx {
            self.transition(id, on);
        }
        if let Some(id) = open_transition_lab {
            self.transition_lab_open_at(ui.ctx(), id);
        }
        if let Some(id) = open_sdr_lut {
            self.sdr_lut_open(id, ui.ctx());
        }
        if let Some(id) = open_pip_chroma {
            self.pip_chroma_open(id, ui.ctx());
        }
    }
    fn monitor(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        readout_surface: Option<studio03::TimelineReadoutSurface>,
    ) {
        let mins = egui::vec2(20.0, 30.0);
        let feedback = self.tools.is_err()
            || self.paused_error().is_some()
            || self.draft_error.is_some()
            || self.audio_warning.is_some()
            || self.tools.as_ref().is_ok_and(|t| t.ffplay().is_none());
        use liquid_glass_layout::{partition_program_footer, ClockPlacement, ProgramFooterMeasure};
        let playing = self.stream.is_some() || self.autoplay;
        let clock = self.program_draft().map(|d| d.clock);
        let fps = clock.map_or(self.cut.base.fps.max(1), ProgramClock::fps);
        let ordinal = clock.map(|clock| clock.frame_at_ms(self.at));
        let displayed = if playing {
            Some(program_frame(self.at, fps, self.cut.native_v1.is_some()))
        } else {
            ordinal.map(u128::from)
        };
        let at = displayed.map_or_else(|| "--:--:--:--".to_string(), |frame| frame_time_label(frame, fps));
        let len = clock.map_or_else(|| "--:--:--:--".to_string(), |clock| {
            frame_time_label(u128::from(clock.frames()), fps)
        });
        let readout = readout_surface.and_then(|surface| {
            if playing || surface.cursor != (self.rev, self.at) || self.program_texture().is_none() {
                return None;
            }
            self.paused_goal().map(|goal| (surface, goal))
        });
        let line = design::program_timecode_galley(ui, &at, &len, false);
        let pair = design::program_timecode_galley(ui, &at, &len, true);
        let w = ui.available_width();
        // Sizes come from the existing 30×26 transport buttons and the
        // quality selector's existing compact/regular width, not frame data.
        let center_width = if w >= 530.0 { 182.0 } else { 107.0 };
        let actual_proxies = self
            .draft
            .as_ref()
            .filter(|draft| draft.rev == self.rev && self.visible_rev == self.rev)
            .map_or(0, |draft| draft.proxy_clips);
        let quality_label = match self.preview_quality {
            PreviewQuality::Draft if actual_proxies != 0 => format!("Прокси {actual_proxies}"),
            PreviewQuality::Draft if w > 515.0 => "Черновик".to_owned(),
            PreviewQuality::Draft => "Draft".to_owned(),
            PreviewQuality::Full if w > 515.0 => "Полный".to_owned(),
            PreviewQuality::Full => "Full".to_owned(),
        };
        let quality_width = if w > 515.0 { 84.0_f32 } else { 50.0_f32 };
        let quality_text = ui.fonts(|fonts| {
            fonts.layout_no_wrap(quality_label.clone(), egui::TextStyle::Button.resolve(ui.style()), WHITE)
                .size().x
        });
        let spacing = ui.spacing();
        let quality_natural = quality_text + spacing.icon_width + spacing.icon_spacing
            + 2.0 * spacing.button_padding.x;
        let trailing_width = (30.0 + 4.0 + quality_width.max(quality_natural) + 5.0).max(96.0);
        let layout = partition_program_footer(w, ProgramFooterMeasure {
            both_clocks: line.size().x + 3.0,
            max_single_clock: pair.size().x + 3.0,
            transport: center_width,
            trailing: trailing_width,
            gap: 5.0,
        }).ok();
        let placement = layout.as_ref().map_or(ClockPlacement::SeparateRows, |p| p.clock_placement);
        let clock_height = match placement {
            ClockPlacement::Inline => 0.0,
            ClockPlacement::OwnRow => line.size().y + 3.0,
            ClockPlacement::SeparateRows => pair.size().y + 3.0,
        };
        let footer = (if feedback { 70.0 } else { 42.0 }) + clock_height;
        let room = (ui.available_size() - egui::vec2(0.0, footer)).max(mins);
        let (r, _) = ui.allocate_exact_size(room, Sense::hover());
        let p = ui.painter_at(r);
        p.rect_filled(r, 2.0, MON);
        let showed_pixels = self.program_texture().is_some();
        if let Some(t) = self.program_texture() {
            let dim = t.size_vec2();
            let scale = (room.x / dim.x).min(room.y / dim.y);
            let mut image_painter = p.clone();
            if !ui.is_enabled() {
                // Preserve the accepted .81 disabled Program fade even
                // though the surrounding interface is now a light theme.
                image_painter.set_fade_to_color(Some(C::from_gray(27)));
            }
            image_painter.image(
                t.id(),
                Rect::from_center_size(r.center(), dim * scale),
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                C::WHITE,
            );
        } else {
            let (head, hint) = if self.len() == 0 {
                (
                    "Пока нет монтажа",
                    "Добавьте видео, звук или титр на таймлайн.".into(),
                )
            } else if self.paused_error().is_some() {
                (
                    "Кадр недоступен",
                    "Повторите запрос под окном просмотра.".into(),
                )
            } else if clock.is_some() && !playing {
                (
                    "Запрашиваем кадр программы",
                    "Предыдущий кадр скрыт, пока текущий декодируется.".into(),
                )
            } else if self.draft_error.is_some() {
                (
                    "Просмотр недоступен",
                    "Посмотрите причину под окном просмотра.".into(),
                )
            } else {
                (
                    "Подготовка предпросмотра",
                    if self.draft_progress > 0.0 && self.progress.is_none() {
                        format!("Кадры пересчитываются… {:.0}%", self.draft_progress * 100.0)
                    } else {
                        "Подождите, кадры пересчитываются…".into()
                    },
                )
            };
            p.text(
                r.center() - egui::vec2(0.0, 9.0),
                Align2::CENTER_CENTER,
                head,
                FontId::proportional(23.0),
                design::PREVIEW_TEXT,
            );
            p.text(
                r.center() + egui::vec2(0.0, 18.0),
                Align2::CENTER_CENTER,
                hint,
                FontId::proportional(12.0),
                design::PREVIEW_MUTED,
            );
        }
        let (bar, _) = ui.allocate_exact_size(egui::vec2(w, 32.0 + clock_height), Sense::hover());
        let row = Rect::from_min_max(bar.min + egui::vec2(0.0, clock_height), bar.max);
        let fallback_center = Rect::from_min_size(row.min, egui::vec2(center_width.min(w), row.height()));
        let span_rect = |span: liquid_glass_layout::Span, r: Rect| {
            Rect::from_min_max(egui::pos2(r.left() + span.start, r.top()),
                egui::pos2(r.left() + span.end, r.bottom()))
        };
        let center = layout.as_ref().map_or(fallback_center, |s| span_rect(s.transport, row));
        let clock_row = if clock_height > 0.0 {
            Rect::from_min_max(bar.min, egui::pos2(bar.right(), row.top()))
        } else { row };
        let left = layout.as_ref().map_or(clock_row, |s| span_rect(s.clocks, clock_row));
        let right = layout.as_ref().map_or_else(
            || Rect::from_min_max(egui::pos2(center.right() + 3.0, row.top()), row.max),
            |s| span_rect(s.trailing, row));
        // A decoration only: stay on the original transport row, behind
        // the unchanged controls, and keep two physical pixels clear of
        // the measured timecode and quality/fullscreen reservations.
        if let Some(capsule) = layout.and_then(|footer| {
            liquid_glass_layout::program_transport_capsule(
                footer, 2.0 / ui.ctx().pixels_per_point(),
            )
        }) {
            self.glass_view.paint_footer(
                ui, span_rect(capsule.clip_x, row), span_rect(capsule.face_x, row),
            );
        }
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(left)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                let label = if placement == ClockPlacement::SeparateRows { pair } else { line };
                let info = match (clock, ordinal) {
                    (Some(clock), Some(ordinal)) => {
                        let description = if playing { "Позиция воспроизведения (мс)" }
                            else if showed_pixels { "Показан кадр" } else { "Запрошен кадр" };
                        let current = if playing { self.at } else { ordinal };
                        format!("{description} {current} · {at}\nДлительность {len} · {} кадров, последний №{} · {fps} кадр/с", clock.frames(), clock.last())
                    }
                    _ => "Количество кадров пока не проверено; линейка сохраняет позицию в мс.".into(),
                };
                ui.add(egui::Label::new(label).extend()).on_hover_text(info);
            },
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(center)
                .layout(egui::Layout::centered_and_justified(
                    egui::Direction::LeftToRight,
                )),
            |ui| {
                ui.horizontal(|ui| {
                    use design::Icon;
                    ui.spacing_mut().item_spacing.x = if w >= 530.0 { 7.0 } else { 3.0 };
                    ui.add_enabled_ui(self.len() > 0, |ui| {
                        if w >= 530.0
                            && design::icon_action(ui, Icon::Start, "В начало", true, false)
                                .clicked()
                        {
                            self.seek(0);
                        }
                        if ui
                            .add_enabled_ui(clock.is_some(), |ui| {
                                design::icon_action(ui, Icon::Back, "Предыдущий кадр", true, false)
                            })
                            .inner
                            .clicked()
                        {
                            self.step_program(-1);
                        }
                        if design::program_play_pause(
                            ui,
                            if playing { Icon::Pause } else { Icon::Play },
                            if playing {
                                "Пауза"
                            } else {
                                "Воспроизвести"
                            },
                        )
                        .clicked()
                        {
                            self.toggle(ctx);
                        }
                        if ui
                            .add_enabled_ui(clock.is_some(), |ui| {
                                design::icon_action(
                                    ui,
                                    Icon::Forward,
                                    "Следующий кадр",
                                    true,
                                    false,
                                )
                            })
                            .inner
                            .clicked()
                        {
                            self.step_program(1);
                        }
                        if w >= 530.0
                            && design::icon_action(ui, Icon::End, "В конец", true, false).clicked()
                        {
                            self.seek(self.len());
                        }
                    });
                });
            },
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(right)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                use design::Icon;
                ui.spacing_mut().item_spacing.x = 4.0;
                if design::icon_action(
                    ui,
                    Icon::Fullscreen,
                    "Полноэкранный режим окна",
                    true,
                    false,
                )
                .clicked()
                {
                    self.toggle_fullscreen(ctx);
                }
                if ui.available_width() > 56.0 {
                    let mut quality = self.preview_quality;
                    egui::ComboBox::from_id_salt("kadrs12.preview-quality")
                        .width(quality_width)
                        .selected_text(quality_label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut quality,
                                PreviewQuality::Draft,
                                "Черновой предпросмотр",
                            );
                            ui.selectable_value(
                                &mut quality,
                                PreviewQuality::Full,
                                "Полный предпросмотр",
                            );
                        });
                    self.set_preview_quality(quality);
                }
            },
        );
        let warn = self.audio_warning.as_deref().or_else(|| {
            self.tools
                .as_ref()
                .ok()
                .filter(|t| t.ffplay().is_none())
                .map(|_| "Нет FFplay: предпросмотр без звука")
        });
        if let Some(w) = warn {
            ui.add(egui::Label::new(Rich::new(w).small().color(GOLD)).truncate())
                .on_hover_text(w);
        }
        if let Err(e) = &self.tools {
            let msg = format!("{e:#}");
            ui.add(egui::Label::new(Rich::new(&msg).color(C::LIGHT_RED)).truncate())
                .on_hover_text(msg);
            if ui.small_button("Проверить FFmpeg ещё раз").clicked() {
                self.tools = MediaTools::discover();
                self.invalidate();
            }
        } else if let Some(msg) = self.paused_error().map(str::to_owned) {
            ui.horizontal(|ui| {
                if ui.small_button("Повторить кадр").clicked() {
                    self.still_failed = None;
                }
                ui.add(egui::Label::new(Rich::new(&msg).small().color(C::LIGHT_RED)).truncate())
                    .on_hover_text(msg);
            });
        } else if let Some(msg) = self.draft_error.clone() {
            ui.horizontal(|ui| {
                if ui.small_button("Пересчитать просмотр").clicked() {
                    self.draft_error = None;
                    self.changed = Instant::now();
                }
                ui.add(egui::Label::new(Rich::new(&msg).small().color(C::LIGHT_RED)).truncate())
                    .on_hover_text(msg);
            });
        }
        // Program rendered its old label above, but a tool or transport
        // command later in the same pass can already change the held frame.
        if let Some((surface, goal)) = readout {
            if self.stream.is_none()
                && !self.autoplay
                && surface.cursor == (self.rev, self.at)
                && self.paused_goal() == Some(goal)
                && self.program_texture().is_some()
            {
                design::paint_timeline_readout(
                    &surface.painter, surface.row, surface.left_end, surface.right_start, &at,
                );
            }
        }
    }
}

type Wave<'a> = (&'a [f32], u64, u64, u64);

impl eframe::App for Studio {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.program_scope_sync();
        self.events(ctx);
        self.motion_stabilize_cache_tick(ctx);
        self.motion_dna_tick(ctx);
        // Poll while closing too so a completed journal write cannot
        // leave this process waiting forever for its final worker.
        self.recovery_tick(ctx);
        self.matte_preflight_tick(ctx);
        self.audio_range_tick(ctx);
        self.high_rate_source_tick(ctx);
        self.killfeed_tick(ctx);
        self.three_point_tick(ctx);
        self.sdr_lut_tick(ctx);
        self.pip_chroma_tick(ctx);
        // A native close may arrive on the same frame as a completed media check.
        // Retire the result before ticking so a close does not commit a new edit.
        if ctx.input(|i| i.viewport().close_requested()) {
            self.temporal_reverse_abort();
            self.transition_catalog_abort();
            self.motion_stabilize_close();
            self.a1_bell_eq_close();
            self.a1_compressor_close();
            self.a1_gain_close();
            self.media_relink_close();
        }
        self.media_relink_tick(ctx);
        self.a1_bell_eq_tick(ctx);
        self.a1_compressor_tick(ctx);
        self.a1_gain_tick(ctx);
        self.temporal_reverse_tick(ctx);
        self.transition_catalog_tick(ctx);
        self.motion_stabilize_tick(ctx);
        self.branch_poll();
        self.branch_native_tick(ctx);
        self.proxy_poll(ctx);
        self.linked_audio_poll();
        self.autocut_poll(ctx);
        self.scene_poll(ctx);
        self.catalog_poll(ctx);
        self.precision_poll(ctx);
        self.auto_caption_poll(ctx);
        if !self.temporal_reverse_busy()
            && !self.transition_catalog_busy()
            && !self.pip_chroma_busy()
            && !self.motion_stabilize_busy()
        {
            if let Some(action) = self.media_proof_switch.take() {
                self.request_switch(action, ctx);
            }
        }
        if !self.auto_caption_busy() {
            if let Some(action) = self.auto_caption_switch.take() {
                self.request_switch(action, ctx);
            }
        }
        if self.proxy_close_requested && !self.proxy_busy() {
            self.proxy_close_requested = false;
            self.request_switch(Switch::Quit, ctx);
        }
        if self.closing && !self.busy() {
            self.switch(Switch::Quit, ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.exiting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.closing {
                self.request_switch(Switch::Quit, ctx);
            }
        }
        let active = self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.branch_busy()
            && !self.autocut_write_busy()
            && !self.recovery_blocks_editor()
            && !self.matte47.is_open()
            && !self.pip_chroma_ui.is_open()
            && !self.a1_bell_eq.is_open()
            && !self.a1_compressor.is_open()
            && !self.a1_gain.is_open()
            && !self.media_relink.is_open()
            && !self.motion_stabilize.is_open();
        if active
            && !self.export13.is_open()
            && !self.impact14.is_open()
            && !self.rhythm15.is_open()
            && !self.temporal16.is_open()
            && !self.transition17.is_open()
            && !self.merge18.is_open()
            && !self.proxy19.is_open()
            && !self.linked20.is_open()
            && !self.autocut21.is_open()
            && !self.scene22.is_open()
            && !self.catalog24.is_open()
            && !self.precision25.is_open()
            && !self.auto_caption28.is_open()
            && !self.killfeed_is_open()
        {
            let paths = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect::<Vec<_>>()
            });
            let (subtitles, media): (Vec<_>, Vec<_>) =
                paths.into_iter().partition(|p: &PathBuf| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("srt"))
                });
            self.import(ctx, media, false);
            match subtitles.len() {
                1 => self.import_subtitles(subtitles.into_iter().next().unwrap()),
                0 => {}
                _ => self.err("Drop one SRT file at a time."),
            }
            self.shortcuts(ctx);
        }
        let viewport = ctx.screen_rect().size();
        let header_cap = if viewport.x < 510.0 {
            if self.qa.is_some() {
                146.0
            } else {
                108.0
            }
        } else if self.qa.is_some() {
            76.0
        } else {
            48.0
        };
        let layout =
            liquid_glass_layout::partition_workspace(viewport.x, viewport.y, header_cap, 20.0)
                .map(|slots| design::DesktopLayout {
                    media_width: slots.media.width(),
                    inspector_width: slots.inspector.width(),
                    timeline_height: slots.timeline_toolbar_y.width()
                        + slots.timeline_body_y.width(),
                })
                .unwrap_or_else(|_| design::layout(viewport));
        // No platform reduced-transparency signal is assumed here. The solid
        // alternative is automatic until a matching UI atlas is available.
        self.glass_view.begin_frame(ctx, 0, false);
        // A non-compact child must never claim the workspace height.
        egui::TopBottomPanel::top("bar")
            .max_height(header_cap)
            .frame(design::bar_frame())
            .show(ctx, |ui| {
                ui.add_enabled_ui(active, |ui| self.banner(ui, ctx));
            });
        egui::TopBottomPanel::bottom("status")
            .exact_height(20.0)
            .frame(design::bar_frame().inner_margin(egui::Margin::symmetric(8, 1)))
            .show(ctx, |ui| {
                ui.spacing_mut().interact_size.y = 17.0;
                ui.horizontal(|ui| {
                    if let Some(p) = self.progress {
                        ui.add(
                            egui::ProgressBar::new(p)
                                .show_percentage()
                                .desired_width(135.0),
                        );
                        if let Some(cancel) = &self.export_cancel {
                            if ui
                                .add_enabled(
                                    active && !cancel.load(Ordering::Relaxed),
                                    egui::Button::new("Отмена экспорта"),
                                )
                                .clicked()
                            {
                                cancel.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    if self.importing || self.draft_cancel.is_some() {
                        ui.spinner();
                    }
                    let color = if self.note.1 {
                        C::from_rgb(161, 41, 47)
                    } else {
                        SOFT
                    };
                    ui.add(
                        egui::Label::new(Rich::new(&self.note.0).color(color).small()).truncate(),
                    )
                    .on_hover_text(&self.note.0);
                });
            });
        let timeline_readout = egui::TopBottomPanel::bottom("tracks")
            .exact_height(layout.timeline_height)
            .frame(design::panel_frame())
            .show(ctx, |ui| {
                ui.add_enabled_ui(active, |ui| self.timeline(ui)).inner
            })
            .inner
            .filter(|_| active);
        let bin = egui::SidePanel::left("bin")
            .exact_width(layout.media_width)
            .frame(liquid_glass_view::sidebar_frame(design::panel_frame()))
            .show(ctx, |ui| {
                let slot = self.glass_view.reserve_sidebar(ui);
                ui.add_enabled_ui(active, |ui| self.bin(ui, ctx));
                slot
            });
        self.glass_view.paint_sidebar(bin.inner, bin.response.rect);
        let inspector = egui::SidePanel::right("edit")
            .exact_width(layout.inspector_width)
            .frame(liquid_glass_view::sidebar_frame(design::panel_frame()))
            .show(ctx, |ui| {
                let slot = self.glass_view.reserve_sidebar(ui);
                ui.add_enabled_ui(active, |ui| self.inspector(ui));
                slot
            });
        self.glass_view
            .paint_sidebar(inspector.inner, inspector.response.rect);
        egui::CentralPanel::default()
            .frame(design::monitor_frame())
            .show(ctx, |ui| {
                ui.add_enabled_ui(active, |ui| self.monitor(ui, ctx, timeline_readout));
            });
        if let Some(s) = self.pending {
            egui::Window::new("Unsaved project")
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label("Save your edits before continuing?");
                    ui.horizontal(|ui| {
                        if ui.button("Save changes").clicked() && self.save_picker(false) {
                            self.pending = None;
                            self.switch(s, ctx);
                        }
                        if ui.button("Discard").clicked() {
                            self.pending = None;
                            self.switch(s, ctx);
                        }
                        if ui.button("Cancel").clicked() {
                            self.pending = None;
                        }
                    });
                });
        }
        if active {
            self.manage_tracks_window(ctx);
            self.caption_window(ctx);
        }
        if self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.recovery_blocks_editor()
            && !self.matte47.is_open()
        {
            self.branch_window(ctx);
            self.branch_merge_window(ctx);
            if !self.branch_busy() && !self.merge18.is_open() && !self.motion_stabilize.is_open() {
                self.motion_dna_window(ctx);
                self.export_dialog(ctx);
                self.impact_window(ctx);
                self.rhythm_window(ctx);
                self.temporal_window(ctx);
                self.transition_lab_window(ctx);
                self.proxy_window(ctx);
                self.linked_audio_window(ctx);
            }
            self.autocut_window(ctx);
            self.scene_window(ctx);
            self.catalog_window(ctx);
            self.precision_window(ctx);
            self.auto_caption_window(ctx);
            self.motion_stabilize_window(ctx);
        }
        if self.pending.is_none() && !self.closing && !self.exiting {
            self.recovery_review_ui(ctx);
            if !self.recovery_blocks_editor() {
                self.matte_window(ctx);
            }
        }
        if active && !self.export13.is_open() {
            self.audio_range_window(ctx);
            self.high_rate_source_window(ctx);
            self.killfeed_window(ctx);
            self.three_point_window(ctx);
        }
        self.program_scope_window(ctx);
        self.sdr_lut_window(ctx);
        self.pip_chroma_window(ctx);
        if self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.recovery_blocks_editor()
        {
            self.media_relink_window(ctx);
        }
        if self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.recovery_blocks_editor()
        {
            self.a1_gain_window(ctx);
            self.a1_bell_eq_window(ctx);
            self.a1_compressor_window(ctx);
        }
        self.schedule(ctx);
    }
}
/// The one paused ordinal comes from the actual baked video stream.
fn still_at(d: &Draft, at: u64) -> u64 {
    d.clock.frame_at_ms(at)
}

fn playback_start_ms(d: &Draft, at: u64) -> u64 {
    let fps = d.clock.fps();
    if d.native {
        // Preserve the old live millisecond seek: just before the baked PTS.
        let key = still_at(d, at);
        ((u128::from(key) * 1000) / u128::from(fps))
            .min(u128::from(d.media.duration_ms.saturating_sub(1))) as u64
    } else {
        // Legacy live decode/pacing remains separate from paused selection.
        at.min(
            d.media
                .duration_ms
                .saturating_sub(1000u64.div_ceil(u64::from(fps))),
        )
    }
}

/// Existing millisecond labels for the ruler and live transport.
fn program_frame(at_ms: u64, fps: u32, native: bool) -> u128 {
    let numerator = u128::from(at_ms) * u128::from(fps.max(1));
    (numerator + if native { 500 } else { 0 }) / 1000
}
fn draw_wave(p: &egui::Painter, r: Rect, (w, from, to, total): Wave<'_>, color: C) {
    if w.len() < 2 || total == 0 || from == to || r.width() <= 2.0 || r.height() <= 2.0 {
        return;
    }
    let reverse = from > to;
    let (from, to) = (from.min(to), from.max(to));
    let from = (from as f64 * w.len() as f64 / total as f64).clamp(0.0, (w.len() - 1) as f64);
    let to = (to as f64 * w.len() as f64 / total as f64).clamp(from + 1.0, w.len() as f64);
    let frames = &w[from.floor() as usize..to.ceil() as usize];
    let peak = frames
        .iter()
        .copied()
        .filter(|x| x.is_finite())
        .fold(0.0_f32, f32::max);
    if peak < 0.002 {
        return;
    }
    // Normalize only the waveform view, not the sound. Keep the actual envelope
    // and silence; per-column peak retains short transients while zooming out.
    let p = p.with_clip_rect(r);
    let n = (r.width() / 1.6).clamp(2.0, 720.0) as usize;
    let mid = r.center().y;
    let half = (r.height() / 2.0 - 1.0).max(0.0);
    let mut mesh = egui::Mesh::default();
    let mut top = Vec::with_capacity(n);
    let mut bottom = Vec::with_capacity(n);
    for i in 0..n {
        let q = i as f32 / (n - 1) as f32;
        let column = if reverse { n - 1 - i } else { i };
        let start =
            ((column as u128 * frames.len() as u128 / n as u128) as usize).min(frames.len() - 1);
        let end = (((column + 1) as u128 * frames.len() as u128 / n as u128) as usize)
            .max(start + 1)
            .min(frames.len());
        let amp = frames[start..end]
            .iter()
            .copied()
            .filter(|x| x.is_finite())
            .fold(0.0_f32, f32::max);
        let value = (amp / peak).clamp(0.0, 1.0).powf(0.72) * half;
        let x = r.left() + q * r.width();
        let lo = egui::pos2(x, mid - value);
        let hi = egui::pos2(x, mid + value);
        top.push(lo);
        bottom.push(hi);
        mesh.colored_vertex(lo, color.gamma_multiply(0.62));
        mesh.colored_vertex(hi, color.gamma_multiply(0.62));
        if i > 0 {
            let k = (i as u32) * 2;
            mesh.add_triangle(k - 2, k - 1, k);
            mesh.add_triangle(k - 1, k + 1, k);
        }
    }
    p.add(egui::Shape::mesh(mesh));
    p.add(egui::Shape::line(top, Stroke::new(0.8_f32, color)));
    p.add(egui::Shape::line(bottom, Stroke::new(0.8_f32, color)));
}

fn frame_time(ms: u64, fps: u32) -> String {
    frame_time_label(program_frame(ms, fps, false), fps)
}

fn frame_time_label(frame: u128, fps: u32) -> String {
    let fps = u128::from(fps.max(1));
    let sec = frame / fps;
    format!(
        "{:02}:{:02}:{:02}:{:02}",
        sec / 3600,
        (sec / 60) % 60,
        sec % 60,
        frame % fps
    )
}

fn configure_draft_size(cut: &mut Timeline, quality: PreviewQuality) -> (u32, u32) {
    // The draft receives a working copy. Only its render grid may change;
    // FPS, clip/transition clocks, and the editable Timeline stay untouched.
    let aspect = (cut.base.width, cut.base.height);
    if cut.motion_stabilize.is_some() {
        // Its correction lattice is defined on physical authored pixels.
        return aspect;
    }
    match quality {
        PreviewQuality::Draft => {
            let (w, h) = fit_preview(aspect.0, aspect.1, 540);
            (cut.base.width, cut.base.height) = (w, h);
            (w, h)
        }
        PreviewQuality::Full => fit_preview(aspect.0, aspect.1, 720),
    }
}
fn fit_preview(w: u32, h: u32, limit: u32) -> (u32, u32) {
    let edge = w.max(h);
    if edge <= limit {
        return (w, h);
    }
    let (mut a, mut b) = (w, h);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let factor = (limit / (edge / a)) / 2 * 2;
    if factor >= 2 {
        return ((w / a) * factor, (h / a) * factor);
    }
    let fit = |side: u32| ((limit * side / edge) / 2 * 2).max(2);
    (fit(w), fit(h))
}
fn nice_tick(ms: u64) -> u64 {
    for tick in [
        100, 200, 500, 1000, 2000, 5000, 10_000, 20_000, 30_000, 60_000, 120_000, 300_000, 600_000,
        1_200_000, 3_600_000,
    ] {
        if ms <= tick {
            return tick;
        }
    }
    ms.max(1)
}
fn heading(ui: &mut egui::Ui, _code: &str, name: &str) {
    ui.label(design::inspector_heading(name));
}
fn section(ui: &mut egui::Ui, label: &str, color: C) {
    ui.label(Rich::new(label).size(10.0).strong().color(color));
}
fn tip(ui: &mut egui::Ui, head: &str, body: &str) {
    egui::Frame::new()
        .fill(BG)
        .corner_radius(6)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.label(Rich::new(head).strong());
            ui.label(Rich::new(body).color(SOFT));
        });
}
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}
fn item_name(ui: &mut egui::Ui, p: &Path) {
    ui.add(egui::Label::new(Rich::new(name(p)).strong()).truncate())
        .on_hover_text(p.display().to_string());
}
fn number(ui: &mut egui::Ui, label: &str, value: &mut u64, min: u64, max: u64) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(egui::DragValue::new(value).range(min..=max).speed(10.0));
    });
}
fn trim(ui: &mut egui::Ui, from: &mut u64, to: &mut u64, max: u64) {
    number(ui, "In (ms)", from, 0, max);
    number(ui, "Out (ms)", to, 0, max);
}
fn coords(ui: &mut egui::Ui, x: &mut f32, y: &mut f32) {
    ui.add(egui::Slider::new(x, 0.0..=0.98).text("X position"));
    ui.add(egui::Slider::new(y, 0.0..=0.98).text("Y position"));
}
fn ext(mut path: PathBuf, e: &str) -> PathBuf {
    if path.extension().is_none() {
        path.set_extension(e);
    }
    path
}
fn time(ms: u64) -> String {
    format!(
        "{:02}:{:02}.{:03}",
        ms / 60_000,
        ms / 1_000 % 60,
        ms % 1_000
    )
}
fn transition_middle(cut: &Timeline, after_id: u64) -> Option<u64> {
    let index = cut.base.clips.iter().position(|c| c.id == after_id)?;
    let spans = cut.video_spans();
    let from = spans.get(index + 1)?.start_ms;
    let to = spans.get(index)?.end_ms;
    (from < to).then(|| from + (to - from) / 2)
}
fn short_time(ms: u64) -> String {
    if ms % 1000 == 0 {
        format!("{:02}:{:02}", ms / 60_000, ms / 1_000 % 60)
    } else {
        format!(
            "{:02}:{:02}.{}",
            ms / 60_000,
            ms / 1_000 % 60,
            ms / 100 % 10
        )
    }
}
fn transition_name(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::Dissolve => "Dissolve",
        TransitionKind::DipToBlack => "Dip to black",
        TransitionKind::WipeLeft => "Wipe left",
        TransitionKind::SlideLeft => "Slide left",
        TransitionKind::PerspectiveFlip => "3D Flip",
        TransitionKind::PerspectiveSwing => "3D Swing",
        TransitionKind::PerspectivePush => "3D Push-through",
        TransitionKind::Graph => "Transition Lab",
    }
}
fn push(stack: &mut Vec<Timeline>, state: Timeline) {
    if stack.len() >= 32 {
        stack.remove(0);
    }
    stack.push(state);
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_studio_flags() {
        let s = args(
            [
                "--import",
                "clip a.mp4",
                "--import",
                "song.wav",
                "--project",
                "edit.kadrs",
            ]
            .map(OsString::from),
        )
        .unwrap();
        assert_eq!(s.import.len(), 2);
        assert_eq!(s.project, Some("edit.kadrs".into()));
        assert!(args(["--import"].map(OsString::from)).is_err());
    }
    #[test]
    fn preview_switch_does_not_change_project_canvas_or_timing() {
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (1920, 1080, 30);
        let fixture = Media {
            path: std::env::current_dir().unwrap().join("test-slate.mp4"),
            duration_ms: 1000,
            has_audio: true,
        };
        let left = cut.append_video(fixture.clone()).unwrap();
        cut.append_video(fixture).unwrap();
        cut.set_transition_with_projection(
            left,
            Some((
                TransitionKind::PerspectiveSwing,
                350,
                TransitionProjection::default(),
            )),
        )
        .unwrap();
        cut.set_motion_blur(
            left,
            Some(kadrs::motion_blur::MotionBlur {
                amount: 80,
                ..Default::default()
            }),
        )
        .unwrap();

        let mut draft = cut.clone();
        let mut full = cut.clone();
        let draft_size = configure_draft_size(&mut draft, PreviewQuality::Draft);
        let full_display_size = configure_draft_size(&mut full, PreviewQuality::Full);
        assert_eq!(draft_size, (512, 288));
        assert_eq!(full_display_size, (704, 396));
        assert_eq!((draft.base.width, draft.base.height), draft_size);
        assert_eq!((full.base.width, full.base.height), (1920, 1080));
        assert_eq!(full, cut);
        assert_eq!(draft.video_spans(), cut.video_spans());
        assert_eq!(draft.duration_ms(), cut.duration_ms());
        assert_eq!(draft.base.fps, cut.base.fps);
        assert_eq!(draft.transitions, cut.transitions);
        assert_eq!(draft.motion_blur(left), cut.motion_blur(left));
        (draft.base.width, draft.base.height) = (cut.base.width, cut.base.height);
        assert_eq!(draft, cut);
    }
    #[test]
    fn active_stabilize_retains_original_preview_lattice() -> Result<()> {
        use kadrs::{media_relink_identity::RelinkFingerprint, motion_stabilize::StabilizeBinding};
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (1280, 720, 24);
        let mut ordinary_draft = cut.clone();
        assert_eq!(
            configure_draft_size(&mut ordinary_draft, PreviewQuality::Draft),
            (512, 288)
        );
        let mut vectors = vec![[8, -8]; 24];
        vectors[0] = [0, 0];
        cut.motion_stabilize = Some(StabilizeBinding::new(
            11,
            24,
            1280,
            720,
            RelinkFingerprint { bytes: 42, sha256: "a".repeat(64) },
            vectors,
            800,
            1000,
            120,
        )?);
        for quality in [PreviewQuality::Draft, PreviewQuality::Full] {
            let mut work = cut.clone();
            assert_eq!(configure_draft_size(&mut work, quality), (1280, 720));
            assert_eq!(work, cut);
        }
        Ok(())
    }

    #[test]
    fn proxy_geometry_and_last_frame() {
        assert_eq!(fit_preview(1920, 1080, 720), (704, 396));
        assert_eq!(fit_preview(1080, 1920, 720), (396, 704));
        assert_eq!(time(82_015), "01:22.015");
        let d = Draft {
            _dir: Arc::new(tempfile::tempdir().unwrap()),
            media: Media {
                path: PathBuf::new(),
                duration_ms: 7667,
                has_audio: true,
            },
            w: 640,
            h: 360,
            clock: ProgramClock::new(30, 230).unwrap(),
            native: false,
            rev: 1,
            proxy_clips: 0,
            proxy_sources: Vec::new(),
            stabilize_source: None,
            angle_bake_sources: Default::default(),
        };
        assert_eq!(still_at(&d, 7650), 229);
        assert_eq!(playback_start_ms(&d, 7650), 7633);
    }

    #[test]
    fn overlay_insertion_targets_unlocked_lane_and_combined_unlock_rolls_back() -> Result<()> {
        let ctx = egui::Context::default();
        let mut app = Studio::new(&ctx, Startup::default());
        let v2 = app.cut.video_tracks[0].id;
        let v3 = app
            .cut
            .add_track(kadrs::timeline::TrackKind::Video, "V3".into())?;
        app.cut.set_edit_lock(EditLane::Video(v2), true)?;
        let before = app.cut.clone();
        let at_revision = app.rev;
        assert!(app
            .mutate(|t| {
                t.set_edit_lock(EditLane::Video(v2), false)?;
                t.base.width = 640;
                Ok(())
            })
            .is_none());
        assert_eq!(app.cut, before);
        assert!(app.history.is_empty());
        assert_eq!(app.rev, at_revision);

        let dir = tempfile::tempdir()?;
        let media = Media {
            path: dir.path().join("overlay.mp4"),
            duration_ms: 1_000,
            has_audio: false,
        };
        app.overlay(media.clone(), v2);
        assert_eq!(app.cut, before);
        assert!(app.history.is_empty());
        app.overlay(media, v3);
        assert_eq!(app.cut.overlays.len(), 1);
        let id = app.cut.overlays[0].id;
        assert_eq!(app.cut.overlay_track(id), v3);
        assert!(app.cut.track_locks.is_edit_locked(EditLane::Video(v2)));
        assert_eq!(app.history.len(), 1);

        let after = app.cut.clone();
        let at_revision = app.rev;
        assert!(app
            .mutate(|t| {
                t.overlay_tracks.insert(id, v2);
                Ok(())
            })
            .is_none());
        assert_eq!(app.cut, after);
        assert_eq!(app.rev, at_revision);
        assert_eq!(app.history.len(), 1);
        app.undo(false);
        assert_eq!(app.cut, before);
        app.undo(true);
        assert_eq!(app.cut, after);
        Ok(())
    }

    #[test]
    fn native_still_and_arrow_step_use_baked_ordinals_including_the_last_frame() {
        let temp = Arc::new(tempfile::tempdir().unwrap());
        for (fps, total) in [(24, 121u64), (30, 151), (60, 301), (120, 601), (120, 605)] {
            let video_ms = (total * 1000).div_ceil(u64::from(fps));
            let draft = Draft {
                _dir: temp.clone(),
                media: Media {
                    path: PathBuf::new(),
                    duration_ms: video_ms,
                    has_audio: true,
                },
                w: 640,
                h: 360,
                clock: ProgramClock::new(fps, total).unwrap(),
                native: true,
                rev: 1,
                proxy_clips: 0,
                proxy_sources: Vec::new(),
                stabilize_source: None,
                angle_bake_sources: Default::default(),
            };
            assert_eq!(still_at(&draft, video_ms), total - 1);
            let last = draft.clock.ms_for_frame(total - 1);
            assert_eq!(still_at(&draft, last), total - 1);
            let first_step = draft.clock.ms_for_frame(draft.clock.step(0, 1));
            assert_eq!(program_frame(first_step, fps, true), 1);
            assert_eq!(still_at(&draft, first_step), 1);
            assert_eq!(
                playback_start_ms(&draft, last),
                (total - 1) * 1000 / u64::from(fps)
            );
            for ordinal in 0..total {
                let ceil_ms = (ordinal * 1000).div_ceil(u64::from(fps));
                assert_eq!(program_frame(ceil_ms, fps, true), u128::from(ordinal));
                let nearest_ms = draft.clock.ms_for_frame(ordinal);
                assert_eq!(still_at(&draft, nearest_ms), ordinal);
            }
        }
        assert_eq!(program_frame(8, 120, true), 1);
        assert_eq!(program_frame(8, 120, false), 0);
        assert_eq!(ProgramClock::new(120, 605).unwrap().ms_for_frame(1), 8);
    }

    #[test]
    fn paused_program_masks_stale_results_and_preserves_raw_ruler_positions() -> Result<()> {
        let ctx = egui::Context::default();
        let mut app = Studio::new(&ctx, Startup::default());
        let dir = Arc::new(tempfile::tempdir()?);
        let media = Media {
            path: dir.path().join("test-slate.mp4"),
            duration_ms: 2000,
            has_audio: false,
        };
        app.cut.base.fps = 24;
        app.cut.append_video(media.clone())?;
        let rev = app.rev;
        app.draft = Some(Draft {
            _dir: dir,
            media,
            w: 1,
            h: 1,
            clock: ProgramClock::new(24, 48)?,
            native: false,
            rev,
            proxy_clips: 0,
            proxy_sources: Vec::new(),
            stabilize_source: None,
            angle_bake_sources: Default::default(),
        });
        let send = |app: &Studio, key, value| {
            app.tx
                .send(Job::Still {
                    key,
                    size: (1, 1),
                    data: Ok(vec![value, 0, 0, 255]),
                    scope: None,
                    refresh_only: false,
                })
                .unwrap();
        };
        app.seek(1320);
        assert_eq!(app.at, 1320);
        assert_eq!(app.paused_goal(), Some((rev, 32)));
        send(&app, (rev, 32), 190);
        app.events(&ctx);
        assert!(app.program_texture().is_some());

        // Same requested ordinal: reuse ready pixels without snapping ruler ms.
        app.seek(1331);
        assert_eq!(app.at, 1331);
        assert!(app.program_texture().is_some());

        // Accept current X, then reject busy Y after moving on to Z.
        app.step_program(1);
        assert_eq!(app.paused_goal(), Some((rev, 33)));
        assert_eq!(app.at, 1375);
        assert!(app.program_texture().is_none());
        app.still_busy = true;
        app.step_program(1);
        send(&app, (rev, 33), 170);
        app.events(&ctx);
        assert!(!app.still_busy);
        assert!(app.program_texture().is_none());
        assert_eq!(app.still_requested, Some((rev, 32)));
        send(&app, (rev, 34), 150);
        app.events(&ctx);
        assert!(app.program_texture().is_some());

        // EOF paints only the clamped last ordinal, and the raw duration is
        // still the EOF sentinel for unchanged live start behaviour.
        app.seek(app.len());
        app.step_program(1);
        assert_eq!(app.at, 2000);
        assert_eq!(app.paused_goal(), Some((rev, 47)));
        assert!(app.program_texture().is_none());
        send(&app, (rev, 47), 130);
        app.events(&ctx);
        assert!(app.program_texture().is_some());
        app.set_preview_quality(PreviewQuality::Full);
        send(&app, (rev, 47), 110);
        app.events(&ctx);
        assert!(app.paused_goal().is_none());
        assert!(app.program_texture().is_none());
        Ok(())
    }
}
