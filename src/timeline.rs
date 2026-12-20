use crate::a1_bell_eq::{A1BellEq, MAX_A1_BELL_SAMPLES};
use crate::a1_compressor::{A1Compressor, MAX_A1_COMPRESSOR_SAMPLES};
use crate::a1_gain_envelope::{
    A1GainEnvelope, A1_GAIN_SAMPLE_RATE, MAX_A1_GAIN_SAMPLES, MIN_A1_GAIN_SAMPLES,
};
use crate::angle_alignment::{self, AngleBinding};
use crate::caption_model::{CaptionCue, CaptionText, TitleStyle, MAX_CAPTION_CUES};
use crate::effects::{Mask, MaskShape, VisualFx};
use crate::event_markers::{
    compare_time as compare_event_time, deserialize_event_markers, validate_event_markers,
    validate_program_time, EventMarker, MAX_EVENT_MARKERS,
};
use crate::foundation::graph::{
    TransitionPreset, ANIMATED_CONSTANT_PRESET_VERSION, WEIGHT_COMBINE_PRESET_VERSION,
};
use crate::grade::ColorGrade;
use crate::hfr_pitch_audio::{
    HfrPitchAudio, HfrPitchAudioClock, HfrPitchAudioInput, HFR_PITCH_PROGRAM_FPS,
};
use crate::impact::{validate_pulses, ImpactPulse, IMPACT_SAMPLE_RATE, MAX_IMPACT_PULSES};
use crate::impact_duck_offset::ImpactDuckOffset;
use crate::impact_flash_offset::ImpactFlashOffset;
use crate::impact_v2::ImpactChroma;
use crate::impact_x_displacement::{self, ImpactXDisplacement};
use crate::linked_audio::{
    deserialize_detached_audio, DetachedAudioLink, MAX_DETACHED_AUDIO_LINKS, MAX_DETACHED_AUDIO_MS,
};
use crate::media_relink_identity::{
    RelinkFingerprint, RelinkGroupPin, RelinkPin, MAX_RELINK_GROUP_CLIPS,
};
use crate::model::{Clip, Media, Project};
use crate::motion_blur::MotionBlur;
use crate::motion_dna::MotionBinding;
use crate::motion_stabilize::{self, StabilizeBinding};
use crate::motion_transition::{
    is_twin_mix_curve, review_pair, supports_twin_drift_graph, MotionTransition,
};
use crate::native_v1::{NativeSpan, NativeV1};
use crate::pip_chroma::PipChromaKey;
use crate::projection_settings::TransitionProjection;
use crate::recovery::RecoveryAnchor;
use crate::retime::Retime;
use crate::rhythm::{validate_beat_markers, BeatMarker, RHYTHM_SAMPLE_RATE};
use crate::scene3d::{
    deserialize_scene_clips, deserialize_scenes, serialize_scenes, SceneClip, SceneDocument,
    SceneId, MAX_SCENES_3D, MAX_SCENE_CLIPS, MAX_SCENE_TIMELINE_MS,
};
use crate::scene_material::ProjectMaterialBudget;
use crate::scene_mesh::{
    MAX_PROJECT_MESH_ASSETS, MAX_PROJECT_MESH_TRIANGLES, MAX_PROJECT_MESH_VERTICES,
};
use crate::scene_rig::MAX_PROJECT_RIGS;
use crate::sdr_lut_model::{
    present_sdr_lut, reject_misplaced_sdr_lut, SdrLutApplication, LUT_LOCATION_ERROR,
    MAX_SDR_LUT_CLIP_MS,
};
use crate::speed_curve::SpeedCurve;
use crate::temporal_brush::{
    double_speed_distinct_donors, frame_echo_donor, reverse_trim_frames, validate_temporal_strokes,
    TemporalMode, TemporalStroke, MAX_TEMPORAL_FRAME_ECHO_CLIP_MS, MAX_TEMPORAL_REVERSE_CLIP_MS,
    MAX_TEMPORAL_STROKES_PER_CLIP,
};
use crate::temporal_follow::TemporalFollow;
use crate::temporal_impact::{ResolvedTemporalImpact, TemporalImpactBinding};
use crate::track_locks::{authorize_edit, check_registry, Lane, TrackLocks};
use crate::transform::TransformFx;
use anyhow::{ensure, Context, Result};
use serde::de::{self, DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

pub(crate) const PROJECT_VERSION: u32 = TWIN_MIX_CURVE_VERSION;
const TWIN_MIX_CURVE_VERSION: u32 = 64;
const TWIN_MIX_CURVE_VERSION_ERROR: &str =
    "Совмещение Twin Drift и прямой кривой Mix A/B требует версии проекта 64; эта версия допустима только с такой парой";
const ANGLE_ALIGNMENT_VERSION: u32 = 63;
const ANGLE_ALIGNMENT_LOCATION_ERROR: &str =
    "Связь ракурсов должна находиться в timeline.angle_alignment версии 63";
const ANGLE_ALIGNMENT_CLEAR_FIRST: &str =
    "Перед изменением защиты или видимости мастера A1 уберите сохранённую связь ракурсов";
const MOTION_SOURCE_PACE_VERSION: u32 = 62;
const MOTION_SOURCE_PACE_LOCATION_ERROR: &str =
    "Темп образца Motion DNA должен находиться в timeline.motion_source_paced версии 62";
const RIGGED_TRANSPARENT_SCENE_VERSION: u32 = 61;
const ANIMATED_TRANSPARENT_SCENE_VERSION: u32 = 60;
const TRANSPARENT_SCENE_VERSION: u32 = 59;
const MOTION_STABILIZE_VERSION: u32 = 58;
const MOTION_STABILIZE_LOCATION_ERROR: &str =
    "Стабилизация должна находиться в timeline.motion_stabilize версии 58";
const MOTION_STABILIZE_CLEAR_FIRST: &str = "Сначала сбросьте стабилизацию фона XY";
const IMPACT_X_PROJECT_VERSION: u32 = 57;
const IMPACT_X_LOCATION_ERROR: &str =
    "Смещение X должно находиться в timeline.impact_x_displacement версии 57";
const IMPACT_X_EDIT_LOCK: &str =
    "Смещение X действует на кадр программы: снимите блокировки редактирования видеодорожек";
const IMPACT_X_CLEAR_FIRST: &str = "Сначала сбросьте смещение X в Impact";
const OUTGOING_HOLD_PROJECT_VERSION: u32 = 56;
const IMPACT_FLASH_OFFSET_VERSION: u32 = 55;
const IMPACT_FLASH_OFFSET_LOCATION_ERROR: &str =
    "Смещение вспышки должно находиться в timeline.impact_flash_offsets версии 55";
const IMPACT_FLASH_OFFSET_EDIT_LOCK: &str =
    "Смещение вспышки действует на кадр программы: снимите блокировки редактирования видеодорожек";
const TEMPORAL_FRAME_ECHO_RAMP_VERSION: u32 = 54;
const ANIMATED_CONSTANT_TRANSITION_VERSION: u32 = 53;
const TEMPORAL_FRAME_ECHO_VERSION: u32 = 52;
const IMPACT_DUCK_OFFSET_VERSION: u32 = 51;
const IMPACT_DUCK_OFFSET_LOCATION_ERROR: &str =
    "Сдвиг Duck должен находиться в timeline.impact_duck_offsets версии 51 или новее";
const IMPACT_DUCK_OFFSET_EDIT_LOCK: &str =
    "Сдвиг Duck действует на весь звук: снимите блокировки редактирования аудиодорожек";
const PIP_CHROMA_RECTANGLE_VERSION: u32 = 50;
const PIP_CHROMA_VERSION: u32 = 49;
const PIP_CHROMA_LOCATION_ERROR: &str =
    "Цветовой ключ SDR должен находиться в timeline.pip_chroma версии 49 или новее";
const MAX_PIP_CHROMA_CLIP_MS: u64 = 12_000;
const WEIGHT_COMBINE_TRANSITION_VERSION: u32 = 48;
const A1_BELL_COMPRESSOR_CHAIN_VERSION: u32 = 47;
const A1_COMPRESSOR_VERSION: u32 = 46;
const A1_COMPRESSOR_LOCATION_ERROR: &str =
    "Компрессор A1 должен находиться в timeline.a1_compressor версии 46";
const A1_COMPRESSOR_CLEAR_FIRST: &str =
    "Перед изменением исходника, обрезки, позиции или дорожки клипа сбросьте компрессор A1";
const A1_COMPRESSOR_NO_STACK: &str =
    "Компрессор и огибающая A1 пока не поддерживаются на одном клипе";
const TEMPORAL_DOUBLE_SPEED_VERSION: u32 = 45;
const TEMPORAL_HALF_SPEED_VERSION: u32 = 44;
const TEMPORAL_STROKES_LOCATION_ERROR: &str =
    "Мазки Temporal Brush должны находиться в timeline.temporal_strokes";
const A1_BELL_EQ_VERSION: u32 = 43;
const A1_BELL_EQ_LOCATION_ERROR: &str = "Bell EQ должен находиться в timeline.a1_bell_eq версии 43";
const A1_BELL_CLEAR_FIRST: &str =
    "Перед изменением исходника, обрезки, позиции или дорожки клипа сбросьте Bell EQ";
const A1_BELL_NO_STACK: &str = "Bell EQ и огибающая A1 пока не поддерживаются на одном клипе";
const SOURCE_RELINK_GROUP_VERSION: u32 = 42;
const SOURCE_RELINK_GROUP_LOCATION_ERROR: &str =
    "Отпечаток группы должен находиться в timeline.source_relink_group_pin версии 42";
const SOURCE_RELINK_GROUP_CLEAR_FIRST: &str =
    "Сначала удалите сохранённый отпечаток группы исходника V1";
const SOURCE_RELINK_VERSION: u32 = 41;
const SOURCE_RELINK_LOCATION_ERROR: &str =
    "Отпечаток исходника должен находиться в timeline.source_relink_pin версии 41";
const SOURCE_RELINK_CLEAR_FIRST: &str = "Сначала удалите сохранённый отпечаток исходника V1";
const HFR_PITCH_AAC_VERSION: u32 = 40;
const HFR_PITCH_AUDIO_VERSION: u32 = 39;
const HFR_PITCH_AUDIO_LOCATION_ERROR: &str =
    "Звук HFR должен находиться в timeline.hfr_pitch_audio версии 39 (PCM) или 40 (AAC-LC)";
const HFR_PITCH_AUDIO_CLEAR_FIRST: &str =
    "Сначала отключите звук HFR с понижением тона для этого клипа V1";
const A1_GAIN_ENVELOPE_VERSION: u32 = 38;
const A1_GAIN_TRACK: u8 = 0;
const A1_GAIN_SAMPLES_PER_MS: u64 = A1_GAIN_SAMPLE_RATE / 1_000;
const A1_GAIN_LOCATION_ERROR: &str =
    "Огибающая A1 должна находиться в timeline.a1_gain_envelope версии 38";
const A1_GAIN_CLEAR_FIRST: &str =
    "Перед изменением исходника, обрезки, позиции или дорожки клипа сбросьте огибающую A1";
const TEMPORAL_REVERSE_VERSION: u32 = 37;
const NATIVE_SDR_LUT_VERSION: u32 = 36;
const SDR_LUT_VERSION: u32 = 35;
const EVENT_MARKERS_VERSION: u32 = 34;
const TRACK_MATTE_VERSION: u32 = 33;
const ANIMATED_TRANSITION_VERSION: u32 = 32;
const PUBLISHED_TRANSITION_VERSION: u32 = 31;
const TEMPORAL_IMPACT_VERSION: u32 = 30;
const TEMPORAL_FOLLOW_VERSION: u32 = 29;
const MOTION_TRANSITION_VERSION: u32 = 28;
const MOTION_SOURCE_CLOCK_VERSION: u32 = 27;
const MOTION_SIMILARITY_VERSION: u32 = 26;
const IMPACT_CHROMA_VERSION: u32 = 25;
const SCENE_MATERIAL_VERSION: u32 = 24;
const MAX_MODERN_PROJECT_JSON_BYTES: u64 = 16 * 1024 * 1024;
const MODERN_PROJECT_SIZE_ERROR: &str = "A v24+ project must not exceed 16 MiB of JSON";
const SCENE_RIG_ROTATION_VERSION: u32 = 23;
const SCENE_RIG_OFFSET_VERSION: u32 = 22;
const SCENE_RIG_VERSION: u32 = 21;
const SCENE_MESH_VERSION: u32 = 20;
const TRACK_LOCKS_VERSION: u32 = 19;
const NATIVE_V1_VERSION: u32 = 18;
const SCENE_ANIMATION_VERSION: u32 = 17;
const SCENE_3D_VERSION: u32 = 16;
const DETACHED_AUDIO_VERSION: u32 = 15;
const TRANSITION_GRAPH_VERSION: u32 = 14;
const TEMPORAL_VERSION: u32 = 13;
const MAX_PROJECT_TEMPORAL_STROKES: usize = 64;
const RHYTHM_VERSION: u32 = 12;
const RHYTHM_SAMPLES_PER_MS: u64 = RHYTHM_SAMPLE_RATE as u64 / 1000;
const IMPACT_VERSION: u32 = 11;
const IMPACT_SAMPLES_PER_MS: u64 = IMPACT_SAMPLE_RATE as u64 / 1000;
pub const MAX_MOTION_BINDINGS: usize = 16;
pub const MAX_TRACKS_PER_KIND: usize = 16;
pub const MAX_TRACK_NAME_CHARS: usize = 64;
pub const MAX_TRANSITION_MS: u64 = 60_000;
pub const MAX_TRANSITION_GRAPHS: usize = 16;
pub const MAX_TITLE_CHARS: usize = 4096;
pub const MAX_TRACK_MATTE_DIMENSION: u32 = 3840;
pub const MAX_TRACK_MATTE_PIXELS: u64 = 8_294_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionKind {
    Dissolve,
    DipToBlack,
    WipeLeft,
    SlideLeft,
    PerspectiveFlip,
    PerspectiveSwing,
    PerspectivePush,
    Graph,
}

impl TransitionKind {
    pub const fn is_projective(self) -> bool {
        matches!(
            self,
            Self::PerspectiveFlip | Self::PerspectiveSwing | Self::PerspectivePush
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    /// ID of the left video clip. Its right neighbor is the other side.
    pub after_id: u64,
    pub kind: TransitionKind,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSpan {
    pub index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioClip {
    pub id: u64,
    pub path: PathBuf,
    pub source_duration_ms: u64,
    pub in_ms: u64,
    pub out_ms: u64,
    pub start_ms: u64,
    pub gain: f32,
    pub track: u8,
}

impl AudioClip {
    pub fn duration_ms(&self) -> u64 {
        self.out_ms.saturating_sub(self.in_ms)
    }

    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overlay {
    pub id: u64,
    pub media: Media,
    pub in_ms: u64,
    pub out_ms: u64,
    pub start_ms: u64,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub opacity: f32,
}

impl Overlay {
    pub fn duration_ms(&self) -> u64 {
        self.out_ms.saturating_sub(self.in_ms)
    }

    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms())
    }
}

/// One signed luminance interpretation for an explicitly authored pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackMatteMode {
    #[default]
    Luma,
    LumaInverted,
}

impl<'de> Deserialize<'de> for TrackMatteMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Mode;
        impl<'de> Visitor<'de> for Mode {
            type Value = TrackMatteMode;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("the string luma or luma_inverted")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "luma" => Ok(TrackMatteMode::Luma),
                    "luma_inverted" => Ok(TrackMatteMode::LumaInverted),
                    _ => Err(E::custom("invalid Track Matte mode")),
                }
            }
        }
        d.deserialize_str(Mode)
    }
}

/// IDs refer to existing V2+ items; this never owns media or an effect graph.
/// Removing the link leaves both original overlays unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TrackMatte {
    pub target_id: u64,
    pub donor_id: u64,
    pub mode: TrackMatteMode,
    pub strength_per_mille: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackMatteWire {
    target_id: u64,
    donor_id: u64,
    mode: TrackMatteMode,
    strength_per_mille: u16,
}

impl<'de> Deserialize<'de> for TrackMatte {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Matte;
        impl<'de> Visitor<'de> for Matte {
            type Value = TrackMatte;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a Track Matte object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                use serde::de::value::MapAccessDeserializer;
                let wire = TrackMatteWire::deserialize(MapAccessDeserializer::new(map))?;
                TrackMatte::try_from(wire).map_err(A::Error::custom)
            }
        }
        d.deserialize_map(Matte)
    }
}

impl TryFrom<TrackMatteWire> for TrackMatte {
    type Error = anyhow::Error;

    fn try_from(wire: TrackMatteWire) -> Result<Self> {
        let matte = Self {
            target_id: wire.target_id,
            donor_id: wire.donor_id,
            mode: wire.mode,
            strength_per_mille: wire.strength_per_mille,
        };
        matte.validate_fields()?;
        Ok(matte)
    }
}

impl TrackMatte {
    fn validate_fields(&self) -> Result<()> {
        ensure!(
            self.target_id != 0 && self.donor_id != 0 && self.target_id != self.donor_id,
            "Яркостная маска связывает два разных существующих клипа V2+"
        );
        ensure!(
            (1..=1000).contains(&self.strength_per_mille),
            "Влияние яркостной маски должно быть от 1 до 1000 промилле; для отключения сбросьте маску"
        );
        Ok(())
    }

    pub(crate) fn participants(self) -> [u64; 2] {
        [self.target_id, self.donor_id]
    }
}

fn present_track_matte<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<TrackMatte>, D::Error> {
    // Omission means there is no pair; explicit null is not a second form
    // of omission, including when an older project claims this field.
    TrackMatte::deserialize(d).map(Some)
}

fn reject_misplaced_track_matte<'de, D: serde::Deserializer<'de>>(_d: D) -> Result<(), D::Error> {
    Err(D::Error::custom(
        "Track Matte must be stored inside the v33 timeline",
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Title {
    pub id: u64,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub color: [u8; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub id: u8,
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    #[serde(deserialize_with = "base_without_versioned_fields")]
    pub base: Project,
    /// Editing policy only: does not affect playback, visibility or export.
    #[serde(default, skip_serializing_if = "TrackLocks::is_empty")]
    pub track_locks: TrackLocks,
    /// Optional authoritative whole-frame clock for V1; base's trims and
    /// v1_gaps then form a checked millisecond compatibility shadow only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_v1: Option<NativeV1>,
    #[serde(default)]
    pub transitions: Vec<Transition>,
    /// Projective settings follow the left ID of the live transition seam.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transition_projections: BTreeMap<u64, TransitionProjection>,
    /// Transition Lab payloads, owned by the left V1 clip of a live Graph seam.
    #[serde(
        default,
        deserialize_with = "deserialize_transition_graphs",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub transition_graphs: BTreeMap<u64, TransitionPreset>,
    /// Source-derived camera-drift metadata for a typed Graph seam, never
    /// bundled into the reusable graph preset or used to move audio/video time.
    #[serde(
        default,
        deserialize_with = "deserialize_motion_transitions",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub motion_transitions: BTreeMap<u64, MotionTransition>,
    #[serde(default)]
    pub audio: Vec<AudioClip>,
    /// Original audio streams represented by existing lane items, keyed by audio ID.
    #[serde(
        default,
        deserialize_with = "deserialize_detached_audio",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub detached_audio: BTreeMap<u64, DetachedAudioLink>,
    #[serde(default)]
    pub overlays: Vec<Overlay>,
    /// Path-independent editable assets. Instances on S1 reference them live.
    #[serde(
        default,
        deserialize_with = "deserialize_scenes",
        serialize_with = "serialize_scenes",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub scenes3d: BTreeMap<SceneId, SceneDocument>,
    /// Opaque S1 instances, ordered by start; no overlap within this lane.
    #[serde(
        default,
        deserialize_with = "deserialize_scene_clips",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub scene_clips: Vec<SceneClip>,
    #[serde(default)]
    pub titles: Vec<Title>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub title_styles: BTreeMap<u64, TitleStyle>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captions: Vec<CaptionCue>,
    /// Visibility controls composited captions, not cue positions or SRT.
    #[serde(default = "captions_visible_default")]
    pub captions_visible: bool,
    #[serde(default)]
    pub overlay_tracks: BTreeMap<u64, u8>,
    #[serde(default = "default_video_tracks")]
    pub video_tracks: Vec<Track>,
    #[serde(default = "default_audio_tracks")]
    pub audio_tracks: Vec<Track>,
    #[serde(default)]
    pub visual_fx: BTreeMap<u64, VisualFx>,
    /// Leading/interior blank time bound to the following V1 clip's ID.
    #[serde(default)]
    pub v1_gaps: BTreeMap<u64, u64>,
    #[serde(default)]
    pub transform_fx: BTreeMap<u64, TransformFx>,
    #[serde(default)]
    pub primary_retimes: BTreeMap<u64, Retime>,
    /// Forward speed curves use clip-local source time from the trim in-point.
    #[serde(default)]
    pub speed_curves: BTreeMap<u64, SpeedCurve>,
    #[serde(default)]
    pub color_grades: BTreeMap<u64, ColorGrade>,
    /// Vector Motion Blur for V1 clips, independent of their Motion Trail.
    #[serde(default, serialize_with = "serialize_motion_blurs")]
    pub motion_blurs: BTreeMap<u64, MotionBlur>,
    /// Reference motion metadata for extra video layers (V2+). Time starts
    /// at the overlay's first visible frame; trims do not rewrite the preset.
    #[serde(
        default,
        deserialize_with = "deserialize_motion_bindings",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub motion_bindings: BTreeMap<u64, MotionBinding>,
    /// Opt in per target. The detached .kmotion profile itself remains unchanged.
    #[serde(
        default,
        deserialize_with = "deserialize_motion_source_paced",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub motion_source_paced: BTreeSet<u64>,
    /// One explicitly reviewed re-alignment on an existing ordinary A/B/A.
    /// The binding contains IDs, physical frame ordinals and original byte
    /// fingerprints, never copies or media paths.
    #[serde(
        default,
        deserialize_with = "present_angle_alignment",
        skip_serializing_if = "Option::is_none"
    )]
    pub angle_alignment: Option<AngleBinding>,
    /// Global, nondestructive Impact markers on the authored 48 kHz sample clock.
    /// They do not change clip positions, project duration, or its frame rate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub impact_pulses: Vec<ImpactPulse>,
    /// Optional chroma displacement keyed by its owning authored Impact ID.
    /// Off is absence, not a stored zero-amount setting.
    #[serde(
        default,
        deserialize_with = "deserialize_impact_chroma",
        serialize_with = "serialize_impact_chroma",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub impact_chroma: BTreeMap<u64, ImpactChroma>,
    /// Signed Duck-only timing on the authored 48 kHz master clock.
    /// Zero is represented by absence; the owning marker keeps its time.
    #[serde(
        default,
        deserialize_with = "deserialize_impact_duck_offsets",
        serialize_with = "serialize_impact_duck_offsets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub impact_duck_offsets: BTreeMap<u64, ImpactDuckOffset>,
    /// Independent timing for Flash only. No value means legacy timing.
    #[serde(
        default,
        deserialize_with = "deserialize_impact_flash_offsets",
        serialize_with = "serialize_impact_flash_offsets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub impact_flash_offsets: BTreeMap<u64, ImpactFlashOffset>,
    /// Optional timeline-only, signed horizontal motion on one Impact marker.
    #[serde(
        default,
        deserialize_with = "present_impact_x_displacement",
        skip_serializing_if = "Option::is_none"
    )]
    pub impact_x_displacement: Option<ImpactXDisplacement>,
    /// One path-free measured original-V1 background stabilization result.
    #[serde(
        default,
        deserialize_with = "present_motion_stabilize",
        skip_serializing_if = "Option::is_none"
    )]
    pub motion_stabilize: Option<StabilizeBinding>,
    /// Confirmed or manually placed edit guides. Never modify playback or rendering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beat_markers: Vec<BeatMarker>,
    /// Clip-owned Temporal Brush data in absolute source time and normalized canvas coordinates.
    #[serde(
        default,
        deserialize_with = "deserialize_temporal_stroke_groups",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub temporal_strokes: BTreeMap<u64, Vec<TemporalStroke>>,
    /// Source-derived proof for an existing brush, keyed by (V1 clip, stroke).
    /// The public field preserves existing external struct-update construction.
    /// Only validated accessors should be used to edit it.
    #[serde(
        default,
        deserialize_with = "deserialize_temporal_follows",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub temporal_follows: BTreeMap<u64, BTreeMap<u64, TemporalFollow>>,
    /// Envelope association for an existing stroke and saved Impact pulse.
    /// Use checked setters so changing owners cannot leave dangling IDs.
    #[serde(
        default,
        deserialize_with = "deserialize_temporal_impacts",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub temporal_impacts: BTreeMap<u64, BTreeMap<u64, TemporalImpactBinding>>,
    /// Optional one explicit neighboring V2+ pair; no implicit relinking.
    #[serde(
        default,
        deserialize_with = "present_track_matte",
        skip_serializing_if = "Option::is_none"
    )]
    pub track_matte: Option<TrackMatte>,
    /// One static PiP source key. Its media proof remains transient.
    #[serde(
        default,
        deserialize_with = "present_pip_chroma",
        skip_serializing_if = "Option::is_none"
    )]
    pub pip_chroma: Option<PipChromaKey>,
    /// Source observations on immutable authored Program time, entirely
    /// separate from timeline content, snap, Rhythm and Impact.
    #[serde(
        default,
        deserialize_with = "deserialize_event_markers",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub event_markers: Vec<EventMarker>,
    /// One explicitly registered, path-free whole byte source fingerprint.
    #[serde(
        default,
        deserialize_with = "present_source_relink_pin",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_relink_pin: Option<RelinkPin>,
    /// Exactly one complete group of split V1 references to a shared original.
    #[serde(
        default,
        deserialize_with = "present_source_relink_group_pin",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_relink_group_pin: Option<RelinkGroupPin>,
    /// One explicitly enabled whole-source HFR pitch-down binding, no media data.
    #[serde(
        default,
        deserialize_with = "present_hfr_pitch_audio",
        skip_serializing_if = "Option::is_none"
    )]
    pub hfr_pitch_audio: Option<HfrPitchAudio>,
    /// One authored single-band effect on an independent A1 item.
    #[serde(
        default,
        deserialize_with = "present_a1_bell_eq",
        skip_serializing_if = "Option::is_none"
    )]
    pub a1_bell_eq: Option<A1BellEq>,
    /// One authored stereo-linked compressor on an independent A1 item.
    #[serde(
        default,
        deserialize_with = "present_a1_compressor",
        skip_serializing_if = "Option::is_none"
    )]
    pub a1_compressor: Option<A1Compressor>,
    /// One optional gain multiplier for an independent clip on stable A1 ID 0.
    #[serde(
        default,
        deserialize_with = "present_a1_gain_envelope",
        skip_serializing_if = "Option::is_none"
    )]
    pub a1_gain_envelope: Option<A1GainEnvelope>,
    /// One clip-owned, path-free LUT lattice; the original stream remains external.
    #[serde(
        default,
        deserialize_with = "present_sdr_lut",
        skip_serializing_if = "Option::is_none"
    )]
    pub v1_sdr_lut: Option<SdrLutApplication>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            base: Project::default(),
            track_locks: TrackLocks::default(),
            native_v1: None,
            transitions: Vec::new(),
            transition_projections: BTreeMap::new(),
            transition_graphs: BTreeMap::new(),
            motion_transitions: BTreeMap::new(),
            audio: Vec::new(),
            detached_audio: BTreeMap::new(),
            overlays: Vec::new(),
            scenes3d: BTreeMap::new(),
            scene_clips: Vec::new(),
            titles: Vec::new(),
            title_styles: BTreeMap::new(),
            captions: Vec::new(),
            captions_visible: captions_visible_default(),
            overlay_tracks: BTreeMap::new(),
            video_tracks: default_video_tracks(),
            audio_tracks: default_audio_tracks(),
            visual_fx: BTreeMap::new(),
            v1_gaps: BTreeMap::new(),
            transform_fx: BTreeMap::new(),
            primary_retimes: BTreeMap::new(),
            speed_curves: BTreeMap::new(),
            color_grades: BTreeMap::new(),
            motion_blurs: BTreeMap::new(),
            motion_bindings: BTreeMap::new(),
            motion_source_paced: BTreeSet::new(),
            angle_alignment: None,
            impact_pulses: Vec::new(),
            impact_chroma: BTreeMap::new(),
            impact_duck_offsets: BTreeMap::new(),
            impact_flash_offsets: BTreeMap::new(),
            impact_x_displacement: None,
            motion_stabilize: None,
            beat_markers: Vec::new(),
            temporal_strokes: BTreeMap::new(),
            temporal_follows: BTreeMap::new(),
            temporal_impacts: BTreeMap::new(),
            track_matte: None,
            pip_chroma: None,
            event_markers: Vec::new(),
            source_relink_pin: None,
            source_relink_group_pin: None,
            hfr_pitch_audio: None,
            a1_bell_eq: None,
            a1_compressor: None,
            a1_gain_envelope: None,
            v1_sdr_lut: None,
        }
    }
}

fn present_source_relink_group_pin<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<RelinkGroupPin>, D::Error> {
    RelinkGroupPin::deserialize(d).map(Some)
}

fn reject_misplaced_source_relink_group_pin<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(SOURCE_RELINK_GROUP_LOCATION_ERROR))
}

fn present_source_relink_pin<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<RelinkPin>, D::Error> {
    RelinkPin::deserialize(d).map(Some)
}

fn reject_misplaced_source_relink_pin<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(SOURCE_RELINK_LOCATION_ERROR))
}

fn present_hfr_pitch_audio<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<HfrPitchAudio>, D::Error> {
    HfrPitchAudio::deserialize(d).map(Some)
}

fn reject_misplaced_hfr_pitch_audio<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(HFR_PITCH_AUDIO_LOCATION_ERROR))
}

fn present_a1_bell_eq<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<A1BellEq>, D::Error> {
    A1BellEq::deserialize(d).map(Some)
}

fn reject_misplaced_a1_bell_eq<'de, D: serde::Deserializer<'de>>(_d: D) -> Result<(), D::Error> {
    Err(D::Error::custom(A1_BELL_EQ_LOCATION_ERROR))
}

fn present_a1_compressor<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<A1Compressor>, D::Error> {
    A1Compressor::deserialize(d).map(Some)
}

fn reject_misplaced_a1_compressor<'de, D: serde::Deserializer<'de>>(_d: D) -> Result<(), D::Error> {
    Err(D::Error::custom(A1_COMPRESSOR_LOCATION_ERROR))
}

fn present_pip_chroma<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<PipChromaKey>, D::Error> {
    PipChromaKey::deserialize(d).map(Some)
}

fn reject_misplaced_pip_chroma<'de, D: serde::Deserializer<'de>>(_d: D) -> Result<(), D::Error> {
    Err(D::Error::custom(PIP_CHROMA_LOCATION_ERROR))
}

fn present_a1_gain_envelope<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<A1GainEnvelope>, D::Error> {
    A1GainEnvelope::deserialize(d).map(Some)
}

fn reject_misplaced_a1_gain_envelope<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(A1_GAIN_LOCATION_ERROR))
}

fn present_motion_stabilize<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<StabilizeBinding>, D::Error> {
    StabilizeBinding::deserialize(d).map(Some)
}

fn reject_misplaced_motion_stabilize<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(MOTION_STABILIZE_LOCATION_ERROR))
}

fn present_impact_x_displacement<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<ImpactXDisplacement>, D::Error> {
    ImpactXDisplacement::deserialize(d).map(Some)
}

fn reject_misplaced_impact_x_displacement<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(IMPACT_X_LOCATION_ERROR))
}

const MARKERS_LOCATION_ERROR: &str =
    "Метки наблюдений должны находиться в timeline.event_markers версии 34";

fn reject_misplaced_temporal_strokes<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(TEMPORAL_STROKES_LOCATION_ERROR))
}

fn reject_misplaced_event_markers<'de, D: serde::Deserializer<'de>>(_d: D) -> Result<(), D::Error> {
    Err(D::Error::custom(MARKERS_LOCATION_ERROR))
}

// Preserve the base Project decoder, including its legacy accepted shape,
// without first creating a JSON value that would discard duplicate keys.
// Only the checked versioned field names are disallowed at this old location.
struct WithoutVersionedFields<A>(A);

impl<'de, A: MapAccess<'de>> MapAccess<'de> for WithoutVersionedFields<A> {
    type Error = A::Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        self.0
            .next_key::<String>()?
            .map(|key| {
                match key.as_str() {
                    "temporal_strokes" => {
                        return Err(A::Error::custom(TEMPORAL_STROKES_LOCATION_ERROR))
                    }
                    "event_markers" => return Err(A::Error::custom(MARKERS_LOCATION_ERROR)),
                    "source_relink_group_pin" => {
                        return Err(A::Error::custom(SOURCE_RELINK_GROUP_LOCATION_ERROR))
                    }
                    "source_relink_pin" => {
                        return Err(A::Error::custom(SOURCE_RELINK_LOCATION_ERROR))
                    }
                    "hfr_pitch_audio" => {
                        return Err(A::Error::custom(HFR_PITCH_AUDIO_LOCATION_ERROR))
                    }
                    "a1_bell_eq" => return Err(A::Error::custom(A1_BELL_EQ_LOCATION_ERROR)),
                    "a1_compressor" => return Err(A::Error::custom(A1_COMPRESSOR_LOCATION_ERROR)),
                    "a1_gain_envelope" => return Err(A::Error::custom(A1_GAIN_LOCATION_ERROR)),
                    "pip_chroma" => return Err(A::Error::custom(PIP_CHROMA_LOCATION_ERROR)),
                    "impact_duck_offsets" => {
                        return Err(A::Error::custom(IMPACT_DUCK_OFFSET_LOCATION_ERROR))
                    }
                    "impact_flash_offsets" => {
                        return Err(A::Error::custom(IMPACT_FLASH_OFFSET_LOCATION_ERROR))
                    }
                    "impact_x_displacement" => {
                        return Err(A::Error::custom(IMPACT_X_LOCATION_ERROR))
                    }
                    "motion_stabilize" => {
                        return Err(A::Error::custom(MOTION_STABILIZE_LOCATION_ERROR))
                    }
                    "angle_alignment" => {
                        return Err(A::Error::custom(ANGLE_ALIGNMENT_LOCATION_ERROR))
                    }
                    "motion_source_paced" => {
                        return Err(A::Error::custom(MOTION_SOURCE_PACE_LOCATION_ERROR))
                    }
                    "v1_sdr_lut" => return Err(A::Error::custom(LUT_LOCATION_ERROR)),
                    _ => {}
                }
                seed.deserialize(de::value::StringDeserializer::<A::Error>::new(key))
            })
            .transpose()
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        self.0.next_value_seed(seed)
    }
}

fn base_without_versioned_fields<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Project, D::Error> {
    struct Base;
    impl<'de> Visitor<'de> for Base {
        type Value = Project;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("base project")
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Project, A::Error> {
            Project::deserialize(de::value::MapAccessDeserializer::new(
                WithoutVersionedFields(map),
            ))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Project, A::Error> {
            Project::deserialize(de::value::SeqAccessDeserializer::new(seq))
        }
    }
    d.deserialize_struct("Project", &["width", "height", "fps", "clips"], Base)
}

// Typed timeline envelopes ignore an older unused "project" payload, but
// reject the new field if someone hides it there. Other ignored legacy
// content is consumed without building a JSON tree or changing Timeline.
fn check_unused_project_for_versioned_fields<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<(), D::Error> {
    struct Unused;
    impl<'de> Visitor<'de> for Unused {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an unused older project payload")
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
            de::IgnoredAny::deserialize(de::value::MapAccessDeserializer::new(
                WithoutVersionedFields(map),
            ))
            .map(|_| ())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
            de::IgnoredAny::deserialize(de::value::SeqAccessDeserializer::new(seq)).map(|_| ())
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }
    }
    d.deserialize_any(Unused)
}

fn reject_misplaced_angle_alignment<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(ANGLE_ALIGNMENT_LOCATION_ERROR))
}

fn present_angle_alignment<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<AngleBinding>, D::Error> {
    AngleBinding::deserialize(d).map(Some)
}

fn reject_misplaced_motion_source_paced<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(MOTION_SOURCE_PACE_LOCATION_ERROR))
}

fn deserialize_motion_source_paced<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeSet<u64>, D::Error> {
    struct PacedTargets;
    impl<'de> Visitor<'de> for PacedTargets {
        type Value = BTreeSet<u64>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "1–{MAX_MOTION_BINDINGS} distinct positive Motion DNA overlay IDs"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            if seq
                .size_hint()
                .is_some_and(|count| count > MAX_MOTION_BINDINGS)
            {
                return Err(A::Error::custom("Too many paced Motion DNA targets"));
            }
            let mut ids = BTreeSet::new();
            while let Some(id) = seq.next_element::<u64>()? {
                if ids.len() >= MAX_MOTION_BINDINGS {
                    return Err(A::Error::custom("Too many paced Motion DNA targets"));
                }
                if id == 0 || !ids.insert(id) {
                    return Err(A::Error::custom(
                        "Duplicate or zero paced Motion DNA overlay ID",
                    ));
                }
            }
            if ids.is_empty() {
                return Err(A::Error::custom(
                    "An empty paced Motion DNA sidecar must be omitted",
                ));
            }
            Ok(ids)
        }
    }
    d.deserialize_seq(PacedTargets)
}

fn deserialize_motion_bindings<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<u64, MotionBinding>, D::Error> {
    struct Bindings;
    impl<'de> Visitor<'de> for Bindings {
        type Value = BTreeMap<u64, MotionBinding>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a map of at most {MAX_MOTION_BINDINGS} distinct Motion DNA bindings"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            if access
                .size_hint()
                .is_some_and(|count| count > MAX_MOTION_BINDINGS)
            {
                return Err(A::Error::custom("Too many Motion DNA bindings"));
            }
            let mut entries = BTreeMap::new();
            while let Some(id) = access.next_key::<u64>()? {
                if id == 0 || entries.contains_key(&id) {
                    return Err(A::Error::custom("Duplicate or zero Motion DNA overlay ID"));
                }
                if entries.len() >= MAX_MOTION_BINDINGS {
                    return Err(A::Error::custom("Too many Motion DNA bindings"));
                }
                let binding: MotionBinding = access.next_value()?;
                binding.validate().map_err(A::Error::custom)?;
                entries.insert(id, binding);
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Bindings)
}

fn validate_impact_chroma(map: &BTreeMap<u64, ImpactChroma>) -> Result<()> {
    ensure!(
        map.len() <= MAX_IMPACT_PULSES,
        "Impact supports at most {MAX_IMPACT_PULSES} chroma settings per project"
    );
    for (&id, fx) in map {
        ensure!(id != 0, "Impact chroma marker ID cannot be zero");
        fx.validate()
            .with_context(|| format!("Invalid chroma for Impact marker {id}"))?;
    }
    Ok(())
}

fn validate_impact_state(
    pulses: &[ImpactPulse],
    chroma: &BTreeMap<u64, ImpactChroma>,
    offsets: &BTreeMap<u64, ImpactDuckOffset>,
    flash_offsets: &BTreeMap<u64, ImpactFlashOffset>,
) -> Result<()> {
    validate_pulses(pulses)?;
    validate_impact_flash_offsets(flash_offsets)?;
    for id in flash_offsets.keys() {
        ensure!(
            pulses.iter().any(|pulse| pulse.id == *id),
            "Смещение вспышки относится к отсутствующей метке Impact #{id}"
        );
    }
    validate_impact_chroma(chroma)?;
    validate_impact_duck_offsets(offsets)?;
    for id in chroma.keys() {
        ensure!(
            pulses.iter().any(|pulse| pulse.id == *id),
            "Impact chroma refers to missing Impact marker {id}"
        );
    }
    for id in offsets.keys() {
        ensure!(
            pulses.iter().any(|pulse| pulse.id == *id),
            "Сдвиг Duck относится к отсутствующей метке Impact #{id}"
        );
    }
    Ok(())
}

fn validate_impact_duck_offsets(offsets: &BTreeMap<u64, ImpactDuckOffset>) -> Result<()> {
    ensure!(
        offsets.len() <= MAX_IMPACT_PULSES,
        "Допустимо не больше {MAX_IMPACT_PULSES} сдвигов Duck"
    );
    for (&id, &offset) in offsets {
        ensure!(id != 0, "ID метки сдвига Duck должен быть больше нуля");
        offset.validate()?;
    }
    Ok(())
}

fn serialize_impact_duck_offsets<S: serde::Serializer>(
    offsets: &BTreeMap<u64, ImpactDuckOffset>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    validate_impact_duck_offsets(offsets).map_err(S::Error::custom)?;
    offsets.serialize(serializer)
}

fn deserialize_impact_duck_offsets<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<u64, ImpactDuckOffset>, D::Error> {
    struct Offsets;
    impl<'de> Visitor<'de> for Offsets {
        type Value = BTreeMap<u64, ImpactDuckOffset>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a nonempty map of at most {MAX_IMPACT_PULSES} distinct Impact Duck offsets"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut result = BTreeMap::new();
            while let Some(key) = access.next_key::<String>()? {
                if result.len() >= MAX_IMPACT_PULSES {
                    return Err(A::Error::custom("Too many Impact Duck offsets"));
                }
                if key.len() > 20
                    || !key
                        .as_bytes()
                        .first()
                        .is_some_and(|b| matches!(b, b'1'..=b'9'))
                    || !key.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(A::Error::custom(
                        "Expected a canonical positive Impact marker ID",
                    ));
                }
                let id = key.parse::<u64>().map_err(A::Error::custom)?;
                if result.contains_key(&id) {
                    return Err(A::Error::custom("Duplicate Impact Duck marker ID"));
                }
                result.insert(id, access.next_value()?);
            }
            if result.is_empty() {
                return Err(A::Error::custom("Omit impact_duck_offsets when empty"));
            }
            Ok(result)
        }
    }
    d.deserialize_map(Offsets)
}

fn reject_misplaced_impact_duck_offsets<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(IMPACT_DUCK_OFFSET_LOCATION_ERROR))
}

fn validate_impact_flash_offsets(offsets: &BTreeMap<u64, ImpactFlashOffset>) -> Result<()> {
    ensure!(
        offsets.len() <= MAX_IMPACT_PULSES,
        "Допустимо не больше {MAX_IMPACT_PULSES} смещений вспышки"
    );
    for (&id, &offset) in offsets {
        ensure!(id != 0, "ID метки смещения вспышки должен быть больше нуля");
        offset.validate()?;
    }
    Ok(())
}

fn serialize_impact_flash_offsets<S: serde::Serializer>(
    offsets: &BTreeMap<u64, ImpactFlashOffset>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    validate_impact_flash_offsets(offsets).map_err(S::Error::custom)?;
    offsets.serialize(serializer)
}

fn deserialize_impact_flash_offsets<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<u64, ImpactFlashOffset>, D::Error> {
    struct Offsets;
    impl<'de> Visitor<'de> for Offsets {
        type Value = BTreeMap<u64, ImpactFlashOffset>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a nonempty map of at most {MAX_IMPACT_PULSES} distinct Impact Flash offsets"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut result = BTreeMap::new();
            while let Some(key) = access.next_key::<String>()? {
                if result.len() >= MAX_IMPACT_PULSES {
                    return Err(A::Error::custom("Too many Impact Flash offsets"));
                }
                if key.len() > 20
                    || !key
                        .as_bytes()
                        .first()
                        .is_some_and(|b| matches!(b, b'1'..=b'9'))
                    || !key.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(A::Error::custom(
                        "Expected a canonical positive Impact marker ID",
                    ));
                }
                let id = key.parse::<u64>().map_err(A::Error::custom)?;
                if result.contains_key(&id) {
                    return Err(A::Error::custom("Duplicate Impact Flash marker ID"));
                }
                result.insert(id, access.next_value()?);
            }
            if result.is_empty() {
                return Err(A::Error::custom("Omit impact_flash_offsets when empty"));
            }
            Ok(result)
        }
    }
    d.deserialize_map(Offsets)
}

fn reject_misplaced_impact_flash_offsets<'de, D: serde::Deserializer<'de>>(
    _d: D,
) -> Result<(), D::Error> {
    Err(D::Error::custom(IMPACT_FLASH_OFFSET_LOCATION_ERROR))
}

fn serialize_impact_chroma<S: serde::Serializer>(
    map: &BTreeMap<u64, ImpactChroma>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    validate_impact_chroma(map).map_err(S::Error::custom)?;
    map.serialize(serializer)
}

fn deserialize_impact_chroma<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<u64, ImpactChroma>, D::Error> {
    struct Chroma;
    impl<'de> Visitor<'de> for Chroma {
        type Value = BTreeMap<u64, ImpactChroma>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a map of at most {MAX_IMPACT_PULSES} distinct Impact chroma settings"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            if access
                .size_hint()
                .is_some_and(|len| len > MAX_IMPACT_PULSES)
            {
                return Err(A::Error::custom("Too many Impact chroma settings"));
            }
            let mut entries = BTreeMap::new();
            while let Some(id) = access.next_key::<u64>()? {
                if id == 0 || entries.contains_key(&id) {
                    return Err(A::Error::custom(
                        "Duplicate or zero Impact chroma marker ID",
                    ));
                }
                if entries.len() >= MAX_IMPACT_PULSES {
                    return Err(A::Error::custom("Too many Impact chroma settings"));
                }
                let fx: ImpactChroma = access.next_value()?;
                fx.validate().map_err(A::Error::custom)?;
                entries.insert(id, fx);
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Chroma)
}

fn captions_visible_default() -> bool {
    true
}

fn default_video_tracks() -> Vec<Track> {
    vec![Track {
        id: 0,
        name: "V2".into(),
        enabled: true,
    }]
}

fn default_audio_tracks() -> Vec<Track> {
    vec![
        Track {
            id: 0,
            name: "A1".into(),
            enabled: true,
        },
        Track {
            id: 1,
            name: "A2".into(),
            enabled: true,
        },
    ]
}

#[derive(Deserialize)]
struct ProjectEnvelope {
    version: u32,
    project: Option<serde_json::Value>,
    timeline: Option<serde_json::Value>,
    #[serde(
        default,
        rename = "track_matte",
        deserialize_with = "reject_misplaced_track_matte"
    )]
    _unexpected_track_matte: (),
    #[serde(
        default,
        rename = "pip_chroma",
        deserialize_with = "reject_misplaced_pip_chroma"
    )]
    _unexpected_pip_chroma: (),
    #[serde(
        default,
        rename = "impact_duck_offsets",
        deserialize_with = "reject_misplaced_impact_duck_offsets"
    )]
    _unexpected_impact_duck_offsets: (),
    #[serde(
        default,
        rename = "impact_flash_offsets",
        deserialize_with = "reject_misplaced_impact_flash_offsets"
    )]
    _unexpected_impact_flash_offsets: (),
    #[serde(
        default,
        rename = "impact_x_displacement",
        deserialize_with = "reject_misplaced_impact_x_displacement"
    )]
    _unexpected_impact_x_displacement: (),
    #[serde(
        default,
        rename = "motion_stabilize",
        deserialize_with = "reject_misplaced_motion_stabilize"
    )]
    _unexpected_motion_stabilize: (),
    #[serde(
        default,
        rename = "motion_source_paced",
        deserialize_with = "reject_misplaced_motion_source_paced"
    )]
    _unexpected_motion_source_paced: (),
    #[serde(
        default,
        rename = "angle_alignment",
        deserialize_with = "reject_misplaced_angle_alignment"
    )]
    _unexpected_angle_alignment: (),
    #[serde(
        default,
        rename = "temporal_strokes",
        deserialize_with = "reject_misplaced_temporal_strokes"
    )]
    _unexpected_temporal_strokes: (),
    #[serde(
        default,
        rename = "event_markers",
        deserialize_with = "reject_misplaced_event_markers"
    )]
    _unexpected_event_markers: (),
    #[serde(
        default,
        rename = "v1_sdr_lut",
        deserialize_with = "reject_misplaced_sdr_lut"
    )]
    _unexpected_sdr_lut: (),
    #[serde(
        default,
        rename = "a1_gain_envelope",
        deserialize_with = "reject_misplaced_a1_gain_envelope"
    )]
    _unexpected_a1_gain_envelope: (),
    #[serde(
        default,
        rename = "a1_bell_eq",
        deserialize_with = "reject_misplaced_a1_bell_eq"
    )]
    _unexpected_a1_bell_eq: (),
    #[serde(
        default,
        rename = "a1_compressor",
        deserialize_with = "reject_misplaced_a1_compressor"
    )]
    _unexpected_a1_compressor: (),
    #[serde(
        default,
        rename = "hfr_pitch_audio",
        deserialize_with = "reject_misplaced_hfr_pitch_audio"
    )]
    _unexpected_hfr_pitch_audio: (),
    #[serde(
        default,
        rename = "source_relink_pin",
        deserialize_with = "reject_misplaced_source_relink_pin"
    )]
    _unexpected_source_relink_pin: (),
    #[serde(
        default,
        rename = "source_relink_group_pin",
        deserialize_with = "reject_misplaced_source_relink_group_pin"
    )]
    _unexpected_source_relink_group_pin: (),
}

// Inspect the version without allocating a legacy JSON tree for the newer
// typed formats. Version need not be the first field in the document.
#[derive(Deserialize)]
struct ProjectHeader {
    version: u32,
}

// These formats deserialize typed payloads directly, preserving duplicate
// key checks and keeping the feature-specific map bounded at its visitor.
#[derive(Deserialize)]
struct TypedProjectEnvelope {
    version: u32,
    timeline: Timeline,
    #[serde(
        default,
        rename = "track_matte",
        deserialize_with = "reject_misplaced_track_matte"
    )]
    _unexpected_track_matte: (),
    #[serde(
        default,
        rename = "pip_chroma",
        deserialize_with = "reject_misplaced_pip_chroma"
    )]
    _unexpected_pip_chroma: (),
    #[serde(
        default,
        rename = "impact_duck_offsets",
        deserialize_with = "reject_misplaced_impact_duck_offsets"
    )]
    _unexpected_impact_duck_offsets: (),
    #[serde(
        default,
        rename = "impact_flash_offsets",
        deserialize_with = "reject_misplaced_impact_flash_offsets"
    )]
    _unexpected_impact_flash_offsets: (),
    #[serde(
        default,
        rename = "impact_x_displacement",
        deserialize_with = "reject_misplaced_impact_x_displacement"
    )]
    _unexpected_impact_x_displacement: (),
    #[serde(
        default,
        rename = "motion_stabilize",
        deserialize_with = "reject_misplaced_motion_stabilize"
    )]
    _unexpected_motion_stabilize: (),
    #[serde(
        default,
        rename = "motion_source_paced",
        deserialize_with = "reject_misplaced_motion_source_paced"
    )]
    _unexpected_motion_source_paced: (),
    #[serde(
        default,
        rename = "angle_alignment",
        deserialize_with = "reject_misplaced_angle_alignment"
    )]
    _unexpected_angle_alignment: (),
    #[serde(
        default,
        rename = "temporal_strokes",
        deserialize_with = "reject_misplaced_temporal_strokes"
    )]
    _unexpected_temporal_strokes: (),
    #[serde(
        default,
        rename = "event_markers",
        deserialize_with = "reject_misplaced_event_markers"
    )]
    _unexpected_event_markers: (),
    #[serde(
        default,
        rename = "v1_sdr_lut",
        deserialize_with = "reject_misplaced_sdr_lut"
    )]
    _unexpected_sdr_lut: (),
    #[serde(
        default,
        rename = "a1_gain_envelope",
        deserialize_with = "reject_misplaced_a1_gain_envelope"
    )]
    _unexpected_a1_gain_envelope: (),
    #[serde(
        default,
        rename = "a1_bell_eq",
        deserialize_with = "reject_misplaced_a1_bell_eq"
    )]
    _unexpected_a1_bell_eq: (),
    #[serde(
        default,
        rename = "a1_compressor",
        deserialize_with = "reject_misplaced_a1_compressor"
    )]
    _unexpected_a1_compressor: (),
    #[serde(
        default,
        rename = "hfr_pitch_audio",
        deserialize_with = "reject_misplaced_hfr_pitch_audio"
    )]
    _unexpected_hfr_pitch_audio: (),
    #[serde(
        default,
        rename = "source_relink_pin",
        deserialize_with = "reject_misplaced_source_relink_pin"
    )]
    _unexpected_source_relink_pin: (),
    #[serde(
        default,
        rename = "source_relink_group_pin",
        deserialize_with = "reject_misplaced_source_relink_group_pin"
    )]
    _unexpected_source_relink_group_pin: (),
    #[serde(
        default,
        rename = "project",
        deserialize_with = "check_unused_project_for_versioned_fields"
    )]
    _unused_project: (),
}

#[derive(Serialize)]
struct TimelineEnvelope<'a> {
    version: u32,
    timeline: &'a Timeline,
}

// The v24+ cap is enforced while writing, including the final newline;
// older formats use this exact same byte stream without a length limit.
struct ProjectJsonWriter<W> {
    target: W,
    remaining: Option<u64>,
}

impl<W: Write> Write for ProjectJsonWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.remaining.is_some_and(|left| data.len() as u64 > left) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                MODERN_PROJECT_SIZE_ERROR,
            ));
        }
        let count = self.target.write(data)?;
        if let Some(left) = &mut self.remaining {
            *left -= count as u64;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.target.flush()
    }
}

impl Timeline {
    /// The optional verified authored pair for the existing angle cut.
    pub fn angle_alignment(&self) -> Option<&AngleBinding> {
        self.angle_alignment.as_ref()
    }

    /// Extra visual lanes only. The V1 ripple sequence lives in base.clips.
    pub fn tracks(&self, kind: TrackKind) -> &[Track] {
        match kind {
            TrackKind::Video => &self.video_tracks,
            TrackKind::Audio => &self.audio_tracks,
        }
    }

    fn tracks_mut(&mut self, kind: TrackKind) -> &mut Vec<Track> {
        match kind {
            TrackKind::Video => &mut self.video_tracks,
            TrackKind::Audio => &mut self.audio_tracks,
        }
    }

    /// Change one persisted edit-lock checkbox; this does not change content
    /// or affect playback. Track IDs are stable and must already exist.
    pub fn set_edit_lock(&mut self, lane: Lane, locked: bool) -> Result<()> {
        ensure!(
            self.angle_alignment.is_none() || locked || lane != Lane::Audio(0),
            "{ANGLE_ALIGNMENT_CLEAR_FIRST}"
        );
        let mut flags = self.track_locks.clone();
        let set = match lane {
            Lane::V1 => {
                flags.v1_edit = locked;
                flags.validate(self)?;
                self.track_locks = flags;
                return Ok(());
            }
            Lane::Video(id) => {
                self.require_track(TrackKind::Video, id)?;
                (&mut flags.video_edit, id)
            }
            Lane::Audio(id) => {
                self.require_track(TrackKind::Audio, id)?;
                (&mut flags.audio_edit, id)
            }
        };
        if locked {
            set.0.insert(set.1);
        } else {
            set.0.remove(&set.1);
        }
        flags.validate(self)?;
        self.track_locks = flags;
        Ok(())
    }

    /// Sync protection is independent from edit lock and mute.
    pub fn set_sync_lock(&mut self, audio_id: u8, locked: bool) -> Result<()> {
        ensure!(
            self.angle_alignment.is_none() || !locked,
            "{ANGLE_ALIGNMENT_CLEAR_FIRST}"
        );
        self.require_track(TrackKind::Audio, audio_id)?;
        let mut flags = self.track_locks.clone();
        if locked {
            flags.audio_sync.insert(audio_id);
        } else {
            flags.audio_sync.remove(&audio_id);
        }
        flags.validate(self)?;
        self.track_locks = flags;
        Ok(())
    }

    fn require_track(&self, kind: TrackKind, id: u8) -> Result<()> {
        ensure!(
            self.tracks(kind).iter().any(|lane| lane.id == id),
            "Дорожка {kind:?} №{id} не существует"
        );
        Ok(())
    }

    fn require_editable_lane(&self, lane: Lane) -> Result<()> {
        ensure!(
            !self.track_locks.is_edit_locked(lane),
            "Дорожка {lane:?} заблокирована для редактирования"
        );
        Ok(())
    }

    fn side_lane(kind: TrackKind, id: u8) -> Lane {
        match kind {
            TrackKind::Video => Lane::Video(id),
            TrackKind::Audio => Lane::Audio(id),
        }
    }

    /// Stage edits that can affect protected sync or an exact source
    /// effect. Preserve the original fast path for legacy unbound edits.
    fn with_sync_guard<T>(&mut self, edit: impl FnOnce(&mut Timeline) -> Result<T>) -> Result<T> {
        if self.track_locks.audio_sync.is_empty()
            && self.angle_alignment.is_none()
            && self.v1_sdr_lut.is_none()
            && self.a1_gain_envelope.is_none()
            && self.a1_bell_eq.is_none()
            && self.a1_compressor.is_none()
            && self.hfr_pitch_audio.is_none()
            && self.source_relink_pin.is_none()
            && self.source_relink_group_pin.is_none()
            && !self.has_temporal_exact_frame_mode()
            && !crate::transition_hold::has_hold(self)
            && self.impact_x_displacement.is_none()
            && self.motion_stabilize.is_none()
        {
            return edit(self);
        }
        self.with_validated_edit(edit)
    }

    fn with_validated_edit<T>(
        &mut self,
        edit: impl FnOnce(&mut Timeline) -> Result<T>,
    ) -> Result<T> {
        self.validate()?;
        let mut candidate = self.clone();
        let result = edit(&mut candidate)?;
        candidate.validate()?;
        authorize_edit(self, &candidate)?;
        *self = candidate;
        Ok(result)
    }

    /// Stage only video-registry edits that can affect a typed overlay effect.
    /// The ordinary path remains unchanged, including implicit legacy lanes.
    fn with_overlay_effect_guard<T>(
        &mut self,
        kind: TrackKind,
        edit: impl FnOnce(&mut Timeline) -> Result<T>,
    ) -> Result<T> {
        if kind != TrackKind::Video || (self.track_matte.is_none() && self.pip_chroma.is_none()) {
            return edit(self);
        }
        let mut candidate = self.clone();
        let value = edit(&mut candidate)?;
        if let Some(matte) = self.track_matte {
            candidate.validate_track_matte(&matte).context(
                "Сначала сбросьте яркостную маску, чтобы изменить эти дорожки или клипы",
            )?;
        }
        if let Some(key) = self.pip_chroma {
            candidate.validate_pip_chroma_target(key.clip_id)?;
        }
        *self = candidate;
        Ok(value)
    }

    pub fn add_track(&mut self, kind: TrackKind, name: String) -> Result<u8> {
        let name = normalized_track_name(&name)?.to_owned();
        let tracks = self.tracks_mut(kind);
        ensure!(
            tracks.len() < MAX_TRACKS_PER_KIND,
            "At most {MAX_TRACKS_PER_KIND} {:?} tracks are supported",
            kind
        );
        let id = (0..=u8::MAX)
            .find(|candidate| tracks.iter().all(|track| track.id != *candidate))
            .context("No available track IDs")?;
        tracks.push(Track {
            id,
            name,
            enabled: true,
        });
        Ok(id)
    }

    pub fn remove_track(&mut self, kind: TrackKind, id: u8) -> Result<()> {
        self.require_editable_lane(Self::side_lane(kind, id))?;
        ensure!(
            kind != TrackKind::Audio || !self.track_locks.is_sync_locked(id),
            "Сначала снимите синхронную блокировку аудиодорожки №{id}"
        );
        let tracks = self.tracks(kind);
        let index = tracks
            .iter()
            .position(|track| track.id == id)
            .with_context(|| format!("{kind:?} track {id} does not exist"))?;
        let occupied = match kind {
            TrackKind::Video => self
                .overlays
                .iter()
                .any(|clip| self.overlay_track(clip.id) == id),
            TrackKind::Audio => self.audio.iter().any(|clip| clip.track == id),
        };
        ensure!(
            kind != TrackKind::Video
                || self.track_matte.is_none_or(|matte| {
                    matte
                        .participants()
                        .into_iter()
                        .all(|clip| self.overlay_track(clip) != id)
                }),
            "Сначала сбросьте яркостную маску, чтобы удалить дорожку цели или донора"
        );
        ensure!(
            !occupied,
            "Move or remove the clips before removing this track"
        );
        ensure!(tracks.len() > 1, "Keep at least one {kind:?} track");
        self.tracks_mut(kind).remove(index);
        if kind == TrackKind::Video {
            // Any current overlay assigned here would have made this lane occupied.
            self.overlay_tracks.retain(|_, track| *track != id);
        }
        Ok(())
    }

    /// Change the lane insertion/compositing order, keeping assigned clips on
    /// the same IDs. The destination is the final zero-based index.
    pub fn reorder_track(&mut self, kind: TrackKind, id: u8, final_index: usize) -> Result<()> {
        self.with_overlay_effect_guard(kind, |candidate| {
            candidate.reorder_track_model(kind, id, final_index)
        })
    }

    fn reorder_track_model(&mut self, kind: TrackKind, id: u8, final_index: usize) -> Result<()> {
        let tracks = self.tracks(kind);
        let old_index = tracks
            .iter()
            .position(|track| track.id == id)
            .with_context(|| format!("{kind:?} track {id} does not exist"))?;
        ensure!(
            final_index < tracks.len(),
            "Track destination {final_index} is out of range"
        );
        if old_index == final_index {
            return Ok(());
        }
        let locks = match kind {
            TrackKind::Video => &self.track_locks.video_edit,
            TrackKind::Audio => &self.track_locks.audio_edit,
        };
        if !locks.is_empty() {
            let mut candidate = tracks.to_vec();
            let moved = candidate.remove(old_index);
            candidate.insert(final_index, moved);
            for &lane in locks {
                check_registry(lane, tracks, &candidate)?;
            }
        }
        if kind == TrackKind::Video {
            // V2 files didn't store explicit assignments; a change to the
            // first lane must not move any legacy overlay to a different ID.
            let fallback = tracks[0].id;
            for overlay in &self.overlays {
                self.overlay_tracks.entry(overlay.id).or_insert(fallback);
            }
        }
        let tracks = self.tracks_mut(kind);
        let track = tracks.remove(old_index);
        tracks.insert(final_index, track);
        Ok(())
    }

    pub fn rename_track(&mut self, kind: TrackKind, id: u8, name: String) -> Result<()> {
        let name = normalized_track_name(&name)?.to_owned();
        self.require_track(kind, id)?;
        if self
            .tracks(kind)
            .iter()
            .any(|track| track.id == id && track.name == name)
        {
            return Ok(());
        }
        self.require_editable_lane(Self::side_lane(kind, id))?;
        self.track_mut(kind, id)?.name = name;
        Ok(())
    }

    pub fn set_track_enabled(&mut self, kind: TrackKind, id: u8, enabled: bool) -> Result<()> {
        ensure!(
            self.angle_alignment.is_none() || kind != TrackKind::Audio || id != 0 || enabled,
            "{ANGLE_ALIGNMENT_CLEAR_FIRST}"
        );
        self.with_overlay_effect_guard(kind, |candidate| {
            candidate.track_mut(kind, id)?.enabled = enabled;
            Ok(())
        })
    }

    fn track_mut(&mut self, kind: TrackKind, id: u8) -> Result<&mut Track> {
        self.tracks_mut(kind)
            .iter_mut()
            .find(|track| track.id == id)
            .with_context(|| format!("{kind:?} track {id} does not exist"))
    }

    pub fn is_track_enabled(&self, kind: TrackKind, id: u8) -> bool {
        self.tracks(kind)
            .iter()
            .any(|track| track.id == id && track.enabled)
    }

    /// Legacy overlay items without an explicit assignment appear in the first lane.
    pub fn overlay_track(&self, id: u64) -> u8 {
        self.overlay_tracks
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.video_tracks.first().map_or(0, |track| track.id))
    }

    pub fn set_overlay_track(&mut self, id: u64, track: u8) -> Result<()> {
        self.with_overlay_effect_guard(TrackKind::Video, |candidate| {
            candidate.set_overlay_track_model(id, track)
        })
    }

    fn set_overlay_track_model(&mut self, id: u64, track: u8) -> Result<()> {
        ensure!(
            self.overlays.iter().any(|clip| clip.id == id),
            "Overlay {id} does not exist"
        );
        ensure!(
            self.video_tracks.iter().any(|lane| lane.id == track),
            "Video track {track} does not exist"
        );
        let old_track = self.overlay_track(id);
        if old_track != track {
            self.require_editable_lane(Lane::Video(old_track))?;
            self.require_editable_lane(Lane::Video(track))?;
        }
        self.overlay_tracks.insert(id, track);
        Ok(())
    }

    /// Active layers from bottom to top, retaining item order inside the same lane.
    pub fn composite_overlays(&self) -> Vec<&Overlay> {
        self.video_tracks
            .iter()
            .filter(|track| track.enabled)
            .flat_map(|track| {
                self.overlays
                    .iter()
                    .filter(move |clip| self.overlay_track(clip.id) == track.id)
            })
            .collect()
    }

    /// Validate the cache-free typed eligibility of this pair. Media
    /// decoding and exact fitted pixel geometry are the renderer's job.
    pub fn validate_track_matte(&self, matte: &TrackMatte) -> Result<()> {
        matte.validate_fields()?;
        let (w, h) = (self.base.width, self.base.height);
        ensure!(
            (2..=MAX_TRACK_MATTE_DIMENSION).contains(&w)
                && (2..=MAX_TRACK_MATTE_DIMENSION).contains(&h)
                && w % 2 == 0
                && h % 2 == 0
                && u64::from(w) * u64::from(h) <= MAX_TRACK_MATTE_PIXELS,
            "Яркостная маска требует чётные размеры кадра, не больше {MAX_TRACK_MATTE_DIMENSION} по каждой стороне и не больше {MAX_TRACK_MATTE_PIXELS} пикселей"
        );
        let find_layer = |id, role| -> Result<_> {
            let item = self
                .overlays
                .iter()
                .find(|item| item.id == id)
                .with_context(|| {
                    format!("{role} яркостной маски должен быть существующим клипом V2+")
                })?;
            validate_overlay(item)?;
            // A linked clip must participate in the ordinary overlay path
            // as well. This is authored lane opacity, not decoded alpha.
            ensure!(
                item.opacity > 0.0,
                "{role} яркостной маски (клип {id}) должен иметь непрозрачность строго больше 0"
            );
            let lane = self.overlay_track(id);
            let index = self
                .video_tracks
                .iter()
                .position(|track| track.id == lane)
                .with_context(|| format!("Не найдена дорожка клипа {id} яркостной маски"))?;
            ensure!(
                self.video_tracks[index].enabled,
                "{role} яркостной маски должен быть на видимой видеодорожке"
            );
            ensure!(
                self.visual_fx.get(&id).is_none_or(|fx| fx.mask.is_none() && fx.keys.is_empty()),
                "Клип {id} яркостной маски не поддерживает локальную маску или ключи положения/прозрачности"
            );
            ensure!(
                self.transform_fx.get(&id).is_none_or(|fx| fx.keys.iter().all(|key| {
                    key.scale == 1.0 && key.rotation_deg == 0.0 && key.crop.is_identity()
                })),
                "Клип {id} яркостной маски не поддерживает масштабирование, поворот или обрезку эффекта"
            );
            ensure!(
                self.motion_binding(id)
                    .is_none_or(|binding| !binding.is_active()),
                "Клип {id} яркостной маски не поддерживает активное Motion DNA"
            );
            Ok((item, index))
        };
        let (target, target_lane) = find_layer(matte.target_id, "Цель")?;
        let (donor, donor_lane) = find_layer(matte.donor_id, "Донор")?;
        ensure!(
            donor_lane == target_lane + 1,
            "Донор яркостной маски должен быть на соседней видеодорожке прямо над целью"
        );
        ensure!(
            target.start_ms == donor.start_ms && target.duration_ms() == donor.duration_ms(),
            "Для яркостной маски цель и донор должны иметь одинаковые начало и длительность на таймлайне"
        );
        ensure!(
            self.color_grade(donor.id).is_identity(),
            "Донор яркостной маски не поддерживает цветокоррекцию"
        );
        Ok(())
    }

    /// Attach/change/reset as one operation; both former and new role
    /// lanes retain their existing edit protection. Reset changes only the
    /// link; the original donor and target parameters are retained.
    pub fn set_track_matte(&mut self, next: Option<TrackMatte>) -> Result<()> {
        if let Some(matte) = &next {
            self.validate_track_matte(matte)?;
        }
        if self.track_matte == next {
            return Ok(());
        }
        let mut candidate = self.clone();
        candidate.track_matte = next;
        authorize_edit(self, &candidate)?;
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }

    /// The authored mask on the keyed layer, even if that lane is hidden.
    /// This is a raw lookup, not eligibility; validate the selected target
    /// before use. It does not inspect other overlays or open media.
    pub fn pip_chroma_rectangle(&self) -> Option<Mask> {
        self.overlay_mask(self.pip_chroma?.clip_id)
    }

    fn overlay_mask(&self, clip_id: u64) -> Option<Mask> {
        self.visual_fx.get(&clip_id).and_then(|fx| fx.mask)
    }

    /// Pure authoring/render shape shared with source verification. No
    /// source is opened here and a later edit lock does not prevent render.
    pub fn validate_pip_chroma_target(&self, clip_id: u64) -> Result<&Overlay> {
        ensure!(
            self.native_v1.is_none() && matches!(self.base.fps, 24 | 60 | 120),
            "Цветовой ключ SDR требует обычный проект на сетке 24, 60 или 120 кадров/с без Native V1"
        );
        ensure!(
            self.track_matte.is_none(),
            "Цветовой ключ SDR пока несовместим с яркостной маской дорожек"
        );
        let target = self
            .overlays
            .iter()
            .find(|item| item.id == clip_id)
            .context("Выберите существующий видеоклип V2+ для цветового ключа SDR")?;
        ensure!(
            clip_id != 0 && self.ids().filter(|&id| id == clip_id).count() == 1,
            "Цветовой ключ SDR требует уникальный ID видеоклипа V2+"
        );
        validate_overlay(target)?;
        self.require_track(TrackKind::Video, self.overlay_track(clip_id))?;
        ensure!(
            target.opacity > 0.0,
            "Цветовой ключ SDR требует клип V2+ с непрозрачностью больше нуля"
        );
        ensure!(
            self.visual_fx.get(&clip_id).is_none_or(|fx| fx.keys.is_empty())
                && self.transform_fx.get(&clip_id).is_none_or(|fx| fx.keys.is_empty())
                && self.color_grade(clip_id).is_identity()
                && !self.motion_bindings.contains_key(&clip_id),
            "Цветовой ключ SDR требует статичный PiP без ключевых кадров, трансформаций, цветокоррекции и Motion DNA"
        );
        let fps = u128::from(self.base.fps);
        ensure!(
            target.duration_ms() <= MAX_PIP_CHROMA_CLIP_MS
                && [target.in_ms, target.out_ms, target.start_ms].into_iter()
                    .all(|ms| u128::from(ms) * fps % 1000 == 0),
            "Цветовой ключ SDR требует обрезку до 12 с; начало, конец и позиция должны точно совпадать с кадровой сеткой"
        );
        if let Some(mask) = self.overlay_mask(clip_id) {
            ensure!(
                mask.shape == MaskShape::Rectangle && !mask.invert,
                "С цветовым ключом SDR доступна только статичная прямоугольная маска без инверсии"
            );
            mask.validate()?;
            crate::compose::validate_pip_chroma_rectangle_fit(
                target,
                self.base.width,
                self.base.height,
                self.base.fps,
            )?;
        }
        Ok(target)
    }

    pub fn set_pip_chroma(&mut self, next: Option<PipChromaKey>) -> Result<()> {
        if self.pip_chroma == next {
            return Ok(());
        }
        if let Some(old) = self.pip_chroma {
            self.require_editable_lane(Lane::Video(self.overlay_track(old.clip_id)))?;
            ensure!(
                next.is_none_or(|key| key.clip_id == old.clip_id),
                "Сначала сбросьте цветовой ключ SDR другого слоя"
            );
        }
        if let Some(key) = next {
            key.validate()?;
            self.validate_pip_chroma_target(key.clip_id)?;
            let track = self.overlay_track(key.clip_id);
            self.require_editable_lane(Lane::Video(track))?;
            ensure!(
                self.is_track_enabled(TrackKind::Video, track),
                "Включите дорожку V2+ перед настройкой цветового ключа SDR"
            );
        }
        self.pip_chroma = next;
        Ok(())
    }

    pub(crate) fn authorize_pip_chroma_edit(&self, after: &Timeline) -> Result<()> {
        let old = self.pip_chroma;
        let new = after.pip_chroma;
        if old.is_none() && new.is_none() {
            return Ok(());
        }
        let id = old.or(new).expect("at least one stored key").clip_id;
        ensure!(
            new.is_none_or(|key| key.clip_id == id),
            "Сначала сбросьте цветовой ключ SDR другого слоя"
        );
        let before_target = self
            .overlays
            .iter()
            .find(|clip| clip.id == id)
            .context("Не найден исходный слой цветового ключа SDR")?;
        let Some(after_target) = after.overlays.iter().find(|clip| clip.id == id) else {
            // Studio authorizes before and after normal orphan cleanup.
            // Do not let a deletion and ID reuse authorize a retarget.
            ensure!(
                old.is_some()
                    && (old == new || new.is_none())
                    && !after.ids().any(|other| other == id),
                "Нельзя перепривязать цветовой ключ SDR удалённого слоя"
            );
            return self.require_editable_lane(Lane::Video(self.overlay_track(id)));
        };
        ensure!(
            before_target.media == after_target.media
                && before_target.media.path.as_os_str() == after_target.media.path.as_os_str(),
            "Сначала сбросьте цветовой ключ SDR перед заменой исходника"
        );
        if old != new {
            self.require_editable_lane(Lane::Video(self.overlay_track(id)))?;
            self.require_editable_lane(Lane::Video(after.overlay_track(id)))?;
            ensure!(
                before_target == after_target && self.overlay_track(id) == after.overlay_track(id),
                "Настраивайте или сбрасывайте цветовой ключ отдельно от изменений его слоя"
            );
            ensure!(
                self.overlay_mask(id) == after.overlay_mask(id),
                "Настраивайте или сбрасывайте цветовой ключ отдельно от прямоугольной маски"
            );
            ensure!(
                new.is_none() || after.is_track_enabled(TrackKind::Video, after.overlay_track(id)),
                "Включите дорожку V2+ перед настройкой цветового ключа SDR"
            );
        }
        if let Some(key) = new {
            key.validate()?;
            after.validate_pip_chroma_target(id)?;
        }
        Ok(())
    }

    pub fn motion_binding(&self, id: u64) -> Option<&MotionBinding> {
        self.motion_bindings.get(&id)
    }

    /// Whether this target is authored to use elapsed source time.
    pub fn motion_source_paced(&self, id: u64) -> bool {
        self.motion_source_paced.contains(&id)
    }

    /// Set legacy length-fitted motion without altering other overlay effects.
    /// A zero-strength binding is kept for editing.
    pub fn set_motion_binding(&mut self, id: u64, binding: Option<MotionBinding>) -> Result<()> {
        self.set_motion_binding_with_pacing(id, binding, false)
    }

    /// Atomically edit the V2+ binding and its target-only pacing policy.
    pub fn set_motion_binding_with_pacing(
        &mut self,
        id: u64,
        binding: Option<MotionBinding>,
        source_paced: bool,
    ) -> Result<()> {
        ensure!(
            self.overlays.iter().any(|overlay| overlay.id == id),
            "Motion DNA target {id} must be an existing V2+ overlay"
        );
        if source_paced {
            ensure!(
                id != 0
                    && binding
                        .as_ref()
                        .is_some_and(|b| b.profile.source_clock().is_some()),
                "Для темпа образца Motion DNA нужна привязка .kmotion v3 с исходными PTS"
            );
        }
        if self.motion_bindings.get(&id) == binding.as_ref()
            && self.motion_source_paced(id) == source_paced
        {
            return Ok(());
        }
        self.require_editable_lane(Lane::Video(self.overlay_track(id)))?;
        if let Some(binding) = binding {
            ensure!(
                self.pip_chroma.is_none_or(|key| key.clip_id != id),
                "Сначала сбросьте цветовой ключ SDR, чтобы добавить Motion DNA к этому слою"
            );
            binding
                .validate()
                .with_context(|| format!("Invalid Motion DNA on overlay {id}"))?;
            ensure!(
                !binding.is_active() || self.track_matte.is_none_or(|matte| !matte.participants().contains(&id)),
                "Сначала сбросьте яркостную маску, чтобы применить активное Motion DNA к клипу {id}"
            );
            ensure!(
                binding.profile.has_measurement(),
                "The Motion DNA profile needs at least one measured point"
            );
            ensure!(
                self.motion_bindings.contains_key(&id)
                    || self.motion_bindings.len() < MAX_MOTION_BINDINGS,
                "At most {MAX_MOTION_BINDINGS} overlays can have a Motion DNA binding"
            );
            self.motion_bindings.insert(id, binding);
        } else {
            self.motion_bindings.remove(&id);
        }
        if source_paced {
            self.motion_source_paced.insert(id);
        } else {
            self.motion_source_paced.remove(&id);
        }
        Ok(())
    }

    /// After clip removal/editing, drop references to deleted items and let
    /// overlay effects normalize their clip-local keyframes to the new duration.
    /// A Freeze sample invalidated by trimming is retained for validation to
    /// report; it must never be silently changed to a different source frame.
    pub fn repair_tracks_fx(&mut self) {
        let primary_editable = self.native_v1.is_none() && !self.track_locks.v1_edit;
        if primary_editable {
            self.repair_speed_curves();
        }
        self.repair_title_styles();
        let overlay_durations: HashMap<_, _> = self
            .overlays
            .iter()
            .map(|overlay| (overlay.id, overlay.duration_ms()))
            .collect();
        let protected_overlays: HashSet<_> = self
            .overlays
            .iter()
            .filter(|overlay| {
                self.track_locks
                    .is_edit_locked(Lane::Video(self.overlay_track(overlay.id)))
            })
            .map(|overlay| overlay.id)
            .collect();
        let video_ids: HashSet<_> = self.video_tracks.iter().map(|track| track.id).collect();
        self.overlay_tracks
            .retain(|id, track| overlay_durations.contains_key(id) && video_ids.contains(track));
        self.visual_fx.retain(|id, fx| {
            if protected_overlays.contains(id) {
                return true;
            }
            if let Some(duration) = overlay_durations.get(id) {
                fx.normalize(*duration);
                true
            } else {
                false
            }
        });
        self.transform_fx.retain(|id, fx| {
            if protected_overlays.contains(id) {
                return true;
            }
            if let Some(duration) = overlay_durations.get(id) {
                fx.normalize(*duration);
                true
            } else {
                false
            }
        });
        self.motion_bindings
            .retain(|id, _| overlay_durations.contains_key(id));
        self.motion_source_paced
            .retain(|id| overlay_durations.contains_key(id));
        if self
            .pip_chroma
            .is_some_and(|key| !overlay_durations.contains_key(&key.clip_id))
        {
            self.pip_chroma = None;
        }
        if !self.primary_retimes.is_empty()
            || !self.color_grades.is_empty()
            || !self.motion_blurs.is_empty()
            || !self.temporal_strokes.is_empty()
            || !self.temporal_follows.is_empty()
            || !self.temporal_impacts.is_empty()
        {
            let primary_ids: HashSet<_> = self.base.clips.iter().map(|clip| clip.id).collect();
            if primary_editable {
                self.primary_retimes
                    .retain(|id, _| primary_ids.contains(id));
                self.temporal_strokes.retain(|id, strokes| {
                    // An unsupported raw edit must not erase an authored
                    // exact brush or allow it to migrate to a reused clip ID.
                    strokes.iter().any(is_temporal_exact_frame_mode)
                        || (primary_ids.contains(id) && !strokes.is_empty())
                });
                self.temporal_follows.retain(|clip, follows| {
                    let Some(strokes) = self.temporal_strokes.get(clip) else {
                        return false;
                    };
                    follows.retain(|id, _| strokes.iter().any(|stroke| stroke.id == *id));
                    !follows.is_empty()
                });
                let strokes = &self.temporal_strokes;
                self.temporal_impacts.retain(|clip, links| {
                    let Some(owned) = strokes.get(clip) else {
                        return false;
                    };
                    links.retain(|id, _| owned.iter().any(|stroke| stroke.id == *id));
                    !links.is_empty()
                });
                self.motion_blurs.retain(|id, settings| {
                    primary_ids.contains(id)
                        && (settings.is_active() || settings.validate().is_err())
                });
            }
            self.color_grades
                .retain(|id, _| primary_ids.contains(id) || overlay_durations.contains_key(id));
        }
    }

    pub fn add_caption(&mut self, data: CaptionText) -> Result<u64> {
        ensure!(
            self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        ensure!(
            self.captions.len() < MAX_CAPTION_CUES,
            "At most {MAX_CAPTION_CUES} caption cues are supported"
        );
        data.validate()?;
        let id = self.fresh_id()?;
        self.captions.push(data.into_cue(id));
        self.sort_captions();
        Ok(id)
    }

    pub fn update_caption(&mut self, id: u64, data: CaptionText) -> Result<()> {
        let index = self.caption_index(id)?;
        data.validate()?;
        self.with_a1_dsp_program_guard(|next| {
            next.captions[index] = data.into_cue(id);
            next.sort_captions();
            Ok(())
        })
    }

    pub fn remove_caption(&mut self, id: u64) -> Result<()> {
        let index = self.caption_index(id)?;
        self.with_a1_dsp_program_guard(|next| {
            next.captions.remove(index);
            Ok(())
        })
    }

    /// SRT/import replaces the caption track only after every cue and all new
    /// IDs can be validated. Equal start times retain their original order.
    pub fn replace_captions(&mut self, data: Vec<CaptionText>) -> Result<()> {
        ensure!(
            data.is_empty() || self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            data.is_empty() || self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        self.with_a1_dsp_program_guard(|next| next.replace_captions_model(data))
    }

    fn with_a1_dsp_program_guard<T>(
        &mut self,
        edit: impl FnOnce(&mut Timeline) -> Result<T>,
    ) -> Result<T> {
        // Caption removal can shorten actual Program by a whole frame and
        // truncate an A1 range even when the audio item itself didn't move.
        if self.a1_bell_eq.is_some() || self.a1_compressor.is_some() {
            self.with_validated_edit(edit)
        } else {
            edit(self)
        }
    }

    fn replace_captions_model(&mut self, data: Vec<CaptionText>) -> Result<()> {
        ensure!(
            data.len() <= MAX_CAPTION_CUES,
            "At most {MAX_CAPTION_CUES} caption cues are supported"
        );
        for (index, cue) in data.iter().enumerate() {
            cue.validate()
                .with_context(|| format!("Invalid caption cue {}", index + 1))?;
        }
        if data.is_empty() {
            self.captions.clear();
            return Ok(());
        }
        let first = self.fresh_id()?;
        first
            .checked_add((data.len() - 1) as u64)
            .context("No more timeline item IDs are available for this caption import")?;
        self.captions = data
            .into_iter()
            .enumerate()
            .map(|(index, cue)| cue.into_cue(first + index as u64))
            .collect();
        self.sort_captions();
        Ok(())
    }

    fn caption_index(&self, id: u64) -> Result<usize> {
        self.captions
            .iter()
            .position(|cue| cue.id == id)
            .with_context(|| format!("Caption cue {id} does not exist"))
    }

    fn sort_captions(&mut self) {
        self.captions.sort_by_key(|cue| cue.start_ms);
    }

    pub fn title_style(&self, id: u64) -> TitleStyle {
        self.title_styles.get(&id).copied().unwrap_or_default()
    }

    pub fn set_title_style(&mut self, id: u64, style: TitleStyle) -> Result<()> {
        ensure!(
            self.titles.iter().any(|title| title.id == id),
            "Title {id} does not exist"
        );
        if style == TitleStyle::default() {
            self.title_styles.remove(&id);
        } else {
            self.title_styles.insert(id, style);
        }
        Ok(())
    }

    fn repair_title_styles(&mut self) {
        if !self.title_styles.is_empty() {
            let ids: HashSet<_> = self.titles.iter().map(|title| title.id).collect();
            self.title_styles
                .retain(|id, style| ids.contains(id) && *style != TitleStyle::default());
        }
    }

    pub fn motion_blur(&self, id: u64) -> Option<&MotionBlur> {
        self.motion_blurs
            .get(&id)
            .filter(|settings| settings.is_active())
    }

    /// Set Motion Blur on V1 only. A disabled setting is equivalent to None.
    /// Invalid settings are never applied; legacy Motion Trail is untouched.
    pub fn set_motion_blur(&mut self, id: u64, settings: Option<MotionBlur>) -> Result<()> {
        self.with_sync_guard(|next| next.set_motion_blur_model(id, settings))
    }

    fn set_motion_blur_model(&mut self, id: u64, settings: Option<MotionBlur>) -> Result<()> {
        self.require_legacy_v1()?;
        self.primary_index(id)?;
        if let Some(settings) = settings {
            settings.validate()?;
            if settings.is_active() {
                self.motion_blurs.insert(id, settings);
                return Ok(());
            }
        }
        self.motion_blurs.remove(&id);
        Ok(())
    }

    pub fn primary_retime(&self, id: u64) -> Retime {
        self.primary_retimes.get(&id).copied().unwrap_or_default()
    }

    pub fn speed_curve(&self, id: u64) -> Option<&SpeedCurve> {
        self.speed_curves.get(&id)
    }

    /// Set a forward speed curve and replace any constant speed, Reverse, or
    /// Freeze on this V1 clip. A unity curve becomes Forward 1.0; None clears
    /// only the curve. Invalid edits leave both motion modes unchanged.
    pub fn set_speed_curve(&mut self, id: u64, curve: Option<SpeedCurve>) -> Result<()> {
        self.with_sync_guard(|next| next.set_speed_curve_model(id, curve))
    }

    fn set_speed_curve_model(&mut self, id: u64, curve: Option<SpeedCurve>) -> Result<()> {
        self.require_legacy_v1()?;
        let index = self.primary_index(id)?;
        let applies_curve = curve.is_some();
        if let Some(curve) = &curve {
            curve.validate(self.base.clips[index].duration_ms())?;
        }
        let curve = curve.filter(|curve| !curve.is_identity());
        if self.speed_curves.get(&id) == curve.as_ref()
            && (!applies_curve || !self.primary_retimes.contains_key(&id))
        {
            return Ok(());
        }
        let old_curve = self.speed_curves.remove(&id);
        let old_retime = if applies_curve {
            self.primary_retimes.remove(&id)
        } else {
            None
        };
        if let Some(curve) = curve {
            self.speed_curves.insert(id, curve);
        }
        let transitions = self.effective_transitions();
        if let Err(error) = self.validate_primary(&self.v1_gaps, &transitions) {
            self.speed_curves.remove(&id);
            if let Some(curve) = old_curve {
                self.speed_curves.insert(id, curve);
            }
            if let Some(retime) = old_retime {
                self.primary_retimes.insert(id, retime);
            }
            return Err(error);
        }
        self.transitions = transitions;
        self.repair_transition_payloads();
        Ok(())
    }

    fn primary_clip_duration(&self, clip: &Clip) -> u64 {
        let source_duration = clip.duration_ms();
        if let Some(curve) = self.speed_curve(clip.id) {
            curve.duration_ms(source_duration)
        } else {
            self.primary_retime(clip.id).duration_ms(source_duration)
        }
    }

    fn repair_speed_curves(&mut self) {
        if self.speed_curves.is_empty() {
            return;
        }
        let durations: HashMap<_, _> = self
            .base
            .clips
            .iter()
            .map(|clip| (clip.id, clip.duration_ms()))
            .collect();
        self.speed_curves.retain(|id, curve| {
            let Some(&duration) = durations.get(id) else {
                return false;
            };
            // If the trim ends before every knot, the retained source was
            // already played at the first key's held speed. Preserve that
            // behavior by anchoring it at zero rather than silently using 1x.
            let head = curve
                .keys
                .iter()
                .rev()
                .min_by_key(|key| key.source_ms)
                .cloned();
            curve.normalize(duration);
            if curve.keys.is_empty() {
                if let Some(mut head) = head {
                    head.source_ms = 0;
                    curve.keys.push(head);
                }
            }
            !curve.is_identity()
        });
    }

    pub fn primary_duration_ms(&self, id: u64) -> Option<u64> {
        let clip = self.base.clips.get(self.primary_index(id).ok()?)?;
        Some(self.primary_clip_duration(clip))
    }

    /// Retiming changes the duration of this V1 clip and ripples following
    /// V1 clips. Other lanes and stored V1 gap lengths stay anchored.
    /// Adjacent transitions keep only the overlap their new handles can hold.
    /// Even explicitly setting Forward 1.0 clears any curve.
    pub fn set_primary_retime(&mut self, id: u64, retime: Retime) -> Result<()> {
        self.with_sync_guard(|next| next.set_primary_retime_model(id, retime))
    }

    fn set_primary_retime_model(&mut self, id: u64, retime: Retime) -> Result<()> {
        self.require_legacy_v1()?;
        let index = self.primary_index(id)?;
        let clip = &self.base.clips[index];
        retime.validate(clip.in_ms, clip.out_ms)?;
        let new = (!retime.is_identity()).then_some(retime);
        let previous = self.primary_retimes.get(&id).copied();
        if new == previous && !self.speed_curves.contains_key(&id) {
            return Ok(());
        }
        let old_curve = self.speed_curves.remove(&id);
        if let Some(value) = new {
            self.primary_retimes.insert(id, value);
        } else {
            self.primary_retimes.remove(&id);
        }
        let transitions = self.effective_transitions();
        if let Err(error) = self.validate_primary(&self.v1_gaps, &transitions) {
            if let Some(value) = previous {
                self.primary_retimes.insert(id, value);
            } else {
                self.primary_retimes.remove(&id);
            }
            if let Some(curve) = old_curve {
                self.speed_curves.insert(id, curve);
            }
            return Err(error);
        }
        self.transitions = transitions;
        self.repair_transition_payloads();
        Ok(())
    }

    /// Absolute source milliseconds for the selected V1 clip at a global
    /// timeline position. During a transition either overlapping clip can
    /// be selected by ID.
    pub fn primary_source_ms(&self, id: u64, timeline_ms: u64) -> Option<u64> {
        let index = self.primary_index(id).ok()?;
        let span = self.video_spans().get(index).copied()?;
        if !(span.start_ms..span.end_ms).contains(&timeline_ms) {
            return None;
        }
        let clip = &self.base.clips[index];
        let offset = timeline_ms - span.start_ms;
        if let Some(curve) = self.speed_curve(id) {
            let duration = clip.duration_ms();
            if curve.is_identity() {
                return (offset < duration).then(|| clip.in_ms + offset);
            }
            let plan = curve.plan(duration).ok()?;
            if offset >= plan.duration_ms() {
                return None;
            }
            let source_offset =
                (plan.source_at(offset as f64).floor() as u64).min(duration.checked_sub(1)?);
            return clip.in_ms.checked_add(source_offset);
        }
        self.primary_retime(id)
            .source_ms(clip.in_ms, clip.out_ms, offset)
    }

    /// The bound target's exact Native V1 source and Programme coordinates.
    /// No ordinal is inferred from the saved millisecond compatibility shadow.
    /// That shadow is still verified so a corrupt Native timeline cannot
    /// silently fall back to the ordinary path.
    pub fn sdr_lut_native_span(&self, clip_id: u64) -> Result<Option<NativeSpan>> {
        let Some(native) = &self.native_v1 else {
            return Ok(None);
        };
        native
            .validate_against(self)
            .context("Некорректная кадровая сетка Native V1 для SDR LUT")?;
        let span = native
            .spans()?
            .into_iter()
            .find(|span| span.id == clip_id)
            .with_context(|| format!("Клип Native V1 #{clip_id} для SDR LUT не найден"))?;
        Ok(Some(span))
    }

    /// Authored compatibility only. This never opens media or infers its
    /// color, stream, frame clock, geometry, or available decoded frames.
    pub fn validate_sdr_lut_target(&self, clip_id: u64) -> Result<()> {
        ensure!(
            self.track_matte.is_none(),
            "Сначала сбросьте яркостную маску: вместе с SDR LUT она пока не поддерживается"
        );
        let fps = self.base.fps;
        ensure!(
            matches!(fps, 24 | 60 | 120),
            "Для SDR LUT нужны 24, 60 или 120 FPS"
        );
        let index = self.primary_index(clip_id)?;
        let clip = &self.base.clips[index];
        if let Some(span) = self.sdr_lut_native_span(clip_id)? {
            let source_count = span.source_out - span.source_in;
            let program_count = span.end - span.start;
            let limit = u64::from(fps) * (MAX_SDR_LUT_CLIP_MS / 1000);
            ensure!(
                (1..=limit).contains(&source_count) && source_count == program_count,
                "Для SDR LUT в Native V1 нужен интервал от 1 до {limit} точных кадров (12 секунд)"
            );
        } else {
            let exact = |ms| u128::from(ms) * u128::from(fps) % 1000 == 0;
            ensure!(
                clip.in_ms < clip.out_ms
                    && clip.out_ms <= clip.media.duration_ms
                    && clip.duration_ms() <= MAX_SDR_LUT_CLIP_MS
                    && exact(clip.in_ms) && exact(clip.out_ms),
                "SDR LUT требует точных границ исходника на кадровой сетке и клип V1 длиной до 12 секунд"
            );
        }
        ensure!(
            self.primary_retime(clip_id).is_identity() && self.speed_curve(clip_id).is_none(),
            "SDR LUT поддерживает только прямое воспроизведение клипа V1 на скорости 1× без кривой"
        );
        ensure!(
            !self.color_grades.contains_key(&clip_id)
                && self.motion_blur(clip_id).is_none()
                && clip.blur_frames == 0
                && self.temporal_strokes_for(clip_id).is_empty(),
            "Снимите цветокоррекцию, Motion Blur, Motion Trail и Temporal Brush с клипа SDR LUT"
        );
        let predecessor = index.checked_sub(1).map(|i| self.base.clips[i].id);
        ensure!(
            !self
                .transitions
                .iter()
                .any(|edge| { edge.after_id == clip_id || Some(edge.after_id) == predecessor }),
            "Снимите переходы с обоих краёв клипа с SDR LUT"
        );
        Ok(())
    }

    /// Install, replace or clear one owned assignment transactionally.
    /// A valid identical assignment is a no-op even when V1 is locked.
    pub fn set_v1_sdr_lut(&mut self, next: Option<SdrLutApplication>) -> Result<()> {
        if let Some(application) = &next {
            application.validate()?;
            self.validate_sdr_lut_target(application.clip_id)?;
        }
        if self.v1_sdr_lut == next {
            return Ok(());
        }
        self.require_editable_lane(Lane::V1)?;
        let mut candidate = self.clone();
        candidate.v1_sdr_lut = next;
        candidate.validate()?;
        authorize_edit(self, &candidate)?;
        *self = candidate;
        Ok(())
    }

    pub fn color_grade(&self, id: u64) -> ColorGrade {
        self.color_grades.get(&id).copied().unwrap_or_default()
    }

    pub fn set_color_grade(&mut self, id: u64, grade: ColorGrade) -> Result<()> {
        ensure!(
            self.base.clips.iter().any(|clip| clip.id == id)
                || self.overlays.iter().any(|clip| clip.id == id),
            "Color grading is available only for video clips and overlays; item {id} is not one"
        );
        grade.validate()?;
        ensure!(
            grade.is_identity() || self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            grade.is_identity() || self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        ensure!(
            grade.is_identity() || self.pip_chroma.is_none_or(|key| key.clip_id != id),
            "Сначала сбросьте цветовой ключ SDR, чтобы применить цветокоррекцию к этому слою"
        );
        ensure!(
            grade.is_identity() || self.track_matte.is_none_or(|matte| matte.donor_id != id),
            "Сначала сбросьте яркостную маску, чтобы применить цветокоррекцию к донору"
        );
        ensure!(
            grade.is_identity() || self.v1_sdr_lut.as_ref().is_none_or(|lut| lut.clip_id != id),
            "Сначала снимите SDR LUT с этого клипа V1"
        );
        ensure!(
            grade.is_identity() || !self.temporal_reverse_on(id),
            "Сначала удалите мазок Temporal Reverse с этого клипа V1"
        );
        ensure!(
            grade.is_identity() || !self.hfr_pitch_audio_on(id),
            "{HFR_PITCH_AUDIO_CLEAR_FIRST}"
        );
        ensure!(
            grade.is_identity()
                || self
                    .source_relink_pin
                    .as_ref()
                    .is_none_or(|pin| pin.clip_id != id),
            "{SOURCE_RELINK_CLEAR_FIRST}"
        );
        ensure!(
            grade.is_identity()
                || self
                    .source_relink_group_pin
                    .as_ref()
                    .is_none_or(|pin| !pin.clip_ids.contains(&id)),
            "{SOURCE_RELINK_GROUP_CLEAR_FIRST}"
        );
        if let Some(name) = self.temporal_guarded_mode_name(id) {
            ensure!(
                grade.is_identity(),
                "Сначала удалите мазок {name} с этого клипа V1"
            );
        }
        let requested = (!grade.is_identity()).then_some(&grade);
        if self.color_grades.get(&id) == requested {
            return Ok(());
        }
        let lane = if self.base.clips.iter().any(|clip| clip.id == id) {
            Lane::V1
        } else {
            Lane::Video(self.overlay_track(id))
        };
        self.require_editable_lane(lane)?;
        if grade.is_identity() {
            self.color_grades.remove(&id);
        } else {
            self.color_grades.insert(id, grade);
        }
        Ok(())
    }

    /// Snap the beginning or end of a dragged item. All item edges remain
    /// available, even in muted/hidden lanes. Ties choose the earlier start.
    pub fn snap_start(
        &self,
        desired_ms: u64,
        duration_ms: u64,
        exclude: Option<u64>,
        playhead_ms: u64,
        tolerance_ms: u64,
    ) -> u64 {
        let latest_start = u64::MAX - duration_ms;
        let desired_ms = desired_ms.min(latest_start);
        let mut best: Option<(u64, u64)> = None;
        let mut consider = |edge: u64| {
            for start in [Some(edge), edge.checked_sub(duration_ms)]
                .into_iter()
                .flatten()
            {
                let distance = desired_ms.abs_diff(start);
                if start <= latest_start && distance <= tolerance_ms {
                    let candidate = (distance, start);
                    if best.is_none_or(|current| candidate < current) {
                        best = Some(candidate);
                    }
                }
            }
        };
        consider(0);
        consider(playhead_ms);
        for beat in self.active_beat_times_ms() {
            consider(beat);
        }
        for span in self.video_spans() {
            if Some(self.base.clips[span.index].id) != exclude {
                consider(span.start_ms);
                consider(span.end_ms);
            }
        }
        for clip in &self.overlays {
            if Some(clip.id) != exclude {
                consider(clip.start_ms);
                consider(clip.end_ms());
            }
        }
        for clip in &self.audio {
            if Some(clip.id) != exclude {
                consider(clip.start_ms);
                consider(clip.end_ms());
            }
        }
        for clip in &self.scene_clips {
            if Some(clip.id) != exclude {
                consider(clip.start_ms);
                consider(clip.end_ms());
            }
        }
        for title in &self.titles {
            if Some(title.id) != exclude {
                consider(title.start_ms);
                consider(title.end_ms);
            }
        }
        for cue in &self.captions {
            if Some(cue.id) != exclude {
                consider(cue.start_ms);
                consider(cue.end_ms);
            }
        }
        best.map_or(desired_ms, |(_, start)| start)
    }

    /// The blank interval immediately before this V1 clip (zero if absent).
    pub fn gap_before(&self, id: u64) -> u64 {
        self.v1_gaps.get(&id).copied().unwrap_or(0)
    }

    /// Set blank time before a clip and ripple the following V1 sequence.
    /// Independent overlays, audio and titles stay at the same time.
    pub fn set_gap_before(&mut self, id: u64, ms: u64) -> Result<()> {
        self.with_sync_guard(|next| next.set_gap_before_model(id, ms))
    }

    fn set_gap_before_model(&mut self, id: u64, ms: u64) -> Result<()> {
        self.require_legacy_v1()?;
        self.primary_index(id)?;
        if self.gap_before(id) == ms {
            return Ok(());
        }
        let mut candidate = self.v1_gaps.clone();
        put_gap(&mut candidate, id, ms);
        self.validate_primary(&candidate, &self.transitions)?;
        self.v1_gaps = candidate;
        Ok(())
    }

    /// Slide a V1 clip into adjacent free space without rippling any other
    /// clip. A transition at either edge must be removed before sliding.
    pub fn move_primary(&mut self, id: u64, new_start_ms: u64) -> Result<()> {
        self.with_sync_guard(|next| next.move_primary_model(id, new_start_ms))
    }

    fn move_primary_model(&mut self, id: u64, new_start_ms: u64) -> Result<()> {
        self.require_legacy_v1()?;
        let index = self.primary_index(id)?;
        let spans = self.video_spans();
        let current_start = spans[index].start_ms;
        if current_start == new_start_ms {
            return Ok(());
        }

        let left_index = index.checked_sub(1);
        let left_id = left_index.map(|i| self.base.clips[i].id);
        ensure!(
            !self
                .transitions
                .iter()
                .any(|t| t.after_id == id || Some(t.after_id) == left_id),
            "Remove the adjacent transition before moving this V1 clip"
        );
        let prev_end = left_index.map_or(0, |i| spans[i].end_ms);
        let before = new_start_ms
            .checked_sub(prev_end)
            .context("This position would overlap the preceding V1 clip")?;
        let new_end = new_start_ms
            .checked_add(self.primary_clip_duration(&self.base.clips[index]))
            .context("V1 clip end exceeds u64 milliseconds")?;

        let mut candidate = self.v1_gaps.clone();
        put_gap(&mut candidate, id, before);
        if let Some(next) = spans.get(index + 1) {
            let after = next
                .start_ms
                .checked_sub(new_end)
                .context("This position would overlap the following V1 clip")?;
            put_gap(&mut candidate, self.base.clips[index + 1].id, after);
        }
        self.validate_primary(&candidate, &self.transitions)?;
        self.v1_gaps = candidate;
        Ok(())
    }

    fn require_legacy_v1(&self) -> Result<()> {
        self.require_editable_lane(Lane::V1)?;
        ensure!(
            self.native_v1.is_none(),
            "Для V1 с нативной кадровой сеткой используйте нативный точный монтаж; эта правка V1 недоступна"
        );
        Ok(())
    }

    fn primary_index(&self, id: u64) -> Result<usize> {
        self.base
            .clips
            .iter()
            .position(|clip| clip.id == id)
            .with_context(|| format!("V1 clip {id} does not exist"))
    }

    /// Half-open media spans in output time. Blank intervals are implicit.
    /// Adjacent spans overlap only at active transition seams.
    /// Call validate() before rendering; this method remains safe during interactive edits.
    pub fn video_spans(&self) -> Vec<VideoSpan> {
        self.video_spans_for(&self.v1_gaps, &self.effective_transitions())
    }

    fn video_spans_for(
        &self,
        gaps: &BTreeMap<u64, u64>,
        transitions: &[Transition],
    ) -> Vec<VideoSpan> {
        let overlaps: HashMap<_, _> = transitions
            .iter()
            .map(|t| (t.after_id, t.duration_ms))
            .collect();
        let mut next_origin_ms = 0_u64;
        self.base
            .clips
            .iter()
            .enumerate()
            .map(|(index, clip)| {
                let start_ms =
                    next_origin_ms.saturating_add(gaps.get(&clip.id).copied().unwrap_or(0));
                let end_ms = start_ms.saturating_add(self.primary_clip_duration(clip));
                let span = VideoSpan {
                    index,
                    start_ms,
                    end_ms,
                };
                next_origin_ms =
                    end_ms.saturating_sub(overlaps.get(&clip.id).copied().unwrap_or(0));
                span
            })
            .collect()
    }

    pub fn duration_ms(&self) -> u64 {
        self.primary_duration_checked(&self.v1_gaps, &self.effective_transitions())
            .unwrap_or(u64::MAX)
            .max(self.audio.iter().map(AudioClip::end_ms).max().unwrap_or(0))
            .max(self.overlays.iter().map(Overlay::end_ms).max().unwrap_or(0))
            .max(
                self.scene_clips
                    .iter()
                    .map(SceneClip::end_ms)
                    .max()
                    .unwrap_or(0),
            )
            .max(
                self.titles
                    .iter()
                    .map(|title| title.end_ms)
                    .max()
                    .unwrap_or(0),
            )
            .max(
                self.captions
                    .iter()
                    .map(|cue| cue.end_ms)
                    .max()
                    .unwrap_or(0),
            )
    }

    /// Pure authoring eligibility for one ordinary V1 source. The caller
    /// must still prove the real local file and the exact old path's absence
    /// when performing relink. A saved pin is valid even while V1 is locked.
    pub fn source_relink_target(&self, clip_id: u64) -> Result<&Media> {
        self.require_source_relink_editable()?;
        ensure!(
            self.source_relink_group_pin.is_none(),
            "{SOURCE_RELINK_GROUP_CLEAR_FIRST}"
        );
        ensure!(
            self.source_relink_pin
                .as_ref()
                .is_none_or(|pin| pin.clip_id == clip_id),
            "{SOURCE_RELINK_CLEAR_FIRST}"
        );
        let index = self.source_relink_index(clip_id)?;
        Ok(&self.base.clips[index].media)
    }

    fn require_source_relink_editable(&self) -> Result<()> {
        self.require_editable_lane(Lane::V1)?;
        ensure!(
            self.track_locks.audio_sync.is_empty(),
            "Для работы с отпечатком исходника снимите синхронные блокировки звука"
        );
        Ok(())
    }

    fn source_relink_index(&self, clip_id: u64) -> Result<usize> {
        ensure!(
            matches!(self.base.fps, 24 | 60 | 120),
            "Отпечаток поддерживает проект 24, 60 или 120 кадров/с"
        );
        self.source_relink_shape_index(clip_id)
    }

    fn source_relink_shape_index(&self, clip_id: u64) -> Result<usize> {
        self.require_source_relink_ordinary()?;
        let index = self.primary_index(clip_id)?;
        self.check_source_relink_member(index)?;
        self.check_relink_locator(index, &self.base.clips[index].media.path)?;
        Ok(index)
    }

    fn require_source_relink_ordinary(&self) -> Result<()> {
        ensure!(
            self.native_v1.is_none() && self.hfr_pitch_audio.is_none(),
            "Отпечаток поддерживает только обычный V1 без Native V1 или HFR"
        );
        Ok(())
    }

    fn check_source_relink_member(&self, index: usize) -> Result<()> {
        let clip = &self.base.clips[index];
        let clip_id = clip.id;
        ensure!(
            clip_id != 0 && self.ids().filter(|&id| id == clip_id).count() == 1,
            "Для отпечатка нужен уникальный ID клипа V1"
        );
        ensure!(
            clip.in_ms < clip.out_ms && clip.out_ms <= clip.media.duration_ms,
            "Некорректный видимый диапазон исходника V1"
        );
        ensure!(
            self.primary_retime(clip_id).is_identity()
                && !self.speed_curves.contains_key(&clip_id)
                && self.linked_audio_for_video(clip_id).is_none(),
            "Отпечаток поддерживает обычный клип V1 на скорости 1× без отделённого звука"
        );
        let previous = index.checked_sub(1).map(|n| self.base.clips[n].id);
        ensure!(
            !self
                .transitions
                .iter()
                .any(|edge| edge.after_id == clip_id || Some(edge.after_id) == previous)
                && !self
                    .motion_transitions
                    .values()
                    .any(|motion| motion.a.clip_id == clip_id || motion.b.clip_id == clip_id),
            "Снимите переходы и привязки движения на границах выбранного клипа V1"
        );
        ensure!(
            clip.blur_frames == 0
                && !self.color_grades.contains_key(&clip_id)
                && !self.motion_blurs.contains_key(&clip_id)
                && !self.temporal_strokes.contains_key(&clip_id)
                && !self.temporal_follows.contains_key(&clip_id)
                && !self.temporal_impacts.contains_key(&clip_id)
                && !self.visual_fx.contains_key(&clip_id)
                && !self.transform_fx.contains_key(&clip_id)
                && !self.motion_bindings.contains_key(&clip_id)
                && self
                    .v1_sdr_lut
                    .as_ref()
                    .is_none_or(|lut| lut.clip_id != clip_id),
            "Снимите эффекты с выбранного клипа V1 перед сохранением отпечатка"
        );
        Ok(())
    }

    fn check_relink_locator(&self, selected: usize, locator: &Path) -> Result<()> {
        validate_relink_locator(locator)?;
        for path in self
            .base
            .clips
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != selected)
            .map(|(_, clip)| clip.media.path.as_path())
            .chain(self.audio.iter().map(|clip| clip.path.as_path()))
            .chain(self.overlays.iter().map(|clip| clip.media.path.as_path()))
        {
            validate_relink_locator(path)
                .context("Нельзя однозначно отличить пути других исходников проекта")?;
            ensure!(
                !same_relink_locator(path, locator),
                "Тот же путь исходника уже используется другим клипом или аудиодорожкой"
            );
        }
        Ok(())
    }

    pub fn set_source_relink_pin(&mut self, pin: Option<RelinkPin>) -> Result<()> {
        ensure!(
            pin.is_none() || self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            pin.is_none() || self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        if self.source_relink_pin == pin {
            return Ok(());
        }
        self.require_source_relink_editable()?;
        if let Some(pin) = &pin {
            ensure!(
                self.source_relink_group_pin.is_none(),
                "{SOURCE_RELINK_GROUP_CLEAR_FIRST}"
            );
            ensure!(
                self.source_relink_pin.is_none(),
                "{SOURCE_RELINK_CLEAR_FIRST}"
            );
            pin.validate()?;
            self.validate()?;
            self.source_relink_index(pin.clip_id)?;
        }
        self.source_relink_pin = pin;
        Ok(())
    }

    /// Only change the selected clip's locator. A held byte witness and
    /// confirmed missing original are mandatory at the calling UI boundary.
    pub fn apply_source_relink(
        &mut self,
        clip_id: u64,
        expected_old: &Path,
        proven: &RelinkFingerprint,
        new_path: PathBuf,
    ) -> Result<()> {
        self.require_source_relink_editable()?;
        self.validate()?;
        let pin = self
            .source_relink_pin
            .as_ref()
            .context("У клипа нет сохранённого отпечатка")?;
        ensure!(
            pin.clip_id == clip_id,
            "Отпечаток относится к другому клипу V1"
        );
        proven.validate()?;
        ensure!(
            &pin.fingerprint == proven,
            "Отпечаток выбранного файла не совпадает"
        );
        let index = self.source_relink_index(clip_id)?;
        let old = &self.base.clips[index].media.path;
        ensure!(
            old.as_os_str() == expected_old.as_os_str(),
            "Путь исходника изменился после проверки"
        );
        ensure!(
            !same_relink_locator(old, &new_path),
            "Выберите другой путь того же исходника"
        );
        self.check_relink_locator(index, &new_path)?;
        // No fallible work or other model changes after the single assignment.
        self.base.clips[index].media.path = new_path;
        Ok(())
    }

    pub(crate) fn authorize_source_relink_edit(&self, after: &Timeline) -> Result<()> {
        match (&self.source_relink_pin, &after.source_relink_pin) {
            (None, None) => Ok(()),
            (Some(old), Some(new)) => {
                ensure!(old == new, "{SOURCE_RELINK_CLEAR_FIRST}");
                let before = &self.base.clips[self.primary_index(old.clip_id)?].media;
                let changed = &after.base.clips[after.source_relink_index(new.clip_id)?].media;
                ensure!(
                    before == changed && before.path.as_os_str() == changed.path.as_os_str(),
                    "Путь закреплённого исходника меняется только через поиск того же файла"
                );
                Ok(())
            }
            (_, new) => {
                self.require_source_relink_editable()?;
                if let Some(pin) = new {
                    pin.validate()?;
                    after.source_relink_index(pin.clip_id)?;
                }
                // Pin/Clear is an explicit, isolated metadata operation; it
                // must not smuggle in a new locator or a different clip edit.
                let scope = "Не удалось сверить точное состояние отпечатка исходника";
                timeline_edit_digest(self, scope)?;
                let mut expected = self.clone();
                expected.source_relink_pin = new.clone();
                ensure!(
                    timeline_edit_digest(after, scope)? == timeline_edit_digest(&expected, scope)?,
                    "Сохраняйте или удаляйте отпечаток исходника отдельной правкой"
                );
                Ok(())
            }
        }
    }

    /// Full sorted group for this exact raw locator; one returned path is
    /// hashed by the authorized caller. Never infer members from duration.
    pub fn source_relink_group_targets(&self, anchor_id: u64) -> Result<(PathBuf, Vec<u64>)> {
        self.require_source_relink_editable()?;
        ensure!(
            self.source_relink_pin.is_none(),
            "{SOURCE_RELINK_CLEAR_FIRST}"
        );
        self.require_relink_group_rate()?;
        let (locator, members) = self.source_relink_group_shape(anchor_id)?;
        let ids: Vec<_> = members.into_iter().map(|(id, _)| id).collect();
        ensure!(
            self.source_relink_group_pin
                .as_ref()
                .is_none_or(|pin| pin.clip_ids == ids),
            "Состав закреплённой группы другой; сначала удалите её отпечаток"
        );
        Ok((locator.to_owned(), ids))
    }

    fn require_relink_group_rate(&self) -> Result<()> {
        ensure!(
            matches!(self.base.fps, 24 | 60 | 120),
            "Отпечаток группы поддерживает проект 24, 60 или 120 кадров/с"
        );
        Ok(())
    }

    fn source_relink_group_shape(&self, anchor_id: u64) -> Result<(&Path, Vec<(u64, usize)>)> {
        self.require_source_relink_ordinary()?;
        let anchor = &self.base.clips[self.primary_index(anchor_id)?].media;
        let locator = anchor.path.as_path();
        validate_relink_locator(locator)?;
        let mut members = Vec::new();
        let mut trims = Vec::new();
        for (index, clip) in self.base.clips.iter().enumerate() {
            let path = clip.media.path.as_path();
            if path.as_os_str() == locator.as_os_str() {
                ensure!(
                    members.len() < MAX_RELINK_GROUP_CLIPS,
                    "Для отпечатка доступно до {MAX_RELINK_GROUP_CLIPS} клипов одного исходника"
                );
                ensure!(
                    clip.media == *anchor,
                    "У клипов одного пути расходятся сохранённые свойства исходника"
                );
                self.check_source_relink_member(index)?;
                members.push((clip.id, index));
                trims.push((clip.in_ms, clip.out_ms));
            } else {
                ensure_distinct_relink_group_locator(locator, path)?;
            }
        }
        ensure!(
            members.len() >= 2,
            "Для группового отпечатка нужны как минимум два клипа одного пути после Split"
        );
        // Gaps and a different timeline order are fine. Repeated or
        // overlapping uses of one source interval are not this split mode.
        trims.sort_unstable();
        ensure!(
            trims.windows(2).all(|p| p[0].1 <= p[1].0),
            "Групповой отпечаток требует непересекающиеся отрезки одного исходника после Split"
        );
        for path in self
            .audio
            .iter()
            .map(|clip| clip.path.as_path())
            .chain(self.overlays.iter().map(|clip| clip.media.path.as_path()))
        {
            ensure_distinct_relink_group_locator(locator, path)?;
        }
        members.sort_unstable_by_key(|(id, _)| *id);
        Ok((locator, members))
    }

    fn checked_relink_group(
        &self,
        pin: &RelinkGroupPin,
        authored_clock: bool,
    ) -> Result<(&Path, Vec<(u64, usize)>)> {
        pin.validate()?;
        if authored_clock {
            self.require_relink_group_rate()?;
        }
        let (locator, members) = self.source_relink_group_shape(pin.clip_ids[0])?;
        ensure!(
            members
                .iter()
                .map(|(id, _)| *id)
                .eq(pin.clip_ids.iter().copied()),
            "Состав ссылок группы исходника изменился; сначала удалите отпечаток группы"
        );
        Ok((locator, members))
    }

    pub fn set_source_relink_group_pin(&mut self, pin: Option<RelinkGroupPin>) -> Result<()> {
        ensure!(
            pin.is_none() || self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            pin.is_none() || self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        if self.source_relink_group_pin == pin {
            return Ok(());
        }
        self.require_source_relink_editable()?;
        if let Some(pin) = &pin {
            ensure!(
                self.source_relink_pin.is_none(),
                "{SOURCE_RELINK_CLEAR_FIRST}"
            );
            ensure!(
                self.source_relink_group_pin.is_none(),
                "{SOURCE_RELINK_GROUP_CLEAR_FIRST}"
            );
            self.validate()?;
            self.checked_relink_group(pin, true)?;
        }
        self.source_relink_group_pin = pin;
        Ok(())
    }

    /// One all-or-nothing locator change for the complete reviewed group.
    /// The calling application must hold the exact local byte proof while
    /// it commits this change and must confirm that the original is absent.
    pub fn apply_source_relink_group(
        &mut self,
        expected_old: &Path,
        ids: &[u64],
        proven: &RelinkFingerprint,
        path: PathBuf,
    ) -> Result<()> {
        self.require_source_relink_editable()?;
        let pin = self
            .source_relink_group_pin
            .as_ref()
            .context("У клипов нет сохранённого отпечатка группы")?;
        ensure!(
            ids == pin.clip_ids.as_slice(),
            "Состав группы изменился после проверки"
        );
        proven.validate()?;
        ensure!(
            &pin.fingerprint == proven,
            "Отпечаток выбранного файла не совпадает с группой"
        );
        self.validate()?;
        let (old, members) = self.checked_relink_group(pin, true)?;
        ensure!(
            old.as_os_str() == expected_old.as_os_str(),
            "Путь группы изменился после проверки"
        );
        validate_relink_locator(&path)?;
        ensure!(
            !same_relink_locator(old, &path),
            "Выберите другой путь того же исходника"
        );
        for (index, clip) in self.base.clips.iter().enumerate() {
            if !members.iter().any(|(_, member)| *member == index) {
                ensure_distinct_relink_group_locator(&path, &clip.media.path)?;
            }
        }
        for other in self
            .audio
            .iter()
            .map(|clip| clip.path.as_path())
            .chain(self.overlays.iter().map(|clip| clip.media.path.as_path()))
        {
            ensure_distinct_relink_group_locator(&path, other)?;
        }
        let updates: Vec<_> = members
            .into_iter()
            .map(|(_, i)| (i, path.clone()))
            .collect();
        for (i, replacement) in updates {
            self.base.clips[i].media.path = replacement;
        }
        Ok(())
    }

    pub(crate) fn authorize_source_relink_group_edit(&self, after: &Timeline) -> Result<()> {
        match (
            &self.source_relink_group_pin,
            &after.source_relink_group_pin,
        ) {
            (None, None) => Ok(()),
            (Some(old), Some(new)) => {
                ensure!(old == new, "{SOURCE_RELINK_GROUP_CLEAR_FIRST}");
                let (was_path, was) = self.checked_relink_group(old, true)?;
                let (now_path, now) = after.checked_relink_group(new, true)?;
                ensure!(
                    was_path.as_os_str() == now_path.as_os_str()
                        && was.iter().zip(&now).all(|((_, i), (_, j))| {
                            self.base.clips[*i].media == after.base.clips[*j].media
                        }),
                    "Путь закреплённой группы меняется только через поиск того же файла"
                );
                Ok(())
            }
            (_, new) => {
                self.require_source_relink_editable()?;
                if let Some(pin) = new {
                    ensure!(
                        self.source_relink_pin.is_none(),
                        "{SOURCE_RELINK_CLEAR_FIRST}"
                    );
                    after.checked_relink_group(pin, true)?;
                }
                let scope = "Не удалось сверить точное состояние отпечатка группы";
                timeline_edit_digest(self, scope)?;
                let mut expected = self.clone();
                expected.source_relink_group_pin = new.clone();
                ensure!(
                    timeline_edit_digest(after, scope)? == timeline_edit_digest(&expected, scope)?,
                    "Сохраняйте или удаляйте отпечаток группы отдельной правкой"
                );
                Ok(())
            }
        }
    }

    fn hfr_pitch_audio_on(&self, id: u64) -> bool {
        self.hfr_pitch_audio
            .is_some_and(|binding| binding.clip_id == id)
    }

    /// A model clock, not a media witness. The renderer must independently
    /// verify the decoded original picture and audio against these bounds.
    pub fn hfr_pitch_audio_clock(&self) -> Result<Option<HfrPitchAudioClock>> {
        self.hfr_pitch_audio
            .map(|binding| self.hfr_pitch_audio_clock_for(binding))
            .transpose()
    }

    fn hfr_pitch_audio_clock_for(&self, binding: HfrPitchAudio) -> Result<HfrPitchAudioClock> {
        binding.validate()?;
        ensure!(
            self.base.fps == HFR_PITCH_PROGRAM_FPS && self.native_v1.is_none(),
            "Звук HFR требует обычный V1 на проектной сетке 60 кадров/с"
        );
        ensure!(
            self.transitions.is_empty() && self.track_matte.is_none(),
            "Звук HFR пока не поддерживает переходы V1 или яркостную маску"
        );
        let clip = self
            .base
            .clips
            .first()
            .filter(|clip| clip.id == binding.clip_id)
            .context("Звук HFR разрешён только на первом клипе V1")?;
        ensure!(
            self.ids().filter(|&id| id == binding.clip_id).count() == 1,
            "ID клипа звука HFR должен быть уникальным во всём проекте"
        );
        validate_media_path(&clip.media.path)?;
        ensure!(
            clip.media.has_audio
                && clip.volume.is_finite()
                && (0.0..=2.0).contains(&clip.volume)
                && clip.volume > 0.0,
            "Для звука HFR нужен исходник со звуком и положительная громкость клипа V1"
        );
        let source_ms = clip.media.duration_ms;
        ensure!(
            source_ms > 0 && source_ms % 1_000 == 0 && clip.in_ms == 0 && clip.out_ms == source_ms,
            "Звук HFR требует целый исходник в полных секундах, без обрезки"
        );
        let id = binding.clip_id;
        ensure!(
            clip.blur_frames == 0
                && !self.speed_curves.contains_key(&id)
                && !self.color_grades.contains_key(&id)
                && self.motion_blur(id).is_none()
                && !self.temporal_strokes.contains_key(&id)
                && !self.temporal_follows.contains_key(&id)
                && !self.temporal_impacts.contains_key(&id)
                && !self.visual_fx.contains_key(&id)
                && !self.transform_fx.contains_key(&id)
                && !self.motion_bindings.contains_key(&id)
                && self.v1_sdr_lut.as_ref().is_none_or(|lut| lut.clip_id != id)
                && self.linked_audio_for_video(id).is_none(),
            "Звук HFR требует первый клип V1 без эффектов, кривой скорости и отделённого звука"
        );
        let retime = self.primary_retime(id);
        ensure!(
            matches!(retime, Retime::Forward { speed }
                if speed == HFR_PITCH_PROGRAM_FPS as f32 / binding.source_rate as f32),
            "Скорость V1 должна точно соответствовать выбранному замедлению HFR"
        );
        let start_ms = self.gap_before(id);
        let fps = u128::from(HFR_PITCH_PROGRAM_FPS);
        let start_scaled = u128::from(start_ms) * fps;
        ensure!(
            start_scaled % 1_000 == 0,
            "Начало клипа звука HFR должно лежать ровно на сетке 60 кадров/с"
        );
        let start_frame = u64::try_from(start_scaled / 1_000)?;
        let decoded_frames = (source_ms / 1_000)
            .checked_mul(u64::from(binding.source_rate))
            .context("Число кадров исходника HFR переполнено")?;
        let clock = HfrPitchAudioClock::new(binding.source_rate, decoded_frames, start_frame)?;
        let end_ms = start_ms
            .checked_add(retime.checked_duration_ms(source_ms)?)
            .context("Граница клипа звука HFR выходит за пределы Program")?;
        ensure!(
            u128::from(end_ms) * fps == u128::from(clock.program_end_frame()) * 1_000,
            "Длительность видимого клипа не совпала с точными кадровыми часами звука HFR"
        );
        Ok(clock)
    }

    /// Change only the authored binding. Source admission and the proposed
    /// plain Forward retime take place separately from this transaction.
    pub fn set_hfr_pitch_audio(&mut self, binding: Option<HfrPitchAudio>) -> Result<()> {
        if self.hfr_pitch_audio == binding {
            return Ok(());
        }
        self.require_editable_lane(Lane::V1)?;
        if let Some(binding) = binding {
            ensure!(
                self.hfr_pitch_audio.is_none(),
                "{HFR_PITCH_AUDIO_CLEAR_FIRST}"
            );
            self.validate()?;
            self.hfr_pitch_audio_clock_for(binding)?;
        }
        self.hfr_pitch_audio = binding;
        Ok(())
    }

    pub(crate) fn authorize_hfr_pitch_audio_edit(&self, after: &Timeline) -> Result<()> {
        if self.hfr_pitch_audio != after.hfr_pitch_audio {
            self.require_editable_lane(Lane::V1)?;
        }
        let Some(bound) = self.hfr_pitch_audio else {
            after.hfr_pitch_audio_clock()?;
            return Ok(());
        };
        if let Some(next) = after.hfr_pitch_audio {
            ensure!(next == bound, "{HFR_PITCH_AUDIO_CLEAR_FIRST}");
            let old = self
                .base
                .clips
                .first()
                .filter(|clip| clip.id == bound.clip_id);
            let new = after
                .base
                .clips
                .first()
                .filter(|clip| clip.id == bound.clip_id);
            ensure!(
                old.zip(new)
                    .is_some_and(|(old, new)| old.media == new.media),
                "{HFR_PITCH_AUDIO_CLEAR_FIRST}"
            );
            after.hfr_pitch_audio_clock()?;
            return Ok(());
        }

        // The only combined Clear is the explicit conversion to the older
        // silent picture mode. Reject any accompanying edit, including a
        // bit-level change elsewhere in the serialized project.
        let scope = "Не удалось сверить точное состояние звука HFR";
        timeline_edit_digest(self, scope)?; // bound the authored snapshot before cloning
        let mut expected = self.clone();
        expected.hfr_pitch_audio = None;
        if after
            .base
            .clips
            .first()
            .is_some_and(|clip| clip.id == bound.clip_id && clip.volume.to_bits() == 0)
        {
            let clip = expected
                .base
                .clips
                .first_mut()
                .filter(|clip| clip.id == bound.clip_id)
                .context("Не найден исходный клип звука HFR")?;
            clip.volume = 0.0;
        }
        ensure!(
            timeline_edit_digest(after, scope)? == timeline_edit_digest(&expected, scope)?,
            "Отключайте звук HFR отдельно либо оставьте только его покадровое видео без звука"
        );
        Ok(())
    }

    /// Authoring query only: a previously authored Bell stays valid under
    /// later mute/locks. Format and file identity are proved outside Timeline.
    pub fn a1_bell_target_samples(&self, clip_id: u64) -> Result<u64> {
        self.require_a1_bell_editable()?;
        ensure!(
            self.a1_bell_eq.is_none_or(|eq| eq.clip_id == clip_id),
            "Сначала сбросьте Bell EQ другого клипа"
        );
        ensure!(
            self.is_track_enabled(TrackKind::Audio, A1_GAIN_TRACK),
            "Включите A1 перед настройкой Bell EQ"
        );
        self.base.validate()?;
        if let Some(native) = &self.native_v1 {
            native.validate_against(self)?;
        }
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        self.a1_bell_samples_on_valid_clock(clip_id)
    }

    fn require_a1_bell_editable(&self) -> Result<()> {
        self.require_editable_lane(Lane::Audio(A1_GAIN_TRACK))?;
        ensure!(
            !self.track_locks.is_sync_locked(A1_GAIN_TRACK),
            "Снимите синхронную блокировку A1 перед правкой Bell EQ"
        );
        Ok(())
    }

    pub fn set_a1_bell_eq(&mut self, settings: A1BellEq) -> Result<()> {
        ensure!(
            self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        settings.validate()?;
        ensure!(
            settings.visible_samples == self.a1_bell_target_samples(settings.clip_id)?,
            "Длина Bell EQ не совпадает с текущей обрезкой клипа A1"
        );
        self.validate()?;
        self.a1_bell_eq = Some(settings);
        Ok(())
    }

    pub fn clear_a1_bell_eq(&mut self, clip_id: u64) -> Result<()> {
        self.require_a1_bell_editable()?;
        ensure!(
            self.a1_bell_eq.is_some_and(|eq| eq.clip_id == clip_id),
            "У выбранного клипа нет Bell EQ"
        );
        self.a1_bell_eq = None;
        Ok(())
    }

    fn a1_bell_member(&self, clip_id: u64) -> Result<&AudioClip> {
        ensure!(
            self.a1_gain_envelope
                .as_ref()
                .is_none_or(|gain| gain.clip_id != clip_id),
            "{A1_BELL_NO_STACK}"
        );
        self.a1_effect_member(clip_id, "Bell EQ")
    }

    fn a1_bell_samples_on_valid_clock(&self, clip_id: u64) -> Result<u64> {
        let audio = self.a1_bell_member(clip_id)?;
        self.a1_effect_samples_on_valid_clock(audio, 1, MAX_A1_BELL_SAMPLES, "Bell EQ")
    }

    pub(crate) fn authorize_a1_bell_edit(&self, after: &Timeline) -> Result<()> {
        if self.a1_bell_eq != after.a1_bell_eq {
            self.require_a1_bell_editable()?;
            if let Some(next) = after.a1_bell_eq {
                next.validate()?;
                ensure!(
                    next.visible_samples == after.a1_bell_target_samples(next.clip_id)?,
                    "Длина Bell EQ не совпадает с текущей обрезкой клипа A1"
                );
            }
            let scope = "Не удалось сверить точное состояние Bell EQ";
            timeline_edit_digest(self, scope)?;
            let mut expected = self.clone();
            expected.a1_bell_eq = after.a1_bell_eq;
            ensure!(
                timeline_edit_digest(after, scope)? == timeline_edit_digest(&expected, scope)?,
                "Применяйте или сбрасывайте Bell EQ отдельно от других правок"
            );
        }
        let Some(bound) = self.a1_bell_eq else {
            return Ok(());
        };
        ensure!(
            after
                .a1_bell_eq
                .is_none_or(|eq| eq.clip_id == bound.clip_id),
            "Сначала сбросьте Bell EQ другого клипа"
        );
        let old = self.audio.iter().find(|clip| clip.id == bound.clip_id);
        let new = after.audio.iter().find(|clip| clip.id == bound.clip_id);
        ensure!(
            old.zip(new).is_some_and(|(old, new)| {
                old.path.as_os_str() == new.path.as_os_str()
                    && old.source_duration_ms == new.source_duration_ms
                    && old.in_ms == new.in_ms
                    && old.out_ms == new.out_ms
                    && old.start_ms == new.start_ms
                    && old.track == new.track
                    && self.detached_audio.get(&bound.clip_id)
                        == after.detached_audio.get(&bound.clip_id)
            }),
            "{A1_BELL_CLEAR_FIRST}"
        );
        Ok(())
    }

    /// Stored stage pair on one owner, in fixed Bell → compressor order.
    /// Bypass does not remove the pair from the authored state; playback
    /// separately checks each stage and the clip/lane gain or mute.
    pub fn a1_bell_compressor_chain(&self) -> Option<(&A1BellEq, &A1Compressor)> {
        let bell = self.a1_bell_eq.as_ref()?;
        let compressor = self.a1_compressor.as_ref()?;
        (bell.clip_id == compressor.clip_id).then_some((bell, compressor))
    }

    /// Check authored A1 ownership, clocks and geometry without opening media.
    /// An installed setting may be read while the lane is muted or locked;
    /// this authoring query is intentionally stricter.
    pub fn a1_compressor_target_samples(&self, clip_id: u64) -> Result<u64> {
        self.require_a1_compressor_editable()?;
        ensure!(
            self.a1_compressor
                .is_none_or(|current| current.clip_id == clip_id),
            "Сначала сбросьте компрессор A1 другого клипа"
        );
        ensure!(
            self.is_track_enabled(TrackKind::Audio, A1_GAIN_TRACK),
            "Включите A1 перед настройкой компрессора"
        );
        let owner = self.a1_compressor_member(clip_id)?;
        self.base.validate()?;
        if let Some(native) = &self.native_v1 {
            native.validate_against(self)?;
        }
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        self.a1_effect_samples_on_valid_clock(owner, 1, MAX_A1_COMPRESSOR_SAMPLES, "Компрессор A1")
    }

    fn require_a1_compressor_editable(&self) -> Result<()> {
        self.require_editable_lane(Lane::Audio(A1_GAIN_TRACK))?;
        ensure!(
            !self.track_locks.is_sync_locked(A1_GAIN_TRACK),
            "Снимите синхронную блокировку A1 перед правкой компрессора"
        );
        Ok(())
    }

    pub fn set_a1_compressor(&mut self, settings: A1Compressor) -> Result<()> {
        ensure!(
            self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        settings.validate()?;
        ensure!(
            settings.visible_samples == self.a1_compressor_target_samples(settings.clip_id)?,
            "Длина компрессора A1 не совпадает с текущей обрезкой клипа"
        );
        self.validate()?;
        self.a1_compressor = Some(settings);
        Ok(())
    }

    pub fn clear_a1_compressor(&mut self, clip_id: u64) -> Result<()> {
        self.require_a1_compressor_editable()?;
        ensure!(
            self.a1_compressor
                .is_some_and(|settings| settings.clip_id == clip_id),
            "У выбранного клипа нет компрессора A1"
        );
        self.a1_compressor = None;
        Ok(())
    }

    fn a1_compressor_member(&self, clip_id: u64) -> Result<&AudioClip> {
        ensure!(
            self.a1_gain_envelope
                .as_ref()
                .is_none_or(|gain| gain.clip_id != clip_id),
            "{A1_COMPRESSOR_NO_STACK}"
        );
        self.a1_effect_member(clip_id, "Компрессор A1")
    }

    pub(crate) fn authorize_a1_compressor_edit(&self, after: &Timeline) -> Result<()> {
        let old = self.a1_compressor;
        let new = after.a1_compressor;
        if old != new {
            self.require_a1_compressor_editable()?;
            if let Some(next) = new {
                ensure!(
                    old.is_none_or(|bound| bound.clip_id == next.clip_id),
                    "Сначала сбросьте компрессор A1 другого клипа"
                );
                next.validate()?;
                ensure!(
                    next.visible_samples == after.a1_compressor_target_samples(next.clip_id)?,
                    "Длина компрессора A1 не совпадает с текущей обрезкой клипа"
                );
            }
            // Do not trust typed equality alone for an edit authorization:
            // it can hide a raw path spelling or an unrelated signed-zero edit.
            let scope = "Не удалось сверить точное состояние компрессора A1";
            timeline_edit_digest(self, scope)?;
            let mut expected = self.clone();
            expected.a1_compressor = new;
            ensure!(
                timeline_edit_digest(after, scope)? == timeline_edit_digest(&expected, scope)?,
                "Применяйте или сбрасывайте компрессор A1 отдельно от других правок"
            );
        }
        if let Some(bound) = old {
            let old = self.audio.iter().find(|clip| clip.id == bound.clip_id);
            let new = after.audio.iter().find(|clip| clip.id == bound.clip_id);
            ensure!(
                old.zip(new).is_some_and(|(old, new)| {
                    old.path.as_os_str() == new.path.as_os_str()
                        && old.source_duration_ms == new.source_duration_ms
                        && old.in_ms == new.in_ms
                        && old.out_ms == new.out_ms
                        && old.start_ms == new.start_ms
                        && old.track == new.track
                        && self.detached_audio.get(&bound.clip_id)
                            == after.detached_audio.get(&bound.clip_id)
                }),
                "{A1_COMPRESSOR_CLEAR_FIRST}"
            );
        }
        Ok(())
    }

    /// The whole trimmed length must fit the emitted Program, not only its
    /// rounded authoring duration in milliseconds. Pure structural check;
    /// the local original's codec/rate/channels are proved separately.
    pub fn a1_gain_target_samples(&self, clip_id: u64) -> Result<u64> {
        // The compositor's frame scheduler expects valid native shadows or
        // valid legacy seams. This public authoring query can also receive
        // an unvalidated draft and must refuse malformed timing first.
        self.base.validate()?;
        if let Some(native) = &self.native_v1 {
            native.validate_against(self)?;
        }
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        self.a1_gain_samples_on_valid_clock(clip_id)
    }

    fn a1_gain_samples_on_valid_clock(&self, clip_id: u64) -> Result<u64> {
        ensure!(
            self.a1_compressor
                .is_none_or(|compressor| compressor.clip_id != clip_id),
            "{A1_COMPRESSOR_NO_STACK}"
        );
        let audio = self.a1_effect_member(clip_id, "Огибающая A1")?;
        self.a1_effect_samples_on_valid_clock(
            audio,
            MIN_A1_GAIN_SAMPLES,
            MAX_A1_GAIN_SAMPLES,
            "Огибающая A1",
        )
    }

    fn a1_effect_member(&self, clip_id: u64, effect: &str) -> Result<&AudioClip> {
        self.require_track(TrackKind::Audio, A1_GAIN_TRACK)?;
        ensure!(
            clip_id != 0 && self.ids().filter(|&id| id == clip_id).count() == 1,
            "{effect}: нужен существующий клип A1 с уникальным ID"
        );
        let audio = self
            .audio
            .iter()
            .find(|clip| clip.id == clip_id && clip.track == A1_GAIN_TRACK)
            .with_context(|| format!("{effect}: выберите независимый клип на A1"))?;
        ensure!(
            !self.detached_audio.contains_key(&clip_id),
            "{effect}: отделённый или связанный звук V1 не поддерживается"
        );
        validate_audio(audio)?;
        Ok(audio)
    }

    fn a1_effect_samples_on_valid_clock(
        &self,
        audio: &AudioClip,
        minimum: u64,
        maximum: u64,
        effect: &str,
    ) -> Result<u64> {
        let fps = self.base.fps;
        ensure!(
            matches!(fps, 24 | 60 | 120),
            "{effect}: поддерживается проект 24, 60 или 120 FPS"
        );
        // Both trim endpoints must be representable on the same exact 48 kHz
        // source clock, even if their difference would happen to fit.
        let source_in = a1_gain_ms_to_samples(audio.in_ms)?;
        let source_out = a1_gain_ms_to_samples(audio.out_ms)?;
        let visible = source_out - source_in;
        ensure!(
            (minimum..=maximum).contains(&visible),
            "{effect}: поддерживается от {minimum} до {maximum} отсчётов"
        );
        let end = a1_gain_ms_to_samples(audio.start_ms)?
            .checked_add(visible)
            .with_context(|| {
                format!("{effect}: граница клипа не помещается в звуковой такт проекта")
            })?;
        // These rates all divide 48000 exactly. Use the same frame count
        // as Compose including ordinary min-one-frame and exact native V1.
        let program_end = crate::compose::canonical_program_frames(self)?
            .checked_mul(A1_GAIN_SAMPLE_RATE / u64::from(fps))
            .context("Длительность Program не помещается в звуковой такт проекта")?;
        ensure!(
            end <= program_end,
            "{effect}: конец клипа A1 выходит за фактическую границу Program; сократите клип или продлите Program"
        );
        Ok(visible)
    }

    pub fn set_a1_gain_envelope(&mut self, envelope: A1GainEnvelope) -> Result<()> {
        ensure!(
            self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        ensure!(
            self.impact_x_displacement.is_none(),
            "{IMPACT_X_CLEAR_FIRST}"
        );
        self.require_editable_lane(Lane::Audio(A1_GAIN_TRACK))?;
        ensure!(
            self.a1_bell_eq
                .is_none_or(|eq| eq.clip_id != envelope.clip_id),
            "{A1_BELL_NO_STACK}"
        );
        ensure!(
            self.a1_gain_envelope
                .as_ref()
                .is_none_or(|current| current.clip_id == envelope.clip_id),
            "Сначала сбросьте существующую огибающую A1"
        );
        envelope.validate()?;
        self.validate()?;
        self.check_a1_gain_envelope(&envelope)?;
        self.a1_gain_envelope = Some(envelope);
        Ok(())
    }

    pub fn clear_a1_gain_envelope(&mut self, clip_id: u64) -> Result<()> {
        self.require_editable_lane(Lane::Audio(A1_GAIN_TRACK))?;
        ensure!(
            self.a1_gain_envelope
                .as_ref()
                .is_some_and(|envelope| envelope.clip_id == clip_id),
            "У выбранного клипа нет огибающей A1"
        );
        self.a1_gain_envelope = None;
        Ok(())
    }

    fn check_a1_gain_envelope(&self, envelope: &A1GainEnvelope) -> Result<()> {
        ensure!(
            envelope.visible_samples == self.a1_gain_samples_on_valid_clock(envelope.clip_id)?,
            "Длина огибающей A1 не совпадает с текущей обрезкой клипа"
        );
        Ok(())
    }

    /// Compare parts that a valid standalone snapshot cannot prove stayed
    /// fixed across an edit (e.g. an equal-length source slip).
    pub(crate) fn authorize_a1_gain_edit(&self, after: &Timeline) -> Result<()> {
        if self.a1_gain_envelope != after.a1_gain_envelope {
            self.require_editable_lane(Lane::Audio(A1_GAIN_TRACK))?;
        }
        let Some(bound) = &self.a1_gain_envelope else {
            return Ok(());
        };
        ensure!(
            after
                .a1_gain_envelope
                .as_ref()
                .is_none_or(|next| next.clip_id == bound.clip_id),
            "Сначала сбросьте существующую огибающую A1"
        );
        let old = self.audio.iter().find(|clip| clip.id == bound.clip_id);
        let new = after.audio.iter().find(|clip| clip.id == bound.clip_id);
        ensure!(
            old.zip(new).is_some_and(|(old, new)| {
                old.path == new.path
                    && old.source_duration_ms == new.source_duration_ms
                    && old.in_ms == new.in_ms
                    && old.out_ms == new.out_ms
                    && old.start_ms == new.start_ms
                    && old.track == new.track
                    && self.detached_audio.get(&bound.clip_id)
                        == after.detached_audio.get(&bound.clip_id)
            }),
            "{A1_GAIN_CLEAR_FIRST}"
        );
        Ok(())
    }

    /// Replace the marker set, preserving channels for surviving IDs and
    /// clearing any removed marker's X binding in the same transaction.
    pub fn set_impact_pulses(&mut self, pulses: Vec<ImpactPulse>) -> Result<()> {
        let chroma = pulses
            .iter()
            .take(MAX_IMPACT_PULSES)
            .filter_map(|pulse| self.impact_chroma.get(&pulse.id).map(|&fx| (pulse.id, fx)))
            .collect();
        self.set_impact_state(pulses, chroma)
    }

    /// Replace the original Impact layers, retaining Duck and Flash timing for
    /// surviving marker IDs. An ordinary deletion cannot leave an orphan.
    pub fn set_impact_state(
        &mut self,
        pulses: Vec<ImpactPulse>,
        chroma: BTreeMap<u64, ImpactChroma>,
    ) -> Result<()> {
        let offsets = pulses
            .iter()
            .take(MAX_IMPACT_PULSES)
            .filter_map(|pulse| {
                self.impact_duck_offsets
                    .get(&pulse.id)
                    .map(|&offset| (pulse.id, offset))
            })
            .collect();
        self.set_impact_state_with_duck_offsets(pulses, chroma, offsets)
    }

    /// Replace the older Impact layers while retaining Flash offsets for
    /// marker IDs that survive the transaction.
    pub fn set_impact_state_with_duck_offsets(
        &mut self,
        pulses: Vec<ImpactPulse>,
        chroma: BTreeMap<u64, ImpactChroma>,
        offsets: BTreeMap<u64, ImpactDuckOffset>,
    ) -> Result<()> {
        let flash_offsets = pulses
            .iter()
            .take(MAX_IMPACT_PULSES)
            .filter_map(|pulse| {
                self.impact_flash_offsets
                    .get(&pulse.id)
                    .map(|&offset| (pulse.id, offset))
            })
            .collect();
        self.set_impact_state_with_offsets(pulses, chroma, offsets, flash_offsets)
    }

    /// Replace pulse shapes and the older Impact channels atomically.
    /// The timeline-only X binding survives only with its original owner.
    pub fn set_impact_state_with_offsets(
        &mut self,
        mut pulses: Vec<ImpactPulse>,
        chroma: BTreeMap<u64, ImpactChroma>,
        offsets: BTreeMap<u64, ImpactDuckOffset>,
        flash_offsets: BTreeMap<u64, ImpactFlashOffset>,
    ) -> Result<()> {
        ensure!(
            pulses.is_empty() || self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        validate_impact_state(&pulses, &chroma, &offsets, &flash_offsets)?;
        self.authorize_impact_flash_change(&pulses, &flash_offsets)?;
        let x = self
            .impact_x_displacement
            .filter(|binding| pulses.iter().any(|pulse| pulse.id == binding.pulse_id()));
        self.authorize_impact_x_change(&pulses, x)?;
        if self.impact_duck_offsets != offsets {
            ensure!(
                self.track_locks.audio_edit.is_empty(),
                "{IMPACT_DUCK_OFFSET_EDIT_LOCK}"
            );
        }
        pulses.sort_unstable_by_key(|event| (event.peak_sample, event.id));
        if self.track_locks.is_edit_locked(Lane::V1) {
            ensure!(
                self.preserves_bound_brush_pulses(&pulses),
                "V1 заблокирована: нельзя удалить или изменить огибающую Impact связанного мазка"
            );
        }
        // A deleted marker has no future identity claim. Cleared links fall
        // back to the original brush and cannot relink if an ID is reused.
        self.temporal_impacts.retain(|_, links| {
            links.retain(|_, link| pulses.iter().any(|event| event.id == link.pulse_id));
            !links.is_empty()
        });
        self.impact_pulses = pulses;
        self.impact_chroma = chroma;
        self.impact_duck_offsets = offsets;
        self.impact_flash_offsets = flash_offsets;
        self.impact_x_displacement = x;
        Ok(())
    }

    /// Set only the timeline-owned channel. Clearing is allowed without
    /// reopening the media; activation source proof is a separate boundary.
    pub fn set_impact_x_displacement(&mut self, next: Option<ImpactXDisplacement>) -> Result<()> {
        ensure!(
            next.is_none() || self.motion_stabilize.is_none(),
            "{MOTION_STABILIZE_CLEAR_FIRST}"
        );
        self.authorize_impact_x_change(&self.impact_pulses, next)?;
        if let Some(binding) = next {
            self.validate_impact_x(binding)?;
            self.validate()?;
        }
        self.impact_x_displacement = next;
        Ok(())
    }

    fn validate_impact_x(&self, binding: ImpactXDisplacement) -> Result<()> {
        impact_x_displacement::validate_scope(self)
            .context("Недопустимый проект для смещения X")?;
        ensure!(
            self.impact_pulses.len() <= MAX_IMPACT_PULSES,
            "Слишком много меток Impact"
        );
        let mut owners = self
            .impact_pulses
            .iter()
            .filter(|pulse| pulse.id == binding.pulse_id());
        let owner = owners
            .next()
            .context("У смещения X отсутствует метка Impact")?;
        ensure!(
            owners.next().is_none(),
            "ID метки смещения X должен быть уникальным"
        );
        owner.validate()?;
        Ok(())
    }

    fn authorize_impact_x_change(
        &self,
        after_pulses: &[ImpactPulse],
        next: Option<ImpactXDisplacement>,
    ) -> Result<()> {
        if !self.track_locks.v1_edit && self.track_locks.video_edit.is_empty() {
            return Ok(());
        }
        ensure!(self.impact_x_displacement == next, "{IMPACT_X_EDIT_LOCK}");
        if let Some(binding) = self.impact_x_displacement {
            ensure!(
                self.impact_pulses.len() <= MAX_IMPACT_PULSES
                    && after_pulses.len() <= MAX_IMPACT_PULSES,
                "Слишком много меток Impact"
            );
            let pulse = |pulses: &[ImpactPulse]| {
                pulses.iter().find(|p| p.id == binding.pulse_id()).map(|p| {
                    (
                        p.peak_sample,
                        p.attack_samples,
                        p.hold_samples,
                        p.decay_samples,
                        p.intensity.to_bits(),
                    )
                })
            };
            let old = pulse(&self.impact_pulses);
            ensure!(
                old.is_some() && pulse(after_pulses) == old,
                "{IMPACT_X_EDIT_LOCK}"
            );
        }
        Ok(())
    }

    pub(crate) fn authorize_impact_x_edit(&self, after: &Timeline) -> Result<()> {
        self.authorize_impact_x_change(&after.impact_pulses, after.impact_x_displacement)?;
        if let Some(binding) = after.impact_x_displacement {
            after.validate_impact_x(binding)?;
        }
        Ok(())
    }

    /// Install or clear only the stabilization binding; source proof is
    /// separate. Clear never opens the source and honors the same V1 lock.
    pub fn set_motion_stabilize(&mut self, next: Option<StabilizeBinding>) -> Result<()> {
        if self.motion_stabilize == next {
            return Ok(());
        }
        self.require_editable_lane(Lane::V1)?;
        if let Some(binding) = &next {
            self.check_motion_stabilize(binding)?;
            ensure!(
                self.motion_stabilize
                    .as_ref()
                    .is_none_or(|old| old.source == binding.source),
                "Сначала сбросьте стабилизацию прежнего оригинала"
            );
            self.validate()?;
        }
        self.motion_stabilize = next;
        Ok(())
    }

    fn check_motion_stabilize(&self, binding: &StabilizeBinding) -> Result<()> {
        let frames = motion_stabilize::validate_scope(self)
            .context("Недопустимый проект для стабилизации фона XY")?;
        ensure!(
            binding.clip_id == self.base.clips[0].id
                && (binding.width, binding.height, binding.fps)
                    == (self.base.width, self.base.height, self.base.fps)
                && binding.vectors_q4.len() as u64 == frames,
            "Стабилизация должна совпадать с ID, растром и полным кадровым диапазоном V1"
        );
        binding.validate()
    }

    /// The exact-source binding cannot migrate as a consequence of an
    /// ordinary edit. Explicit Apply/Clear is one isolated field change.
    pub(crate) fn authorize_motion_stabilize_edit(&self, after: &Timeline) -> Result<()> {
        let old = self.motion_stabilize.as_ref();
        let new = after.motion_stabilize.as_ref();
        if old.is_none() && new.is_none() {
            return Ok(());
        }
        if old != new {
            self.require_editable_lane(Lane::V1)?;
            let scope = "Не удалось сверить точное состояние проекта при правке стабилизации";
            let prior = timeline_edit_digest(self, scope)?;
            timeline_edit_digest(after, scope)?;
            let mut normalized = after.clone();
            normalized.motion_stabilize = old.cloned();
            ensure!(
                &normalized == self && timeline_edit_digest(&normalized, scope)? == prior,
                "Настраивайте или сбрасывайте стабилизацию отдельно от других правок проекта"
            );
        }
        if let Some(new) = new {
            after.check_motion_stabilize(new)?;
            let a = self
                .base
                .clips
                .first()
                .context("Исходный клип стабилизации отсутствует")?;
            let b = &after.base.clips[0];
            ensure!(
                (a.id, a.in_ms, a.out_ms) == (b.id, b.in_ms, b.out_ms)
                    && a.media == b.media
                    && a.media.path.as_os_str() == b.media.path.as_os_str()
                    && (self.base.width, self.base.height, self.base.fps)
                        == (after.base.width, after.base.height, after.base.fps)
                    && old.is_none_or(|old| old.source == new.source),
                "{MOTION_STABILIZE_CLEAR_FIRST}"
            );
        }
        Ok(())
    }

    /// Only the unshifted master Impact envelope drives X. In particular
    /// this lookup does not depend on Flash, Duck or Chroma being enabled.
    pub fn impact_x_pulse(&self) -> Option<(ImpactXDisplacement, ImpactPulse)> {
        let binding = self.impact_x_displacement?;
        let end = self.impact_canvas_end_sample();
        self.impact_pulses
            .iter()
            .find(|pulse| {
                pulse.id == binding.pulse_id() && pulse.peak_sample < end && pulse.intensity > 0.0
            })
            .map(|&pulse| (binding, pulse))
    }

    fn authorize_impact_flash_change(
        &self,
        after_pulses: &[ImpactPulse],
        after_offsets: &BTreeMap<u64, ImpactFlashOffset>,
    ) -> Result<()> {
        if self.track_locks.v1_edit || !self.track_locks.video_edit.is_empty() {
            ensure!(
                &self.impact_flash_offsets == after_offsets
                    && self
                        .impact_flash_offsets
                        .keys()
                        .all(|id| after_pulses.iter().any(|pulse| pulse.id == *id)),
                "{IMPACT_FLASH_OFFSET_EDIT_LOCK}"
            );
        }
        Ok(())
    }

    pub(crate) fn authorize_impact_flash_offset_edit(&self, after: &Timeline) -> Result<()> {
        self.authorize_impact_flash_change(&after.impact_pulses, &after.impact_flash_offsets)
    }

    pub(crate) fn authorize_impact_duck_offset_edit(&self, after: &Timeline) -> Result<()> {
        if self.track_locks.audio_edit.is_empty() {
            return Ok(());
        }
        // Reject an owner's removal even during pre-cleanup authorization,
        // when a raw candidate can still carry its now-dangling offset.
        ensure!(
            self.impact_duck_offsets == after.impact_duck_offsets
                && self
                    .impact_duck_offsets
                    .keys()
                    .all(|&id| { after.impact_pulses.iter().any(|pulse| pulse.id == id) }),
            "{IMPACT_DUCK_OFFSET_EDIT_LOCK}"
        );
        Ok(())
    }

    pub fn impact_canvas_end_sample(&self) -> u64 {
        self.duration_ms().saturating_mul(IMPACT_SAMPLES_PER_MS)
    }

    pub(crate) fn active_impact_pulses(&self) -> Vec<ImpactPulse> {
        let end = self.impact_canvas_end_sample();
        self.impact_pulses
            .iter()
            .filter(|event| {
                event.peak_sample < end
                    && event.intensity > 0.0
                    && (event.flash > 0.0 || event.duck > 0.0)
            })
            .copied()
            .collect()
    }

    pub(crate) fn active_impact_chroma(&self) -> Vec<(ImpactPulse, ImpactChroma)> {
        let end = self.impact_canvas_end_sample();
        self.impact_pulses
            .iter()
            .filter(|pulse| pulse.peak_sample < end && pulse.intensity > 0.0)
            .filter_map(|pulse| self.impact_chroma.get(&pulse.id).map(|&fx| (*pulse, fx)))
            .collect()
    }

    /// Update edit guides as one transaction. Duplicate timestamps do not
    /// overwrite one another. Guides outside a trimmed timeline stay editable.
    pub fn set_beat_markers(&mut self, mut marks: Vec<BeatMarker>) -> Result<()> {
        validate_beat_markers(&marks)?;
        marks.sort_unstable_by_key(|event| (event.sample, event.id));
        self.beat_markers = marks;
        Ok(())
    }

    /// Observations use their original frame/rate even after a project
    /// FPS or content edit. They never extend the Program duration.
    pub fn event_markers(&self) -> &[EventMarker] {
        &self.event_markers
    }

    /// Check the full candidate (including duplicate rational times against
    /// other FPS grids) before changing any marker. UI handles selection
    /// and file witnesses before invoking this one metadata transaction.
    pub fn insert_event_markers(&mut self, markers: &[EventMarker]) -> Result<()> {
        ensure!(!markers.is_empty(), "Выберите хотя бы одно наблюдение");
        let count = self
            .event_markers
            .len()
            .checked_add(markers.len())
            .filter(|&count| count <= MAX_EVENT_MARKERS)
            .context("Слишком много меток наблюдений в проекте")?;
        validate_event_markers(&self.event_markers)?;
        for marker in markers {
            marker.validate()?;
        }
        let mut next = Vec::new();
        next.try_reserve_exact(count)?;
        next.extend_from_slice(&self.event_markers);
        next.extend_from_slice(markers);
        next.sort_unstable_by(EventMarker::time_cmp);
        validate_event_markers(&next)?;
        self.event_markers = next;
        Ok(())
    }

    /// Remove one exact Program time, also permitting an equivalent
    /// frame/rate representation when the ruler has changed cadence.
    pub fn remove_event_marker(&mut self, frame: u64, fps: u32) -> Result<()> {
        validate_program_time(frame, fps)?;
        validate_event_markers(&self.event_markers)?;
        let at = self
            .event_markers
            .binary_search_by(|marker| compare_event_time(marker.frame, marker.fps, frame, fps))
            .map_err(|_| anyhow::anyhow!("Метка наблюдения не найдена"))?;
        self.event_markers.remove(at);
        Ok(())
    }

    /// Convert a decoded selection-relative sample to authored timeline
    /// time without rounding or counting source trim twice. The caller
    /// separately decodes source in_ms + relative_selection_start_ms.
    pub fn map_rhythm_sample(
        &self,
        clip_id: u64,
        relative_selection_start_ms: u64,
        relative_sample: u64,
    ) -> Result<u64> {
        let clip = self
            .audio
            .iter()
            .find(|c| c.id == clip_id)
            .context("Нет выбранного аудиоклипа на таймлайне")?;
        let relative = relative_selection_start_ms
            .checked_mul(RHYTHM_SAMPLES_PER_MS)
            .and_then(|offset| offset.checked_add(relative_sample))
            .context("Отметка ритма вне поддерживаемой шкалы")?;
        ensure!(
            relative < clip.duration_ms().saturating_mul(RHYTHM_SAMPLES_PER_MS),
            "Отметка ритма выходит за пределы выбранного аудиоклипа"
        );
        clip.start_ms
            .checked_mul(RHYTHM_SAMPLES_PER_MS)
            .and_then(|start| start.checked_add(relative))
            .context("Отметка ритма вне поддерживаемой шкалы")
    }

    /// Editing clips still uses millisecond positions. Beat guides retain
    /// exact audio samples and only their snapping positions round to ms.
    pub fn nearest_beat_ms(&self, desired_ms: u64, tolerance_ms: u64) -> Option<u64> {
        self.active_beat_times_ms()
            .map(|ms| (ms.abs_diff(desired_ms), ms))
            .filter(|(distance, _)| *distance <= tolerance_ms)
            .min()
            .map(|(_, ms)| ms)
    }

    fn active_beat_times_ms(&self) -> impl Iterator<Item = u64> + '_ {
        let length = self.duration_ms();
        let limit = length.saturating_mul(RHYTHM_SAMPLES_PER_MS);
        self.beat_markers
            .iter()
            .filter(move |mark| mark.sample < limit)
            .map(move |mark| {
                (mark.sample.saturating_add(RHYTHM_SAMPLES_PER_MS / 2) / RHYTHM_SAMPLES_PER_MS)
                    .min(length.saturating_sub(1))
            })
    }

    pub fn temporal_strokes_for(&self, clip_id: u64) -> &[TemporalStroke] {
        self.temporal_strokes
            .get(&clip_id)
            .map_or(&[], Vec::as_slice)
    }

    /// Authored evidence may be valid but stale following a trim/mode edit.
    /// The renderer makes the final eligibility and local-source decision.
    pub fn temporal_follow(&self, clip_id: u64, stroke_id: u64) -> Option<&TemporalFollow> {
        self.temporal_follows.get(&clip_id)?.get(&stroke_id)
    }

    pub fn has_temporal_follow(&self) -> bool {
        !self.temporal_follows.is_empty()
    }

    /// Attach/clear one measured brush. This spatial-only edit deliberately
    /// does not alter clips, authored stroke times, or protected audio anchors.
    pub fn set_temporal_follow(
        &mut self,
        clip_id: u64,
        stroke_id: u64,
        follow: Option<TemporalFollow>,
    ) -> Result<()> {
        if follow.is_none() && self.temporal_follow(clip_id, stroke_id).is_none() {
            return Ok(());
        }
        self.require_editable_lane(Lane::V1)?;
        if let Some(follow) = follow {
            ensure!(
                !self.temporal_reverse_on(clip_id),
                "Temporal Reverse нельзя привязать к движению Follow"
            );
            if let Some(name) = self.temporal_guarded_mode_name(clip_id) {
                anyhow::bail!("{name} нельзя привязать к движению Follow");
            }
            follow
                .validate()
                .context("Invalid Temporal Brush motion evidence")?;
            let index = self.primary_index(clip_id)?;
            ensure!(
                follow.matches_timeline(self, clip_id, stroke_id),
                "Мазок, обрезка или режим клипа изменились. Повторите анализ."
            );
            ensure!(
                follow.sources_match(&self.base.clips[index]),
                "Локальный источник изменился после анализа. Повторите анализ."
            );
            ensure!(
                self.temporal_follow(clip_id, stroke_id).is_some()
                    || self
                        .temporal_follows
                        .values()
                        .map(BTreeMap::len)
                        .sum::<usize>()
                        < MAX_PROJECT_TEMPORAL_STROKES,
                "Too many tracked Temporal Brush strokes"
            );
            let group = self.temporal_follows.entry(clip_id).or_default();
            ensure!(
                group.contains_key(&stroke_id) || group.len() < MAX_TEMPORAL_STROKES_PER_CLIP,
                "Too many tracked Temporal Brush strokes on a clip"
            );
            group.insert(stroke_id, follow);
        } else if let Some(group) = self.temporal_follows.get_mut(&clip_id) {
            group.remove(&stroke_id);
            if group.is_empty() {
                self.temporal_follows.remove(&clip_id);
            }
        }
        Ok(())
    }

    pub fn temporal_impact(&self, clip_id: u64, stroke_id: u64) -> Option<TemporalImpactBinding> {
        self.temporal_impacts
            .get(&clip_id)?
            .get(&stroke_id)
            .copied()
    }

    pub fn set_temporal_impact(
        &mut self,
        clip_id: u64,
        stroke_id: u64,
        binding: Option<TemporalImpactBinding>,
    ) -> Result<()> {
        if binding == self.temporal_impact(clip_id, stroke_id) {
            return Ok(());
        }
        self.require_editable_lane(Lane::V1)?;
        if let Some(binding) = binding {
            ensure!(
                !self.temporal_reverse_on(clip_id),
                "Temporal Reverse нельзя привязать к огибающей Impact"
            );
            if let Some(name) = self.temporal_guarded_mode_name(clip_id) {
                anyhow::bail!("{name} нельзя привязать к огибающей Impact");
            }
            binding
                .validate()
                .context("Некорректная привязка к Impact")?;
            ensure!(
                self.temporal_enabled(clip_id),
                "Связь Impact работает на обычном V1 в прямом направлении 1×"
            );
            ensure!(
                self.temporal_strokes_for(clip_id)
                    .iter()
                    .any(|item| item.id == stroke_id),
                "Сначала сохраните существующий мазок Temporal Brush"
            );
            ensure!(
                self.impact_pulses
                    .iter()
                    .any(|pulse| pulse.id == binding.pulse_id && pulse.validate().is_ok()),
                "Нет сохранённого маркера Impact с таким ID"
            );
            ensure!(
                self.temporal_impact(clip_id, stroke_id).is_some()
                    || self
                        .temporal_impacts
                        .values()
                        .map(BTreeMap::len)
                        .sum::<usize>()
                        < MAX_PROJECT_TEMPORAL_STROKES,
                "Too many Temporal Brush Impact links"
            );
            let group = self.temporal_impacts.entry(clip_id).or_default();
            ensure!(
                group.contains_key(&stroke_id) || group.len() < MAX_TEMPORAL_STROKES_PER_CLIP,
                "Too many Temporal Brush Impact links on a clip"
            );
            group.insert(stroke_id, binding);
        } else if let Some(group) = self.temporal_impacts.get_mut(&clip_id) {
            group.remove(&stroke_id);
            if group.is_empty() {
                self.temporal_impacts.remove(&clip_id);
            }
        }
        Ok(())
    }

    pub(crate) fn resolved_temporal_impact(
        &self,
        clip_id: u64,
        stroke_id: u64,
    ) -> Option<ResolvedTemporalImpact> {
        let binding = self.temporal_impact(clip_id, stroke_id)?;
        let pulse = self
            .impact_pulses
            .iter()
            .find(|p| p.id == binding.pulse_id)?;
        ResolvedTemporalImpact::new(*pulse, binding, self.impact_canvas_end_sample()).ok()
    }

    pub(crate) fn preserves_bound_brush_pulses(&self, next: &[ImpactPulse]) -> bool {
        fn shape(pulse: &ImpactPulse) -> (u64, u32, u32, u32, f32) {
            (
                pulse.peak_sample,
                pulse.attack_samples,
                pulse.hold_samples,
                pulse.decay_samples,
                pulse.intensity,
            )
        }
        self.temporal_impacts
            .values()
            .flat_map(BTreeMap::values)
            .all(|binding| {
                let old = self.impact_pulses.iter().find(|p| p.id == binding.pulse_id);
                let new = next.iter().find(|p| p.id == binding.pulse_id);
                old.is_some() && old.map(shape) == new.map(shape)
            })
    }

    /// The first CPU renderer supports a V1 clip at ordinary forward 1×.
    /// Retiming keeps brush data, but makes it dormant rather than deleting it.
    pub fn temporal_enabled(&self, clip_id: u64) -> bool {
        self.native_v1.is_none()
            && self.base.clips.iter().any(|clip| clip.id == clip_id)
            && self.primary_retime(clip_id).is_identity()
            && self.speed_curve(clip_id).is_none()
    }

    fn has_temporal_reverse(&self) -> bool {
        self.temporal_strokes
            .values()
            .flatten()
            .any(is_temporal_reverse)
    }

    fn has_temporal_exact_frame_mode(&self) -> bool {
        self.temporal_strokes
            .values()
            .flatten()
            .any(is_temporal_exact_frame_mode)
    }

    pub(crate) fn temporal_half_speed_binding(&self) -> Option<(u64, &TemporalStroke)> {
        self.temporal_strokes
            .iter()
            .find_map(|(&clip_id, strokes)| {
                strokes
                    .iter()
                    .find(|stroke| stroke.mode.is_half_speed())
                    .map(|stroke| (clip_id, stroke))
            })
    }

    pub(crate) fn temporal_double_speed_binding(&self) -> Option<(u64, &TemporalStroke)> {
        self.temporal_strokes
            .iter()
            .find_map(|(&clip_id, strokes)| {
                strokes
                    .iter()
                    .find(|stroke| stroke.mode.is_double_speed())
                    .map(|stroke| (clip_id, stroke))
            })
    }

    pub(crate) fn temporal_frame_echo_binding(&self) -> Option<(u64, &TemporalStroke)> {
        self.temporal_strokes
            .iter()
            .find_map(|(&clip_id, strokes)| {
                strokes
                    .iter()
                    .find(|stroke| stroke.mode.is_frame_echo())
                    .map(|stroke| (clip_id, stroke))
            })
    }

    fn temporal_guarded_mode_name(&self, clip_id: u64) -> Option<&'static str> {
        self.temporal_strokes_for(clip_id)
            .iter()
            .find_map(|stroke| temporal_guarded_mode_name(stroke.mode))
    }

    fn temporal_reverse_on(&self, clip_id: u64) -> bool {
        self.temporal_strokes_for(clip_id)
            .iter()
            .any(is_temporal_reverse)
    }

    /// Check the supported authored context for this exact Reverse stroke.
    /// This works for a prospective stroke and an installed one alike. The
    /// lock is an editing policy, not a reason to refuse reading/rendering.
    /// No media inspection or source-file proof is performed here.
    pub fn validate_temporal_reverse_target(
        &self,
        clip_id: u64,
        stroke: &TemporalStroke,
    ) -> Result<()> {
        let TemporalMode::ReverseFrames {
            fps,
            start_frame,
            end_frame,
        } = stroke.mode
        else {
            anyhow::bail!("Ожидается мазок Temporal Reverse с кадровыми границами");
        };
        stroke.validate()?;
        ensure!(
            self.temporal_enabled(clip_id),
            "Temporal Reverse требует обычный V1 1× без Native V1, реверса, стоп-кадра или кривой скорости"
        );
        ensure!(
            self.base.fps == fps,
            "FPS мазка Temporal Reverse должен совпадать с FPS проекта"
        );
        let index = self.primary_index(clip_id)?;
        let clip = &self.base.clips[index];
        ensure!(
            clip.out_ms <= clip.media.duration_ms
                && clip.duration_ms() <= MAX_TEMPORAL_REVERSE_CLIP_MS,
            "Temporal Reverse поддерживает клип V1 длиной до 12 секунд"
        );
        let (source_in, source_out) = reverse_trim_frames(clip.in_ms, clip.out_ms, fps)?;
        ensure!(
            source_in <= start_frame && end_frame <= source_out,
            "Весь интервал Temporal Reverse должен оставаться внутри обрезки источника"
        );
        ensure!(
            self.track_matte.is_none()
                && clip.blur_frames == 0
                && self.motion_blur(clip_id).is_none()
                && !self.color_grades.contains_key(&clip_id)
                && self.linked_audio_for_video(clip_id).is_none()
                && self.v1_sdr_lut.as_ref().is_none_or(|lut| lut.clip_id != clip_id),
            "Temporal Reverse несовместим с Track Matte, эффектами цвета/движения и отделённым звуком целевого клипа"
        );
        let predecessor = index.checked_sub(1).map(|i| self.base.clips[i].id);
        ensure!(
            !self
                .transitions
                .iter()
                .any(|edge| edge.after_id == clip_id || Some(edge.after_id) == predecessor),
            "Снимите переходы с обоих краёв клипа Temporal Reverse"
        );
        ensure!(
            !self.temporal_follows.contains_key(&clip_id)
                && !self.temporal_impacts.contains_key(&clip_id),
            "Сначала снимите привязки Follow и Impact с мазка на этом клипе"
        );
        let current = self.temporal_strokes_for(clip_id);
        ensure!(
            (current.is_empty() || (current.len() == 1 && current[0].id == stroke.id))
                && self
                    .temporal_strokes
                    .iter()
                    .all(|(&id, strokes)| id == clip_id
                        || !strokes.iter().any(is_temporal_exact_frame_mode)),
            "Разрешён один Reverse на весь проект, как единственный мазок на своём клипе V1"
        );
        // Legacy one-frame gap/minimum-handle repair may steal a frame
        // from a later clip. Refuse that layout before editing or loading;
        // the renderer still rechecks its actual planned window and source.
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        let (start, end) = crate::compose::legacy_authoring_frame_span(self, index)
            .context("Не удалось найти интервал Program клипа Temporal Reverse")?;
        ensure!(
            end.checked_sub(start) == Some(source_out - source_in),
            "Фактическая длина клипа Program не совпадает с точным интервалом источника Temporal Reverse"
        );
        Ok(())
    }

    /// Check the exact authored Half Speed shape without media I/O.
    pub fn validate_temporal_half_speed_target(
        &self,
        clip_id: u64,
        stroke: &TemporalStroke,
    ) -> Result<()> {
        ensure!(
            stroke.mode.is_half_speed(),
            "Ожидается мазок Temporal Brush ½ с точными кадровыми границами"
        );
        self.validate_temporal_local_speed_target(clip_id, stroke)
    }

    /// Check the exact authored Double Speed shape without media I/O.
    /// Both physical source trim edges and the actual Program span must
    /// agree with the selected FPS; callers prove the source separately.
    pub fn validate_temporal_double_speed_target(
        &self,
        clip_id: u64,
        stroke: &TemporalStroke,
    ) -> Result<()> {
        ensure!(
            stroke.mode.is_double_speed(),
            "Ожидается мазок Temporal Brush 2× с точными кадровыми границами"
        );
        self.validate_temporal_local_speed_target(clip_id, stroke)
    }

    /// Validate a prospective or saved Frame Echo without opening media.
    /// Source authenticity is a separate witness; lock policy is applied
    /// only when editing, not when loading or rendering an existing stroke.
    pub fn validate_temporal_frame_echo_target(
        &self,
        clip_id: u64,
        stroke: &TemporalStroke,
    ) -> Result<()> {
        let TemporalMode::FrameEcho {
            fps,
            start_frame,
            end_frame,
            delay_frames,
            ..
        } = stroke.mode
        else {
            anyhow::bail!("Ожидается мазок Frame Echo с точными кадровыми границами");
        };
        stroke.validate()?;
        self.base
            .validate()
            .context("Некорректный холст или V1 для Frame Echo")?;
        ensure!(
            self.temporal_enabled(clip_id) && self.base.fps == fps,
            "Frame Echo требует обычный V1 1× и совпадающую кадровую сетку проекта 24/60/120"
        );
        let (width, height) = (self.base.width, self.base.height);
        ensure!(
            width <= 1920 && height <= 1080,
            "Frame Echo поддерживает холст до 1920×1080"
        );
        let index = self.primary_index(clip_id)?;
        let clip = &self.base.clips[index];
        validate_relink_locator(&clip.media.path)
            .context("Frame Echo требует локальный исходник")?;
        ensure!(
            clip.media.path.extension().is_some_and(|s| {
                s.eq_ignore_ascii_case("mp4") || s.eq_ignore_ascii_case("mov")
            }),
            "Frame Echo требует локальный исходник MP4 или MOV"
        );
        ensure!(
            clip.out_ms <= clip.media.duration_ms
                && clip.duration_ms() <= MAX_TEMPORAL_FRAME_ECHO_CLIP_MS,
            "Frame Echo поддерживает обрезку клипа V1 до 12 секунд"
        );
        let (source_in, source_out) = reverse_trim_frames(clip.in_ms, clip.out_ms, fps)
            .context("Обе границы обрезки Frame Echo должны совпадать с физическими кадрами")?;
        ensure!(
            source_in <= start_frame && end_frame <= source_out,
            "Весь интервал Frame Echo должен оставаться внутри обрезки исходника"
        );
        // On this forward interval the last included recipient has the
        // latest possible donor. The exclusive OUT never provides a donor.
        ensure!(
            frame_echo_donor(
                start_frame,
                end_frame,
                end_frame - 1,
                source_in,
                delay_frames
            )
            .is_some(),
            "У Frame Echo нет кадра-донора внутри текущей обрезки"
        );
        ensure!(
            clip.blur_frames == 0
                && self.motion_blur(clip_id).is_none()
                && !self.color_grades.contains_key(&clip_id)
                && !self.visual_fx.contains_key(&clip_id)
                && !self.transform_fx.contains_key(&clip_id)
                && !self.motion_bindings.contains_key(&clip_id)
                && self.linked_audio_for_video(clip_id).is_none()
                && self.v1_sdr_lut.as_ref().is_none_or(|lut| lut.clip_id != clip_id),
            "Frame Echo несовместим с LUT, эффектами цвета/движения, трансформациями и отделённым звуком целевого клипа"
        );
        ensure!(
            self.source_relink_pin
                .as_ref()
                .is_none_or(|pin| pin.clip_id != clip_id)
                && self
                    .source_relink_group_pin
                    .as_ref()
                    .is_none_or(|pin| !pin.clip_ids.contains(&clip_id)),
            "Сначала снимите отпечаток Relink с клипа Frame Echo"
        );
        let predecessor = index.checked_sub(1).map(|i| self.base.clips[i].id);
        ensure!(
            !self
                .transitions
                .iter()
                .any(|edge| edge.after_id == clip_id || Some(edge.after_id) == predecessor),
            "Снимите переходы с обоих краёв клипа Frame Echo"
        );
        ensure!(
            !self.temporal_follows.contains_key(&clip_id)
                && !self.temporal_impacts.contains_key(&clip_id),
            "Frame Echo нельзя совмещать с привязками Follow или Impact на его клипе"
        );
        let current = self.temporal_strokes_for(clip_id);
        ensure!(
            (current.is_empty() || (current.len() == 1 && current[0].id == stroke.id))
                && self.temporal_strokes.iter().all(|(&id, strokes)| {
                    id == clip_id || !strokes.iter().any(is_temporal_exact_frame_mode)
                }),
            "Разрешён один точный кадровый режим на проект; Frame Echo должен быть единственным мазком на своём клипе"
        );
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        let (start, end) = crate::compose::legacy_authoring_frame_span(self, index)
            .context("Не найден интервал Program клипа Frame Echo")?;
        let authored_start = self
            .video_spans()
            .get(index)
            .context("Не найдено начало клипа Frame Echo")?
            .start_ms;
        ensure!(
            u128::from(authored_start) * u128::from(fps) == u128::from(start) * 1000
                && end.checked_sub(start) == Some(source_out - source_in),
            "Положение и длина клипа Frame Echo должны точно совпадать с кадровой сеткой Program"
        );
        if stroke.strength > 0.0 {
            crate::temporal_brush_render::check_frame_echo_budget(
                width,
                height,
                source_out - source_in,
                delay_frames,
            )?;
        }
        Ok(())
    }

    // Shared by the two local speed modes, historically ½. Reverse keeps
    // its original separate validation and wire to avoid changing old edits.
    fn validate_temporal_local_speed_target(
        &self,
        clip_id: u64,
        stroke: &TemporalStroke,
    ) -> Result<()> {
        let (TemporalMode::HalfSpeedFrames {
            fps,
            start_frame,
            end_frame,
        }
        | TemporalMode::DoubleSpeedFrames {
            fps,
            start_frame,
            end_frame,
        }) = stroke.mode
        else {
            anyhow::bail!("Ожидается мазок Temporal Brush ½ или 2×");
        };
        let name = temporal_guarded_mode_name(stroke.mode)
            .context("Ожидается мазок Temporal Brush ½ или 2×")?;
        stroke.validate()?;
        self.base
            .validate()
            .with_context(|| format!("Некорректный холст или V1 для {name}"))?;
        ensure!(
            self.temporal_enabled(clip_id) && self.base.fps == fps,
            "{name} требует обычный V1 1× и совпадающую кадровую сетку проекта 24/60/120"
        );
        let (width, height) = (self.base.width, self.base.height);
        ensure!(
            width.min(height) >= 2 && width.max(height) <= 1920 && width.min(height) <= 1080,
            "{name} поддерживает холст до 1920×1080 (или портретный до 1080×1920)"
        );
        let index = self.primary_index(clip_id)?;
        let clip = &self.base.clips[index];
        validate_relink_locator(&clip.media.path)?;
        ensure!(
            clip.media.path.extension().is_some_and(|s| {
                s.eq_ignore_ascii_case("mp4") || s.eq_ignore_ascii_case("mov")
            }),
            "{name} требует локальный исходник MP4 или MOV"
        );
        ensure!(
            clip.out_ms <= clip.media.duration_ms
                && clip.duration_ms() <= MAX_TEMPORAL_REVERSE_CLIP_MS,
            "{name} поддерживает обрезку клипа V1 до 12 секунд"
        );
        let (source_in, source_out) = reverse_trim_frames(clip.in_ms, clip.out_ms, fps)
            .with_context(|| {
                format!("Обе границы обрезки {name} должны совпадать с физическими кадрами")
            })?;
        ensure!(
            source_in <= start_frame && end_frame <= source_out,
            "Весь интервал {name} должен оставаться внутри обрезки исходника"
        );
        ensure!(
            self.track_matte.is_none()
                && clip.blur_frames == 0
                && self.motion_blur(clip_id).is_none()
                && !self.color_grades.contains_key(&clip_id)
                && self.linked_audio_for_video(clip_id).is_none()
                && self.v1_sdr_lut.as_ref().is_none_or(|lut| lut.clip_id != clip_id),
            "{name} несовместим с Track Matte, LUT, эффектами цвета/движения и отделённым звуком целевого клипа"
        );
        let predecessor = index.checked_sub(1).map(|i| self.base.clips[i].id);
        ensure!(
            !self
                .transitions
                .iter()
                .any(|edge| edge.after_id == clip_id || Some(edge.after_id) == predecessor),
            "Снимите переходы с обоих краёв клипа {name}"
        );
        ensure!(
            !self.temporal_follows.contains_key(&clip_id)
                && !self.temporal_impacts.contains_key(&clip_id),
            "{name} несовместим с привязками Follow и Impact этого клипа"
        );
        let current = self.temporal_strokes_for(clip_id);
        ensure!(
            (current.is_empty() || (current.len() == 1 && current[0].id == stroke.id))
                && self.temporal_strokes.iter().all(|(&id, strokes)| id == clip_id || !strokes.iter().any(is_temporal_exact_frame_mode)),
            "Разрешён один точный кадровый режим на проект (Reverse, ½ или 2×) как единственный мазок на своём клипе"
        );
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        let (start, end) = crate::compose::legacy_authoring_frame_span(self, index)
            .with_context(|| format!("Не найден интервал Program клипа {name}"))?;
        let authored_start = self
            .video_spans()
            .get(index)
            .with_context(|| format!("Не найдено начало клипа {name}"))?
            .start_ms;
        ensure!(
            u128::from(authored_start) * u128::from(fps) == u128::from(start) * 1000
                && end.checked_sub(start) == Some(source_out - source_in),
            "Положение и длина клипа {name} должны точно совпадать с кадровой сеткой Program"
        );
        if stroke.strength > 0.0 {
            let window = end_frame - start_frame;
            if stroke.mode.is_double_speed() {
                let count = double_speed_distinct_donors(start_frame, end_frame).context(
                    "Temporal Brush 2×: не удалось определить число физических кадров-доноров",
                )?;
                crate::temporal_brush_render::check_double_speed_donor_budget(
                    width, height, count,
                )?;
            } else {
                crate::temporal_brush_render::check_half_speed_donor_budget(
                    width,
                    height,
                    window.div_ceil(2),
                )?;
            }
            let area = u128::from(width) * u128::from(height);
            ensure!(
                area * u128::from(source_out - source_in) <= crate::temporal_brush_render::MAX_FULL_PIXEL_FRAMES
                    && area * u128::from(window) <= crate::temporal_brush_render::MAX_MASK_PIXEL_FRAMES,
                "{name}: сократите клип или окно либо уменьшите разрешение, превышен предел обработки"
            );
        }
        Ok(())
    }

    pub(crate) fn authorize_temporal_half_speed_edit(&self, after: &Timeline) -> Result<()> {
        // Keep the existing track_locks hook for both exact speed modes.
        // Using one fence also covers a same-transaction ½ ↔ 2× switch.
        let old = self
            .temporal_half_speed_binding()
            .or_else(|| self.temporal_double_speed_binding());
        let new = after
            .temporal_half_speed_binding()
            .or_else(|| after.temporal_double_speed_binding());
        let Some(name) = old
            .or(new)
            .and_then(|(_, stroke)| temporal_guarded_mode_name(stroke.mode))
        else {
            return Ok(());
        };
        let mut target_timing_changed = false;
        if let Some((id, _)) = old {
            ensure!(
                new.is_none_or(|(next, _)| next == id),
                "Сначала удалите мазок {name} с прежнего клипа V1"
            );
            let old_index = self.primary_index(id)?;
            let index = after.primary_index(id).with_context(|| {
                format!("Сначала удалите мазок {name} перед удалением клипа V1")
            })?;
            let old_clip = &self.base.clips[old_index];
            let next = &after.base.clips[index];
            ensure!(
                old_clip.media == next.media
                    && old_clip.media.path.as_os_str() == next.media.path.as_os_str(),
                "Сначала удалите мазок {name} перед заменой исходника"
            );
            let old_spans = self.video_spans();
            let new_spans = after.video_spans();
            target_timing_changed = (old_clip.in_ms, old_clip.out_ms) != (next.in_ms, next.out_ms)
                || old_spans
                    .get(old_index)
                    .map(|span| (span.start_ms, span.end_ms))
                    != new_spans
                        .get(index)
                        .map(|span| (span.start_ms, span.end_ms));
        }
        if old != new || target_timing_changed {
            self.require_editable_lane(Lane::V1)?;
            ensure!(
                self.track_locks.audio_sync.is_empty(),
                "Снимите синхронные блокировки звука перед правкой {name}"
            );
        }
        Ok(())
    }

    pub(crate) fn authorize_temporal_frame_echo_edit(&self, after: &Timeline) -> Result<()> {
        let old = self.temporal_frame_echo_binding();
        let new = after.temporal_frame_echo_binding();
        let mut target_timing_changed = false;
        if let Some((id, _)) = old {
            ensure!(
                new.is_none_or(|(next, _)| next == id),
                "Сначала удалите мазок Frame Echo с прежнего клипа V1"
            );
            let old_index = self.primary_index(id)?;
            let index = after
                .primary_index(id)
                .context("Сначала удалите мазок Frame Echo перед удалением клипа V1")?;
            let old_clip = &self.base.clips[old_index];
            let next = &after.base.clips[index];
            ensure!(
                old_clip.media == next.media
                    && old_clip.media.path.as_os_str() == next.media.path.as_os_str(),
                "Сначала удалите мазок Frame Echo перед заменой исходника"
            );
            let old_spans = self.video_spans();
            let new_spans = after.video_spans();
            target_timing_changed = (old_clip.in_ms, old_clip.out_ms) != (next.in_ms, next.out_ms)
                || old_spans
                    .get(old_index)
                    .map(|span| (span.start_ms, span.end_ms))
                    != new_spans
                        .get(index)
                        .map(|span| (span.start_ms, span.end_ms));
        }
        if old != new || target_timing_changed {
            self.require_editable_lane(Lane::V1)?;
            ensure!(
                self.track_locks.audio_sync.is_empty(),
                "Снимите синхронные блокировки звука перед правкой Frame Echo"
            );
        }
        Ok(())
    }

    pub fn set_temporal_strokes(
        &mut self,
        clip_id: u64,
        strokes: Vec<TemporalStroke>,
    ) -> Result<()> {
        if strokes.iter().any(is_temporal_exact_frame_mode) {
            self.with_validated_edit(|next| next.set_temporal_strokes_model(clip_id, strokes))
        } else {
            self.with_sync_guard(|next| next.set_temporal_strokes_model(clip_id, strokes))
        }
    }

    fn set_temporal_strokes_model(
        &mut self,
        clip_id: u64,
        strokes: Vec<TemporalStroke>,
    ) -> Result<()> {
        self.require_legacy_v1()?;
        self.primary_index(clip_id)?;
        validate_temporal_strokes(&strokes)?;
        if let Some(stroke) = strokes
            .iter()
            .find(|stroke| is_temporal_exact_frame_mode(stroke))
        {
            if stroke.mode.is_half_speed() {
                ensure!(
                    strokes.len() == 1,
                    "Temporal Brush ½ должен быть единственным мазком на клипе V1"
                );
                self.validate_temporal_half_speed_target(clip_id, stroke)?;
            } else if stroke.mode.is_double_speed() {
                ensure!(
                    strokes.len() == 1,
                    "Temporal Brush 2× должен быть единственным мазком на клипе V1"
                );
                self.validate_temporal_double_speed_target(clip_id, stroke)?;
            } else if stroke.mode.is_frame_echo() {
                ensure!(
                    strokes.len() == 1,
                    "Frame Echo должен быть единственным мазком на клипе V1"
                );
                self.validate_temporal_frame_echo_target(clip_id, stroke)?;
            } else {
                ensure!(
                    strokes.len() == 1,
                    "Temporal Reverse должен быть единственным мазком на клипе V1"
                );
                self.validate_temporal_reverse_target(clip_id, stroke)?;
            }
        }
        let other_count: usize = self
            .temporal_strokes
            .iter()
            .filter(|(id, _)| **id != clip_id)
            .map(|(_, strokes)| strokes.len())
            .sum();
        ensure!(
            other_count.saturating_add(strokes.len()) <= MAX_PROJECT_TEMPORAL_STROKES,
            "At most {MAX_PROJECT_TEMPORAL_STROKES} Temporal Brush strokes per project"
        );
        if let Some(follows) = self.temporal_follows.get_mut(&clip_id) {
            follows.retain(|id, _| strokes.iter().any(|stroke| stroke.id == *id));
            if follows.is_empty() {
                self.temporal_follows.remove(&clip_id);
            }
        }
        if let Some(links) = self.temporal_impacts.get_mut(&clip_id) {
            links.retain(|id, _| strokes.iter().any(|stroke| stroke.id == *id));
            if links.is_empty() {
                self.temporal_impacts.remove(&clip_id);
            }
        }
        if strokes.is_empty() {
            self.temporal_strokes.remove(&clip_id);
        } else {
            // Draw order specifies overlap precedence. Do not sort strokes.
            self.temporal_strokes.insert(clip_id, strokes);
        }
        Ok(())
    }

    pub(crate) fn active_temporal_strokes(&self, clip: &Clip) -> Vec<TemporalStroke> {
        if !self.temporal_enabled(clip.id) {
            return Vec::new();
        }
        self.temporal_strokes_for(clip.id)
            .iter()
            .filter_map(|stroke| stroke.trimmed_local(clip.in_ms, clip.out_ms))
            .collect()
    }

    /// True only for authored graphs carrying published Transition Lab controls.
    /// Their graph schema stays unchanged; a saved project must explicitly
    /// require support for the added authoring metadata.
    fn has_published_transition_parameters(&self) -> bool {
        self.transition_graphs
            .values()
            .any(|preset| !preset.published.is_empty())
    }

    fn has_animated_transition_parameters(&self) -> bool {
        self.transition_graphs
            .values()
            .any(|preset| preset.animation.is_some())
    }

    fn has_animated_constant_transition(&self) -> bool {
        self.transition_graphs
            .values()
            .any(|preset| preset.version == ANIMATED_CONSTANT_PRESET_VERSION)
    }

    fn has_temporal_frame_echo_ramp(&self) -> bool {
        self.temporal_strokes.values().flatten().any(|stroke| {
            matches!(
                stroke.mode,
                TemporalMode::FrameEcho {
                    mix_end_permille: Some(_),
                    ..
                }
            )
        })
    }

    fn has_weight_combine_transitions(&self) -> bool {
        self.transition_graphs
            .values()
            .any(|preset| preset.version == WEIGHT_COMBINE_PRESET_VERSION)
    }

    /// The envelope is determined by the actual typed same-seam pair,
    /// not two independent features and not current access to the originals.
    fn twin_mix_curve_count(&self) -> usize {
        self.motion_transitions
            .keys()
            .filter(|&&id| self.transition_graph(id).is_some_and(is_twin_mix_curve))
            .take(2)
            .count()
    }

    /// Keep vanilla saves readable by Kadrs 0.12/0.13; older applications
    /// refuse variant data they cannot correctly render rather than drop it.
    pub(crate) fn project_schema_version(&self) -> u32 {
        if self.twin_mix_curve_count() != 0 {
            TWIN_MIX_CURVE_VERSION
        } else {
            self.prior_project_schema_version()
        }
    }

    /// The complete v1–63 selection, also needed inside the v64 envelope.
    fn prior_project_schema_version(&self) -> u32 {
        if self.angle_alignment.is_some() {
            ANGLE_ALIGNMENT_VERSION
        } else if !self.motion_source_paced.is_empty() {
            MOTION_SOURCE_PACE_VERSION
        } else if self.has_rigged_transparent_scene_background() {
            RIGGED_TRANSPARENT_SCENE_VERSION
        } else if self.has_animated_transparent_scene_background() {
            ANIMATED_TRANSPARENT_SCENE_VERSION
        } else if self.has_transparent_scene_background() {
            TRANSPARENT_SCENE_VERSION
        } else if self.motion_stabilize.is_some() {
            MOTION_STABILIZE_VERSION
        } else if self.impact_x_displacement.is_some() {
            IMPACT_X_PROJECT_VERSION
        } else if crate::transition_hold::has_hold(self) {
            OUTGOING_HOLD_PROJECT_VERSION
        } else if !self.impact_flash_offsets.is_empty() {
            IMPACT_FLASH_OFFSET_VERSION
        } else if self.has_temporal_frame_echo_ramp() {
            TEMPORAL_FRAME_ECHO_RAMP_VERSION
        } else if self.has_animated_constant_transition() {
            ANIMATED_CONSTANT_TRANSITION_VERSION
        } else if self.temporal_frame_echo_binding().is_some() {
            TEMPORAL_FRAME_ECHO_VERSION
        } else if !self.impact_duck_offsets.is_empty() {
            IMPACT_DUCK_OFFSET_VERSION
        } else if self.pip_chroma_rectangle().is_some() {
            PIP_CHROMA_RECTANGLE_VERSION
        } else if self.pip_chroma.is_some() {
            PIP_CHROMA_VERSION
        } else if self.has_weight_combine_transitions() {
            WEIGHT_COMBINE_TRANSITION_VERSION
        } else if self.a1_bell_compressor_chain().is_some() {
            A1_BELL_COMPRESSOR_CHAIN_VERSION
        } else if self.a1_compressor.is_some() {
            A1_COMPRESSOR_VERSION
        } else if self.temporal_double_speed_binding().is_some() {
            TEMPORAL_DOUBLE_SPEED_VERSION
        } else if self.temporal_half_speed_binding().is_some() {
            TEMPORAL_HALF_SPEED_VERSION
        } else if self.a1_bell_eq.is_some() {
            A1_BELL_EQ_VERSION
        } else if self.source_relink_group_pin.is_some() {
            SOURCE_RELINK_GROUP_VERSION
        } else if self.source_relink_pin.is_some() {
            SOURCE_RELINK_VERSION
        } else if let Some(binding) = self.hfr_pitch_audio {
            match binding.input {
                HfrPitchAudioInput::Pcm16 => HFR_PITCH_AUDIO_VERSION,
                HfrPitchAudioInput::AacLc => HFR_PITCH_AAC_VERSION,
            }
        } else if self.a1_gain_envelope.is_some() {
            A1_GAIN_ENVELOPE_VERSION
        } else if self.has_temporal_reverse() {
            TEMPORAL_REVERSE_VERSION
        } else if self.v1_sdr_lut.is_some() {
            if self.native_v1.is_some() {
                NATIVE_SDR_LUT_VERSION
            } else {
                SDR_LUT_VERSION
            }
        } else if !self.event_markers.is_empty() {
            EVENT_MARKERS_VERSION
        } else if self.track_matte.is_some() {
            TRACK_MATTE_VERSION
        } else if self.has_animated_transition_parameters() {
            ANIMATED_TRANSITION_VERSION
        } else if self.has_published_transition_parameters() {
            PUBLISHED_TRANSITION_VERSION
        } else if !self.temporal_impacts.is_empty() {
            TEMPORAL_IMPACT_VERSION
        } else if self.has_temporal_follow() {
            TEMPORAL_FOLLOW_VERSION
        } else if self.has_motion_transitions() {
            MOTION_TRANSITION_VERSION
        } else if self.has_motion_source_clock() {
            MOTION_SOURCE_CLOCK_VERSION
        } else if self.has_motion_similarity() {
            MOTION_SIMILARITY_VERSION
        } else if !self.impact_chroma.is_empty() {
            IMPACT_CHROMA_VERSION
        } else if self.has_scene_materials() {
            SCENE_MATERIAL_VERSION
        } else if self.has_manual_scene_rig_rotations() {
            SCENE_RIG_ROTATION_VERSION
        } else if self.has_manual_scene_rig_offsets() {
            SCENE_RIG_OFFSET_VERSION
        } else if self.has_imported_scene_skins() {
            SCENE_RIG_VERSION
        } else if self.has_imported_scene_meshes() {
            SCENE_MESH_VERSION
        } else if !self.track_locks.is_empty() {
            TRACK_LOCKS_VERSION
        } else if self.native_v1.is_some() {
            NATIVE_V1_VERSION
        } else if self.has_scene_animation() {
            SCENE_ANIMATION_VERSION
        } else if !self.scenes3d.is_empty() || !self.scene_clips.is_empty() {
            SCENE_3D_VERSION
        } else if !self.detached_audio.is_empty() {
            DETACHED_AUDIO_VERSION
        } else if !self.transition_graphs.is_empty() {
            TRANSITION_GRAPH_VERSION
        } else if !self.temporal_strokes.is_empty() {
            TEMPORAL_VERSION
        } else if !self.beat_markers.is_empty() {
            RHYTHM_VERSION
        } else if self.impact_pulses.is_empty() {
            10
        } else {
            IMPACT_VERSION
        }
    }

    /// A typed similarity profile needs v26 irrespective of strength or
    /// enabled channels. Disabling an effect never strips its stored values.
    pub fn has_motion_similarity(&self) -> bool {
        self.motion_bindings
            .values()
            .any(|binding| binding.profile.similarity.is_some())
    }

    /// Exact observed source ticks change the timing contract even if they
    /// are not currently rendered. Ordinary V1/V2 data remain in v10/v26.
    pub fn has_motion_source_clock(&self) -> bool {
        self.motion_bindings
            .values()
            .any(|binding| binding.profile.source_clock().is_some())
    }

    /// Embedded base-color assets require v24 even before placement,
    /// independently of their gain, rigs, or any of the edit key layers.
    pub fn has_scene_materials(&self) -> bool {
        self.scenes3d
            .values()
            .any(|scene| !scene.mesh_materials.is_empty())
    }

    /// A stored manual joint orientation requires v23, even if it is an
    /// identity quaternion, outside the visible trim, or in an unplaced scene.
    pub fn has_manual_scene_rig_rotations(&self) -> bool {
        self.scenes3d
            .values()
            .any(|scene| !scene.mesh_rig_rotations.is_empty())
    }

    /// Stored additive joint keys require v22, even on an unplaced scene
    /// or at times outside its current S1 trims. This checks authored data,
    /// not whether a pose visibly moves or imported motion is enabled.
    pub fn has_manual_scene_rig_offsets(&self) -> bool {
        self.scenes3d
            .values()
            .any(|scene| !scene.mesh_rig_offsets.is_empty())
    }

    /// Store joints and weights only in the version that can evaluate them.
    /// This also covers unplaced assets and animation amount equal to zero.
    pub fn has_imported_scene_skins(&self) -> bool {
        self.scenes3d
            .values()
            .any(|scene| !scene.mesh_rigs.is_empty())
    }

    /// Stored imported geometry requires v20 even before its first S1 placement.
    pub fn has_imported_scene_meshes(&self) -> bool {
        self.scenes3d
            .values()
            .any(|scene| !scene.mesh_assets.is_empty())
    }

    /// The authored flag requires the new format even before S1 placement.
    fn has_transparent_scene_background(&self) -> bool {
        self.scenes3d.values().any(|scene| scene.transparent_background)
    }

    fn has_animated_transparent_scene_background(&self) -> bool {
        self.scenes3d
            .values()
            .any(SceneDocument::has_animated_transparent_background)
    }

    fn has_rigged_transparent_scene_background(&self) -> bool {
        self.scenes3d
            .values()
            .any(SceneDocument::has_rigged_transparent_background)
    }

    fn has_scene_animation(&self) -> bool {
        self.scenes3d
            .values()
            .any(|scene| !scene.animation.is_empty())
    }

    pub fn fresh_id(&self) -> Result<u64> {
        self.ids()
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("No more timeline item IDs are available")
    }

    /// Create an unplaced, path-free editable asset. Its resource ID is
    /// separate from timeline item IDs and does not change programme length.
    pub fn new_scene_3d(&mut self, name: String) -> Result<SceneId> {
        ensure!(
            self.scenes3d.len() < MAX_SCENES_3D,
            "At most {MAX_SCENES_3D} 3D scene assets are supported"
        );
        let id = SceneId(
            self.scenes3d
                .keys()
                .next_back()
                .map_or(0, |id| id.0)
                .checked_add(1)
                .context("No more 3D scene asset IDs are available")?,
        );
        let document = SceneDocument::new(id, name);
        document.validate()?;
        self.edit_scene_lane(|timeline| {
            timeline.scenes3d.insert(id, document);
            Ok(id)
        })
    }

    /// Edit one live asset while retaining every instance's source and
    /// timeline ranges. Real edits compare-and-swap the supplied revision;
    /// replaying identical content is an exact no-op.
    pub fn update_scene_3d(&mut self, id: SceneId, mut document: SceneDocument) -> Result<()> {
        let old = self
            .scenes3d
            .get(&id)
            .with_context(|| format!("3D scene asset {} does not exist", id.0))?;
        ensure!(document.id == id, "Cannot change a 3D scene asset ID");
        let from_revision = document.revision;
        document.revision = old.revision;
        if &document == old {
            return Ok(());
        }
        ensure!(
            from_revision == old.revision,
            "3D scene was edited since this version opened; reopen the latest revision"
        );
        document.revision = old
            .revision
            .checked_add(1)
            .context("3D scene revision overflow")?;
        self.edit_scene_lane(|timeline| {
            timeline.scenes3d.insert(id, document);
            Ok(())
        })
    }

    pub fn add_scene_clip(
        &mut self,
        scene_id: SceneId,
        start_ms: u64,
        in_ms: u64,
        out_ms: u64,
    ) -> Result<u64> {
        ensure!(
            self.scene_clips.len() < MAX_SCENE_CLIPS,
            "At most {MAX_SCENE_CLIPS} S1 clips are supported"
        );
        let id = self.fresh_id()?;
        self.edit_scene_lane(|timeline| {
            timeline.scene_clips.push(SceneClip {
                id,
                scene_id,
                start_ms,
                in_ms,
                out_ms,
            });
            Ok(id)
        })
    }

    pub fn edit_scene_clip(
        &mut self,
        id: u64,
        start_ms: u64,
        in_ms: u64,
        out_ms: u64,
    ) -> Result<()> {
        let index = self.scene_clip_index(id)?;
        let clip = self.scene_clips[index];
        let candidate = SceneClip {
            start_ms,
            in_ms,
            out_ms,
            ..clip
        };
        if candidate == clip {
            return Ok(());
        }
        self.edit_scene_lane(|timeline| {
            timeline.scene_clips[index] = candidate;
            Ok(())
        })
    }

    pub fn remove_scene_clip(&mut self, id: u64) -> Result<()> {
        let index = self.scene_clip_index(id)?;
        self.edit_scene_lane(|timeline| {
            timeline.scene_clips.remove(index);
            Ok(())
        })
    }

    pub fn remove_scene_3d(&mut self, id: SceneId) -> Result<()> {
        ensure!(
            self.scenes3d.contains_key(&id),
            "3D scene asset {} does not exist",
            id.0
        );
        ensure!(
            !self.scene_clips.iter().any(|clip| clip.scene_id == id),
            "Remove the placements of 3D scene {} from S1 before deleting the asset",
            id.0
        );
        self.edit_scene_lane(|timeline| {
            timeline.scenes3d.remove(&id);
            Ok(())
        })
    }

    /// Active authored S1 instance; at a touching boundary the right clip
    /// owns that timestamp. Empty spans and gaps have no S1 coverage.
    pub fn scene_clip_at(&self, ms: u64) -> Option<&SceneClip> {
        let index = self
            .scene_clips
            .partition_point(|clip| clip.start_ms <= ms)
            .checked_sub(1)?;
        let clip = &self.scene_clips[index];
        clip.source_ms_at(ms).map(|_| clip)
    }

    fn scene_clip_index(&self, id: u64) -> Result<usize> {
        self.scene_clips
            .iter()
            .position(|clip| clip.id == id)
            .with_context(|| format!("S1 clip {id} does not exist"))
    }

    fn edit_scene_lane<T>(&mut self, edit: impl FnOnce(&mut Timeline) -> Result<T>) -> Result<T> {
        let mut candidate = self.clone();
        let value = edit(&mut candidate)?;
        candidate
            .scene_clips
            .sort_unstable_by_key(|clip| (clip.start_ms, clip.id));
        candidate.validate()?;
        *self = candidate;
        Ok(value)
    }

    fn validate_scenes_3d(&self) -> Result<()> {
        ensure!(
            self.scenes3d.len() <= MAX_SCENES_3D && self.scene_clips.len() <= MAX_SCENE_CLIPS,
            "Project exceeds the 3D asset ({MAX_SCENES_3D}) or S1 placement ({MAX_SCENE_CLIPS}) limit"
        );
        let (mut asset_count, mut vertices, mut triangles) = (0usize, 0usize, 0usize);
        let mut rig_count = 0usize;
        let mut material_budget = ProjectMaterialBudget::default();
        for (&id, scene) in &self.scenes3d {
            ensure!(
                id == scene.id,
                "3D scene asset key does not match document ID {}",
                scene.id.0
            );
            scene
                .validate()
                .with_context(|| format!("Invalid 3D scene asset {}", id.0))?;
            material_budget.account(&scene.mesh_materials)?;
            rig_count = rig_count.saturating_add(scene.mesh_rigs.len());
            ensure!(
                rig_count <= MAX_PROJECT_RIGS,
                "Лимит скелетных ресурсов проекта: до {MAX_PROJECT_RIGS}"
            );
            asset_count = asset_count.saturating_add(scene.mesh_assets.len());
            for mesh in scene.mesh_assets.values() {
                vertices = vertices.saturating_add(mesh.positions.len());
                triangles = triangles.saturating_add(mesh.triangles.len());
            }
            ensure!(
                asset_count <= MAX_PROJECT_MESH_ASSETS
                    && vertices <= MAX_PROJECT_MESH_VERTICES
                    && triangles <= MAX_PROJECT_MESH_TRIANGLES,
                "Лимит геометрии проекта: до {MAX_PROJECT_MESH_ASSETS} ресурсов, {MAX_PROJECT_MESH_VERTICES} вершин и {MAX_PROJECT_MESH_TRIANGLES} треугольников"
            );
        }
        let mut previous_end = 0;
        for clip in &self.scene_clips {
            let scene = self.scenes3d.get(&clip.scene_id).with_context(|| {
                format!(
                    "S1 clip {} refers to missing 3D scene asset {}",
                    clip.id, clip.scene_id.0
                )
            })?;
            let end = clip
                .checked_end_ms()
                .with_context(|| format!("Invalid range for S1 clip {}", clip.id))?;
            ensure!(
                clip.out_ms <= scene.duration_ms,
                "S1 clip {} is trimmed outside its 3D asset (0–{} ms)",
                clip.id,
                scene.duration_ms
            );
            ensure!(
                end <= MAX_SCENE_TIMELINE_MS,
                "S1 clips must end within the first 24 hours"
            );
            ensure!(
                clip.start_ms >= previous_end,
                "S1 clips must be sorted and cannot overlap; check clip {}",
                clip.id
            );
            previous_end = end;
        }
        Ok(())
    }

    /// The lane item replacing this V1 source's built-in audio; a muted
    /// destination still replaces the source and must not play it twice.
    pub fn linked_audio_for_video(&self, video_id: u64) -> Option<u64> {
        self.detached_audio
            .iter()
            .find_map(|(&audio_id, link)| (link.video_id == video_id).then_some(audio_id))
    }

    /// Detach the probed absolute audio stream into an enabled free lane.
    /// No source bytes are changed. Initially, the lane has the same source
    /// range, timeline placement and gain as the ordinary V1 source.
    pub fn detach_source_audio(
        &mut self,
        video_id: u64,
        stream_index: u32,
        track: u8,
    ) -> Result<u64> {
        self.with_sync_guard(|next| next.detach_source_audio_model(video_id, stream_index, track))
    }

    fn detach_source_audio_model(
        &mut self,
        video_id: u64,
        stream_index: u32,
        track: u8,
    ) -> Result<u64> {
        self.require_legacy_v1()?;
        self.require_editable_lane(Lane::Audio(track))?;
        self.validate()?;
        ensure!(
            self.detached_audio.len() < MAX_DETACHED_AUDIO_LINKS,
            "At most {MAX_DETACHED_AUDIO_LINKS} detached audio items are supported"
        );
        self.ensure_video_not_linked(video_id)?;
        ensure!(
            self.is_track_enabled(TrackKind::Audio, track),
            "Choose an existing enabled audio track to detach the source audio"
        );

        let index = self.primary_index(video_id)?;
        let clip = &self.base.clips[index];
        let span = self.video_spans()[index];
        let audio_id = self.fresh_id()?;
        self.audio.push(AudioClip {
            id: audio_id,
            path: clip.media.path.clone(),
            source_duration_ms: clip.media.duration_ms,
            in_ms: clip.in_ms,
            out_ms: clip.out_ms,
            start_ms: span.start_ms,
            gain: clip.volume,
            track,
        });
        self.detached_audio.insert(
            audio_id,
            DetachedAudioLink {
                video_id,
                stream_index,
                anchor_start_ms: span.start_ms,
                anchor_end_ms: span.end_ms,
            },
        );
        if let Err(error) = self.validate() {
            self.audio.pop();
            self.detached_audio.remove(&audio_id);
            return Err(error);
        }
        Ok(audio_id)
    }

    /// Edit the half-open audio trim, position, and gain together or not at
    /// all. Source handles outside the picture trim are available. For a
    /// synced J-cut, move source-in and timeline-start by the same amount;
    /// independent offset/slip is permitted and intentionally changes sync.
    pub fn update_detached_audio(
        &mut self,
        audio_id: u64,
        in_ms: u64,
        out_ms: u64,
        start_ms: u64,
        gain: f32,
    ) -> Result<()> {
        self.with_sync_guard(|next| {
            next.update_detached_audio_model(audio_id, in_ms, out_ms, start_ms, gain)
        })
    }

    fn update_detached_audio_model(
        &mut self,
        audio_id: u64,
        in_ms: u64,
        out_ms: u64,
        start_ms: u64,
        gain: f32,
    ) -> Result<()> {
        let index = self.detached_audio_index(audio_id)?;
        let mut candidate = self.audio[index].clone();
        candidate.in_ms = in_ms;
        candidate.out_ms = out_ms;
        candidate.start_ms = start_ms;
        candidate.gain = gain;
        if candidate == self.audio[index] {
            return Ok(());
        }
        self.require_editable_lane(Lane::Audio(candidate.track))?;
        let previous = std::mem::replace(&mut self.audio[index], candidate);
        if let Err(error) = self.validate() {
            self.audio[index] = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Remove only the detached lane item. The original V1 gain was never
    /// changed by detaching or editing that lane and becomes audible again.
    pub fn restore_source_audio(&mut self, audio_id: u64) -> Result<()> {
        self.with_sync_guard(|next| next.restore_source_audio_model(audio_id))
    }

    fn restore_source_audio_model(&mut self, audio_id: u64) -> Result<()> {
        let index = self.detached_audio_index(audio_id)?;
        self.require_editable_lane(Lane::V1)?;
        self.require_editable_lane(Lane::Audio(self.audio[index].track))?;
        let audio = self.audio.remove(index);
        let link = self.detached_audio.remove(&audio_id).expect("checked link");
        if let Err(error) = self.validate() {
            self.audio.insert(index, audio);
            self.detached_audio.insert(audio_id, link);
            return Err(error);
        }
        Ok(())
    }

    fn detached_audio_index(&self, audio_id: u64) -> Result<usize> {
        ensure!(
            self.detached_audio.contains_key(&audio_id),
            "Audio item {audio_id} is not detached V1 source audio"
        );
        self.audio
            .iter()
            .position(|audio| audio.id == audio_id)
            .with_context(|| format!("Detached audio lane item {audio_id} is missing"))
    }

    fn ensure_video_not_linked(&self, video_id: u64) -> Result<()> {
        ensure!(
            self.linked_audio_for_video(video_id).is_none(),
            "Restore the detached source audio of V1 clip {video_id} before editing its picture timing"
        );
        Ok(())
    }

    /// A cue's anchor detects ripples, but cannot distinguish raw same-length
    /// source trims. Editors must use this guarded trim, rather than Project::trim
    /// on the publicly readable base, to preserve the owning source range.
    pub fn trim_video(&mut self, index: usize, in_ms: u64, out_ms: u64) -> Result<()> {
        self.require_legacy_v1()?;
        let clip = self
            .base
            .clips
            .get(index)
            .with_context(|| format!("Clip index {index} is out of range"))?;
        if (clip.in_ms, clip.out_ms) == (in_ms, out_ms) {
            return Ok(());
        }
        self.ensure_video_not_linked(clip.id)?;
        self.edit_video_sequence(None, |base| base.trim(index, in_ms, out_ms))
    }

    pub fn remove_video(&mut self, index: usize) -> Result<()> {
        self.require_legacy_v1()?;
        let clip = self
            .base
            .clips
            .get(index)
            .with_context(|| format!("Clip index {index} is out of range"))?;
        self.ensure_video_not_linked(clip.id)?;
        ensure!(
            !self.temporal_reverse_on(clip.id),
            "Сначала удалите мазок Temporal Reverse, затем удалите его клип"
        );
        if let Some(name) = self.temporal_guarded_mode_name(clip.id) {
            anyhow::bail!("Сначала удалите мазок {name}, затем удалите его клип");
        }
        self.edit_video_sequence(Some(clip.id), |base| base.remove(index))
    }

    pub fn reorder_video(&mut self, from: usize, to: usize) -> Result<()> {
        self.require_legacy_v1()?;
        let clip = self
            .base
            .clips
            .get(from)
            .with_context(|| format!("Clip index {from} is out of range"))?;
        if from == to {
            return Ok(());
        }
        self.ensure_video_not_linked(clip.id)?;
        self.edit_video_sequence(None, |base| base.move_clip(from, to))
    }

    fn edit_video_sequence(
        &mut self,
        deleting_id: Option<u64>,
        edit: impl FnOnce(&mut Project) -> Result<()>,
    ) -> Result<()> {
        let mut next = self.clone();
        edit(&mut next.base)?;
        if next
            .v1_sdr_lut
            .as_ref()
            .is_some_and(|lut| Some(lut.clip_id) == deleting_id)
        {
            // Only an explicit successful deletion of the owner clears the
            // assignment. Generic repairs and raw state changes never do.
            next.v1_sdr_lut = None;
        }
        next.repair_tracks_fx();
        next.repair_transitions();
        next.validate()?;
        authorize_edit(self, &next)?;
        *self = next;
        Ok(())
    }

    /// Base video and all additional lanes share one ID namespace.
    pub fn append_video(&mut self, media: Media) -> Result<u64> {
        self.with_sync_guard(|next| next.append_video_model(media))
    }

    fn append_video_model(&mut self, media: Media) -> Result<u64> {
        self.require_legacy_v1()?;
        let id = self.fresh_id()?;
        let transitions = self.effective_transitions();
        self.primary_duration_checked(&self.v1_gaps, &transitions)?
            .checked_add(media.duration_ms)
            .context("V1 timeline duration exceeds u64 milliseconds")?;
        self.base.append(media)?;
        self.base.clips.last_mut().expect("append succeeded").id = id;
        // A reused highest ID must not inherit stale clip metadata.
        self.motion_transitions.remove(&id);
        self.v1_gaps.remove(&id);
        self.primary_retimes.remove(&id);
        self.speed_curves.remove(&id);
        self.color_grades.remove(&id);
        self.motion_blurs.remove(&id);
        self.temporal_strokes.remove(&id);
        self.temporal_follows.remove(&id);
        self.temporal_impacts.remove(&id);
        self.transition_projections.remove(&id);
        self.transition_graphs.remove(&id);
        self.title_styles.remove(&id);
        self.transitions = transitions;
        self.repair_transitions();
        Ok(id)
    }

    /// Keep a transition to the following clip at its original seam on a split.
    pub fn split_video(&mut self, index: usize, source_ms: u64) -> Result<u64> {
        self.with_sync_guard(|next| next.split_video_model(index, source_ms))
    }

    fn split_video_model(&mut self, index: usize, source_ms: u64) -> Result<u64> {
        self.require_legacy_v1()?;
        ensure!(
            !crate::transition_hold::has_hold(self),
            "Сначала снимите стоп-кадр A: деление клипов его стыка не поддерживается"
        );
        let left_id = self
            .base
            .clips
            .get(index)
            .with_context(|| format!("Clip index {index} is out of range"))?
            .id;
        ensure!(
            self.v1_sdr_lut
                .as_ref()
                .is_none_or(|lut| lut.clip_id != left_id),
            "Сначала снимите SDR LUT: разделение назначенного клипа V1 пока не поддерживается"
        );
        ensure!(
            !self.temporal_reverse_on(left_id),
            "Сначала удалите мазок Temporal Reverse: разделение его клипа не поддерживается"
        );
        if let Some(name) = self.temporal_guarded_mode_name(left_id) {
            anyhow::bail!("Сначала удалите мазок {name}: разделение его клипа не поддерживается");
        }
        ensure!(
            self.speed_curve(left_id).is_none() && self.primary_retime(left_id).is_identity(),
            "Clear Speed, Reverse, Freeze, or the Speed Curve before splitting this V1 clip"
        );
        self.ensure_video_not_linked(left_id)?;
        let predecessor = index.checked_sub(1).and_then(|i| self.base.clips.get(i));
        let touches_curve = |id| {
            self.transition_graph(id)
                .is_some_and(|preset| preset.animation.is_some())
        };
        ensure!(
            !touches_curve(left_id) && !predecessor.is_some_and(|clip| touches_curve(clip.id)),
            "Сначала снимите анимацию стыка Transition Lab: деление его клипов пока не поддерживается"
        );
        let right_source_end = self.base.clips[index].out_ms;
        let right_temporal: Vec<_> = self
            .temporal_strokes_for(left_id)
            .iter()
            .filter(|stroke| stroke.end_ms > source_ms && stroke.start_ms < right_source_end)
            .cloned()
            .collect();
        let retained: usize = self.temporal_strokes.values().map(Vec::len).sum();
        ensure!(
            retained.saturating_add(right_temporal.len()) <= MAX_PROJECT_TEMPORAL_STROKES,
            "Clear some Temporal Brush strokes before splitting this clip; the project limit would be exceeded"
        );
        let id = self.fresh_id()?;
        let previous = (
            self.base.clone(),
            self.v1_gaps.clone(),
            self.transitions.clone(),
            self.transition_projections.clone(),
            self.transition_graphs.clone(),
            self.motion_transitions.clone(),
            self.primary_retimes.clone(),
            self.speed_curves.clone(),
        );
        self.base.split(index, source_ms)?;
        self.base.clips[index + 1].id = id;
        self.v1_gaps.remove(&id);
        self.primary_retimes.remove(&id);
        self.speed_curves.remove(&id);
        self.transitions.retain(|t| t.after_id != id);
        self.transition_projections.remove(&id);
        if let Some(projection) = self.transition_projections.remove(&left_id) {
            self.transition_projections.insert(id, projection);
        }
        self.transition_graphs.remove(&id);
        if let Some(graph) = self.transition_graphs.remove(&left_id) {
            self.transition_graphs.insert(id, graph);
        }
        // The new left clip has a different source range/identity. Refit it
        // explicitly; the old evidence stays available only in Undo/branches.
        self.motion_transitions.remove(&id);
        self.motion_transitions.remove(&left_id);
        for transition in &mut self.transitions {
            if transition.after_id == left_id {
                transition.after_id = id;
            }
        }
        self.repair_transitions();
        if let Err(error) = self.validate_primary(&self.v1_gaps, &self.transitions) {
            (
                self.base,
                self.v1_gaps,
                self.transitions,
                self.transition_projections,
                self.transition_graphs,
                self.motion_transitions,
                self.primary_retimes,
                self.speed_curves,
            ) = previous;
            return Err(error);
        }
        if let Some(grade) = self.color_grades.get(&left_id).copied() {
            self.color_grades.insert(id, grade);
        } else {
            self.color_grades.remove(&id);
        }
        if let Some(settings) = self.motion_blur(left_id).copied() {
            // New ID: settings are inherited, but frame history is clip-local.
            self.motion_blurs.insert(id, settings);
        } else {
            self.motion_blurs.remove(&id);
        }
        self.title_styles.remove(&id);
        self.temporal_strokes.remove(&id);
        // A split creates a new source trim/ID. Keep left evidence for
        // inspection but never copy it to the new right clip automatically.
        self.temporal_follows.remove(&id);
        self.temporal_impacts.remove(&id);
        if !right_temporal.is_empty() {
            // Preserve the temporal gain for strokes retained by the ordinary
            // right-clip split policy. Pulse clock is global, not a source pose.
            let linked: BTreeMap<_, _> = right_temporal
                .iter()
                .filter_map(|stroke| {
                    self.temporal_impact(left_id, stroke.id)
                        .map(|binding| (stroke.id, binding))
                })
                .collect();
            if !linked.is_empty() {
                self.temporal_impacts.insert(id, linked);
            }
            self.temporal_strokes.insert(id, right_temporal);
        }
        Ok(id)
    }

    /// A transition and the clear source handle in each participating clip
    /// must each occupy at least one full output frame in integer milliseconds.
    pub fn min_transition_ms(&self) -> u64 {
        1_000_u64.div_ceil(u64::from(self.base.fps.max(1)))
    }

    /// Maximum possible replacement length without changing neighboring transitions.
    /// None means there is no usable seam or too little material.
    pub fn max_transition_ms(&self, after_id: u64) -> Option<u64> {
        if self.native_v1.is_some() || self.track_locks.v1_edit {
            return None;
        }
        let index = self
            .base
            .clips
            .iter()
            .position(|clip| clip.id == after_id)?;
        let left = self.base.clips.get(index)?;
        let right = self.base.clips.get(index.checked_add(1)?)?;
        if self.gap_before(right.id) != 0
            || self.linked_audio_for_video(left.id).is_some()
            || self.linked_audio_for_video(right.id).is_some()
        {
            return None;
        }
        let effective = self.effective_transitions();
        let overlap_after = |id| {
            effective
                .iter()
                .find(|t| t.after_id == id)
                .map_or(0, |t| t.duration_ms)
        };
        let incoming = index
            .checked_sub(1)
            .map_or(0, |prev| overlap_after(self.base.clips[prev].id));
        let outgoing = overlap_after(right.id);
        let frame = self.min_transition_ms();
        let max = MAX_TRANSITION_MS
            .min(
                self.primary_clip_duration(left)
                    .saturating_sub(frame)
                    .saturating_sub(incoming),
            )
            .min(
                self.primary_clip_duration(right)
                    .saturating_sub(frame)
                    .saturating_sub(outgoing),
            );
        (max >= frame).then_some(max)
    }

    /// A flat or absent seam has no effective projective settings.
    pub fn transition_projection(&self, after_id: u64) -> TransitionProjection {
        if self
            .transitions
            .iter()
            .any(|t| t.after_id == after_id && t.kind.is_projective())
        {
            self.transition_projections
                .get(&after_id)
                .copied()
                .unwrap_or_default()
        } else {
            TransitionProjection::default()
        }
    }

    /// Payload of the current Transition Lab seam, if it is authored.
    /// A detached preset is invalid and is never exposed as a live graph.
    pub fn transition_graph(&self, after_id: u64) -> Option<&TransitionPreset> {
        self.transitions
            .iter()
            .any(|t| t.after_id == after_id && t.kind == TransitionKind::Graph)
            .then(|| self.transition_graphs.get(&after_id))
            .flatten()
    }

    /// Read a saved edit even when corrected motion cannot currently render.
    /// The compiler separately checks current context and original-source stamps.
    pub fn motion_transition(&self, after_id: u64) -> Option<&MotionTransition> {
        self.motion_transitions.get(&after_id)
    }

    pub fn has_motion_transitions(&self) -> bool {
        !self.motion_transitions.is_empty()
    }

    /// A motion draft is detached from the project until this one picture-only
    /// transaction. Verify current clips and local content before any mutation.
    pub fn set_motion_transition(
        &mut self,
        after_id: u64,
        binding: Option<MotionTransition>,
    ) -> Result<()> {
        if binding.is_some()
            && self.transition_graph(after_id).is_some_and(is_twin_mix_curve)
        {
            return self.with_validated_edit(|next| {
                next.set_motion_transition_model(after_id, binding)
            });
        }
        self.set_motion_transition_model(after_id, binding)
    }

    fn set_motion_transition_model(
        &mut self,
        after_id: u64,
        binding: Option<MotionTransition>,
    ) -> Result<()> {
        if binding.is_none() && !self.motion_transitions.contains_key(&after_id) {
            return Ok(());
        }
        self.require_editable_lane(Lane::V1)?;
        if let Some(binding) = binding {
            ensure!(
                self.transition_graph(after_id)
                    .is_none_or(|preset| preset.outgoing_hold.is_none()),
                "Сначала снимите стоп-кадр A: Twin Drift нельзя применить на том же стыке"
            );
            ensure!(
                !self.transition_graph(after_id).is_some_and(|preset| preset.version == WEIGHT_COMBINE_PRESET_VERSION),
                "Twin Drift пока не поддерживает комбинирование масок на том же стыке Transition Lab"
            );
            ensure!(
                self.transition_graph(after_id).is_none_or(supports_twin_drift_graph),
                "На одном стыке Twin Drift поддерживает только статический граф или прямую кривую Mix A/B"
            );
            binding
                .validate()
                .context("Invalid measured motion transition")?;
            let pair = review_pair(self, after_id)?;
            ensure!(
                binding.matches_timeline(self, after_id),
                "Изменились исходники, границы, перекрытие или FPS. Повторите анализ стыка."
            );
            ensure!(
                binding.sources_match(&pair),
                "Локальный источник изменился после анализа. Повторите анализ стыка."
            );
            ensure!(
                self.motion_transitions.contains_key(&after_id)
                    || self.motion_transitions.len() < MAX_TRANSITION_GRAPHS,
                "At most {MAX_TRANSITION_GRAPHS} measured motion transitions"
            );
            self.motion_transitions.insert(after_id, binding);
        } else {
            self.motion_transitions.remove(&after_id);
        }
        Ok(())
    }

    /// Install a complete typed graph and overlap atomically. Both geometry
    /// and preset reachability (A and B) are validated before editing the seam.
    pub fn set_transition_graph(
        &mut self,
        after_id: u64,
        duration_ms: u64,
        preset: TransitionPreset,
    ) -> Result<()> {
        self.commit_transition(
            after_id,
            Some((
                TransitionKind::Graph,
                duration_ms,
                TransitionProjection::default(),
            )),
            Some(preset),
        )
    }

    /// Preserve 3D settings, or use defaults when making a flat seam 3D.
    /// For Graph, this geometry-only API can resize an existing authored graph
    /// but cannot create one without calling set_transition_graph.
    pub fn set_transition(
        &mut self,
        after_id: u64,
        choice: Option<(TransitionKind, u64)>,
    ) -> Result<()> {
        let choice = choice
            .map(|(kind, duration_ms)| (kind, duration_ms, self.transition_projection(after_id)));
        self.set_transition_with_projection(after_id, choice)
    }

    /// Change the transition and its settings atomically. Non-projective
    /// kinds ignore perspective settings; None removes the entire seam.
    pub fn set_transition_with_projection(
        &mut self,
        after_id: u64,
        choice: Option<(TransitionKind, u64, TransitionProjection)>,
    ) -> Result<()> {
        if choice.is_some_and(|(kind, _, _)| kind == TransitionKind::Graph) {
            ensure!(
                self.transition_graph(after_id).is_some(),
                "Transition Lab needs a saved graph after V1 clip {after_id}; use set_transition_graph"
            );
        }
        self.commit_transition(after_id, choice, None)
    }

    fn commit_transition(
        &mut self,
        after_id: u64,
        choice: Option<(TransitionKind, u64, TransitionProjection)>,
        preset: Option<TransitionPreset>,
    ) -> Result<()> {
        let edits_twin_mix = preset.as_ref().is_some_and(|preset| {
            self.motion_transitions.contains_key(&after_id)
                && (is_twin_mix_curve(preset)
                    || self.transition_graph(after_id).is_some_and(is_twin_mix_curve))
        });
        if edits_twin_mix || preset.as_ref().is_some_and(|p| p.outgoing_hold.is_some()) {
            self.with_validated_edit(|next| next.commit_transition_model(after_id, choice, preset))
        } else {
            self.with_sync_guard(|next| next.commit_transition_model(after_id, choice, preset))
        }
    }

    fn check_twin_mix_curve_edit(
        &self,
        after_id: u64,
        duration_ms: u64,
        installed: &TransitionPreset,
        preset: &TransitionPreset,
        binding: &MotionTransition,
    ) -> Result<()> {
        if !is_twin_mix_curve(installed) && !is_twin_mix_curve(preset) {
            return Ok(());
        }
        ensure!(
            self.transitions.iter().any(|seam| seam.after_id == after_id
                && seam.kind == TransitionKind::Graph
                && seam.duration_ms == duration_ms),
            "При правке Mix A/B с Twin Drift оставьте прежнюю длительность стыка"
        );

        let target = preset.animation.as_ref().or(installed.animation.as_ref())
            .context("Не найдена прямая кривая Mix A/B")?;
        let mut curve_only = installed.clone();
        let keys = preset.animation.as_ref().map(|curve| curve.keys.clone());
        curve_only.set_published_animation(target.node, target.field, keys)?;
        let proposed = serde_json::to_vec(preset)?;
        ensure!(
            serde_json::to_vec(&curve_only)? == proposed,
            "При правке Mix A/B с Twin Drift измените только кривую сохранённого графа"
        );

        // A no-op doesn't revive motion; explicit curve-only removal is an
        // independent clear, even if the remaining binding is now dormant.
        if preset.animation.is_none() || serde_json::to_vec(installed)? == proposed {
            return Ok(());
        }
        let pair = review_pair(self, after_id)?;
        ensure!(
            binding.matches_timeline(self, after_id),
            "Привязка Twin Drift устарела. Повторите анализ стыка перед изменением Mix A/B."
        );
        ensure!(
            binding.sources_match(&pair),
            "Локальный исходник Twin Drift изменился. Повторите анализ стыка перед изменением Mix A/B."
        );
        Ok(())
    }

    fn commit_transition_model(
        &mut self,
        after_id: u64,
        choice: Option<(TransitionKind, u64, TransitionProjection)>,
        preset: Option<TransitionPreset>,
    ) -> Result<()> {
        self.require_legacy_v1()?;
        if preset.is_none()
            && self.motion_transitions.contains_key(&after_id)
            && self.transition_graph(after_id).is_some_and(is_twin_mix_curve)
        {
            ensure!(
                choice.is_some_and(|(kind, duration, _)| kind == TransitionKind::Graph
                    && self.transitions.iter().any(|seam| seam.after_id == after_id
                        && seam.kind == kind && seam.duration_ms == duration)),
                "Перед изменением стыка снимите Twin Drift или уберите кривую Mix A/B"
            );
        }
        let mut candidate = self.transitions.clone();
        let mut graphs = self.transition_graphs.clone();
        let mut projection = None;
        if let Some((kind, duration_ms, settings)) = choice {
            if kind.is_projective() {
                settings.validate()?;
                projection = Some(settings);
            }
            if kind == TransitionKind::Graph {
                if let Some(preset) = preset {
                    ensure!(
                        preset.outgoing_hold.is_none()
                            || !self.motion_transitions.contains_key(&after_id),
                        "Сначала снимите Twin Drift: его нельзя совместить со стоп-кадром A"
                    );
                    ensure!(
                        preset.version != WEIGHT_COMBINE_PRESET_VERSION || !self.motion_transitions.contains_key(&after_id),
                        "Сначала снимите Twin Drift: его совмещение с комбинированием масок Transition Lab пока не поддерживается"
                    );
                    if let Some(binding) = self.motion_transitions.get(&after_id) {
                        ensure!(
                            supports_twin_drift_graph(&preset),
                            "На одном стыке Twin Drift поддерживает только статический граф или прямую кривую Mix A/B"
                        );
                        let installed = self.transition_graph(after_id)
                            .context("Twin Drift требует сохранённый граф на том же стыке")?;
                        self.check_twin_mix_curve_edit(after_id, duration_ms, installed, &preset, binding)?;
                    }
                    graphs.insert(after_id, preset);
                }
            } else {
                graphs.remove(&after_id);
            }
            let replacement = Transition {
                after_id,
                kind,
                duration_ms,
            };
            if let Some(old) = candidate.iter_mut().find(|t| t.after_id == after_id) {
                *old = replacement;
            } else {
                candidate.push(replacement);
            }
        } else {
            candidate.retain(|t| t.after_id != after_id);
            graphs.remove(&after_id);
        }
        self.validate_primary(&self.v1_gaps, &candidate)?;
        Self::validate_transition_graphs(&candidate, &graphs)?;

        self.transitions = candidate;
        self.transition_graphs = graphs;
        if !self.transition_graphs.contains_key(&after_id) {
            self.motion_transitions.remove(&after_id);
        }
        if let Some(settings) = projection {
            self.transition_projections.insert(after_id, settings);
        } else {
            self.transition_projections.remove(&after_id);
        }
        self.repair_transition_projections();
        Ok(())
    }

    fn validate_transition_graphs(
        transitions: &[Transition],
        graphs: &BTreeMap<u64, TransitionPreset>,
    ) -> Result<()> {
        ensure!(
            graphs.len() <= MAX_TRANSITION_GRAPHS,
            "At most {MAX_TRANSITION_GRAPHS} Transition Lab seams are supported per project"
        );
        let live: HashSet<_> = transitions
            .iter()
            .filter(|t| t.kind == TransitionKind::Graph)
            .map(|t| t.after_id)
            .collect();
        ensure!(
            live.len() <= MAX_TRANSITION_GRAPHS,
            "At most {MAX_TRANSITION_GRAPHS} Transition Lab seams are supported per project"
        );
        for (&id, preset) in graphs {
            ensure!(
                live.contains(&id),
                "Transition Lab payload after V1 clip {id} has no Graph seam"
            );
            preset
                .validate()
                .with_context(|| format!("Invalid Transition Lab payload after V1 clip {id}"))?;
        }
        for seam in transitions
            .iter()
            .filter(|t| t.kind == TransitionKind::Graph)
        {
            ensure!(
                graphs.contains_key(&seam.after_id),
                "Graph seam after V1 clip {} has no Transition Lab preset",
                seam.after_id
            );
        }
        Ok(())
    }

    fn projective_seam_ids(&self) -> HashSet<u64> {
        self.transitions
            .iter()
            .filter(|t| t.kind.is_projective())
            .map(|t| t.after_id)
            .collect()
    }

    fn repair_transition_projections(&mut self) {
        if !self.transition_projections.is_empty() {
            let ids = self.projective_seam_ids();
            self.transition_projections.retain(|id, _| ids.contains(id));
        }
    }

    fn repair_transition_payloads(&mut self) {
        self.repair_transition_projections();
        if !self.transition_graphs.is_empty() {
            let ids: HashSet<_> = self
                .transitions
                .iter()
                .filter(|t| t.kind == TransitionKind::Graph)
                .map(|t| t.after_id)
                .collect();
            self.transition_graphs.retain(|id, _| ids.contains(id));
        }
        self.motion_transitions
            .retain(|id, _| self.transition_graphs.contains_key(id));
    }

    /// Drop orphaned/duplicate transitions and shorten transitions that no
    /// longer have handles. If two compete, the earlier seam takes priority.
    /// A shortened transition below the one-frame minimum or on a gapped
    /// seam is removed. Gaps follow their clip IDs across ripple reorders.
    pub fn repair_transitions(&mut self) {
        // Native V1 must never silently discard incompatible data or
        // repair its checked shadow. Validation reports any inconsistency.
        if self.native_v1.is_some()
            || self.track_locks.v1_edit
            || crate::transition_hold::has_hold(self)
        {
            return;
        }
        self.repair_speed_curves();
        if !self.v1_gaps.is_empty() || !self.primary_retimes.is_empty() {
            let ids: HashSet<_> = self.base.clips.iter().map(|clip| clip.id).collect();
            self.v1_gaps.retain(|id, ms| *ms != 0 && ids.contains(id));
            self.primary_retimes.retain(|id, _| ids.contains(id));
        }
        self.transitions = self.effective_transitions();
        self.repair_transition_payloads();
    }

    fn validate_temporal_impacts(&self) -> Result<()> {
        ensure!(
            self.temporal_impacts
                .values()
                .map(BTreeMap::len)
                .sum::<usize>()
                <= MAX_PROJECT_TEMPORAL_STROKES,
            "Too many Temporal Brush Impact links"
        );
        for (&clip, group) in &self.temporal_impacts {
            ensure!(
                !group.is_empty() && group.len() <= MAX_TEMPORAL_STROKES_PER_CLIP,
                "Invalid Temporal Brush Impact group"
            );
            let strokes = self.temporal_strokes_for(clip);
            for (&stroke, binding) in group {
                binding.validate().with_context(|| {
                    format!("Invalid Temporal Brush Impact link {clip}/{stroke}")
                })?;
                ensure!(
                    strokes.iter().any(|item| item.id == stroke)
                        && self
                            .impact_pulses
                            .iter()
                            .any(|pulse| pulse.id == binding.pulse_id),
                    "Temporal Brush Impact link {clip}/{stroke} has no owning stroke or pulse"
                );
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inner(true)
    }

    /// For an export snapshot that overrides only output FPS after the
    /// authored project was validated. Byte identity and bypassed audio
    /// effects do not impose an output clock.
    pub(crate) fn validate_for_render(&self) -> Result<()> {
        self.validate_inner(false)
    }

    fn validate_inner(&self, authored_feature_clock: bool) -> Result<()> {
        self.track_locks.validate(self)?;
        self.base.validate().context("Invalid base video")?;
        if let Some(pin) = &self.source_relink_group_pin {
            ensure!(
                self.source_relink_pin.is_none(),
                "Одинарный и групповой отпечатки V1 не могут храниться вместе"
            );
            self.checked_relink_group(pin, authored_feature_clock)
                .context("Недопустимый отпечаток группы V1; перед несовместимой правкой удалите отпечаток группы")?;
        }
        if let Some(pin) = &self.source_relink_pin {
            pin.validate()?;
            let shape = if authored_feature_clock {
                self.source_relink_index(pin.clip_id)
            } else {
                self.source_relink_shape_index(pin.clip_id)
            };
            shape.context("Недопустимый отпечаток исходника V1; сначала удалите отпечаток перед несовместимой правкой")?;
        }
        self.hfr_pitch_audio_clock()
            .context("Недопустимое назначение звука HFR")?;
        if let Some(native) = &self.native_v1 {
            native
                .validate_against(self)
                .context("Invalid native V1 frame state or its millisecond shadow")?;
        }
        if let Some(binding) = &self.angle_alignment {
            angle_alignment::validate_bound_state(self, binding).context(
                "Недопустимая сохранённая пара A/B; перед несовместимой правкой уберите связь ракурсов",
            )?;
        }
        self.validate_scenes_3d()?;
        validate_impact_state(
            &self.impact_pulses,
            &self.impact_chroma,
            &self.impact_duck_offsets,
            &self.impact_flash_offsets,
        )
        .context("Invalid Impact markers")?;
        if let Some(binding) = self.impact_x_displacement {
            self.validate_impact_x(binding)?;
        }
        if let Some(binding) = &self.motion_stabilize {
            self.check_motion_stabilize(binding)?;
        }
        validate_beat_markers(&self.beat_markers).context("Invalid edit beat markers")?;
        validate_event_markers(&self.event_markers).context("Неверные метки наблюдений проекта")?;
        if let Some(application) = &self.v1_sdr_lut {
            application.validate()?;
            self.validate_sdr_lut_target(application.clip_id)
                .with_context(|| {
                    format!(
                        "Недопустимое назначение SDR LUT для V1 #{}",
                        application.clip_id
                    )
                })?;
        }
        ensure!(
            self.temporal_strokes.values().map(Vec::len).sum::<usize>()
                <= MAX_PROJECT_TEMPORAL_STROKES,
            "Too many Temporal Brush strokes in project"
        );
        for (&clip, strokes) in &self.temporal_strokes {
            self.primary_index(clip)?;
            ensure!(
                !strokes.is_empty(),
                "Empty Temporal Brush list for clip {clip}"
            );
            validate_temporal_strokes(strokes)
                .with_context(|| format!("Invalid Temporal Brush strokes for V1 clip {clip}"))?;
            if let Some(stroke) = strokes.iter().find(|stroke| is_temporal_reverse(stroke)) {
                self.validate_temporal_reverse_target(clip, stroke)
                    .with_context(|| {
                        format!("Некорректный мазок Temporal Reverse на V1 #{clip}")
                    })?;
            }
            if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_half_speed()) {
                self.validate_temporal_half_speed_target(clip, stroke)
                    .with_context(|| {
                        format!("Некорректный мазок Temporal Brush ½ на V1 #{clip}")
                    })?;
            }
            if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_double_speed()) {
                self.validate_temporal_double_speed_target(clip, stroke)
                    .with_context(|| {
                        format!("Некорректный мазок Temporal Brush 2× на V1 #{clip}")
                    })?;
            }
            if let Some(stroke) = strokes.iter().find(|stroke| stroke.mode.is_frame_echo()) {
                self.validate_temporal_frame_echo_target(clip, stroke)
                    .with_context(|| format!("Некорректный мазок Frame Echo на V1 #{clip}"))?;
            }
        }
        ensure!(
            self.temporal_follows
                .values()
                .map(BTreeMap::len)
                .sum::<usize>()
                <= MAX_PROJECT_TEMPORAL_STROKES,
            "Too many tracked Temporal Brush strokes"
        );
        for (&clip, follows) in &self.temporal_follows {
            let strokes = self.temporal_strokes_for(clip);
            ensure!(
                !follows.is_empty() && follows.len() <= MAX_TEMPORAL_STROKES_PER_CLIP,
                "Invalid Temporal Brush tracking group"
            );
            for (&id, follow) in follows {
                ensure!(
                    follow.clip_id == clip
                        && follow.stroke_id == id
                        && strokes.iter().any(|stroke| stroke.id == id),
                    "Temporal Brush tracker {clip}/{id} has no owning stroke"
                );
                // Structural proof remains inspectable if runtime context
                // changes, but is never silently rebound to different media.
                follow
                    .validate()
                    .with_context(|| format!("Invalid tracking proof {clip}/{id}"))?;
            }
        }
        self.validate_temporal_impacts()?;
        self.validate_primary(&self.v1_gaps, &self.transitions)?;
        Self::validate_transition_graphs(&self.transitions, &self.transition_graphs)?;
        crate::transition_hold::plan(self).context("Недопустимый стык со стоп-кадром A")?;
        ensure!(
            self.motion_transitions.len() <= MAX_TRANSITION_GRAPHS,
            "Too many measured motion transitions"
        );
        for (&id, motion) in &self.motion_transitions {
            ensure!(
                self.transition_graphs.contains_key(&id) && id == motion.a.clip_id,
                "Measured motion transition after V1 clip {id} has no owning Graph seam"
            );
            ensure!(
                self.transition_graphs
                    .get(&id)
                    .is_some_and(supports_twin_drift_graph),
                "Twin Drift requires a compatible static graph or direct A/B Mix curve on V1 seam {id}"
            );
            ensure!(
                self.transition_graphs
                    .get(&id)
                    .is_some_and(|preset| preset.version != WEIGHT_COMBINE_PRESET_VERSION),
                "Twin Drift и комбинирование масок Transition Lab не могут быть на одном стыке V1 #{id}"
            );
            // A trim/rate/media edit may deliberately leave well-formed
            // evidence dormant until the user refits it. Never silently
            // reinterpret old evidence against changed clips at render time.
            motion.validate().with_context(|| {
                format!("Invalid measured motion transition after V1 clip {id}")
            })?;
        }
        if self.twin_mix_curve_count() != 0 {
            // Validate v64 in-memory too: a successful mutation or save
            // must not create data the underlying prior envelope refuses.
            self.check_timeline_schema(TWIN_MIX_CURVE_VERSION)?;
        }
        if !self.transition_projections.is_empty() {
            let ids = self.projective_seam_ids();
            for (id, settings) in &self.transition_projections {
                ensure!(
                    ids.contains(id),
                    "Perspective settings refer to a missing 3D transition after V1 clip {id}"
                );
                settings
                    .validate()
                    .with_context(|| format!("Invalid perspective settings after V1 clip {id}"))?;
            }
        }
        let video_ids = validate_tracks(TrackKind::Video, &self.video_tracks)?;
        let audio_ids = validate_tracks(TrackKind::Audio, &self.audio_tracks)?;

        let mut ids = HashSet::new();
        for id in self.ids() {
            ensure!(id != 0, "Timeline item ID cannot be zero");
            ensure!(ids.insert(id), "Duplicate timeline item ID {id}");
        }

        for audio in &self.audio {
            ensure!(
                audio_ids.contains(&audio.track),
                "Audio clip {} refers to missing track {}",
                audio.id,
                audio.track
            );
            validate_audio(audio).with_context(|| format!("Invalid audio item {}", audio.id))?;
        }
        if let Some((bell, compressor)) = self.a1_bell_compressor_chain() {
            // Also check in transient render snapshots where bypassed stages
            // may legitimately skip validation against an output-only FPS.
            ensure!(
                bell.visible_samples == compressor.visible_samples,
                "У Bell EQ и компрессора на одном A1 должна быть одна точная длина обрезки"
            );
        }
        if let Some(envelope) = &self.a1_gain_envelope {
            envelope.validate()?;
            self.check_a1_gain_envelope(envelope).context(
                "Некорректная огибающая A1; перед несовместимой правкой сбросьте огибающую",
            )?;
        }
        if let Some(eq) = &self.a1_bell_eq {
            eq.validate()?;
            let owner = self.a1_bell_member(eq.clip_id)?;
            let played = eq.is_active()
                && owner.gain > 0.0
                && self.is_track_enabled(TrackKind::Audio, A1_GAIN_TRACK);
            if authored_feature_clock || played {
                let exact = self.a1_effect_samples_on_valid_clock(
                    owner,
                    1,
                    MAX_A1_BELL_SAMPLES,
                    "Bell EQ",
                )?;
                ensure!(
                    eq.visible_samples == exact,
                    "Длина Bell EQ не совпадает с текущей обрезкой клипа A1"
                );
            }
        }
        if let Some(compressor) = &self.a1_compressor {
            compressor.validate()?;
            let owner = self.a1_compressor_member(compressor.clip_id)?;
            let played = compressor.is_active()
                && owner.gain > 0.0
                && self.is_track_enabled(TrackKind::Audio, A1_GAIN_TRACK);
            if authored_feature_clock || played {
                let exact = self.a1_effect_samples_on_valid_clock(
                    owner,
                    1,
                    MAX_A1_COMPRESSOR_SAMPLES,
                    "Компрессор A1",
                )?;
                ensure!(
                    compressor.visible_samples == exact,
                    "Длина компрессора A1 не совпадает с текущей обрезкой клипа"
                );
            }
        }
        let mut overlay_durations = HashMap::with_capacity(self.overlays.len());
        for overlay in &self.overlays {
            validate_overlay(overlay)
                .with_context(|| format!("Invalid overlay item {}", overlay.id))?;
            overlay_durations.insert(overlay.id, overlay.duration_ms());
        }
        if let Some(key) = self.pip_chroma {
            key.validate()?;
            self.validate_pip_chroma_target(key.clip_id)?;
        }
        if let Some(matte) = &self.track_matte {
            self.validate_track_matte(matte)
                .context("Недопустимая яркостная маска; сначала сбросьте яркостную маску перед несовместимой правкой")?;
        }
        for (&overlay_id, track) in &self.overlay_tracks {
            ensure!(
                overlay_durations.contains_key(&overlay_id),
                "Track mapping refers to missing overlay {overlay_id}"
            );
            ensure!(
                video_ids.contains(track),
                "Overlay {overlay_id} refers to missing track {track}"
            );
        }
        for (overlay_id, fx) in &self.visual_fx {
            let duration = overlay_durations
                .get(overlay_id)
                .with_context(|| format!("Visual effects refer to missing overlay {overlay_id}"))?;
            fx.validate(*duration)
                .with_context(|| format!("Invalid visual effects on overlay {overlay_id}"))?;
        }
        for (overlay_id, fx) in &self.transform_fx {
            let duration = overlay_durations.get(overlay_id).with_context(|| {
                format!("Transform effects refer to missing overlay {overlay_id}")
            })?;
            fx.validate(*duration)
                .with_context(|| format!("Invalid transform effects on overlay {overlay_id}"))?;
        }
        ensure!(
            self.motion_bindings.len() <= MAX_MOTION_BINDINGS,
            "At most {MAX_MOTION_BINDINGS} overlays can have a Motion DNA binding"
        );
        for (id, binding) in &self.motion_bindings {
            ensure!(
                overlay_durations.contains_key(id),
                "Motion DNA refers to missing V2+ overlay {id}"
            );
            binding
                .validate()
                .with_context(|| format!("Invalid Motion DNA on overlay {id}"))?;
            ensure!(
                binding.profile.has_measurement(),
                "Motion DNA on overlay {id} has no measured point"
            );
        }
        ensure!(
            self.motion_source_paced.len() <= MAX_MOTION_BINDINGS,
            "At most {MAX_MOTION_BINDINGS} Motion DNA targets can have source pacing"
        );
        for &id in &self.motion_source_paced {
            ensure!(
                id != 0
                    && self
                        .motion_bindings
                        .get(&id)
                        .is_some_and(|binding| binding.profile.source_clock().is_some()),
                "Темп образца Motion DNA на слое {id} требует действительной привязки с исходными PTS"
            );
        }
        if !self.color_grades.is_empty() || !self.motion_blurs.is_empty() {
            let primary_ids: HashSet<_> = self.base.clips.iter().map(|clip| clip.id).collect();
            for (id, grade) in &self.color_grades {
                ensure!(
                    primary_ids.contains(id) || overlay_durations.contains_key(id),
                    "Color grade refers to missing video item {id}"
                );
                grade
                    .validate()
                    .with_context(|| format!("Invalid color grade on video item {id}"))?;
            }
            for (id, settings) in &self.motion_blurs {
                ensure!(
                    primary_ids.contains(id),
                    "Motion Blur refers to missing V1 clip {id}"
                );
                settings
                    .validate()
                    .with_context(|| format!("Invalid Motion Blur on V1 clip {id}"))?;
            }
        }
        for title in &self.titles {
            validate_title(title).with_context(|| format!("Invalid title item {}", title.id))?;
        }
        if !self.title_styles.is_empty() {
            let ids: HashSet<_> = self.titles.iter().map(|title| title.id).collect();
            for id in self.title_styles.keys() {
                ensure!(ids.contains(id), "Title style refers to missing title {id}");
            }
        }
        ensure!(
            self.captions.len() <= MAX_CAPTION_CUES,
            "At most {MAX_CAPTION_CUES} caption cues are supported"
        );
        ensure!(
            self.captions
                .windows(2)
                .all(|pair| pair[0].start_ms <= pair[1].start_ms),
            "Caption cues must be sorted by start time"
        );
        for cue in &self.captions {
            cue.validate()
                .with_context(|| format!("Invalid caption cue {}", cue.id))?;
        }
        Ok(())
    }

    /// Store the source references and timeline metadata, not media contents.
    /// Build and sync a temporary file beside the destination, then replace it atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_inner(path, false).map(|_| ())
    }

    /// The optional recovery identity is computed on the exact staged
    /// representation, never by reopening a potentially replaced pathname.
    pub fn save_with_recovery_anchor(&self, path: &Path) -> Result<Option<RecoveryAnchor>> {
        self.save_inner(path, true)
    }

    fn save_inner(&self, path: &Path, stamp_recovery: bool) -> Result<Option<RecoveryAnchor>> {
        self.validate()?;
        let path = absolute_project_path(path)?;
        let parent = path.parent().context("Project has no parent directory")?;
        self.protect_sources(&path)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("Cannot create a temporary project in {}", parent.display())
        })?;
        {
            let version = self.project_schema_version();
            let mut writer = ProjectJsonWriter {
                target: BufWriter::new(temp.as_file_mut()),
                remaining: (version >= SCENE_MATERIAL_VERSION)
                    .then_some(MAX_MODERN_PROJECT_JSON_BYTES),
            };
            serde_json::to_writer_pretty(
                &mut writer,
                &TimelineEnvelope {
                    version,
                    timeline: self,
                },
            )
            .context("Cannot serialize timeline")?;
            writer
                .write_all(b"\n")
                .context("Cannot finish project JSON")?;
            writer.flush().context("Cannot flush project JSON")?;
        }
        temp.as_file()
            .sync_all()
            .context("Cannot sync project file")?;
        let anchor = stamp_recovery
            .then(|| RecoveryAnchor::from_file(temp.as_file_mut()).ok())
            .flatten();
        temp.persist(&path)
            .with_context(|| format!("Cannot save project to {}", path.display()))?;
        Ok(anchor)
    }

    /// Open a supported project or migrate an older project in memory. Relative
    /// media references are interpreted from this project file's directory.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_inner(path, false).map(|(timeline, _)| timeline)
    }

    /// For a bounded regular project, parse the same buffer used to derive
    /// the recovery identity. A path swap or an unrelated later Save cannot
    /// bind these in-memory edits to other bytes. Oversize legacy projects
    /// keep the ordinary parser and simply do not get a v2 anchor.
    pub fn load_with_recovery_anchor(path: &Path) -> Result<(Self, Option<RecoveryAnchor>)> {
        Self::load_inner(path, true)
    }

    fn load_inner(path: &Path, stamp_recovery: bool) -> Result<(Self, Option<RecoveryAnchor>)> {
        let path = absolute_project_path(path)?;
        let metadata = fs::metadata(&path)
            .with_context(|| format!("Cannot open project {}", path.display()))?;
        ensure!(
            metadata.is_file(),
            "Project is not a regular file: {}",
            path.display()
        );
        let mut file =
            File::open(&path).with_context(|| format!("Cannot open project {}", path.display()))?;
        if stamp_recovery
            && file.metadata()?.len() <= MAX_MODERN_PROJECT_JSON_BYTES
            && fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_file())
        {
            let mut input = Vec::new();
            (&mut file)
                .take(MAX_MODERN_PROJECT_JSON_BYTES + 1)
                .read_to_end(&mut input)
                .with_context(|| format!("Cannot read project {}", path.display()))?;
            if input.len() as u64 <= MAX_MODERN_PROJECT_JSON_BYTES {
                let anchor = RecoveryAnchor::from_bytes(&input).ok();
                let timeline =
                    Self::load_reader(&path, input.len() as u64, io::Cursor::new(input))?;
                return Ok((timeline, anchor));
            }
            // Restore the old streamed route if the file grew during this
            // attempt. It will still independently enforce modern limits.
            file.rewind().context("Cannot rewind project")?;
        }
        let length = file.metadata()?.len();
        Self::load_reader(&path, length, BufReader::new(file)).map(|timeline| (timeline, None))
    }

    fn load_reader(path: &Path, file_length: u64, mut reader: impl Read + Seek) -> Result<Self> {
        let ProjectHeader { version } = serde_json::from_reader(&mut reader)
            .with_context(|| format!("Invalid project JSON in {}", path.display()))?;
        ensure!(
            (1..=PROJECT_VERSION).contains(&version),
            "Unsupported project version {version}; this application supports versions 1–{PROJECT_VERSION}"
        );
        reader.rewind().context("Cannot rewind project")?;
        let mut timeline: Self = if version >= TRANSITION_GRAPH_VERSION {
            let typed: TypedProjectEnvelope = if version >= SCENE_MATERIAL_VERSION {
                // Header discovery skips non-header values, preserving
                // legacy version ordering. Use a hard cap on the actual
                // typed stream too in case the opened file grows.
                ensure!(
                    file_length <= MAX_MODERN_PROJECT_JSON_BYTES,
                    "{MODERN_PROJECT_SIZE_ERROR}"
                );
                let mut bounded = (&mut reader).take(MAX_MODERN_PROJECT_JSON_BYTES + 1);
                let parsed = serde_json::from_reader(&mut bounded);
                ensure!(bounded.limit() > 0, "{MODERN_PROJECT_SIZE_ERROR}");
                parsed
            } else {
                serde_json::from_reader(&mut reader)
            }
            .with_context(|| format!("Invalid v{version} timeline data in {}", path.display()))?;
            ensure!(
                typed.version == version,
                "Project version changed while opening {}",
                path.display()
            );
            typed.timeline
        } else {
            // Keep the on-disk compatibility rules of the legacy formats.
            let data: ProjectEnvelope = serde_json::from_reader(&mut reader)
                .with_context(|| format!("Invalid project JSON in {}", path.display()))?;
            ensure!(
                data.version == version,
                "Project version changed while opening {}",
                path.display()
            );
            ensure!(
                data.project
                    .as_ref()
                    .and_then(|v| v.get("track_matte"))
                    .is_none(),
                "Track Matte must be stored inside the v33 timeline"
            );
            ensure!(
                data.project
                    .as_ref()
                    .and_then(|v| v.get("event_markers"))
                    .is_none(),
                "{MARKERS_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("pip_chroma").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("pip_chroma").is_none()
                            && v.get("base").and_then(|b| b.get("pip_chroma")).is_none()
                    }),
                "{PIP_CHROMA_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("impact_duck_offsets").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("impact_duck_offsets").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("impact_duck_offsets"))
                                .is_none()
                    }),
                "{IMPACT_DUCK_OFFSET_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("impact_flash_offsets").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("impact_flash_offsets").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("impact_flash_offsets"))
                                .is_none()
                    }),
                "{IMPACT_FLASH_OFFSET_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("impact_x_displacement").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("impact_x_displacement").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("impact_x_displacement"))
                                .is_none()
                    }),
                "{IMPACT_X_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("angle_alignment").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("angle_alignment").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("angle_alignment"))
                                .is_none()
                    }),
                "{ANGLE_ALIGNMENT_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("motion_source_paced").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("motion_source_paced").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("motion_source_paced"))
                                .is_none()
                    }),
                "{MOTION_SOURCE_PACE_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("motion_stabilize").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("motion_stabilize").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("motion_stabilize"))
                                .is_none()
                    }),
                "{MOTION_STABILIZE_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("v1_sdr_lut").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("v1_sdr_lut").is_none()
                            && v.get("base").and_then(|b| b.get("v1_sdr_lut")).is_none()
                    }),
                "{LUT_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("a1_gain_envelope").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("a1_gain_envelope").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("a1_gain_envelope"))
                                .is_none()
                    }),
                "{A1_GAIN_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("hfr_pitch_audio").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("hfr_pitch_audio").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("hfr_pitch_audio"))
                                .is_none()
                    }),
                "{HFR_PITCH_AUDIO_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("source_relink_pin").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("source_relink_pin").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("source_relink_pin"))
                                .is_none()
                    }),
                "{SOURCE_RELINK_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("source_relink_group_pin").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("source_relink_group_pin").is_none()
                            && v.get("base")
                                .and_then(|b| b.get("source_relink_group_pin"))
                                .is_none()
                    }),
                "{SOURCE_RELINK_GROUP_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("a1_compressor").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("a1_compressor").is_none()
                            && v.get("base").and_then(|b| b.get("a1_compressor")).is_none()
                    }),
                "{A1_COMPRESSOR_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("a1_bell_eq").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("a1_bell_eq").is_none()
                            && v.get("base").and_then(|b| b.get("a1_bell_eq")).is_none()
                    }),
                "{A1_BELL_EQ_LOCATION_ERROR}"
            );
            ensure!(
                data.project
                    .as_ref()
                    .is_none_or(|v| v.get("temporal_strokes").is_none())
                    && data.timeline.as_ref().is_none_or(|v| {
                        v.get("base")
                            .and_then(|b| b.get("temporal_strokes"))
                            .is_none()
                    }),
                "{TEMPORAL_STROKES_LOCATION_ERROR}"
            );
            if version == 1 {
                let base = data.project.context("Missing v1 project data")?;
                ensure!(
                    data.timeline
                        .as_ref()
                        .is_none_or(|v| v.get("temporal_strokes").is_none()),
                    "{TEMPORAL_STROKES_LOCATION_ERROR}"
                );
                ensure!(
                    data.timeline.as_ref().is_none_or(|v| {
                        v.get("event_markers").is_none()
                            && v.get("base").and_then(|b| b.get("event_markers")).is_none()
                    }),
                    "{MARKERS_LOCATION_ERROR}"
                );
                ensure!(
                    data.timeline
                        .as_ref()
                        .and_then(|v| v.get("track_matte"))
                        .is_none(),
                    "Track Matte is not supported by timeline version 1"
                );
                ensure!(
                    base.get("temporal_impacts").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("temporal_impacts"))
                            .is_none(),
                    "Temporal Brush Impact is not supported by timeline version 1"
                );
                ensure!(
                    base.get("temporal_follows").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("temporal_follows"))
                            .is_none(),
                    "Tracked Temporal Brush is not supported by timeline version 1"
                );
                ensure!(
                    base.get("motion_transitions").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("motion_transitions"))
                            .is_none(),
                    "Measured motion transitions are not supported by timeline version 1"
                );
                ensure!(
                    base.get("motion_bindings").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("motion_bindings"))
                            .is_none(),
                    "Motion DNA bindings are not supported by timeline version 1"
                );
                ensure!(
                    base.get("impact_chroma").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("impact_chroma"))
                            .is_none(),
                    "Impact chroma is not supported by timeline version 1"
                );
                ensure!(
                    base.get("track_locks").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("track_locks"))
                            .is_none(),
                    "Track Locks are not supported by timeline version 1"
                );
                ensure!(
                    base.get("native_v1").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("native_v1"))
                            .is_none(),
                    "Native V1 frames are not supported by timeline version 1"
                );
                ensure!(
                    base.get("detached_audio").is_none()
                        && data
                            .timeline
                            .as_ref()
                            .and_then(|v| v.get("detached_audio"))
                            .is_none(),
                    "Detached audio is not supported by timeline version 1"
                );
                ensure!(
                    ["scenes3d", "scene_clips"].iter().all(|field| {
                        base.get(*field).is_none()
                            && data.timeline.as_ref().and_then(|v| v.get(*field)).is_none()
                    }),
                    "3D scenes are not supported by timeline version 1"
                );
                Self {
                    base: serde_json::from_value(base).context("Invalid v1 project data")?,
                    ..Self::default()
                }
            } else {
                let timeline = data
                    .timeline
                    .with_context(|| format!("Missing v{version} timeline data"))?;
                serde_json::from_value(timeline)
                    .with_context(|| format!("Invalid v{version} timeline data"))?
            }
        };
        timeline.check_timeline_schema(version)?;
        timeline
            .beat_markers
            .sort_unstable_by_key(|event| (event.sample, event.id));
        timeline
            .impact_pulses
            .sort_unstable_by_key(|event| (event.peak_sample, event.id));
        let parent = path.parent().context("Project has no parent directory")?;
        for clip in &mut timeline.base.clips {
            resolve_path(parent, &mut clip.media.path)?;
        }
        for audio in &mut timeline.audio {
            resolve_path(parent, &mut audio.path)?;
        }
        for overlay in &mut timeline.overlays {
            resolve_path(parent, &mut overlay.media.path)?;
        }
        // Detached 3D metadata on legacy flat transitions has no effect.
        // Do not repair V1 in a v18 project: validate the exact typed state.
        if timeline.native_v1.is_none() {
            timeline.repair_transition_projections();
        }
        timeline.repair_title_styles();
        ensure!(
            timeline.captions.len() <= MAX_CAPTION_CUES,
            "At most {MAX_CAPTION_CUES} caption cues are supported"
        );
        for cue in &mut timeline.captions {
            cue.validate()
                .with_context(|| format!("Invalid caption cue {}", cue.id))?;
            cue.normalize_newlines();
        }
        timeline.sort_captions();
        timeline
            .validate()
            .with_context(|| format!("Invalid project {}", path.display()))?;
        if timeline.native_v1.is_none() {
            timeline
                .motion_blurs
                .retain(|_, settings| settings.is_active());
        }
        Ok(timeline)
    }

    pub(crate) fn check_timeline_schema(&self, version: u32) -> Result<()> {
        let combined = version == TWIN_MIX_CURVE_VERSION;
        let pairs = self.twin_mix_curve_count();
        ensure!(pairs <= 1, "Twin Drift и кривая Mix A/B могут совпадать только на одном стыке проекта");
        ensure!(combined == (pairs == 1), "{TWIN_MIX_CURVE_VERSION_ERROR}");
        self.check_prior_timeline_schema(if combined {
            self.prior_project_schema_version()
        } else {
            version
        })
    }

    fn check_prior_timeline_schema(&self, version: u32) -> Result<()> {
        ensure!(
            (version == ANGLE_ALIGNMENT_VERSION) == self.angle_alignment.is_some(),
            "{ANGLE_ALIGNMENT_LOCATION_ERROR}; версия {ANGLE_ALIGNMENT_VERSION} требует одну сохранённую пару"
        );
        let pace_envelope = version == MOTION_SOURCE_PACE_VERSION;
        ensure!(
            pace_envelope == !self.motion_source_paced.is_empty(),
            "{MOTION_SOURCE_PACE_LOCATION_ERROR}; версия {MOTION_SOURCE_PACE_VERSION} требует хотя бы один слой с темпом образца"
        );
        let rigged_transparent = self.has_rigged_transparent_scene_background();
        ensure!(
            (version >= RIGGED_TRANSPARENT_SCENE_VERSION || !rigged_transparent)
                && (version != RIGGED_TRANSPARENT_SCENE_VERSION || rigged_transparent),
            "Для прозрачного фона со скелетом нужна версия проекта {RIGGED_TRANSPARENT_SCENE_VERSION}; эта версия требует хотя бы одну такую сцену"
        );
        let animated_transparent = self.has_animated_transparent_scene_background();
        ensure!(
            (version >= ANIMATED_TRANSPARENT_SCENE_VERSION || !animated_transparent)
                && (version != ANIMATED_TRANSPARENT_SCENE_VERSION || animated_transparent),
            "Для прозрачного фона с ключами 3D-сцены нужна версия проекта {ANIMATED_TRANSPARENT_SCENE_VERSION}; эта версия требует хотя бы одну такую сцену"
        );
        let transparent_envelope = matches!(
            version,
            TRANSPARENT_SCENE_VERSION
                | ANIMATED_TRANSPARENT_SCENE_VERSION
                | RIGGED_TRANSPARENT_SCENE_VERSION
        );
        ensure!(
            pace_envelope || transparent_envelope == self.has_transparent_scene_background(),
            "Для статичного прозрачного фона 3D-сцены нужна версия проекта {TRANSPARENT_SCENE_VERSION}; эта версия требует хотя бы одну такую сцену"
        );
        if transparent_envelope || pace_envelope {
            // Newer envelopes retain one previously valid lower binding,
            // without bypassing its normal scope. They do not combine these
            // mutually exclusive picture effects.
            ensure!(
                self.motion_stabilize.is_none() || self.impact_x_displacement.is_none(),
                "Стабилизацию и смещение X Impact нельзя совмещать"
            );
        } else {
            ensure!(
                (version == MOTION_STABILIZE_VERSION) == self.motion_stabilize.is_some(),
                "{MOTION_STABILIZE_LOCATION_ERROR}; версия {MOTION_STABILIZE_VERSION} требует привязку"
            );
            ensure!(
                (version == IMPACT_X_PROJECT_VERSION) == self.impact_x_displacement.is_some(),
                "{IMPACT_X_LOCATION_ERROR}; версия {IMPACT_X_PROJECT_VERSION} требует привязку"
            );
        }
        let has_hold = crate::transition_hold::has_hold(self);
        ensure!(
            (version >= OUTGOING_HOLD_PROJECT_VERSION || !has_hold)
                && (version != OUTGOING_HOLD_PROJECT_VERSION || has_hold),
            "Стоп-кадр A требует версии проекта {OUTGOING_HOLD_PROJECT_VERSION}, которая допустима только с сохранённым стоп-кадром"
        );
        let has_flash = !self.impact_flash_offsets.is_empty();
        ensure!(
            (version >= IMPACT_FLASH_OFFSET_VERSION || !has_flash)
                && (version != IMPACT_FLASH_OFFSET_VERSION || has_flash),
            "{IMPACT_FLASH_OFFSET_LOCATION_ERROR}; поле должно быть непустым"
        );
        let has_echo_ramp = self.has_temporal_frame_echo_ramp();
        ensure!(
            (version >= TEMPORAL_FRAME_ECHO_RAMP_VERSION || !has_echo_ramp)
                && (version != TEMPORAL_FRAME_ECHO_RAMP_VERSION || has_echo_ramp),
            "Линейная примесь Frame Echo требует версии таймлайна {TEMPORAL_FRAME_ECHO_RAMP_VERSION} или новее; версия {TEMPORAL_FRAME_ECHO_RAMP_VERSION} допустима только с линейной примесью"
        );
        let has_mix_curve = self.has_animated_constant_transition();
        ensure!(
            (version >= ANIMATED_CONSTANT_TRANSITION_VERSION || !has_mix_curve)
                && (version != ANIMATED_CONSTANT_TRANSITION_VERSION || has_mix_curve),
            "Кривая Mix на стыке Transition Lab требует версии таймлайна {ANIMATED_CONSTANT_TRANSITION_VERSION} или новее; версия {ANIMATED_CONSTANT_TRANSITION_VERSION} допустима только с такой кривой"
        );
        let has_echo = self.temporal_frame_echo_binding().is_some();
        ensure!(
            (version >= TEMPORAL_FRAME_ECHO_VERSION || !has_echo)
                && (version != TEMPORAL_FRAME_ECHO_VERSION || has_echo),
            "Мазок Frame Echo в timeline.temporal_strokes требует версии таймлайна {TEMPORAL_FRAME_ECHO_VERSION} или новее"
        );
        let has_duck_offsets = !self.impact_duck_offsets.is_empty();
        ensure!(
            (version >= IMPACT_DUCK_OFFSET_VERSION || !has_duck_offsets)
                && (version != IMPACT_DUCK_OFFSET_VERSION || has_duck_offsets),
            "{IMPACT_DUCK_OFFSET_LOCATION_ERROR}; поле должно быть непустым"
        );
        let has_chroma_rectangle = self.pip_chroma_rectangle().is_some();
        ensure!(
            (version >= PIP_CHROMA_RECTANGLE_VERSION || !has_chroma_rectangle)
                && (version != PIP_CHROMA_RECTANGLE_VERSION || has_chroma_rectangle),
            "Версия {PIP_CHROMA_RECTANGLE_VERSION} или новее требуется для цветового ключа SDR и прямоугольной маски на одном слое"
        );
        ensure!(
            version >= PIP_CHROMA_VERSION || self.pip_chroma.is_none(),
            "{PIP_CHROMA_LOCATION_ERROR}"
        );
        ensure!(
            version != PIP_CHROMA_VERSION || self.pip_chroma.is_some(),
            "Версия таймлайна {version} требует сохранённый цветовой ключ SDR"
        );
        let weight_combo = self.has_weight_combine_transitions();
        ensure!(
            version >= WEIGHT_COMBINE_TRANSITION_VERSION || !weight_combo,
            "Комбинирование масок Transition Lab требует версии таймлайна {WEIGHT_COMBINE_TRANSITION_VERSION}"
        );
        ensure!(
            version != WEIGHT_COMBINE_TRANSITION_VERSION || weight_combo,
            "Версия таймлайна {version} требует установленный на стык граф Transition Lab с комбинированием масок"
        );
        let chain = self.a1_bell_compressor_chain().is_some();
        ensure!(
            version >= A1_BELL_COMPRESSOR_CHAIN_VERSION || !chain,
            "Bell EQ и компрессор на одном A1 требуют версии таймлайна {A1_BELL_COMPRESSOR_CHAIN_VERSION}"
        );
        ensure!(
            version != A1_BELL_COMPRESSOR_CHAIN_VERSION || chain,
            "Версия таймлайна {version} требует Bell EQ и компрессор на одном клипе A1"
        );
        ensure!(
            version >= A1_COMPRESSOR_VERSION || self.a1_compressor.is_none(),
            "{A1_COMPRESSOR_LOCATION_ERROR}"
        );
        ensure!(
            version != A1_COMPRESSOR_VERSION || self.a1_compressor.is_some(),
            "Версия таймлайна {version} требует сохранённый компрессор A1"
        );
        let double = self.temporal_double_speed_binding().is_some();
        ensure!(
            version >= TEMPORAL_DOUBLE_SPEED_VERSION || !double,
            "Temporal Brush 2× требует версии таймлайна {TEMPORAL_DOUBLE_SPEED_VERSION}; указана {version}"
        );
        ensure!(
            version != TEMPORAL_DOUBLE_SPEED_VERSION || double,
            "Версия таймлайна {version} требует мазка Temporal Brush 2×"
        );
        let half = self.temporal_half_speed_binding().is_some();
        ensure!(
            version >= TEMPORAL_HALF_SPEED_VERSION || !half,
            "Temporal Brush ½ требует версии таймлайна {TEMPORAL_HALF_SPEED_VERSION}; указана {version}"
        );
        ensure!(
            version != TEMPORAL_HALF_SPEED_VERSION || half,
            "Версия таймлайна {version} требует мазка Temporal Brush ½"
        );
        ensure!(
            version >= A1_BELL_EQ_VERSION || self.a1_bell_eq.is_none(),
            "{A1_BELL_EQ_LOCATION_ERROR}"
        );
        ensure!(
            version != A1_BELL_EQ_VERSION || self.a1_bell_eq.is_some(),
            "Версия таймлайна {version} требует сохранённый Bell EQ"
        );
        ensure!(
            version >= SOURCE_RELINK_GROUP_VERSION || self.source_relink_group_pin.is_none(),
            "{SOURCE_RELINK_GROUP_LOCATION_ERROR}"
        );
        ensure!(
            version != SOURCE_RELINK_GROUP_VERSION || self.source_relink_group_pin.is_some(),
            "Версия таймлайна {version} требует сохранённого отпечатка группы"
        );
        ensure!(
            self.source_relink_group_pin.is_none() || self.source_relink_pin.is_none(),
            "Одинарный и групповой отпечатки V1 не могут храниться вместе"
        );
        ensure!(
            version >= SOURCE_RELINK_VERSION || self.source_relink_pin.is_none(),
            "{SOURCE_RELINK_LOCATION_ERROR}"
        );
        ensure!(
            version != SOURCE_RELINK_VERSION || self.source_relink_pin.is_some(),
            "Версия таймлайна {version} требует сохранённого отпечатка исходника"
        );
        let aac = self
            .hfr_pitch_audio
            .is_some_and(|binding| binding.input == HfrPitchAudioInput::AacLc);
        ensure!(
            version >= HFR_PITCH_AAC_VERSION || !aac,
            "AAC-LC для звука HFR требует версии таймлайна {HFR_PITCH_AAC_VERSION}"
        );
        ensure!(
            version != HFR_PITCH_AAC_VERSION || aac,
            "Версия таймлайна {version} требует явное назначение звука HFR AAC-LC"
        );
        ensure!(
            version >= HFR_PITCH_AUDIO_VERSION || self.hfr_pitch_audio.is_none(),
            "{HFR_PITCH_AUDIO_LOCATION_ERROR}"
        );
        ensure!(
            version != HFR_PITCH_AUDIO_VERSION || self.hfr_pitch_audio.is_some(),
            "Версия таймлайна {version} требует явное назначение звука HFR"
        );
        ensure!(
            version >= A1_GAIN_ENVELOPE_VERSION || self.a1_gain_envelope.is_none(),
            "{A1_GAIN_LOCATION_ERROR}"
        );
        ensure!(
            version != A1_GAIN_ENVELOPE_VERSION || self.a1_gain_envelope.is_some(),
            "Версия таймлайна {version} требует огибающую A1"
        );
        let reverse = self.has_temporal_reverse();
        ensure!(
            version >= TEMPORAL_REVERSE_VERSION || !reverse,
            "Temporal Reverse требует версии таймлайна {TEMPORAL_REVERSE_VERSION}; указана {version}"
        );
        ensure!(
            version != TEMPORAL_REVERSE_VERSION || reverse,
            "Версия таймлайна {version} требует мазка Temporal Reverse"
        );
        let native_lut = self.native_v1.is_some() && self.v1_sdr_lut.is_some();
        ensure!(
            version >= NATIVE_SDR_LUT_VERSION || !native_lut,
            "Для SDR LUT в Native V1 нужна версия таймлайна {NATIVE_SDR_LUT_VERSION}; указана {version}"
        );
        ensure!(
            version != NATIVE_SDR_LUT_VERSION || native_lut,
            "Версия таймлайна {version} требует одновременно Native V1 и назначения SDR LUT"
        );
        ensure!(
            version >= SDR_LUT_VERSION || self.v1_sdr_lut.is_none(),
            "Для SDR LUT нужна версия таймлайна {SDR_LUT_VERSION}; указана {version}"
        );
        ensure!(
            version != SDR_LUT_VERSION || self.v1_sdr_lut.is_some(),
            "Версия таймлайна {version} требует назначения SDR LUT"
        );
        ensure!(
            version >= EVENT_MARKERS_VERSION || self.event_markers.is_empty(),
            "Для меток наблюдений нужна версия таймлайна {EVENT_MARKERS_VERSION}; указана {version}"
        );
        ensure!(
            version != EVENT_MARKERS_VERSION || !self.event_markers.is_empty(),
            "Версия таймлайна {version} требует метки наблюдений"
        );
        ensure!(
            version >= TRACK_MATTE_VERSION || self.track_matte.is_none(),
            "Track Matte requires timeline version {TRACK_MATTE_VERSION}; found {version}"
        );
        ensure!(
            version != TRACK_MATTE_VERSION || self.track_matte.is_some(),
            "Timeline version {version} requires a Track Matte pair"
        );
        let animated = self.has_animated_transition_parameters();
        ensure!(
            version >= ANIMATED_TRANSITION_VERSION || !animated,
            "Animated Transition Lab parameters require timeline version {ANIMATED_TRANSITION_VERSION}; found {version}"
        );
        ensure!(
            version != ANIMATED_TRANSITION_VERSION || animated,
            "Timeline version {version} requires an animated Transition Lab parameter"
        );
        let published = self.has_published_transition_parameters();
        ensure!(
            version >= PUBLISHED_TRANSITION_VERSION || !published,
            "Transition Lab published parameters require timeline version {PUBLISHED_TRANSITION_VERSION}; found {version}"
        );
        ensure!(
            version != PUBLISHED_TRANSITION_VERSION || published,
            "Timeline version {version} requires published Transition Lab parameters"
        );
        let driven_brush = !self.temporal_impacts.is_empty();
        ensure!(
            version >= TEMPORAL_IMPACT_VERSION || !driven_brush,
            "Temporal Brush Impact requires timeline version {TEMPORAL_IMPACT_VERSION}; found {version}"
        );
        ensure!(
            version != TEMPORAL_IMPACT_VERSION || driven_brush,
            "Timeline version {version} requires a Temporal Brush Impact binding"
        );
        let tracked_brush = self.has_temporal_follow();
        ensure!(
            version >= TEMPORAL_FOLLOW_VERSION || !tracked_brush,
            "Tracked Temporal Brush requires timeline version {TEMPORAL_FOLLOW_VERSION}; found {version}"
        );
        ensure!(
            version != TEMPORAL_FOLLOW_VERSION || tracked_brush,
            "Timeline version {version} requires tracked Temporal Brush data"
        );
        let motion_transition = self.has_motion_transitions();
        ensure!(
            version >= MOTION_TRANSITION_VERSION || !motion_transition,
            "Measured motion transitions require timeline version {MOTION_TRANSITION_VERSION}; found {version}"
        );
        ensure!(
            version != MOTION_TRANSITION_VERSION || motion_transition,
            "Timeline version {version} requires a measured motion transition"
        );
        let source_clock = self.has_motion_source_clock();
        ensure!(
            version >= MOTION_SOURCE_CLOCK_VERSION || !source_clock,
            "Observed Motion DNA source PTS require timeline version {MOTION_SOURCE_CLOCK_VERSION}; found {version}"
        );
        ensure!(
            version != MOTION_SOURCE_CLOCK_VERSION || source_clock,
            "Timeline version {version} requires observed Motion DNA source PTS"
        );
        let similarity = self.has_motion_similarity();
        ensure!(
            version >= MOTION_SIMILARITY_VERSION || !similarity,
            "Motion DNA similarity requires timeline version {MOTION_SIMILARITY_VERSION}; found {version}"
        );
        ensure!(
            version != MOTION_SIMILARITY_VERSION || similarity,
            "Timeline version {version} requires Motion DNA similarity"
        );
        ensure!(
            version >= IMPACT_CHROMA_VERSION || self.impact_chroma.is_empty(),
            "Impact chroma requires timeline version {IMPACT_CHROMA_VERSION}; found {version}"
        );
        ensure!(
            version != IMPACT_CHROMA_VERSION || !self.impact_chroma.is_empty(),
            "Timeline version {version} requires Impact chroma"
        );
        let has_materials = self.has_scene_materials();
        ensure!(
            version >= SCENE_MATERIAL_VERSION || !has_materials,
            "Embedded mesh materials require timeline version {SCENE_MATERIAL_VERSION}; found {version}"
        );
        ensure!(
            version != SCENE_MATERIAL_VERSION || has_materials,
            "Timeline version {version} requires an embedded mesh material"
        );
        let has_manual_rotations = self.has_manual_scene_rig_rotations();
        ensure!(
            version >= SCENE_RIG_ROTATION_VERSION || !has_manual_rotations,
            "Manual joint rotations require timeline version {SCENE_RIG_ROTATION_VERSION}; found {version}"
        );
        ensure!(
            version != SCENE_RIG_ROTATION_VERSION || has_manual_rotations,
            "Timeline version {version} requires manual joint rotations"
        );
        let has_manual_offsets = self.has_manual_scene_rig_offsets();
        ensure!(
            version >= SCENE_RIG_OFFSET_VERSION || !has_manual_offsets,
            "Manual joint offsets require timeline version {SCENE_RIG_OFFSET_VERSION}; found {version}"
        );
        ensure!(
            version != SCENE_RIG_OFFSET_VERSION || has_manual_offsets,
            "Timeline version {version} requires manual joint offsets"
        );
        let has_rig = self.has_imported_scene_skins();
        ensure!(
            version >= SCENE_RIG_VERSION || !has_rig,
            "The project contains skinning resources, which require version {SCENE_RIG_VERSION}; found {version}"
        );
        ensure!(
            version != SCENE_RIG_VERSION || has_rig,
            "Timeline version {version} requires an imported skinning resource"
        );
        let has_mesh = self.has_imported_scene_meshes();
        ensure!(
            version >= SCENE_MESH_VERSION || !has_mesh,
            "Imported 3D mesh resources require version {SCENE_MESH_VERSION}; found {version}"
        );
        ensure!(
            version != SCENE_MESH_VERSION || has_mesh,
            "Timeline version {version} requires an imported 3D mesh resource"
        );
        ensure!(
            version >= TRACK_LOCKS_VERSION || self.track_locks.is_empty(),
            "Track Locks are not supported by timeline version {version}"
        );
        ensure!(
            version != TRACK_LOCKS_VERSION || !self.track_locks.is_empty(),
            "Timeline version {version} requires Track Locks"
        );
        ensure!(
            version >= NATIVE_V1_VERSION || self.native_v1.is_none(),
            "Native V1 frames are not supported by timeline version {version}"
        );
        ensure!(
            version != NATIVE_V1_VERSION || self.native_v1.is_some(),
            "Timeline version {version} requires native V1 frames"
        );
        // Check the typed resource payload, even when it has no S1 instance
        // or its key range falls outside all currently visible trims.
        let has_animation = self.has_scene_animation();
        ensure!(
            version >= SCENE_ANIMATION_VERSION || !has_animation,
            "3D scene animation is not supported by timeline version {version}"
        );
        ensure!(
            version != SCENE_ANIMATION_VERSION || has_animation,
            "Timeline version {version} requires 3D scene animation"
        );
        ensure!(
            version >= SCENE_3D_VERSION
                || (self.scenes3d.is_empty() && self.scene_clips.is_empty()),
            "3D scenes are not supported by timeline version {version}"
        );
        ensure!(
            version != SCENE_3D_VERSION || !self.scenes3d.is_empty(),
            "Timeline version {version} requires 3D scene assets"
        );
        ensure!(
            version >= DETACHED_AUDIO_VERSION || self.detached_audio.is_empty(),
            "Detached audio is not supported by timeline version {version}"
        );
        ensure!(
            version != DETACHED_AUDIO_VERSION || !self.detached_audio.is_empty(),
            "Timeline version {version} requires detached audio links"
        );
        ensure!(
            version >= 10 || self.motion_bindings.is_empty(),
            "Motion DNA bindings are not supported by timeline version {version}"
        );
        ensure!(
            version >= IMPACT_VERSION || self.impact_pulses.is_empty(),
            "Impact markers are not supported by timeline version {version}"
        );
        ensure!(
            version >= RHYTHM_VERSION || self.beat_markers.is_empty(),
            "Beat markers are not supported by timeline version {version}"
        );
        ensure!(
            version >= TEMPORAL_VERSION || self.temporal_strokes.is_empty(),
            "Temporal Brush strokes are not supported by timeline version {version}"
        );
        ensure!(
            version >= TRANSITION_GRAPH_VERSION
                || (self.transition_graphs.is_empty()
                    && self
                        .transitions
                        .iter()
                        .all(|t| t.kind != TransitionKind::Graph)),
            "Transition Lab graphs are not supported by timeline version {version}"
        );
        Ok(())
    }

    fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.base
            .clips
            .iter()
            .map(|clip| clip.id)
            .chain(self.audio.iter().map(|clip| clip.id))
            .chain(self.overlays.iter().map(|clip| clip.id))
            .chain(self.titles.iter().map(|title| title.id))
            .chain(self.captions.iter().map(|cue| cue.id))
            .chain(self.scene_clips.iter().map(|clip| clip.id))
    }

    fn paths(&self) -> impl Iterator<Item = &Path> + '_ {
        self.base
            .clips
            .iter()
            .map(|clip| clip.media.path.as_path())
            .chain(self.audio.iter().map(|clip| clip.path.as_path()))
            .chain(self.overlays.iter().map(|clip| clip.media.path.as_path()))
    }

    fn protect_sources(&self, dest: &Path) -> Result<()> {
        let target_regular = match fs::metadata(dest) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "Project destination is not a regular file: {}",
                    dest.display()
                );
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Cannot inspect project destination {}", dest.display())
                });
            }
        };
        let target_path = target_regular
            .then(|| fs::canonicalize(dest).ok())
            .flatten();
        let target_id = target_regular
            .then(|| same_file::Handle::from_path(dest).ok())
            .flatten();
        let mut paths_seen = HashSet::new();
        for source in self.paths().filter(|path| paths_seen.insert(*path)) {
            let same_canonical = target_path
                .as_ref()
                .is_some_and(|target| fs::canonicalize(source).ok().as_ref() == Some(target));
            let same_identity = target_id.as_ref().is_some_and(|target| {
                // In particular, never open a FIFO from a hand-edited project.
                fs::metadata(source).is_ok_and(|metadata| metadata.is_file())
                    && same_file::Handle::from_path(source).ok().as_ref() == Some(target)
            });
            ensure!(
                source != dest && !same_canonical && !same_identity,
                "The project file cannot overwrite source media: {}",
                dest.display()
            );
        }
        Ok(())
    }

    fn primary_duration_checked(
        &self,
        gaps: &BTreeMap<u64, u64>,
        transitions: &[Transition],
    ) -> Result<u64> {
        let failure = "V1 timeline duration exceeds u64 milliseconds";
        // Subtract the overlap before constraining the final timeline to
        // u64. Slow clips can make the intermediate sum larger than u64.
        let mut base_ms = 0_u128;
        let mut gap_ms = 0_u128;
        for clip in &self.base.clips {
            let source_duration = clip.duration_ms();
            let duration = if let Some(curve) = self.speed_curve(clip.id) {
                curve
                    .plan(source_duration)
                    .with_context(|| format!("Invalid speed curve on V1 clip {}", clip.id))?
                    .duration_ms()
            } else {
                let retime = self.primary_retime(clip.id);
                if retime.is_identity() {
                    source_duration
                } else {
                    retime
                        .checked_duration_ms(source_duration)
                        .with_context(|| format!("Invalid retime on V1 clip {}", clip.id))?
                }
            };
            base_ms += u128::from(duration);
            gap_ms += u128::from(gaps.get(&clip.id).copied().unwrap_or(0));
        }
        let overlap_ms: u128 = transitions.iter().map(|t| u128::from(t.duration_ms)).sum();
        let video_ms = base_ms.checked_sub(overlap_ms).context(failure)?;
        u64::try_from(video_ms + gap_ms).context(failure)
    }

    fn validate_primary(
        &self,
        gaps: &BTreeMap<u64, u64>,
        transitions: &[Transition],
    ) -> Result<()> {
        if !gaps.is_empty() || !self.primary_retimes.is_empty() || !self.speed_curves.is_empty() {
            let clips: HashMap<_, _> = self.base.clips.iter().map(|clip| (clip.id, clip)).collect();
            for id in gaps.keys() {
                ensure!(clips.contains_key(id), "V1 gap refers to missing clip {id}");
            }
            for (id, retime) in &self.primary_retimes {
                let clip = clips
                    .get(id)
                    .with_context(|| format!("Retime refers to missing V1 clip {id}"))?;
                retime
                    .validate(clip.in_ms, clip.out_ms)
                    .with_context(|| format!("Invalid retime on V1 clip {id}"))?;
            }
            for (id, curve) in &self.speed_curves {
                let clip = clips
                    .get(id)
                    .with_context(|| format!("Speed curve refers to missing V1 clip {id}"))?;
                ensure!(
                    !self.primary_retimes.contains_key(id),
                    "V1 clip {id} cannot have both a speed curve and a standalone retime"
                );
                curve
                    .validate(clip.duration_ms())
                    .with_context(|| format!("Invalid speed curve on V1 clip {id}"))?;
            }
        }
        self.validate_transitions(gaps, transitions)?;
        let v1_end = self.primary_duration_checked(gaps, transitions)?;
        self.validate_detached_audio(gaps, transitions, v1_end)?;
        Ok(())
    }

    /// Check against the provided V1 timing, not just self's committed
    /// transitions/gaps. This protects commands that tentatively ripple the
    /// sequence, including an edit entirely before the linked video itself.
    fn validate_detached_audio(
        &self,
        gaps: &BTreeMap<u64, u64>,
        transitions: &[Transition],
        v1_end: u64,
    ) -> Result<()> {
        if self.detached_audio.is_empty() {
            return Ok(());
        }
        ensure!(
            self.detached_audio.len() <= MAX_DETACHED_AUDIO_LINKS,
            "At most {MAX_DETACHED_AUDIO_LINKS} detached audio items are supported"
        );
        let spans = self.video_spans_for(gaps, transitions);
        let seam_ids: HashSet<_> = transitions.iter().map(|t| t.after_id).collect();
        let mut linked_videos = HashSet::with_capacity(self.detached_audio.len());
        for (&audio_id, link) in &self.detached_audio {
            ensure!(
                linked_videos.insert(link.video_id),
                "V1 clip {} has more than one detached audio item",
                link.video_id
            );
            ensure!(
                i32::try_from(link.stream_index).is_ok(),
                "Detached audio item {audio_id} has an invalid stream index"
            );
            let index = self.primary_index(link.video_id)?;
            let clip = &self.base.clips[index];
            let span = spans[index];
            ensure!(
                clip.media.has_audio,
                "V1 clip {} has no source audio to detach",
                clip.id
            );
            ensure!(
                self.primary_retime(clip.id).is_identity() && self.speed_curve(clip.id).is_none(),
                "Restore the detached source audio of V1 clip {} before applying a retime or speed curve",
                clip.id
            );
            let incoming = index
                .checked_sub(1)
                .is_some_and(|i| seam_ids.contains(&self.base.clips[i].id));
            ensure!(
                !incoming && !seam_ids.contains(&clip.id),
                "V1 clip {} cannot have both detached source audio and a touching transition",
                clip.id
            );
            ensure!(
                (span.start_ms, span.end_ms) == (link.anchor_start_ms, link.anchor_end_ms),
                "Restore the detached source audio of V1 clip {} before changing its picture span",
                clip.id
            );
            ensure!(
                span.end_ms <= MAX_DETACHED_AUDIO_MS,
                "Detached audio is limited to the first 24 hours of the V1 timeline"
            );
            let audio = &self.audio[self.detached_audio_index(audio_id)?];
            ensure!(
                audio.path == clip.media.path && audio.source_duration_ms == clip.media.duration_ms,
                "Detached audio item {audio_id} does not match the V1 source media"
            );
            validate_audio(audio)
                .with_context(|| format!("Invalid detached audio item {audio_id}"))?;
            ensure!(
                audio.out_ms <= MAX_DETACHED_AUDIO_MS && audio.end_ms() <= MAX_DETACHED_AUDIO_MS,
                "Detached audio is limited to the first 24 hours of source and timeline time"
            );
            ensure!(
                audio.end_ms() <= v1_end,
                "Detached audio item {audio_id} ends beyond the V1 timeline ({v1_end} ms)"
            );
            ensure!(
                self.audio.iter().all(|other| other.id == audio_id
                    || other.track != audio.track
                    || audio.end_ms() <= other.start_ms
                    || other.end_ms() <= audio.start_ms),
                "Detached audio item {audio_id} overlaps another item on the same audio track"
            );
        }
        Ok(())
    }

    fn validate_transitions(
        &self,
        gaps: &BTreeMap<u64, u64>,
        transitions: &[Transition],
    ) -> Result<()> {
        if transitions.is_empty() {
            return Ok(());
        }
        let clips = &self.base.clips;
        let frame = self.min_transition_ms();
        let clip_indices: HashMap<_, _> = clips
            .iter()
            .enumerate()
            .map(|(index, clip)| (clip.id, index))
            .collect();
        let mut overlaps = vec![0_u64; clips.len()];
        for transition in transitions {
            let id = transition.after_id;
            let index = clip_indices
                .get(&id)
                .copied()
                .with_context(|| format!("Transition refers to missing video clip {id}"))?;
            ensure!(
                index + 1 < clips.len(),
                "Transition after clip {id} needs a following video clip"
            );
            ensure!(
                gaps.get(&clips[index + 1].id).copied().unwrap_or(0) == 0,
                "Remove the gap or transition at the seam after V1 clip {id}"
            );
            ensure!(overlaps[index] == 0, "Duplicate transition after clip {id}");
            ensure!(
                (frame..=MAX_TRANSITION_MS).contains(&transition.duration_ms),
                "Transition after clip {id} must be {frame}–{MAX_TRANSITION_MS} ms"
            );
            overlaps[index] = transition.duration_ms;
        }
        let mut incoming = 0;
        for (clip, outgoing) in clips.iter().zip(overlaps) {
            if incoming != 0 || outgoing != 0 {
                let available = self.primary_clip_duration(clip).saturating_sub(frame);
                ensure!(
                    incoming <= available && outgoing <= available - incoming,
                    "Video clip {} has {} ms for both transitions; needs {} + {} ms while preserving {frame} ms",
                    clip.id, available, incoming, outgoing
                );
            }
            incoming = outgoing;
        }
        Ok(())
    }

    fn effective_transitions(&self) -> Vec<Transition> {
        if self.transitions.is_empty() {
            return Vec::new();
        }
        let frame = self.min_transition_ms();
        let mut by_left = HashMap::new();
        for transition in &self.transitions {
            if transition.duration_ms >= frame {
                by_left.entry(transition.after_id).or_insert(transition);
            }
        }
        let mut incoming = 0;
        let mut repaired = Vec::new();
        for clips in self.base.clips.windows(2) {
            let left = &clips[0];
            let right = &clips[1];
            let previous = incoming;
            incoming = 0;
            if self.gap_before(right.id) != 0 {
                continue;
            }
            if let Some(transition) = by_left.remove(&left.id) {
                let available_left = self
                    .primary_clip_duration(left)
                    .saturating_sub(frame)
                    .saturating_sub(previous);
                let available_right = self.primary_clip_duration(right).saturating_sub(frame);
                let duration_ms = transition
                    .duration_ms
                    .min(MAX_TRANSITION_MS)
                    .min(available_left)
                    .min(available_right);
                if duration_ms >= frame {
                    repaired.push(Transition {
                        duration_ms,
                        ..transition.clone()
                    });
                    incoming = duration_ms;
                }
            }
        }
        repaired
    }
}

fn deserialize_transition_graphs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u64, TransitionPreset>, D::Error> {
    struct Graphs;
    impl<'de> Visitor<'de> for Graphs {
        type Value = BTreeMap<u64, TransitionPreset>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a map of at most {MAX_TRANSITION_GRAPHS} distinct Transition Lab seams"
            )
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut access: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut graphs = BTreeMap::new();
            while let Some(id) = access.next_key::<u64>()? {
                if graphs.contains_key(&id) {
                    return Err(A::Error::custom(format!(
                        "Repeated Transition Lab seam after V1 clip {id}"
                    )));
                }
                if graphs.len() == MAX_TRANSITION_GRAPHS {
                    return Err(A::Error::custom(format!("At most {MAX_TRANSITION_GRAPHS} Transition Lab seams are supported per project")));
                }
                graphs.insert(id, access.next_value()?);
            }
            Ok(graphs)
        }
    }
    deserializer.deserialize_map(Graphs)
}

fn deserialize_temporal_impacts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u64, BTreeMap<u64, TemporalImpactBinding>>, D::Error> {
    struct StrokeLinks(BTreeMap<u64, TemporalImpactBinding>);
    impl<'de> Deserialize<'de> for StrokeLinks {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            struct StrokeMap;
            impl<'de> Visitor<'de> for StrokeMap {
                type Value = StrokeLinks;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, "up to {MAX_TEMPORAL_STROKES_PER_CLIP} distinct Temporal Brush Impact strokes")
                }
                fn visit_map<A: MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut links = BTreeMap::new();
                    while let Some(id) = map.next_key::<u64>()? {
                        if id == 0
                            || links.contains_key(&id)
                            || links.len() >= MAX_TEMPORAL_STROKES_PER_CLIP
                        {
                            return Err(A::Error::custom(
                                "Invalid, duplicate or excessive Temporal Brush Impact strokes",
                            ));
                        }
                        let binding: TemporalImpactBinding = map.next_value()?;
                        binding.validate().map_err(A::Error::custom)?;
                        links.insert(id, binding);
                    }
                    if links.is_empty() {
                        return Err(A::Error::custom(
                            "Temporal Brush Impact group must not be empty",
                        ));
                    }
                    Ok(StrokeLinks(links))
                }
            }
            d.deserialize_map(StrokeMap)
        }
    }
    struct ClipLinks;
    impl<'de> Visitor<'de> for ClipLinks {
        type Value = BTreeMap<u64, BTreeMap<u64, TemporalImpactBinding>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "up to {MAX_PROJECT_TEMPORAL_STROKES} Temporal Brush Impact links grouped by clip"
            )
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut groups = BTreeMap::new();
            let mut count = 0;
            while let Some(clip) = map.next_key::<u64>()? {
                if clip == 0 || groups.contains_key(&clip) || count >= MAX_PROJECT_TEMPORAL_STROKES
                {
                    return Err(A::Error::custom(
                        "Invalid, duplicate or excessive Temporal Brush Impact clip groups",
                    ));
                }
                let StrokeLinks(links) = map.next_value()?;
                count += links.len();
                if count > MAX_PROJECT_TEMPORAL_STROKES {
                    return Err(A::Error::custom("Too many Temporal Brush Impact links"));
                }
                groups.insert(clip, links);
            }
            if groups.is_empty() {
                return Err(A::Error::custom(
                    "Temporal Brush Impact must be omitted when empty",
                ));
            }
            Ok(groups)
        }
    }
    deserializer.deserialize_map(ClipLinks)
}

fn is_temporal_reverse(stroke: &TemporalStroke) -> bool {
    matches!(stroke.mode, TemporalMode::ReverseFrames { .. })
}

fn is_temporal_exact_frame_mode(stroke: &TemporalStroke) -> bool {
    stroke.mode.is_exact_frame_mode()
}

fn temporal_guarded_mode_name(mode: TemporalMode) -> Option<&'static str> {
    match mode {
        TemporalMode::HalfSpeedFrames { .. } => Some("Temporal Brush ½"),
        TemporalMode::DoubleSpeedFrames { .. } => Some("Temporal Brush 2×"),
        TemporalMode::FrameEcho { .. } => Some("Frame Echo"),
        _ => None,
    }
}

fn deserialize_temporal_stroke_groups<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<u64, Vec<TemporalStroke>>, D::Error> {
    struct GroupList {
        remaining: usize,
    }

    impl<'de> DeserializeSeed<'de> for GroupList {
        type Value = Vec<TemporalStroke>;

        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_seq(self)
        }
    }

    impl<'de> Visitor<'de> for GroupList {
        type Value = Vec<TemporalStroke>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a nonempty list of at most {} Temporal Brush strokes",
                self.remaining
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut strokes = Vec::new();
            while strokes.len() < self.remaining {
                let Some(stroke) = seq.next_element::<TemporalStroke>()? else {
                    break;
                };
                strokes.push(stroke);
            }
            if strokes.is_empty() || seq.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(A::Error::custom(
                    "Empty or excessive Temporal Brush stroke group",
                ));
            }
            validate_temporal_strokes(&strokes).map_err(A::Error::custom)?;
            Ok(strokes)
        }
    }

    struct Groups;
    impl<'de> Visitor<'de> for Groups {
        type Value = BTreeMap<u64, Vec<TemporalStroke>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "at most {MAX_PROJECT_TEMPORAL_STROKES} total Temporal Brush strokes by V1 ID"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut remaining = MAX_PROJECT_TEMPORAL_STROKES;
            let mut groups = BTreeMap::new();
            while let Some(id) = map.next_key::<u64>()? {
                if id == 0 || remaining == 0 || groups.contains_key(&id) {
                    return Err(A::Error::custom(
                        "Invalid, duplicate or excessive Temporal Brush clip group",
                    ));
                }
                let strokes = map.next_value_seed(GroupList {
                    remaining: remaining.min(MAX_TEMPORAL_STROKES_PER_CLIP),
                })?;
                remaining -= strokes.len();
                groups.insert(id, strokes);
            }
            Ok(groups)
        }
    }
    d.deserialize_map(Groups)
}

fn deserialize_temporal_follows<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u64, BTreeMap<u64, TemporalFollow>>, D::Error> {
    struct Follows;
    struct StrokeFollows(BTreeMap<u64, TemporalFollow>);
    impl<'de> Deserialize<'de> for StrokeFollows {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            struct StrokeMap;
            impl<'de> Visitor<'de> for StrokeMap {
                type Value = StrokeFollows;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(
                        f,
                        "at most {MAX_TEMPORAL_STROKES_PER_CLIP} tracked brush strokes"
                    )
                }
                fn visit_map<A: MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut result = BTreeMap::new();
                    while let Some(id) = map.next_key::<u64>()? {
                        if result.contains_key(&id) || result.len() >= MAX_TEMPORAL_STROKES_PER_CLIP
                        {
                            return Err(A::Error::custom(
                                "Duplicate or excessive tracked brush strokes",
                            ));
                        }
                        let follow: TemporalFollow = map.next_value()?;
                        if id != follow.stroke_id {
                            return Err(A::Error::custom(
                                "Tracked brush stroke ID does not match the key",
                            ));
                        }
                        follow.validate().map_err(A::Error::custom)?;
                        result.insert(id, follow);
                    }
                    if result.is_empty() {
                        return Err(A::Error::custom("Tracked brush group must not be empty"));
                    }
                    Ok(StrokeFollows(result))
                }
            }
            d.deserialize_map(StrokeMap)
        }
    }
    impl<'de> Visitor<'de> for Follows {
        type Value = BTreeMap<u64, BTreeMap<u64, TemporalFollow>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "{MAX_PROJECT_TEMPORAL_STROKES} tracked brush strokes grouped by V1 clip"
            )
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut groups = BTreeMap::new();
            let mut total = 0;
            while let Some(clip) = map.next_key::<u64>()? {
                if clip == 0 || groups.contains_key(&clip) || total >= MAX_PROJECT_TEMPORAL_STROKES
                {
                    return Err(A::Error::custom(
                        "Invalid, duplicate or excessive tracked brush groups",
                    ));
                }
                let StrokeFollows(group) = map.next_value()?;
                total += group.len();
                if total > MAX_PROJECT_TEMPORAL_STROKES || group.values().any(|v| v.clip_id != clip)
                {
                    return Err(A::Error::custom(
                        "Tracked brush count or owning clip ID is invalid",
                    ));
                }
                groups.insert(clip, group);
            }
            Ok(groups)
        }
    }
    deserializer.deserialize_map(Follows)
}

fn deserialize_motion_transitions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u64, MotionTransition>, D::Error> {
    struct MotionSeams;
    impl<'de> Visitor<'de> for MotionSeams {
        type Value = BTreeMap<u64, MotionTransition>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {MAX_TRANSITION_GRAPHS} measured Graph seams")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut access: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut seams = BTreeMap::new();
            while let Some(id) = access.next_key::<u64>()? {
                if seams.contains_key(&id) || seams.len() >= MAX_TRANSITION_GRAPHS {
                    return Err(A::Error::custom(
                        "Duplicate or excessive measured Graph seams",
                    ));
                }
                let value: MotionTransition = access.next_value()?;
                if id != value.a.clip_id {
                    return Err(A::Error::custom(
                        "Measured Graph seam has the wrong left clip ID",
                    ));
                }
                value.validate().map_err(A::Error::custom)?;
                seams.insert(id, value);
            }
            Ok(seams)
        }
    }
    deserializer.deserialize_map(MotionSeams)
}

fn serialize_motion_blurs<S: serde::Serializer>(
    values: &BTreeMap<u64, MotionBlur>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_map(values.iter().filter(|(_, settings)| settings.is_active()))
}

fn put_gap(gaps: &mut BTreeMap<u64, u64>, id: u64, ms: u64) {
    if ms == 0 {
        gaps.remove(&id);
    } else {
        gaps.insert(id, ms);
    }
}

fn normalized_track_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(
        !name.is_empty()
            && name.chars().count() <= MAX_TRACK_NAME_CHARS
            && !name.chars().any(char::is_control),
        "Track names must have 1–{MAX_TRACK_NAME_CHARS} characters and no control characters"
    );
    Ok(name)
}

fn validate_tracks(kind: TrackKind, tracks: &[Track]) -> Result<HashSet<u8>> {
    ensure!(
        (1..=MAX_TRACKS_PER_KIND).contains(&tracks.len()),
        "There must be 1–{MAX_TRACKS_PER_KIND} {kind:?} tracks"
    );
    let mut ids = HashSet::with_capacity(tracks.len());
    for track in tracks {
        ensure!(
            ids.insert(track.id),
            "Duplicate {kind:?} track {}",
            track.id
        );
        normalized_track_name(&track.name)
            .with_context(|| format!("Invalid {kind:?} track {}", track.id))?;
    }
    Ok(ids)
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

fn validate_media_path(path: &Path) -> Result<()> {
    validate_path_name(path)?;
    ensure!(
        path.is_absolute(),
        "Media path must be absolute: {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn resolve_path(parent: &Path, path: &mut PathBuf) -> Result<()> {
    validate_path_name(path)?;
    if !path.is_absolute() {
        ensure!(
            !path.has_root() && !matches!(path.components().next(), Some(Component::Prefix(_))),
            "Media path is neither absolute nor project-relative: {}",
            path.display()
        );
        *path = parent.join(&*path);
    }
    Ok(())
}

fn validate_range(source_ms: u64, in_ms: u64, out_ms: u64, start_ms: u64) -> Result<()> {
    ensure!(
        in_ms < out_ms && out_ms <= source_ms,
        "Expected 0 ≤ in < out ≤ {source_ms} ms, got {in_ms}..{out_ms} ms"
    );
    start_ms
        .checked_add(out_ms - in_ms)
        .context("Timeline position exceeds u64 milliseconds")?;
    Ok(())
}

fn validate_xy(x: f32, y: f32) -> Result<()> {
    ensure!(
        (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y),
        "Position must be between 0 and 1 on each axis"
    );
    Ok(())
}

fn timeline_edit_digest(timeline: &Timeline, scope: &'static str) -> Result<String> {
    struct Digest(crate::catalog_assets::Sha256);
    impl Write for Digest {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bounded = ProjectJsonWriter {
        target: Digest(crate::catalog_assets::Sha256::new()),
        remaining: Some(MAX_MODERN_PROJECT_JSON_BYTES),
    };
    serde_json::to_writer(&mut bounded, timeline).context(scope)?;
    Ok(bounded.target.0.finish_hex())
}

fn validate_relink_locator(path: &Path) -> Result<()> {
    validate_media_path(path)?;
    ensure!(
        !path
            .components()
            .any(|part| matches!(part, Component::ParentDir)),
        "Для отпечатка нужен однозначный прямой путь к локальному файлу"
    );
    #[cfg(windows)]
    ensure!(
        matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))),
        "Для отпечатка не поддерживаются сетевые пути и устройства"
    );
    Ok(())
}

fn ensure_distinct_relink_group_locator(locator: &Path, other: &Path) -> Result<()> {
    validate_relink_locator(other)
        .context("Нельзя однозначно отличить пути других исходников проекта")?;
    ensure!(
        !same_relink_locator(locator, other),
        "Один путь группы уже используется под другой записью или в другой дорожке"
    );
    Ok(())
}

fn same_relink_locator(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        // Usual local spelling aliases on Windows. Filesystem / inode
        // identity remains the verified caller's responsibility.
        let key = |path: &Path| {
            path.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .replace('/', "\\")
                .to_lowercase()
        };
        a == b || key(a) == key(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn a1_gain_ms_to_samples(ms: u64) -> Result<u64> {
    ms.checked_mul(A1_GAIN_SAMPLES_PER_MS)
        .context("Позиция огибающей A1 не помещается в такт 48 кГц")
}

fn validate_audio(clip: &AudioClip) -> Result<()> {
    validate_media_path(&clip.path)?;
    validate_range(
        clip.source_duration_ms,
        clip.in_ms,
        clip.out_ms,
        clip.start_ms,
    )?;
    ensure!(
        (0.0..=2.0).contains(&clip.gain),
        "Audio gain must be between 0 and 2"
    );
    Ok(())
}

fn validate_overlay(clip: &Overlay) -> Result<()> {
    validate_media_path(&clip.media.path)?;
    validate_range(
        clip.media.duration_ms,
        clip.in_ms,
        clip.out_ms,
        clip.start_ms,
    )?;
    validate_xy(clip.x, clip.y)?;
    ensure!(
        clip.width > 0.0 && clip.width <= 1.0,
        "Overlay width must be greater than 0 and at most 1"
    );
    ensure!(
        (0.0..=1.0).contains(&clip.opacity),
        "Overlay opacity must be between 0 and 1"
    );
    Ok(())
}

fn validate_title(title: &Title) -> Result<()> {
    ensure!(
        title.start_ms < title.end_ms,
        "Title end must be after its start"
    );
    validate_xy(title.x, title.y)?;
    ensure!(
        title.size > 0.0 && title.size <= 1.0,
        "Title size must be greater than 0 and at most 1"
    );
    ensure!(
        !title.text.trim().is_empty()
            && !title.text.contains('\0')
            && title.text.chars().count() <= MAX_TITLE_CHARS,
        "Title must have between 1 and {MAX_TITLE_CHARS} characters and cannot contain NUL"
    );
    Ok(())
}

#[cfg(test)]
mod recovery_anchor_tests {
    use super::*;
    use crate::recovery::RecoveryStore;

    fn named_title(text: &str) -> Timeline {
        let mut t = Timeline::default();
        t.titles.push(Title {
            id: 1,
            text: text.into(),
            start_ms: 0,
            end_ms: 900,
            x: 0.1,
            y: 0.1,
            size: 0.09,
            color: [250, 250, 250],
        });
        t
    }

    #[test]
    fn exact_recovery_capture_does_not_change_ordinary_saved_or_loaded_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ordinary = temp.path().join("Обычный монтаж.kadrs");
        let primary = temp.path().join("Мой проект.kadrs");
        let timeline = named_title("One editor");
        timeline.save(&ordinary)?;
        let saved = timeline
            .save_with_recovery_anchor(&primary)?
            .expect("anchor");
        let bytes = fs::read(&primary)?;
        assert_eq!(fs::read(ordinary)?, bytes);
        assert!(saved == RecoveryAnchor::from_bytes(&bytes)?);
        let (opened_project, opened) = Timeline::load_with_recovery_anchor(&primary)?;
        let opened = opened.expect("anchor");
        assert!(opened == saved);
        assert_eq!(opened_project, Timeline::load(&primary)?);
        let later = named_title("Two editor");
        later.save(&primary)?;
        let store = RecoveryStore::for_project(&primary)?;
        assert_eq!(fs::metadata(&primary)?.len(), bytes.len() as u64);
        assert!(store.anchor()? != saved);
        assert!(store.snapshot_anchored(&saved, &opened_project).is_err());
        assert_eq!(Timeline::load(&primary)?, later);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn previously_openable_project_link_does_not_arm_automatic_recovery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let original = temp.path().join("Сохранённый оригинал.kadrs");
        let alias = temp.path().join("Ссылка.kadrs");
        let timeline = named_title("Link");
        timeline.save(&original)?;
        std::os::unix::fs::symlink(&original, &alias)?;
        let (opened, anchor) = Timeline::load_with_recovery_anchor(&alias)?;
        assert_eq!(opened, Timeline::load(&original)?);
        assert!(anchor.is_none());
        Ok(())
    }
}

#[cfg(test)]
#[path = "temporal_reverse_model_tests.rs"]
mod temporal_reverse_model_tests;

#[cfg(test)]
mod a1_gain_timeline_tests {
    use super::*;
    use crate::a1_gain_envelope::A1GainKey;

    fn cut(root: &Path, fps: u32, native: bool) -> Result<Timeline> {
        let mut timeline = Timeline::default();
        timeline.base.fps = fps;
        timeline.base.append(Media {
            path: root.join("video.mp4"),
            duration_ms: 250,
            has_audio: false,
        })?;
        timeline.audio.push(AudioClip {
            id: 2,
            path: root.join("clip.wav"),
            source_duration_ms: 1000,
            in_ms: 10,
            out_ms: 60,
            start_ms: 200,
            gain: 0.8,
            track: 0,
        });
        if native {
            timeline.native_v1 = Some(NativeV1::from_legacy(&timeline)?);
        }
        timeline.validate()?;
        Ok(timeline)
    }

    fn curve() -> A1GainEnvelope {
        A1GainEnvelope {
            clip_id: 2,
            visible_samples: 2400,
            keys: vec![
                A1GainKey {
                    sample: 0,
                    gain_permille: 1000,
                },
                A1GainKey {
                    sample: 2399,
                    gain_permille: 250,
                },
            ],
        }
    }

    #[test]
    fn target_uses_exclusive_physical_program_end_on_ordinary_and_native() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            for native in [false, true] {
                let mut t = cut(temp.path(), fps, native)?;
                assert_eq!(t.a1_gain_target_samples(2)?, 2400);
                let bare = t.clone();
                t.set_a1_gain_envelope(curve())?;
                assert_eq!(t.project_schema_version(), 38);
                let mut clipped = bare.clone();
                clipped.audio[0].start_ms += 1;
                assert_eq!(clipped.duration_ms(), 251);
                assert!(clipped.set_a1_gain_envelope(curve()).is_err());
                assert!(clipped.a1_gain_envelope.is_none());
                assert!(clipped.a1_gain_target_samples(2).is_err());
                t.clear_a1_gain_envelope(2)?;
                assert_eq!(t, bare);
            }
        }
        // A raw stale seam must be refused by the public helper before
        // handing it to Compose's scheduler, which assumes valid inputs.
        let mut bad_seam = cut(temp.path(), 24, false)?;
        bad_seam.base.trim(0, 0, 1)?;
        bad_seam.base.append(Media {
            path: temp.path().join("video-b.mp4"),
            duration_ms: 100,
            has_audio: false,
        })?;
        bad_seam.transitions.push(Transition {
            after_id: 1,
            kind: TransitionKind::Dissolve,
            duration_ms: 1,
        });
        assert!(bad_seam.a1_gain_target_samples(2).is_err());
        Ok(())
    }

    #[test]
    fn edit_is_atomic_and_disallows_retarget_or_equal_length_source_slip() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut t = cut(temp.path(), 120, false)?;
        let mut another = t.audio[0].clone();
        another.id = 3;
        t.audio.push(another);
        t.set_a1_gain_envelope(curve())?;
        let original = t.clone();
        let mut bad = curve();
        bad.visible_samples = 2399;
        bad.keys[1].sample = 2398;
        assert!(t.set_a1_gain_envelope(bad).is_err());
        let mut different = curve();
        different.clip_id = 3;
        assert!(t.set_a1_gain_envelope(different).is_err());
        assert!(t.clear_a1_gain_envelope(3).is_err());
        assert_eq!(t, original);

        let mut slipped = t.clone();
        slipped.audio[0].in_ms += 1;
        slipped.audio[0].out_ms += 1;
        slipped.validate()?; // Same length alone cannot detect this edit.
        assert!(authorize_edit(&t, &slipped).is_err());
        let mut moved = t.clone();
        moved.audio[0].start_ms -= 1;
        assert!(authorize_edit(&t, &moved).is_err());
        let mut deletion = t.clone();
        deletion.audio.remove(0);
        assert!(deletion.validate().is_err());
        deletion.a1_gain_envelope = None;
        assert!(authorize_edit(&t, &deletion).is_err());
        let mut gain = t.clone();
        gain.audio[0].gain = 0.4;
        authorize_edit(&t, &gain)?;
        assert_eq!(gain.a1_gain_target_samples(2)?, 2400);

        t.set_edit_lock(Lane::Audio(0), true)?;
        t.validate()?;
        let locked = t.clone();
        assert!(t.clear_a1_gain_envelope(2).is_err());
        assert!(t.set_a1_gain_envelope(curve()).is_err());
        let mut raw = t.clone();
        raw.a1_gain_envelope = None;
        assert!(authorize_edit(&locked, &raw).is_err());
        t.set_track_enabled(TrackKind::Audio, 0, false)?;
        authorize_edit(&locked, &t)?;
        assert_eq!(t.a1_gain_target_samples(2)?, 2400);
        Ok(())
    }

    #[test]
    fn strict_project_version_and_no_silent_optional_holes() -> Result<()> {
        use serde_json::Value;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("proof.kadrs");
        let mut t = cut(temp.path(), 24, false)?;
        let legacy_version = t.project_schema_version();
        t.save(&path)?;
        let previous = fs::read(&path)?;
        t.set_a1_gain_envelope(curve())?;
        t.save(&path)?;
        let valid = fs::read(&path)?;
        let parsed: Value = serde_json::from_slice(&valid)?;
        assert_eq!(parsed["version"], 38);
        assert_eq!(Timeline::load(&path)?, t);
        let envelope = parsed["timeline"]["a1_gain_envelope"].clone();
        for bad in [
            {
                let mut p = parsed.clone();
                p["version"] = legacy_version.into();
                p
            },
            {
                let mut p = parsed.clone();
                p["version"] = 37.into();
                p
            },
            {
                let mut p = parsed.clone();
                p["timeline"]["a1_gain_envelope"] = Value::Null;
                p
            },
            {
                let mut p = parsed.clone();
                p["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("a1_gain_envelope");
                p
            },
            {
                let mut p = parsed.clone();
                p["a1_gain_envelope"] = envelope.clone();
                p
            },
            {
                let mut p = parsed.clone();
                p["timeline"]["base"]["a1_gain_envelope"] = envelope.clone();
                p
            },
            {
                let mut p = parsed.clone();
                p["project"] = serde_json::json!({"a1_gain_envelope": envelope.clone()});
                p
            },
            {
                let mut p = parsed.clone();
                p["timeline"]["a1_gain_envelope"]["keys"][0]["gain"] = 1.into();
                p
            },
        ] {
            fs::write(&path, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&path).is_err(), "{bad}");
        }
        let duplicate = String::from_utf8(valid)?.replacen(
            "\"a1_gain_envelope\": {",
            &format!("\"a1_gain_envelope\":{envelope},\"a1_gain_envelope\":{{"),
            1,
        );
        fs::write(&path, duplicate)?;
        assert!(Timeline::load(&path).is_err());
        t.clear_a1_gain_envelope(2)?;
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, previous);
        Ok(())
    }
}

#[cfg(test)]
mod hfr_pitch_timeline_tests {
    use super::*;

    fn original(root: &Path, rate: u32) -> Result<(Timeline, HfrPitchAudio)> {
        let mut cut = Timeline::default();
        cut.base.fps = 60;
        let clip_id = cut.append_video(Media {
            path: root.join("Origin.mov"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        cut.set_primary_retime(
            clip_id,
            Retime::Forward {
                speed: 60.0 / rate as f32,
            },
        )?;
        cut.set_gap_before(clip_id, 500)?;
        cut.audio.push(AudioClip {
            id: 2,
            path: root.join("A1.wav"),
            source_duration_ms: 2_000,
            in_ms: 125,
            out_ms: 1_875,
            start_ms: 0,
            gain: 0.8,
            track: 0,
        });
        cut.validate()?;
        Ok((
            cut,
            HfrPitchAudio {
                clip_id,
                source_rate: rate,
                input: HfrPitchAudioInput::Pcm16,
            },
        ))
    }

    #[test]
    fn clock_and_no_mutation_for_incompatible_source_or_timing() -> Result<()> {
        let home = tempfile::tempdir()?;
        for rate in [144, 240] {
            let (mut cut, binding) = original(home.path(), rate)?;
            let prior = cut.clone();
            cut.set_hfr_pitch_audio(Some(binding))?;
            let clock = cut.hfr_pitch_audio_clock()?.unwrap();
            assert_eq!(clock.program_start_frame(), 30);
            assert_eq!(clock.program_end_frame(), 30 + 2 * u64::from(rate));
            assert_eq!(clock.program_start_sample(), 24_000);
            assert_eq!(clock.source_samples(), 96_000);
            assert_eq!(clock.program_end_sample(), (30 + 2 * u64::from(rate)) * 800);
            assert_eq!(cut.audio, prior.audio);
            assert_eq!(cut.base, prior.base);
            let before = cut.clone();
            assert!(cut.set_gap_before(binding.clip_id, 501).is_err());
            assert!(cut.trim_video(0, 1, 2_000).is_err());
            assert!(cut.remove_video(0).is_err());
            assert!(cut
                .set_primary_retime(binding.clip_id, Retime::default())
                .is_err());
            assert!(cut
                .set_color_grade(
                    binding.clip_id,
                    ColorGrade {
                        brightness: 0.1,
                        ..ColorGrade::default()
                    }
                )
                .is_err());
            let mut wrong_path = before.clone();
            wrong_path.base.clips[0].media.path = home.path().join("another.mov");
            assert!(authorize_edit(&before, &wrong_path).is_err());
            let mut altered_rate = before.clone();
            altered_rate.base.fps = 120;
            assert!(altered_rate.validate().is_err());
            assert_eq!(cut, before);

            let other = cut.append_video(Media {
                path: home.path().join("later.mp4"),
                duration_ms: 1000,
                has_audio: false,
            })?;
            cut.append_video(Media {
                path: home.path().join("last.mp4"),
                duration_ms: 1000,
                has_audio: false,
            })?;
            let before = cut.clone();
            assert!(cut
                .set_transition(other, Some((TransitionKind::Dissolve, 250)))
                .is_err());
            assert!(cut.reorder_video(0, 1).is_err());
            assert!(cut
                .set_hfr_pitch_audio(Some(HfrPitchAudio {
                    clip_id: other,
                    ..binding
                }))
                .is_err());
            assert_eq!(cut, before);
        }
        Ok(())
    }

    #[test]
    fn only_exact_clear_or_explicit_picture_only_conversion_can_remove_binding() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (mut active, binding) = original(home.path(), 144)?;
        active.set_hfr_pitch_audio(Some(binding))?;

        let mut mute_in_place = active.clone();
        mute_in_place.base.clips[0].volume = 0.0;
        assert!(mute_in_place.validate().is_err());
        assert!(authorize_edit(&active, &mute_in_place).is_err());

        let mut kept_audible = active.clone();
        kept_audible.set_hfr_pitch_audio(None)?;
        authorize_edit(&active, &kept_audible)?;
        let mut picture_only = kept_audible.clone();
        picture_only.base.clips[0].volume = 0.0;
        authorize_edit(&active, &picture_only)?;
        assert!(picture_only.hfr_pitch_audio_clock()?.is_none());
        assert_eq!(
            picture_only.primary_retime(binding.clip_id),
            active.primary_retime(binding.clip_id)
        );
        let mut two_edits = picture_only.clone();
        two_edits.audio[0].start_ms += 1;
        assert!(authorize_edit(&active, &two_edits).is_err());

        // Ordinary lock operations preserve the effect, but changing or
        // clearing it (even by direct mutation) is not an allowed edit.
        active.set_edit_lock(Lane::V1, true)?;
        active.validate()?;
        assert!(active.set_hfr_pitch_audio(None).is_err());
        let mut locked_replace = active.clone();
        locked_replace.hfr_pitch_audio = None;
        assert!(authorize_edit(&active, &locked_replace).is_err());
        Ok(())
    }

    #[test]
    fn only_present_named_binding_uses_v39_and_clear_restores_prior_bytes() -> Result<()> {
        use serde_json::Value;
        let home = tempfile::tempdir()?;
        let path = home.path().join("test.kadrs");
        let (mut cut, binding) = original(home.path(), 240)?;
        cut.save(&path)?;
        let old = fs::read(&path)?;
        let old_version = cut.project_schema_version();
        assert_ne!(old_version, HFR_PITCH_AUDIO_VERSION);
        cut.set_hfr_pitch_audio(Some(binding))?;
        cut.save(&path)?;
        let written = fs::read(&path)?;
        let valid: Value = serde_json::from_slice(&written)?;
        let payload = valid["timeline"]["hfr_pitch_audio"].clone();
        assert_eq!(valid["version"], 39);
        assert_eq!(payload.as_object().unwrap().len(), 2);
        assert_eq!(Timeline::load(&path)?, cut);
        for bad in [
            {
                let mut p = valid.clone();
                p["version"] = old_version.into();
                p
            },
            {
                let mut p = valid.clone();
                p["version"] = 38.into();
                p
            },
            {
                let mut p = valid.clone();
                p["timeline"]["hfr_pitch_audio"] = Value::Null;
                p
            },
            {
                let mut p = valid.clone();
                p["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("hfr_pitch_audio");
                p
            },
            {
                let mut p = valid.clone();
                p["hfr_pitch_audio"] = payload.clone();
                p
            },
            {
                let mut p = valid.clone();
                p["timeline"]["base"]["hfr_pitch_audio"] = payload.clone();
                p
            },
            {
                let mut p = valid.clone();
                p["project"] = serde_json::json!({"hfr_pitch_audio": payload.clone()});
                p
            },
            {
                let mut p = valid.clone();
                p["timeline"]["hfr_pitch_audio"]["path"] = "/wrong.mov".into();
                p
            },
            {
                let mut p = valid.clone();
                p["timeline"]["hfr_pitch_audio"] =
                    serde_json::json!([binding.clip_id, binding.source_rate]);
                p
            },
        ] {
            fs::write(&path, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&path).is_err(), "{bad}");
        }
        let duplicate = String::from_utf8(written)?.replacen(
            "\"hfr_pitch_audio\": {",
            &format!("\"hfr_pitch_audio\":{payload},\"hfr_pitch_audio\":{{"),
            1,
        );
        fs::write(&path, duplicate)?;
        assert!(Timeline::load(&path).is_err());
        cut.set_hfr_pitch_audio(None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, old);
        Ok(())
    }

    #[test]
    fn aac_v40_preserves_a1_and_refuses_retag_or_legacy_fallback_on_disk() -> Result<()> {
        use crate::a1_gain_envelope::{A1GainEnvelope, A1GainKey};
        use serde_json::Value;
        let home = tempfile::tempdir()?;
        let path = home.path().join("hfr-a1.kadrs");
        let (mut cut, pcm) = original(home.path(), 144)?;
        let samples = cut.a1_gain_target_samples(2)?;
        cut.set_a1_gain_envelope(A1GainEnvelope {
            clip_id: 2,
            visible_samples: samples,
            keys: vec![
                A1GainKey {
                    sample: 0,
                    gain_permille: 925,
                },
                A1GainKey {
                    sample: samples - 1,
                    gain_permille: 1400,
                },
            ],
        })?;
        cut.save(&path)?;
        let baseline_v38 = fs::read(&path)?;
        assert_eq!(cut.project_schema_version(), 38);

        cut.set_hfr_pitch_audio(Some(pcm))?;
        cut.save(&path)?;
        let baseline_v39 = fs::read(&path)?;
        let old: Value = serde_json::from_slice(&baseline_v39)?;
        assert_eq!(old["version"], 39);
        assert!(old["timeline"]["hfr_pitch_audio"].get("input").is_none());
        let before = cut.clone();
        let aac = HfrPitchAudio {
            input: HfrPitchAudioInput::AacLc,
            ..pcm
        };
        assert!(cut.set_hfr_pitch_audio(Some(aac)).is_err());
        assert_eq!(cut, before);
        let mut retagged = cut.clone();
        retagged.hfr_pitch_audio = Some(aac);
        retagged.validate()?; // An isolated valid snapshot cannot prove intent.
        assert!(authorize_edit(&cut, &retagged).is_err());

        cut.set_hfr_pitch_audio(None)?;
        cut.set_hfr_pitch_audio(Some(aac))?;
        cut.save(&path)?;
        let active_v40 = fs::read(&path)?;
        let wire: Value = serde_json::from_slice(&active_v40)?;
        assert_eq!(wire["version"], 40);
        assert_eq!(wire["timeline"]["hfr_pitch_audio"]["input"], "aac_lc");
        assert_eq!(
            wire["timeline"]["hfr_pitch_audio"]
                .as_object()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            wire["timeline"]["a1_gain_envelope"],
            old["timeline"]["a1_gain_envelope"]
        );
        assert_eq!(cut, Timeline::load(&path)?);
        assert_eq!(
            cut.hfr_pitch_audio_clock()?,
            before.hfr_pitch_audio_clock()?
        );
        assert!(cut.set_hfr_pitch_audio(Some(pcm)).is_err());
        let mut wrong = cut.clone();
        wrong.hfr_pitch_audio = Some(pcm);
        assert!(authorize_edit(&cut, &wrong).is_err());

        for bad in [
            {
                let mut p = wire.clone();
                p["version"] = 39.into();
                p
            },
            {
                let mut p = wire.clone();
                p["timeline"]["hfr_pitch_audio"] = old["timeline"]["hfr_pitch_audio"].clone();
                p
            },
            {
                let mut p = wire.clone();
                p["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("hfr_pitch_audio");
                p
            },
            {
                let mut p = wire.clone();
                p["timeline"]["hfr_pitch_audio"]["input"] = Value::Null;
                p
            },
            {
                let mut p = wire.clone();
                p["timeline"]["hfr_pitch_audio"]["input"] = "pcm16".into();
                p
            },
        ] {
            fs::write(&path, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&path).is_err(), "{bad}");
        }
        cut.set_hfr_pitch_audio(None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, baseline_v38);
        cut.set_hfr_pitch_audio(Some(pcm))?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, baseline_v39);
        Ok(())
    }
}

#[cfg(test)]
mod source_relink_timeline_tests {
    use super::*;
    use crate::branches_compare::{MergeKey, MergePlan, MergeStatus};
    use serde_json::Value;

    fn prepared(root: &Path, fps: u32) -> Result<(Timeline, RelinkPin)> {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        let id = cut.append_video(Media {
            path: root.join("исходник • A.mov"),
            duration_ms: 1500,
            has_audio: true,
        })?;
        cut.trim_video(0, 250, 1000)?;
        cut.base.clips[0].volume = 0.81;
        cut.append_video(Media {
            path: root.join("neighbor.mov"),
            duration_ms: 1750,
            has_audio: false,
        })?;
        cut.audio.push(AudioClip {
            id: cut.fresh_id()?,
            path: root.join("independent.wav"),
            source_duration_ms: 2000,
            in_ms: 250,
            out_ms: 1750,
            start_ms: 5,
            track: 0,
            gain: 0.67,
        });
        cut.validate()?;
        Ok((
            cut,
            RelinkPin {
                clip_id: id,
                fingerprint: RelinkFingerprint {
                    bytes: 121700,
                    sha256: "5b".repeat(32),
                },
            },
        ))
    }

    #[test]
    fn exact_path_only_with_lock_stale_and_reuse_refusals() -> Result<()> {
        let home = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut cut, pin) = prepared(home.path(), fps)?;
            let before = cut.clone();
            let id = pin.clip_id;
            let old = cut.source_relink_target(id)?.path.clone();
            let replacement = home.path().join("перемещённый A.mov");
            assert!(cut
                .apply_source_relink(id, &old, &pin.fingerprint, replacement.clone())
                .is_err());
            cut.set_source_relink_pin(Some(pin.clone()))?;
            authorize_edit(&before, &cut)?;
            assert!(cut.source_relink_target(cut.base.clips[1].id).is_err());
            let stable = cut.clone();
            let invalid = RelinkFingerprint {
                bytes: pin.fingerprint.bytes,
                sha256: "c9".repeat(32),
            };
            let spelling = home.path().join(".").join(old.file_name().unwrap());
            assert_eq!(spelling, old); // Component equality is not the expected name.
            assert_ne!(spelling.as_os_str(), old.as_os_str());
            for (expected, digest, path) in [
                (spelling, &pin.fingerprint, replacement.clone()),
                (old.clone(), &invalid, replacement.clone()),
                (old.clone(), &pin.fingerprint, old.clone()),
                (old.clone(), &pin.fingerprint, cut.audio[0].path.clone()),
                (
                    old.clone(),
                    &pin.fingerprint,
                    cut.base.clips[1].media.path.clone(),
                ),
                (
                    old.clone(),
                    &pin.fingerprint,
                    home.path().join("child").join("..").join("other.mov"),
                ),
                (old.clone(), &pin.fingerprint, PathBuf::from("relative.mov")),
            ] {
                assert!(cut
                    .apply_source_relink(id, &expected, digest, path)
                    .is_err());
                assert_eq!(cut, stable);
            }
            assert!(cut.remove_video(0).is_err());
            assert!(cut.split_video(0, 500).is_err());
            assert!(cut
                .set_primary_retime(id, Retime::Forward { speed: 2.0 })
                .is_err());
            cut.set_sync_lock(0, true)?;
            cut.validate()?; // Stored evidence remains usable for a read-only render.
            assert!(cut
                .apply_source_relink(id, &old, &pin.fingerprint, replacement.clone())
                .is_err());
            cut.set_sync_lock(0, false)?;
            cut.set_edit_lock(Lane::V1, true)?;
            cut.validate()?;
            assert!(cut
                .apply_source_relink(id, &old, &pin.fingerprint, replacement.clone())
                .is_err());
            cut.set_edit_lock(Lane::V1, false)?;

            cut.apply_source_relink(id, &old, &pin.fingerprint, replacement.clone())?;
            let mut expected = stable.clone();
            expected.base.clips[0].media.path = replacement;
            assert_eq!(cut, expected);
            assert!(authorize_edit(&stable, &cut).is_err());
            let mut next_gain = stable.clone();
            next_gain.audio[0].gain = 0.5;
            authorize_edit(&stable, &next_gain)?;
            let mut generic_clear = cut.clone();
            generic_clear.source_relink_pin = None;
            assert!(authorize_edit(&stable, &generic_clear).is_err());
            let mut retagged = stable.clone();
            retagged.source_relink_pin.as_mut().unwrap().fingerprint = invalid;
            assert!(authorize_edit(&stable, &retagged).is_err());

            let mut export = cut.clone();
            export.base.fps = 30;
            assert!(export.validate().is_err());
            export.validate_for_render()?;
            cut.set_source_relink_pin(None)?;
            cut.remove_video(0)?;
            assert!(cut.source_relink_pin.is_none());
        }
        Ok(())
    }

    #[test]
    fn v41_requires_exact_named_pin_while_clear_restores_old_bytes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (mut cut, pin) = prepared(home.path(), 60)?;
        let path = home.path().join("editor.kadrs");
        cut.save(&path)?;
        let baseline = fs::read(&path)?;
        let ordinary_version = cut.project_schema_version();
        cut.set_source_relink_pin(Some(pin))?;
        cut.save(&path)?;
        let authored = fs::read(&path)?;
        let v41: Value = serde_json::from_slice(&authored)?;
        let payload = v41["timeline"]["source_relink_pin"].clone();
        assert_eq!(v41["version"], 41);
        assert_eq!(payload.as_object().unwrap().len(), 2);
        assert_eq!(Timeline::load(&path)?, cut); // Originals intentionally absent; wire is still reviewable.
        for broken in [
            {
                let mut v = v41.clone();
                v["version"] = ordinary_version.into();
                v
            },
            {
                let mut v = v41.clone();
                v["version"] = 40.into();
                v
            },
            {
                let mut v = v41.clone();
                v["timeline"]["source_relink_pin"] = Value::Null;
                v
            },
            {
                let mut v = v41.clone();
                v["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("source_relink_pin");
                v
            },
            {
                let mut v = v41.clone();
                v["timeline"]["base"]["source_relink_pin"] = payload.clone();
                v
            },
            {
                let mut v = v41.clone();
                v["source_relink_pin"] = payload.clone();
                v
            },
            {
                let mut v = v41.clone();
                v["project"] = serde_json::json!({"source_relink_pin":payload.clone()});
                v
            },
            {
                let mut v = v41.clone();
                v["timeline"]["source_relink_pin"]["clip_id"] = 999.into();
                v
            },
            {
                let mut v = v41.clone();
                v["timeline"]["source_relink_pin"]["fingerprint"]["path"] = "/injected.mov".into();
                v
            },
        ] {
            fs::write(&path, serde_json::to_vec(&broken)?)?;
            assert!(Timeline::load(&path).is_err(), "{broken}");
        }
        let duplicate = String::from_utf8(authored)?.replacen(
            "\"source_relink_pin\": {",
            &format!("\"source_relink_pin\":{payload},\"source_relink_pin\":{{"),
            1,
        );
        fs::write(&path, duplicate)?;
        assert!(Timeline::load(&path).is_err());
        cut.set_source_relink_pin(None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, baseline);
        Ok(())
    }

    #[test]
    fn compare_marks_pin_and_locator_unsupported_without_blocking_separate_audio_gain() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        let (plain, pin) = prepared(home.path(), 60)?;
        let mut pinned = plain.clone();
        pinned.set_source_relink_pin(Some(pin.clone()))?;
        let first = MergePlan::compare(Some(&plain), &plain, &pinned)?;
        assert!(first
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(first.check_supported_branch_child().is_err());
        let old = pinned.base.clips[0].media.path.clone();
        let mut incoming = pinned.clone();
        incoming.apply_source_relink(
            pin.clip_id,
            &old,
            &pin.fingerprint,
            home.path().join("moved.mov"),
        )?;
        incoming.audio[0].gain = 0.95;
        let plan = MergePlan::compare(Some(&pinned), &pinned, &incoming)?;
        assert!(plan
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::TimelineStructure
                && row.status == MergeStatus::Unsupported));
        assert!(plan.apply(&pinned, &[MergeKey::TimelineStructure]).is_err());
        let gain = plan.apply(&pinned, &[MergeKey::AudioGain(pinned.audio[0].id)])?;
        assert_eq!(gain.base.clips[0].media.path, old);
        assert_eq!(gain.source_relink_pin, Some(pin));
        assert_eq!(gain.audio[0].gain, 0.95);
        Ok(())
    }
}

#[cfg(test)]
mod source_relink_group_timeline_tests {
    use super::*;
    use crate::branches_compare::{MergeKey, MergePlan, MergeStatus};
    use serde_json::Value;

    fn cut(root: &Path) -> Result<(Timeline, RelinkGroupPin)> {
        let mut cut = Timeline::default();
        cut.base.fps = 60;
        let left = cut.append_video(Media {
            path: root.join("source.mov"),
            duration_ms: 1000,
            has_audio: true,
        })?;
        let next = cut.append_video(Media {
            path: root.join("neighbor.mov"),
            duration_ms: 700,
            has_audio: false,
        })?;
        let later_half = cut.split_video(0, 600)?;
        let middle = cut.split_video(0, 300)?;
        let audio_id = cut.fresh_id()?;
        cut.audio.push(AudioClip {
            id: audio_id,
            path: root.join("A1.wav"),
            source_duration_ms: 1000,
            in_ms: 99,
            out_ms: 999,
            start_ms: 27,
            gain: 0.8,
            track: 0,
        });
        assert_eq!(
            cut.base.clips.iter().map(|c| c.id).collect::<Vec<_>>(),
            [left, middle, later_half, next]
        );
        let ids = vec![left, later_half, middle];
        Ok((
            cut,
            RelinkGroupPin {
                clip_ids: ids,
                fingerprint: RelinkFingerprint {
                    bytes: 8291,
                    sha256: "91".repeat(32),
                },
            },
        ))
    }

    #[test]
    fn complete_sorted_group_and_stale_scope_are_enforced_before_any_locator_mutation() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let (mut cut, pin) = cut(root.path())?;
        let bare = cut.clone();
        let old = cut.base.clips[0].media.path.clone();
        let renamed = root.path().join("новый исходник.mov");
        let first = pin.clip_ids[0];
        assert!(cut.source_relink_target(first).is_err());
        for id in &pin.clip_ids {
            assert_eq!(
                cut.source_relink_group_targets(*id)?,
                (old.clone(), pin.clip_ids.clone())
            );
        }
        let mut subset = pin.clone();
        subset.clip_ids.pop();
        assert!(cut
            .set_source_relink_group_pin(Some(subset.clone()))
            .is_err());
        assert_eq!(cut, bare);
        let fourth = cut.base.clips.last().unwrap().id;
        assert!(cut.source_relink_group_targets(fourth).is_err());
        cut.set_source_relink_group_pin(Some(pin.clone()))?;
        authorize_edit(&bare, &cut)?;
        let pinned = cut.clone();

        let wrong = RelinkFingerprint {
            bytes: pin.fingerprint.bytes,
            sha256: "e0".repeat(32),
        };
        let alias = old
            .parent()
            .unwrap()
            .join(".")
            .join(old.file_name().unwrap());
        assert_eq!(alias, old);
        assert_ne!(alias.as_os_str(), old.as_os_str());
        for (old_path, ids, proven, new_path) in [
            (
                alias.clone(),
                pin.clip_ids.as_slice(),
                &pin.fingerprint,
                renamed.clone(),
            ),
            (
                old.clone(),
                subset.clip_ids.as_slice(),
                &pin.fingerprint,
                renamed.clone(),
            ),
            (
                old.clone(),
                pin.clip_ids.as_slice(),
                &wrong,
                renamed.clone(),
            ),
            (
                old.clone(),
                pin.clip_ids.as_slice(),
                &pin.fingerprint,
                old.clone(),
            ),
            (
                old.clone(),
                pin.clip_ids.as_slice(),
                &pin.fingerprint,
                cut.audio[0].path.clone(),
            ),
            (
                old.clone(),
                pin.clip_ids.as_slice(),
                &pin.fingerprint,
                cut.base.clips.last().unwrap().media.path.clone(),
            ),
        ] {
            assert!(cut
                .apply_source_relink_group(&old_path, ids, proven, new_path)
                .is_err());
            assert_eq!(cut, pinned);
        }
        assert!(cut.remove_video(1).is_err());
        assert!(cut.split_video(1, 400).is_err());
        assert!(cut
            .set_primary_retime(first, Retime::Forward { speed: 2.0 })
            .is_err());
        assert_eq!(cut, pinned);
        let mut with_alias = pinned.clone();
        with_alias.base.clips[1].media.path = alias;
        assert!(with_alias.validate().is_err());
        let mut linked_ref = pinned.clone();
        linked_ref.audio[0].path = old.clone();
        assert!(linked_ref.source_relink_group_targets(first).is_err());
        let mut different_media = pinned.clone();
        different_media.base.clips[1].media.duration_ms += 1;
        assert!(different_media.validate().is_err());
        let mut overlap = pinned.clone();
        overlap.base.clips[1].in_ms -= 1;
        assert!(overlap.validate().is_err());
        let mut bad_members = pinned.clone();
        bad_members
            .source_relink_group_pin
            .as_mut()
            .unwrap()
            .clip_ids
            .pop();
        assert!(bad_members.validate().is_err());

        cut.set_sync_lock(0, true)?;
        cut.validate()?;
        assert!(cut
            .apply_source_relink_group(&old, &pin.clip_ids, &pin.fingerprint, renamed.clone())
            .is_err());
        cut.set_sync_lock(0, false)?;
        cut.set_edit_lock(Lane::V1, true)?;
        cut.validate()?;
        assert!(cut
            .apply_source_relink_group(&old, &pin.clip_ids, &pin.fingerprint, renamed.clone())
            .is_err());
        cut.set_edit_lock(Lane::V1, false)?;
        cut.apply_source_relink_group(&old, &pin.clip_ids, &pin.fingerprint, renamed.clone())?;
        let mut expected = pinned.clone();
        for clip in &mut expected.base.clips {
            if pin.clip_ids.contains(&clip.id) {
                clip.media.path = renamed.clone();
            }
        }
        assert_eq!(cut, expected);
        assert!(authorize_edit(&pinned, &cut).is_err());
        let mut raw_clear = cut.clone();
        raw_clear.source_relink_group_pin = None;
        assert!(authorize_edit(&pinned, &raw_clear).is_err());
        let mut resampled = cut.clone();
        resampled.base.fps = 30;
        assert!(resampled.validate().is_err());
        resampled.validate_for_render()?;
        cut.set_source_relink_group_pin(None)?;
        cut.remove_video(1)?;
        Ok(())
    }

    #[test]
    fn v42_requires_only_named_complete_group_and_branch_never_transfers_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (plain, pin) = cut(root.path())?;
        let path = root.path().join("doc.kadrs");
        plain.save(&path)?;
        let old_bytes = fs::read(&path)?;
        let mut pinned = plain.clone();
        pinned.set_source_relink_group_pin(Some(pin.clone()))?;
        let fresh = MergePlan::compare(Some(&plain), &plain, &pinned)?;
        assert!(fresh
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(fresh.check_supported_branch_child().is_err());
        let old = pinned.base.clips[0].media.path.clone();
        let mut incoming = pinned.clone();
        incoming.apply_source_relink_group(
            &old,
            &pin.clip_ids,
            &pin.fingerprint,
            root.path().join("replacement.mov"),
        )?;
        incoming.audio[0].gain = 0.9;
        let plan = MergePlan::compare(Some(&pinned), &pinned, &incoming)?;
        assert!(plan
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::TimelineStructure
                && row.status == MergeStatus::Unsupported));
        assert!(plan.apply(&pinned, &[MergeKey::TimelineStructure]).is_err());
        let mixed = plan.apply(&pinned, &[MergeKey::AudioGain(pinned.audio[0].id)])?;
        assert_eq!(
            mixed.source_relink_group_pin,
            pinned.source_relink_group_pin
        );
        assert_eq!(mixed.base, pinned.base);
        assert_eq!(mixed.audio[0].gain, 0.9);

        pinned.save(&path)?;
        let bytes = fs::read(&path)?;
        let wire: Value = serde_json::from_slice(&bytes)?;
        let payload = wire["timeline"]["source_relink_group_pin"].clone();
        assert_eq!(wire["version"], 42);
        assert_eq!(Timeline::load(&path)?, pinned);
        for broken in [
            {
                let mut value = wire.clone();
                value["version"] = 41.into();
                value
            },
            {
                let mut value = wire.clone();
                value["timeline"]["source_relink_group_pin"] = Value::Null;
                value
            },
            {
                let mut value = wire.clone();
                value["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("source_relink_group_pin");
                value
            },
            {
                let mut value = wire.clone();
                value["timeline"]["source_relink_pin"] = serde_json::json!({
                    "clip_id":pinned.base.clips.last().unwrap().id,
                    "fingerprint":pin.fingerprint
                });
                value
            },
            {
                let mut value = wire.clone();
                value["timeline"]["base"]["source_relink_group_pin"] = payload.clone();
                value
            },
            {
                let mut value = wire.clone();
                value["source_relink_group_pin"] = payload.clone();
                value
            },
            {
                let mut value = wire.clone();
                value["timeline"]["source_relink_group_pin"]["clip_ids"] =
                    serde_json::json!(pin.clip_ids[..2]);
                value
            },
        ] {
            fs::write(&path, serde_json::to_vec(&broken)?)?;
            assert!(Timeline::load(&path).is_err(), "{broken}");
        }
        let duplicate = String::from_utf8(bytes)?.replacen(
            "\"source_relink_group_pin\": {",
            &format!("\"source_relink_group_pin\":{payload},\"source_relink_group_pin\":{{"),
            1,
        );
        fs::write(&path, duplicate)?;
        assert!(Timeline::load(&path).is_err());
        pinned.set_source_relink_group_pin(None)?;
        pinned.save(&path)?;
        assert_eq!(fs::read(&path)?, old_bytes);
        Ok(())
    }
}

#[cfg(test)]
mod a1_bell_timeline_tests {
    use super::*;
    use crate::{
        a1_gain_envelope::A1GainKey,
        branches_compare::{MergeKey, MergePlan, MergeStatus},
    };
    use serde_json::Value;

    fn cut(root: &Path, fps: u32, native: bool) -> Result<Timeline> {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        cut.append_video(Media {
            path: root.join("video.mov"),
            duration_ms: 250,
            has_audio: false,
        })?;
        cut.audio.push(AudioClip {
            id: 2,
            path: root.join("a1.wav"),
            source_duration_ms: 1000,
            in_ms: 125,
            out_ms: 175,
            start_ms: 200,
            gain: 0.8,
            track: A1_GAIN_TRACK,
        });
        if native {
            cut.native_v1 = Some(NativeV1::from_legacy(&cut)?);
        }
        cut.validate()?;
        Ok(cut)
    }

    fn model() -> A1BellEq {
        A1BellEq {
            clip_id: 2,
            visible_samples: 2400,
            center_hz: 1250,
            q_milli: 875,
            gain_cdb: 650,
            enabled: true,
        }
    }

    fn envelope(id: u64) -> A1GainEnvelope {
        A1GainEnvelope {
            clip_id: id,
            visible_samples: 2400,
            keys: vec![
                A1GainKey {
                    sample: 0,
                    gain_permille: 900,
                },
                A1GainKey {
                    sample: 2399,
                    gain_permille: 1200,
                },
            ],
        }
    }

    #[test]
    fn exact_ordinary_native_geometry_with_safe_nonzero_trim_and_clock() -> Result<()> {
        let root = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            for native in [false, true] {
                let mut good = cut(root.path(), fps, native)?;
                let unchanged = good.clone();
                assert_eq!(good.a1_bell_target_samples(2)?, 2400);
                good.set_a1_bell_eq(model())?;
                assert_eq!(good.audio, unchanged.audio);
                assert_eq!(good.base, unchanged.base);
                assert_eq!(good.native_v1, unchanged.native_v1);
                assert_eq!(good.project_schema_version(), 43);
                let mut end_bad = unchanged.clone();
                end_bad.audio[0].start_ms += 1;
                assert_eq!(end_bad.duration_ms(), 251);
                assert!(end_bad.set_a1_bell_eq(model()).is_err());
                assert!(end_bad.a1_bell_eq.is_none());
                good.clear_a1_bell_eq(2)?;
                assert_eq!(good, unchanged);
            }
        }
        Ok(())
    }

    #[test]
    fn bell_edit_scope_guards_split_authority_and_allows_independent_a1_gain() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cut = cut(root.path(), 120, false)?;
        let mut other = cut.audio[0].clone();
        other.id = 3;
        other.path = root.path().join("different-a1.wav");
        cut.audio.push(other);
        cut.set_a1_gain_envelope(envelope(3))?;
        cut.set_sync_lock(1, true)?; // Unrelated A2 protection is preserved.
        let base = cut.clone();
        cut.set_a1_bell_eq(model())?;
        authorize_edit(&base, &cut)?;
        assert_eq!(cut.a1_gain_envelope, base.a1_gain_envelope);
        let original = cut.clone();
        assert!(cut.set_a1_gain_envelope(envelope(2)).is_err());
        assert!(cut
            .set_a1_bell_eq(A1BellEq {
                clip_id: 3,
                ..model()
            })
            .is_err());
        assert!(cut
            .set_a1_bell_eq(A1BellEq {
                visible_samples: 2399,
                ..model()
            })
            .is_err());
        assert_eq!(cut, original);

        let mut newer = cut.clone();
        newer.a1_bell_eq.as_mut().unwrap().center_hz = 1300;
        newer.audio[0].start_ms -= 1;
        assert!(authorize_edit(&cut, &newer).is_err());
        let mut slipped = cut.clone();
        slipped.audio[0].in_ms += 1;
        slipped.audio[0].out_ms += 1;
        slipped.validate()?;
        assert!(authorize_edit(&cut, &slipped).is_err());
        let mut allowed_gain = cut.clone();
        allowed_gain.audio[0].gain = 0.3;
        authorize_edit(&cut, &allowed_gain)?;
        allowed_gain.validate()?;

        cut.set_sync_lock(0, true)?;
        cut.validate()?;
        assert!(cut.clear_a1_bell_eq(2).is_err());
        assert!(cut.a1_bell_target_samples(2).is_err());
        cut.set_sync_lock(0, false)?;
        cut.set_edit_lock(Lane::Audio(A1_GAIN_TRACK), true)?;
        cut.validate()?;
        assert!(cut.set_a1_bell_eq(model()).is_err());
        cut.set_edit_lock(Lane::Audio(A1_GAIN_TRACK), false)?;
        cut.set_track_enabled(TrackKind::Audio, A1_GAIN_TRACK, false)?;
        cut.validate()?;
        assert!(cut.a1_bell_target_samples(2).is_err());
        cut.clear_a1_bell_eq(2)?;
        assert!(cut.a1_bell_eq.is_none());

        let mut relying_on_caption = base;
        relying_on_caption.audio[0].start_ms += 1;
        let cue = relying_on_caption.add_caption(CaptionText {
            start_ms: 200,
            end_ms: 300,
            text: "One optional frame extension".into(),
        })?;
        relying_on_caption.set_a1_bell_eq(model())?;
        let prior = relying_on_caption.clone();
        assert!(relying_on_caption.remove_caption(cue).is_err());
        assert_eq!(relying_on_caption, prior);
        Ok(())
    }

    #[test]
    fn bypass_keeps_strict_v43_wire_and_bell_branch_is_opaque() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("authored.kadrs");
        let old = cut(root.path(), 24, false)?;
        old.save(&path)?;
        let baseline = fs::read(&path)?;
        let mut bypass = old.clone();
        bypass.set_a1_bell_eq(A1BellEq {
            enabled: false,
            ..model()
        })?;
        bypass.save(&path)?;
        let stored = fs::read(&path)?;
        let parsed: Value = serde_json::from_slice(&stored)?;
        let payload = parsed["timeline"]["a1_bell_eq"].clone();
        assert_eq!(parsed["version"], 43);
        assert_eq!(Timeline::load(&path)?, bypass);
        let mut effective = bypass.clone();
        effective.base.fps = 30;
        assert!(effective.validate().is_err());
        effective.validate_for_render()?;
        let plan = MergePlan::compare(Some(&old), &old, &bypass)?;
        assert!(plan
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(plan.check_supported_branch_child().is_err());
        for invalid in [
            {
                let mut v = parsed.clone();
                v["version"] = 42.into();
                v
            },
            {
                let mut v = parsed.clone();
                v["timeline"]["a1_bell_eq"] = Value::Null;
                v
            },
            {
                let mut v = parsed.clone();
                v["timeline"].as_object_mut().unwrap().remove("a1_bell_eq");
                v
            },
            {
                let mut v = parsed.clone();
                v["timeline"]["base"]["a1_bell_eq"] = payload.clone();
                v
            },
            {
                let mut v = parsed.clone();
                v["a1_bell_eq"] = payload.clone();
                v
            },
            {
                let mut v = parsed.clone();
                v["project"] = serde_json::json!({"a1_bell_eq":payload.clone()});
                v
            },
        ] {
            fs::write(&path, serde_json::to_vec(&invalid)?)?;
            assert!(Timeline::load(&path).is_err(), "{invalid}");
        }
        let duplicate = String::from_utf8(stored)?.replacen(
            "\"a1_bell_eq\": {",
            &format!("\"a1_bell_eq\":{payload},\"a1_bell_eq\":{{"),
            1,
        );
        fs::write(&path, duplicate)?;
        assert!(Timeline::load(&path).is_err());
        bypass.clear_a1_bell_eq(2)?;
        bypass.save(&path)?;
        assert_eq!(fs::read(&path)?, baseline);
        Ok(())
    }
}

#[cfg(test)]
mod temporal_half_speed_timeline_tests {
    use super::*;
    use crate::{
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        temporal_brush::{
            double_speed_donor, double_speed_frame_shadow, half_speed_frame_shadow,
            reverse_frame_shadow, BrushPoint,
        },
    };
    use serde_json::Value;

    fn cut(root: &Path, fps: u32) -> Result<(Timeline, u64, u64)> {
        let mut t = Timeline::default();
        t.base.width = 320;
        t.base.height = 180;
        t.base.fps = fps;
        let first = t.append_video(Media {
            path: root.join("before.mov"),
            duration_ms: 2000,
            has_audio: false,
        })?;
        let target = t.append_video(Media {
            path: root.join("target.mp4"),
            duration_ms: 4000,
            has_audio: true,
        })?;
        t.trim_video(1, 500, 2500)?;
        t.set_gap_before(target, 250)?;
        let audio_id = t.fresh_id()?;
        t.audio.push(AudioClip {
            id: audio_id,
            path: root.join("independent.wav"),
            source_duration_ms: 2000,
            in_ms: 125,
            out_ms: 1125,
            start_ms: 7,
            gain: 0.7,
            track: 0,
        });
        Ok((t, first, target))
    }

    fn half(fps: u32, id: u64, start_frame: u64, end_frame: u64) -> Result<TemporalStroke> {
        let (start_ms, end_ms) = half_speed_frame_shadow(fps, start_frame, end_frame)?;
        Ok(TemporalStroke {
            id,
            start_ms,
            end_ms,
            mode: TemporalMode::HalfSpeedFrames {
                fps,
                start_frame,
                end_frame,
            },
            points: vec![BrushPoint { x: 0.65, y: 0.4 }],
            radius: 0.16,
            feather: 0.2,
            strength: 1.0,
        })
    }

    #[test]
    fn half_is_exact_transform_only_and_has_one_donor_at_two_frames() -> Result<()> {
        let root = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut t, _, target) = cut(root.path(), fps)?;
            let before = t.clone();
            let start = u64::from(fps / 2) + 1;
            let short = half(fps, 4, start, start + 2)?;
            t.validate_temporal_half_speed_target(target, &short)?;
            t.set_temporal_strokes(target, vec![short.clone()])?;
            assert_eq!(t.project_schema_version(), 44);
            assert_eq!(t.base, before.base);
            assert_eq!(t.audio, before.audio);
            assert_eq!(t.video_spans(), before.video_spans());
            assert_eq!(
                t.active_temporal_strokes(&t.base.clips[1])[0].mode,
                TemporalMode::HalfSpeedFrames {
                    fps,
                    start_frame: 1,
                    end_frame: 3
                }
            );
            let pinned = t.clone();
            assert!(t.trim_video(1, 501, 2500).is_err());
            assert!(t.trim_video(1, 1000, 2500).is_err());
            assert!(t.set_gap_before(target, 251).is_err());
            assert!(t.remove_video(1).is_err());
            assert!(t.split_video(1, 1250).is_err());
            assert!(t
                .set_primary_retime(target, Retime::Forward { speed: 0.5 })
                .is_err());
            assert_eq!(t, pinned);

            t.trim_video(1, 250, 2500)?;
            let shadow = t.active_temporal_strokes(&t.base.clips[1]);
            assert_eq!(
                shadow[0].mode,
                TemporalMode::HalfSpeedFrames {
                    fps,
                    start_frame: start - u64::from(fps / 4),
                    end_frame: start + 2 - u64::from(fps / 4)
                }
            );
            let mut zero = short;
            zero.strength = 0.0;
            t.set_temporal_strokes(target, vec![zero])?;
            assert!(t.active_temporal_strokes(&t.base.clips[1]).is_empty());
            assert_eq!(t.project_schema_version(), 44);
            t.set_temporal_strokes(target, vec![])?;
            assert_eq!(t.project_schema_version(), before.project_schema_version());
        }
        Ok(())
    }

    #[test]
    fn half_mix_and_lock_refusals_are_atomic_while_independent_gain_still_edits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut t, left, target) = cut(root.path(), 120)?;
        let proposal = half(120, 2, 71, 76)?;
        let mut reverse = half(120, 3, 32, 35)?;
        reverse.mode = TemporalMode::ReverseFrames {
            fps: 120,
            start_frame: 32,
            end_frame: 35,
        };
        (reverse.start_ms, reverse.end_ms) = reverse_frame_shadow(120, 32, 35)?;
        t.set_temporal_strokes(left, vec![reverse.clone()])?;
        let prior = t.clone();
        assert!(t
            .set_temporal_strokes(target, vec![proposal.clone()])
            .is_err());
        assert_eq!(t, prior);
        t.set_temporal_strokes(left, vec![])?;
        t.set_temporal_strokes(target, vec![proposal.clone()])?;
        let saved = t.clone();
        assert!(t.set_temporal_strokes(left, vec![reverse]).is_err());
        assert!(t
            .set_color_grade(
                target,
                ColorGrade {
                    brightness: 0.1,
                    ..ColorGrade::default()
                }
            )
            .is_err());
        assert_eq!(t, saved);

        let mut alien = t.clone();
        alien.base.clips[1].media.path = root.path().join("replaced.mp4");
        alien.validate()?; // Pure shape isn't proof of source history.
        assert!(authorize_edit(&t, &alien).is_err());
        t.set_sync_lock(0, true)?;
        t.validate()?;
        assert!(t.set_temporal_strokes(target, vec![]).is_err());
        assert!(t.set_gap_before(target, 500).is_err());
        let mut gain_only = t.clone();
        gain_only.audio[0].gain = 0.28;
        authorize_edit(&t, &gain_only)?;
        t.set_sync_lock(0, false)?;
        t.set_edit_lock(Lane::V1, true)?;
        t.validate_temporal_half_speed_target(target, &proposal)?;
        assert!(t.set_temporal_strokes(target, vec![]).is_err());

        let (mut large, _, id) = cut(root.path(), 120)?;
        large.base.width = 1920;
        large.base.height = 1080;
        assert!(large
            .set_temporal_strokes(id, vec![half(120, 9, 60, 180)?])
            .is_err());
        assert!(large.temporal_strokes.is_empty());
        large.base.width = 2560;
        assert!(large
            .set_temporal_strokes(id, vec![half(120, 9, 60, 63)?])
            .is_err());
        Ok(())
    }

    #[test]
    fn v44_is_exact_and_other_branch_diff_is_not_selectable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut t, _, target) = cut(root.path(), 60)?;
        let mut eq = crate::a1_bell_eq::A1BellEq {
            clip_id: t.audio[0].id,
            visible_samples: 48000,
            center_hz: 1200,
            q_milli: 1000,
            gain_cdb: 600,
            enabled: false,
        };
        t.set_a1_bell_eq(eq)?;
        let old = t.clone();
        let path = root.path().join("project.kadrs");
        old.save(&path)?;
        let baseline = fs::read(&path)?;
        assert_eq!(old.project_schema_version(), 43);
        let proposal = half(60, 6, 32, 37)?;
        t.set_temporal_strokes(target, vec![proposal])?;
        let review = MergePlan::compare(Some(&old), &old, &t)?;
        assert!(review
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(review.check_supported_branch_child().is_err());
        t.save(&path)?;
        let bytes = fs::read(&path)?;
        let wire: Value = serde_json::from_slice(&bytes)?;
        let key = target.to_string();
        let mode = &wire["timeline"]["temporal_strokes"][&key][0]["mode"];
        assert_eq!(wire["version"], 44);
        assert_eq!(
            mode,
            &serde_json::json!({"HalfSpeedFrames":{"fps":60,"start_frame":32,"end_frame":37}})
        );
        assert_eq!(Timeline::load(&path)?, t);
        for malformed in [
            {
                let mut w = wire.clone();
                w["version"] = 43.into();
                w
            },
            {
                let mut w = wire.clone();
                w["timeline"]["temporal_strokes"][&key][0]["mode"] =
                    serde_json::json!({"ReverseFrames":{"fps":60,"start_frame":32,"end_frame":37}});
                w
            },
            {
                let mut w = wire.clone();
                w["timeline"]["temporal_strokes"][&key][0]["start_ms"] = 1.into();
                w
            },
            {
                let mut w = wire.clone();
                let misplaced = w["timeline"]["temporal_strokes"].clone();
                w["timeline"]["base"]["temporal_strokes"] = misplaced;
                w
            },
        ] {
            fs::write(&path, serde_json::to_vec(&malformed)?)?;
            assert!(Timeline::load(&path).is_err(), "{malformed}");
        }
        t.set_temporal_strokes(target, vec![])?;
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, baseline);
        eq.enabled = true;
        t.set_a1_bell_eq(eq)?; // independent A1 remains editable
        Ok(())
    }

    fn double(fps: u32, id: u64, start_frame: u64, end_frame: u64) -> Result<TemporalStroke> {
        let (start_ms, end_ms) = double_speed_frame_shadow(fps, start_frame, end_frame)?;
        Ok(TemporalStroke {
            id,
            start_ms,
            end_ms,
            mode: TemporalMode::DoubleSpeedFrames {
                fps,
                start_frame,
                end_frame,
            },
            points: vec![BrushPoint { x: 0.72, y: 0.3 }],
            radius: 0.12,
            feather: 0.22,
            strength: 1.0,
        })
    }

    #[test]
    fn double_speed_rebases_exact_source_ordinals_without_changing_program_or_audio() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        // The exact physical right trim edge is included as the exclusive OUT.
        // 24p tests the minimum; 60p the final short donor step of an even window.
        for (fps, count, relative_donors) in [
            (24_u32, 3, &[0_u64, 2, 2][..]),
            (60, 6, &[0, 2, 4, 5, 5, 5]),
            (120, 5, &[0, 2, 4, 4, 4]),
        ] {
            let (mut t, _, target) = cut(root.path(), fps)?;
            let before = t.clone();
            let end = u64::from(fps) * 5 / 2;
            let start = end - count;
            let shift = u64::from(fps) / 2;
            assert!(double(fps, 7, end - 2, end).is_err());
            let stroke = double(fps, 7, start, end)?;
            t.validate_temporal_double_speed_target(target, &stroke)?;
            t.set_temporal_strokes(target, vec![stroke.clone()])?;
            assert_eq!(t.project_schema_version(), 45);
            assert_eq!(t.video_spans(), before.video_spans());
            assert_eq!(t.base, before.base);
            assert_eq!(t.audio, before.audio);
            let active = t.active_temporal_strokes(&t.base.clips[1]);
            assert_eq!(active.len(), 1);
            let TemporalMode::DoubleSpeedFrames {
                fps: clock,
                start_frame: lo,
                end_frame: hi,
            } = active[0].mode
            else {
                panic!("active 2× was not rebased as an exact mode");
            };
            assert_eq!((clock, lo, hi), (fps, start - shift, end - shift));
            assert_eq!(
                (lo..hi)
                    .map(|k| double_speed_donor(lo, hi, k).map(|n| n - lo).unwrap())
                    .collect::<Vec<_>>(),
                relative_donors
            );
            assert_eq!(double_speed_donor(lo, hi, lo - 1), None);
            assert_eq!(double_speed_donor(lo, hi, hi), None);
            let installed = t.clone();
            assert!(t.trim_video(1, 500, 2250).is_err());
            assert!(t.set_gap_before(target, 251).is_err());
            assert!(t.remove_video(1).is_err());
            assert!(t.split_video(1, 1250).is_err());
            assert!(t
                .set_primary_retime(target, Retime::Forward { speed: 2.0 })
                .is_err());
            assert_eq!(t, installed);
            let mut zero = stroke;
            zero.strength = 0.0;
            t.set_temporal_strokes(target, vec![zero])?;
            assert_eq!(t.project_schema_version(), 45);
            assert!(t.active_temporal_strokes(&t.base.clips[1]).is_empty());
            t.set_temporal_strokes(target, vec![])?;
            assert_eq!(t, before);
        }
        Ok(())
    }

    #[test]
    fn double_speed_scope_clock_hard_budget_and_locks_refuse_atomically() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut t, left, target) = cut(root.path(), 120)?;
        let stroke = double(120, 9, 75, 82)?;
        let before = t.clone();
        let half_stroke = half(120, 5, 24, 28)?;
        t.set_temporal_strokes(left, vec![half_stroke.clone()])?;
        let with_half = t.clone();
        assert!(t
            .set_temporal_strokes(target, vec![stroke.clone()])
            .is_err());
        assert_eq!(t, with_half);
        t.set_temporal_strokes(left, vec![])?;
        let mut reverse = half_stroke.clone();
        reverse.mode = TemporalMode::ReverseFrames {
            fps: 120,
            start_frame: 24,
            end_frame: 28,
        };
        (reverse.start_ms, reverse.end_ms) = reverse_frame_shadow(120, 24, 28)?;
        t.set_temporal_strokes(left, vec![reverse.clone()])?;
        assert!(t
            .set_temporal_strokes(target, vec![stroke.clone()])
            .is_err());
        t.set_temporal_strokes(left, vec![])?;
        assert_eq!(t, before);

        let mut wrong_clock = t.clone();
        wrong_clock.base.fps = 60;
        assert!(wrong_clock
            .validate_temporal_double_speed_target(target, &stroke)
            .is_err());
        let mut unsupported = t.clone();
        unsupported.base.clips[1].media.path = root.path().join("image.webm");
        assert!(unsupported
            .validate_temporal_double_speed_target(target, &stroke)
            .is_err());
        t.set_temporal_strokes(target, vec![stroke.clone()])?;
        let saved = t.clone();
        assert!(t.set_temporal_strokes(left, vec![half_stroke]).is_err());
        assert!(t.set_temporal_strokes(left, vec![reverse]).is_err());
        assert!(t
            .set_color_grade(
                target,
                ColorGrade {
                    brightness: 0.1,
                    ..ColorGrade::default()
                }
            )
            .is_err());
        assert_eq!(t, saved);
        let mut stale_source = t.clone();
        stale_source.base.clips[1].media.path = root.path().join("other.mov");
        stale_source.validate()?;
        assert!(authorize_edit(&t, &stale_source).is_err());

        t.set_sync_lock(0, true)?;
        assert!(t.set_temporal_strokes(target, vec![]).is_err());
        let mut audio_only = t.clone();
        audio_only.audio[0].gain = 0.18;
        authorize_edit(&t, &audio_only)?;
        t.set_sync_lock(0, false)?;
        t.set_edit_lock(Lane::V1, true)?;
        t.validate_temporal_double_speed_target(target, &stroke)?;
        assert!(t.set_temporal_strokes(target, vec![]).is_err());

        let (mut portrait, _, id) = cut(root.path(), 60)?;
        portrait.base.width = 1080;
        portrait.base.height = 1920;
        // At 1080×1920, 3 donors fit and 26 exceed the 96 MiB bank,
        // while the frame-area and source work caps still pass this fixture.
        portrait.validate_temporal_double_speed_target(id, &double(60, 10, 40, 44)?)?;
        let too_many = double(60, 10, 40, 90)?;
        assert!(portrait.set_temporal_strokes(id, vec![too_many]).is_err());
        assert!(portrait.temporal_strokes.is_empty());
        Ok(())
    }

    #[test]
    fn v45_requires_double_speed_and_half_v44_preserves_its_wire() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut t, _, target) = cut(root.path(), 60)?;
        let ordinary = t.clone();
        let path = root.path().join("timeline.kadrs");
        t.save(&path)?;
        let before = fs::read(&path)?;
        let half = half(60, 11, 31, 36)?;
        t.set_temporal_strokes(target, vec![half.clone()])?;
        t.save(&path)?;
        let original_half = fs::read(&path)?;
        let half_wire: Value = serde_json::from_slice(&original_half)?;
        assert_eq!(half_wire["version"], 44);
        let restored = Timeline::load(&path)?;
        restored.save(&path)?;
        assert_eq!(fs::read(&path)?, original_half);
        let prior_half = t.clone();

        t.set_temporal_strokes(target, vec![double(60, 11, 31, 36)?])?;
        let review = MergePlan::compare(Some(&ordinary), &ordinary, &t)?;
        assert!(review
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(review.check_supported_branch_child().is_err());
        assert!(MergePlan::compare(Some(&prior_half), &prior_half, &t)?
            .check_supported_branch_child()
            .is_err());

        t.save(&path)?;
        let wire: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let id = target.to_string();
        let double_wire =
            serde_json::json!({"DoubleSpeedFrames":{"fps":60,"start_frame":31,"end_frame":36}});
        assert_eq!(wire["version"], 45);
        assert_eq!(
            wire["timeline"]["temporal_strokes"][&id][0]["mode"],
            double_wire
        );
        assert_eq!(Timeline::load(&path)?, t);
        for malformed in [
            {
                let mut w = wire.clone();
                w["version"] = 44.into();
                w
            },
            {
                let mut w = half_wire.clone();
                w["version"] = 45.into();
                w
            },
            {
                let mut w = wire.clone();
                w["timeline"]["temporal_strokes"][&id][0]["mode"]["DoubleSpeedFrames"]
                    ["end_frame"] = 33.into();
                w
            },
            {
                let mut w = wire.clone();
                w["timeline"]["temporal_strokes"][&id][0]["end_ms"] = 2199.into();
                w
            },
        ] {
            fs::write(&path, serde_json::to_vec(&malformed)?)?;
            assert!(Timeline::load(&path).is_err(), "{malformed}");
        }
        t.set_temporal_strokes(target, vec![half])?;
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, original_half);
        t.set_temporal_strokes(target, vec![])?;
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    }
}

#[cfg(test)]
mod a1_compressor_timeline_tests {
    use super::*;
    use crate::{
        a1_gain_envelope::A1GainKey,
        branches_compare::{MergeKey, MergePlan, MergeStatus},
    };
    use serde_json::{json, Value};

    fn cut(root: &Path, fps: u32, native: bool) -> Result<Timeline> {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        cut.append_video(Media {
            path: root.join("unopened-picture.mp4"),
            duration_ms: 250,
            has_audio: true,
        })?;
        for id in [2, 3, 4] {
            cut.audio.push(AudioClip {
                id,
                path: root.join(format!("unopened-{id}.wav")),
                source_duration_ms: 1000,
                in_ms: 125,
                out_ms: 175,
                start_ms: 200,
                gain: 0.7,
                track: A1_GAIN_TRACK,
            });
        }
        if native {
            cut.native_v1 = Some(NativeV1::from_legacy(&cut)?);
        }
        cut.validate()?;
        Ok(cut)
    }

    fn compressor(clip_id: u64) -> A1Compressor {
        A1Compressor {
            clip_id,
            visible_samples: 2400,
            threshold_cdb: -1800,
            ratio_milli: 4000,
            attack_ms: 10,
            release_ms: 100,
            enabled: true,
        }
    }

    fn bell(clip_id: u64) -> A1BellEq {
        A1BellEq {
            clip_id,
            visible_samples: 2400,
            center_hz: 1300,
            q_milli: 1000,
            gain_cdb: 550,
            enabled: true,
        }
    }

    fn envelope(clip_id: u64) -> A1GainEnvelope {
        A1GainEnvelope {
            clip_id,
            visible_samples: 2400,
            keys: vec![
                A1GainKey {
                    sample: 0,
                    gain_permille: 800,
                },
                A1GainKey {
                    sample: 2399,
                    gain_permille: 1200,
                },
            ],
        }
    }

    #[test]
    fn sample_exact_compressor_shape_refuses_false_clock_and_incomplete_program() -> Result<()> {
        let root = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            for native in [false, true] {
                let mut t = cut(root.path(), fps, native)?;
                let prior = t.clone();
                // Existing trim [125,175), Program [200,250). 50 ms is
                // exactly 2400 sample pairs on all three video clocks.
                assert_eq!(t.a1_compressor_target_samples(2)?, 2400);
                t.set_a1_compressor(compressor(2))?;
                assert_eq!(t.audio, prior.audio);
                assert_eq!(t.base, prior.base);
                assert_eq!(t.native_v1, prior.native_v1);
                assert_eq!(t.project_schema_version(), 46);
                t.clear_a1_compressor(2)?;
                assert_eq!(t, prior);

                let mut over = prior.clone();
                over.audio[0].start_ms += 1;
                assert!(over.set_a1_compressor(compressor(2)).is_err());
                assert!(over.a1_compressor.is_none());
            }
        }
        let mut wrong_fps = cut(root.path(), 30, false)?;
        assert!(wrong_fps.set_a1_compressor(compressor(2)).is_err());
        let mut t = cut(root.path(), 60, false)?;
        // Keep A1 empty so the detached clip is legal and the compressor
        // rejection is for the attached source, not lane overlap.
        for audio in &mut t.audio {
            audio.track = 1;
        }
        assert!(t.set_a1_compressor(compressor(2)).is_err());
        let detached = t.detach_source_audio(t.base.clips[0].id, 1, A1_GAIN_TRACK)?;
        assert!(t.a1_compressor_target_samples(detached).is_err());
        Ok(())
    }

    #[test]
    fn compressor_owner_geometry_locks_and_effect_slots_are_independent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut t = cut(root.path(), 120, false)?;
        t.set_a1_bell_eq(bell(3))?;
        t.set_a1_gain_envelope(envelope(4))?;
        let mut paired = t.clone();
        paired.set_a1_compressor(compressor(3))?;
        assert!(paired.a1_bell_compressor_chain().is_some());
        assert!(t.set_a1_compressor(compressor(4)).is_err());
        let old = t.clone();
        t.set_a1_compressor(compressor(2))?;
        assert_eq!(t.a1_bell_eq, old.a1_bell_eq);
        assert_eq!(t.a1_gain_envelope, old.a1_gain_envelope);
        authorize_edit(&old, &t)?;

        let stable = t.clone();
        let mut locked = stable.clone();
        locked.set_sync_lock(A1_GAIN_TRACK, true)?;
        authorize_edit(&stable, &locked)?;
        let mut raw_locator = locked.audio[0].path.as_os_str().to_owned();
        raw_locator.push("/");
        locked.audio[0].path = PathBuf::from(raw_locator);
        assert_eq!(locked.audio[0].path, stable.audio[0].path); // normalized Path equality
        assert_ne!(
            locked.audio[0].path.as_os_str(),
            stable.audio[0].path.as_os_str()
        );
        assert!(authorize_edit(&stable, &locked).is_err());

        let mut bad = stable.clone();
        bad.a1_bell_eq = None;
        bad.set_a1_bell_eq(bell(2))?;
        assert!(bad.a1_bell_compressor_chain().is_some());
        bad.a1_gain_envelope = None;
        assert!(bad.set_a1_gain_envelope(envelope(2)).is_err());
        bad.a1_bell_eq.as_mut().unwrap().visible_samples -= 1;
        assert!(bad.validate().is_err());
        bad.a1_bell_eq = None;
        bad.a1_gain_envelope = Some(envelope(2));
        assert!(bad.validate().is_err());

        let mut slipped = stable.clone();
        slipped.audio[0].in_ms += 1;
        slipped.audio[0].out_ms += 1;
        slipped.validate()?; // equal duration is not a source identity proof
        assert!(authorize_edit(&stable, &slipped).is_err());
        let mut alias = stable.clone();
        alias.audio[0].path = root.path().join("different-media.wav");
        assert!(authorize_edit(&stable, &alias).is_err());
        let mut removed = stable.clone();
        removed.audio.remove(0);
        assert!(authorize_edit(&stable, &removed).is_err());
        let mut retargeted = stable.clone();
        retargeted.a1_compressor = Some(compressor(3));
        assert!(authorize_edit(&stable, &retargeted).is_err());
        let mut compound = stable.clone();
        compound.a1_compressor = None;
        compound.audio[0].gain = 0.4;
        assert!(authorize_edit(&stable, &compound).is_err());

        let mut gain_only = stable.clone();
        gain_only.audio[0].gain = 0.4;
        authorize_edit(&stable, &gain_only)?;
        gain_only.validate()?;
        t.set_sync_lock(0, true)?;
        t.validate()?;
        assert!(t.clear_a1_compressor(2).is_err());
        t.set_sync_lock(0, false)?;
        t.set_edit_lock(Lane::Audio(A1_GAIN_TRACK), true)?;
        assert!(t.set_a1_compressor(compressor(2)).is_err());
        t.set_edit_lock(Lane::Audio(A1_GAIN_TRACK), false)?;
        t.set_track_enabled(TrackKind::Audio, A1_GAIN_TRACK, false)?;
        t.validate()?;
        assert!(t.a1_compressor_target_samples(2).is_err());
        t.clear_a1_compressor(2)?;
        assert!(t.a1_compressor.is_none());
        Ok(())
    }

    #[test]
    fn compressor_wire_is_strict_even_for_bypass_and_clear_restores_old_bytes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("test.kadrs");
        let mut t = cut(root.path(), 60, false)?;
        t.set_a1_bell_eq(bell(3))?;
        t.set_a1_gain_envelope(envelope(4))?;
        let earlier = t.clone();
        earlier.save(&path)?;
        let former_bytes = fs::read(&path)?;
        t.set_a1_compressor(A1Compressor {
            ratio_milli: 1000,
            ..compressor(2)
        })?;
        t.save(&path)?;
        let stored = fs::read(&path)?;
        let wire: Value = serde_json::from_slice(&stored)?;
        let payload = wire["timeline"]["a1_compressor"].clone();
        assert_eq!(wire["version"], 46);
        assert_eq!(payload["visible_samples"], 2400);
        assert!(!t.a1_compressor.unwrap().is_active());
        assert_eq!(Timeline::load(&path)?, t);
        let plan = MergePlan::compare(Some(&earlier), &earlier, &t)?;
        assert!(plan
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(plan.check_supported_branch_child().is_err());

        let mut old = wire.clone();
        old["version"] = 45.into();
        let mut missing = wire.clone();
        missing["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("a1_compressor");
        let mut null = wire.clone();
        null["timeline"]["a1_compressor"] = Value::Null;
        let mut root_misplaced = missing.clone();
        root_misplaced["a1_compressor"] = payload.clone();
        let mut inside_base = missing.clone();
        inside_base["timeline"]["base"]["a1_compressor"] = payload.clone();
        let mut legacy = wire.clone();
        legacy["project"] = json!({"a1_compressor":payload.clone()});
        let mut unknown = wire.clone();
        unknown["timeline"]["a1_compressor"]["knee"] = json!(1);
        let mut array = wire.clone();
        array["timeline"]["a1_compressor"] = json!([2, 2400, -1800, 1000, 10, 100, true]);
        for malformed in [
            old,
            missing,
            null,
            root_misplaced,
            inside_base,
            legacy,
            unknown,
            array,
        ] {
            fs::write(&path, serde_json::to_vec(&malformed)?)?;
            assert!(Timeline::load(&path).is_err(), "{malformed}");
        }
        let duplicate = String::from_utf8(stored)?.replacen(
            "\"a1_compressor\": {",
            &format!("\"a1_compressor\": {payload}, \"a1_compressor\": {{"),
            1,
        );
        fs::write(&path, duplicate)?;
        assert!(Timeline::load(&path).is_err());
        t.clear_a1_compressor(2)?;
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, former_bytes);
        Ok(())
    }

    fn chain_cut(root: &Path, fps: u32, native: bool) -> Result<Timeline> {
        let mut t = cut(root, fps, native)?;
        // Three distinct, nonoverlapping A1 intervals, all inside 250 ms.
        for (clip, start) in t.audio.iter_mut().zip([33, 105, 177]) {
            clip.start_ms = start;
        }
        t.validate()?;
        Ok(t)
    }

    #[test]
    fn a1_chain_authoring_is_independent_exact_and_locked_for_both_orders() -> Result<()> {
        let root = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            for native in [false, true] {
                let t = chain_cut(root.path(), fps, native)?;
                let mut bell_first = t.clone();
                bell_first.set_a1_bell_eq(bell(2))?;
                assert_eq!(bell_first.project_schema_version(), 43);
                let mut both = bell_first.clone();
                assert_eq!(both.a1_compressor_target_samples(2)?, 2400);
                both.set_a1_compressor(compressor(2))?;
                authorize_edit(&bell_first, &both)?;
                assert_eq!(both.project_schema_version(), 47);
                assert_eq!(
                    both.a1_bell_compressor_chain(),
                    Some((&bell(2), &compressor(2)))
                );
                assert_eq!(both.audio, t.audio);
                assert_eq!(both.base, t.base);
                assert_eq!(both.native_v1, t.native_v1);
                assert!(authorize_edit(&t, &both).is_err()); // must Apply individually

                let mut compressor_first = t.clone();
                compressor_first.set_a1_compressor(compressor(2))?;
                assert_eq!(compressor_first.project_schema_version(), 46);
                let mut inverted_authoring = compressor_first.clone();
                inverted_authoring.set_a1_bell_eq(bell(2))?;
                authorize_edit(&compressor_first, &inverted_authoring)?;
                assert_eq!(inverted_authoring, both);

                let mut clear = both.clone();
                clear.clear_a1_compressor(2)?;
                authorize_edit(&both, &clear)?;
                assert_eq!(clear, bell_first);
                let mut clear = both.clone();
                clear.clear_a1_bell_eq(2)?;
                authorize_edit(&both, &clear)?;
                assert_eq!(clear, compressor_first);

                let mut slipped = both.clone();
                slipped.audio[0].in_ms += 1;
                slipped.audio[0].out_ms += 1;
                slipped.validate()?;
                assert!(authorize_edit(&both, &slipped).is_err());
                let mut muted = both.clone();
                muted.audio[0].gain = 0.0;
                authorize_edit(&both, &muted)?;
                muted.validate()?;
                assert!(muted.a1_bell_compressor_chain().is_some());

                let mut locked = both.clone();
                locked.set_sync_lock(A1_GAIN_TRACK, true)?;
                locked.validate()?;
                assert!(locked.clear_a1_bell_eq(2).is_err());
                assert!(locked.clear_a1_compressor(2).is_err());
                locked.set_sync_lock(A1_GAIN_TRACK, false)?;
                locked.set_edit_lock(Lane::Audio(A1_GAIN_TRACK), true)?;
                locked.validate()?;
                assert!(locked.set_a1_bell_eq(bell(2)).is_err());
                assert!(locked.set_a1_compressor(compressor(2)).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn paired_bypasses_require_v47_distinct_or_one_keep_legacy_tags_and_bytes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("pairs.kadrs");
        let t = chain_cut(root.path(), 60, false)?;
        let bell_off = A1BellEq {
            gain_cdb: 0,
            ..bell(2)
        };
        let comp_off = A1Compressor {
            ratio_milli: 1000,
            ..compressor(2)
        };
        let mut bell_only = t.clone();
        bell_only.set_a1_bell_eq(bell_off)?;
        bell_only.save(&path)?;
        let bell_only_bytes = fs::read(&path)?;
        let mut distinct = bell_only.clone();
        distinct.set_a1_compressor(A1Compressor {
            clip_id: 3,
            ..comp_off
        })?;
        distinct.save(&path)?;
        let distinct_bytes = fs::read(&path)?;
        let distinct_wire: Value = serde_json::from_slice(&distinct_bytes)?;
        assert_eq!(distinct_wire["version"], 46);
        assert_eq!(Timeline::load(&path)?, distinct);
        assert!(distinct.a1_bell_compressor_chain().is_none());

        let mut chain = bell_only.clone();
        chain.set_a1_compressor(comp_off)?;
        chain.save(&path)?;
        let wire: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(wire["version"], 47);
        assert_eq!(Timeline::load(&path)?, chain);
        assert_eq!(
            chain.a1_bell_compressor_chain(),
            Some((&bell_off, &comp_off))
        );
        assert!(!bell_off.is_active() && !comp_off.is_active());

        let plan = MergePlan::compare(Some(&bell_only), &bell_only, &chain)?;
        assert!(plan
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(plan.check_supported_branch_child().is_err());
        let mut wrong_old = wire.clone();
        wrong_old["version"] = 46.into();
        let mut wrong_shared = distinct_wire.clone();
        wrong_shared["version"] = 47.into();
        let mut missing = wire.clone();
        missing["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("a1_bell_eq");
        let mut null = wire.clone();
        null["timeline"]["a1_compressor"] = Value::Null;
        let mut unequal = wire;
        unequal["timeline"]["a1_compressor"]["visible_samples"] = 2399.into();
        for corrupt in [wrong_old, wrong_shared, missing, null, unequal] {
            fs::write(&path, serde_json::to_vec(&corrupt)?)?;
            assert!(Timeline::load(&path).is_err(), "{corrupt}");
        }

        chain.clear_a1_compressor(2)?;
        chain.save(&path)?;
        assert_eq!(fs::read(&path)?, bell_only_bytes);
        distinct.save(&path)?;
        assert_eq!(fs::read(&path)?, distinct_bytes);
        Ok(())
    }

    #[test]
    fn gain_envelope_cannot_share_paired_owner_but_unrelated_a1_stays_editable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut t = chain_cut(root.path(), 60, false)?;
        t.set_a1_gain_envelope(envelope(2))?;
        let prior = t.clone();
        assert!(t.set_a1_bell_eq(bell(2)).is_err());
        assert!(t.set_a1_compressor(compressor(2)).is_err());
        assert_eq!(t, prior);
        t.set_a1_bell_eq(bell(3))?;
        t.set_a1_compressor(compressor(3))?;
        assert_eq!(t.a1_gain_envelope, prior.a1_gain_envelope);
        t.clear_a1_gain_envelope(2)?;
        assert!(t.set_a1_gain_envelope(envelope(3)).is_err());
        t.set_a1_gain_envelope(envelope(4))?;
        t.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod transition_weight_timeline_tests {
    use super::*;
    use crate::{
        branches::BranchStore,
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        catalog_portable::{verify_portable_copy, write_portable_copy},
        foundation::graph::{
            NodeId, PublishedCurveKey, PublishedField, PublishedParameter, WeightCombineOp,
        },
        media::{command, MediaTools},
        motion_dna::MotionSourceClock,
        motion_transition::{MotionTransitionSide, SourceStamp},
        recovery::{RecoverySource, RecoveryStore},
    };
    use serde_json::{json, Value};
    use std::sync::atomic::AtomicBool;

    fn model(dir: &Path) -> Result<(Timeline, [u64; 4])> {
        let mut t = Timeline::default();
        t.base.width = 160;
        t.base.height = 96;
        t.base.fps = 60;
        let mut ids = [0; 4];
        for (i, id) in ids.iter_mut().enumerate() {
            *id = t.append_video(Media {
                path: dir.join(format!("scope-{i}.mp4")),
                duration_ms: 2000,
                has_audio: false,
            })?;
        }
        Ok((t, ids))
    }

    fn legacy_curve() -> Result<TransitionPreset> {
        let mut preset = TransitionPreset::iris();
        let field = PublishedField::RevealFeather;
        preset.publish_parameter(PublishedParameter {
            node: NodeId(5),
            field,
            label: "Legacy Feather".into(),
        })?;
        preset.set_published_animation(
            NodeId(5),
            field,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.08,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 0.16,
                },
            ]),
        )?;
        Ok(preset)
    }

    #[test]
    fn v48_requires_installed_weight_preset_and_keeps_v32_curve_and_v47_pair() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, [left, _, other, _]) = model(dir.path())?;
        let file = dir.path().join("timeline.kadrs");
        let plain = cut.clone();
        let legacy_v1 = dir.path().join("genuine-shape-v1.kadrs");
        fs::write(
            &legacy_v1,
            serde_json::to_vec(&json!({"version":1,"project":plain.base}))?,
        )?;
        assert_eq!(Timeline::load(&legacy_v1)?, plain);
        let curve = legacy_curve()?;
        cut.set_transition_graph(other, 720, curve.clone())?;
        cut.save(&file)?;
        let former_bytes = fs::read(&file)?;
        assert_eq!(cut.project_schema_version(), 32);
        Timeline::load(&file)?.save(&file)?;
        assert_eq!(fs::read(&file)?, former_bytes);

        let audio_clip_id = cut.fresh_id()?;
        cut.audio.push(AudioClip {
            id: audio_clip_id,
            path: dir.path().join("independent-a1.wav"),
            source_duration_ms: 1000,
            in_ms: 125,
            out_ms: 625,
            start_ms: 100,
            gain: 1.0,
            track: 0,
        });
        cut.set_a1_bell_eq(A1BellEq {
            clip_id: audio_clip_id,
            visible_samples: 24_000,
            center_hz: 1200,
            q_milli: 1000,
            gain_cdb: 0,
            enabled: true,
        })?;
        cut.set_a1_compressor(A1Compressor {
            clip_id: audio_clip_id,
            visible_samples: 24_000,
            threshold_cdb: -1800,
            ratio_milli: 1000,
            attack_ms: 10,
            release_ms: 100,
            enabled: true,
        })?;
        cut.set_transition(left, Some((TransitionKind::Dissolve, 640)))?;
        assert_eq!(cut.project_schema_version(), 47);
        cut.save(&file)?;
        let former47 = fs::read(&file)?;
        let baseline = cut.clone();
        let min = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let _draft_only = min.clone();
        cut.save(&file)?;
        assert_eq!(fs::read(&file)?, former47);
        cut.set_transition_graph(left, 640, min.clone())?;
        authorize_edit(&baseline, &cut)?;
        assert_eq!(cut.video_spans(), baseline.video_spans());
        assert_eq!(cut.audio, baseline.audio);
        assert_eq!(cut.transition_graph(other), Some(&curve));
        assert_eq!(
            cut.a1_bell_compressor_chain(),
            baseline.a1_bell_compressor_chain()
        );
        cut.save(&file)?;
        let authored = fs::read(&file)?;
        let wire: Value = serde_json::from_slice(&authored)?;
        assert_eq!(wire["version"], 48);
        assert_eq!(Timeline::load(&file)?, cut);

        let mut lower = wire.clone();
        lower["version"] = 47.into();
        let mut orphan = wire.clone();
        orphan["timeline"]["transitions"]
            .as_array_mut()
            .unwrap()
            .retain(|s| s["after_id"] != left);
        let mut higher: Value = serde_json::from_slice(&former47)?;
        higher["version"] = 48.into();
        for malformed in [lower, orphan, higher] {
            fs::write(&file, serde_json::to_vec(&malformed)?)?;
            assert!(Timeline::load(&file).is_err(), "{malformed}");
        }
        cut.set_transition(left, Some((TransitionKind::Dissolve, 640)))?;
        cut.save(&file)?;
        assert_eq!(fs::read(&file)?, former47); // same atomic shape as Undo
        cut.set_transition_graph(left, 640, min)?;
        cut.save(&file)?;
        assert_eq!(fs::read(&file)?, authored);
        Ok(())
    }

    fn stored_twin(cut: &Timeline) -> Result<MotionTransition> {
        stored_twin_at(cut, 0)
    }

    fn stored_twin_at(cut: &Timeline, first: usize) -> Result<MotionTransition> {
        let side = |index: usize| -> Result<MotionTransitionSide> {
            let clip = &cut.base.clips[index];
            fs::write(&clip.media.path, [4, 8, 15, 16, 23, 42])?;
            Ok(MotionTransitionSide {
                clip_id: clip.id,
                in_ms: 0,
                out_ms: 2000,
                seek_ms: if index == first { 1400 } else { 0 },
                window_ms: 600,
                fit_width: 320,
                fit_height: 180,
                vx: 0.13,
                vy: -0.1,
                confidence: 0.89,
                residual: 0.007,
                observed: MotionSourceClock {
                    time_base_num: 1,
                    time_base_den: 1000,
                    first_pts: 0,
                    ticks: vec![0, 100, 200, 300, 400, 500],
                },
                stamp: SourceStamp::read(&clip.media.path)?,
            })
        };
        let binding = MotionTransition {
            fps: 60,
            overlap_ms: 600,
            a: side(first)?,
            b: side(first + 1)?,
            strength: 0.0,
            phase_x: 0.0,
            phase_y: 0.0,
        };
        binding.validate()?;
        Ok(binding)
    }

    fn mix_curve(center: f32) -> Result<TransitionPreset> {
        let mut preset = TransitionPreset::keyframed_mix();
        preset.set_published_animation(
            NodeId(3),
            PublishedField::ConstantValue,
            Some(vec![
                PublishedCurveKey { at_permille: 0, value: 0.0 },
                PublishedCurveKey { at_permille: 333, value: center },
                PublishedCurveKey { at_permille: 1000, value: 1.0 },
            ]),
        )?;
        Ok(preset)
    }

    #[test]
    fn twin_mix_v64_is_same_seam_only_and_each_effect_clears_independently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, [left, _, other, _]) = model(dir.path())?;
        let path = dir.path().join("mix-twin.kadrs");
        let curved = mix_curve(0.73)?;
        let static_mix = TransitionPreset::keyframed_mix();
        cut.set_transition_graph(left, 600, curved.clone())?;
        let mut motion = stored_twin(&cut)?;
        motion.strength = 0.72;
        let mix_only = cut.clone();
        assert_eq!(mix_only.project_schema_version(), ANIMATED_CONSTANT_TRANSITION_VERSION);

        cut.set_motion_transition(left, Some(motion.clone()))?;
        assert_eq!(cut.project_schema_version(), TWIN_MIX_CURVE_VERSION);
        assert_eq!(cut.video_spans(), mix_only.video_spans());
        assert_eq!(cut.transition_graph(left), Some(&curved));
        cut.save(&path)?;
        let current: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(current["version"], 64);
        assert_eq!(Timeline::load(&path)?, cut);

        let mut forged = current;
        forged["version"] = 53.into();
        fs::write(&path, serde_json::to_vec(&forged)?)?;
        assert!(Timeline::load(&path).is_err());
        let installed = cut.clone();
        cut.set_motion_transition(left, None)?;
        assert_eq!(cut, mix_only);
        cut.save(&path)?;
        let mut forged: Value = serde_json::from_slice(&fs::read(&path)?)?;
        forged["version"] = 64.into();
        fs::write(&path, serde_json::to_vec(&forged)?)?;
        assert!(Timeline::load(&path).is_err());

        let mut legacy_twin = mix_only.clone();
        legacy_twin.set_transition_graph(left, 600, TransitionPreset::twin_drift())?;
        legacy_twin.set_motion_transition(left, Some(motion.clone()))?;
        assert_eq!(legacy_twin.project_schema_version(), MOTION_TRANSITION_VERSION);
        legacy_twin.save(&path)?;
        let saved_legacy_twin: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(saved_legacy_twin["version"], 28);
        assert_eq!(Timeline::load(&path)?, legacy_twin);

        let mut twin_only = mix_only.clone();
        twin_only.set_transition_graph(left, 600, static_mix.clone())?;
        twin_only.set_motion_transition(left, Some(motion.clone()))?;
        // Clearing animation retains the saved static Mix alias (v31).
        assert_eq!(twin_only.project_schema_version(), PUBLISHED_TRANSITION_VERSION);
        twin_only.save(&path)?;
        let before = fs::read(&path)?;
        twin_only.set_transition_graph(left, 600, curved)?;
        assert_eq!(twin_only, installed);
        twin_only.set_transition_graph(left, 600, static_mix)?;
        twin_only.save(&path)?;
        assert_eq!(fs::read(&path)?, before);

        twin_only.set_transition_graph(other, 600, mix_curve(0.52)?)?;
        assert_eq!(twin_only.project_schema_version(), ANIMATED_CONSTANT_TRANSITION_VERSION);
        twin_only.save(&path)?;
        assert_eq!(Timeline::load(&path)?, twin_only);
        Ok(())
    }

    #[test]
    fn paired_mix_change_is_exactly_one_curve_same_geometry_and_fresh_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, [left, _, other, _]) = model(dir.path())?;
        cut.set_transition_graph(left, 600, mix_curve(0.75)?)?;
        let motion = stored_twin(&cut)?;
        cut.set_motion_transition(left, Some(motion.clone()))?;
        let pair = cut.clone();
        let other_curve = mix_curve(0.22)?;

        assert!(cut.set_transition_graph(left, 650, other_curve.clone()).is_err());
        assert!(cut.set_transition(left, Some((TransitionKind::Graph, 650))).is_err());
        assert!(cut.set_transition(left, Some((TransitionKind::Dissolve, 600))).is_err());
        assert!(cut.set_transition(left, None).is_err());
        let mut wrong_static = other_curve.clone();
        wrong_static.set_published_value(NodeId(3), PublishedField::ConstantValue, 0.7)?;
        assert!(cut.set_transition_graph(left, 600, wrong_static).is_err());
        assert!(cut.set_transition_graph(left, 600, TransitionPreset::sweep()).is_err());
        assert_eq!(cut, pair);

        cut.set_transition_graph(left, 600, other_curve.clone())?;
        assert_eq!(cut.motion_transition(left), Some(&motion));
        assert_eq!(cut.video_spans(), pair.video_spans());
        assert_eq!(cut.base, pair.base);
        assert_eq!(cut.audio, pair.audio);

        // A separate curve is fine; the second same-seam pair is not.
        cut.set_transition_graph(other, 600, mix_curve(0.35)?)?;
        let other_motion = stored_twin_at(&cut, 2)?;
        let before_second = cut.clone();
        assert!(cut.set_motion_transition(other, Some(other_motion)).is_err());
        assert_eq!(cut, before_second);
        cut.set_edit_lock(Lane::V1, true)?;
        let locked = cut.clone();
        assert!(cut.set_transition_graph(left, 600, mix_curve(0.7)?).is_err());
        assert!(cut.set_motion_transition(left, None).is_err());
        assert_eq!(cut, locked);
        cut.set_edit_lock(Lane::V1, false)?;

        let original = cut.base.clips[0].media.path.clone();
        fs::remove_file(&original)?;
        let path = dir.path().join("dormant-pair.kadrs");
        cut.save(&path)?;
        let dormant = Timeline::load(&path)?;
        assert_eq!(dormant, cut);
        assert!(cut.set_transition_graph(left, 600, mix_curve(0.6)?).is_err());
        assert_eq!(cut, dormant);

        cut.set_transition_graph(left, 600, other_curve)?;
        assert_eq!(cut, dormant); // exact no-op needs no new approval
        cut.set_transition_graph(left, 600, TransitionPreset::keyframed_mix())?;
        assert_eq!(cut.motion_transition(left), Some(&motion)); // clear one, keep the other
        assert_eq!(cut.project_schema_version(), ANIMATED_CONSTANT_TRANSITION_VERSION);
        Ok(())
    }

    #[test]
    fn twin_mix_v64_keeps_a_real_higher_prior_envelope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, [left, _, _, _]) = model(dir.path())?;
        cut.set_transition_graph(left, 600, mix_curve(0.2)?)?;
        let pulse = ImpactPulse::from_preset(8, 4000, crate::impact::ImpactPreset::default())?;
        cut.set_impact_state_with_offsets(
            vec![pulse],
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::from([(8, ImpactFlashOffset::new(19)?)]),
        )?;
        let path = dir.path().join("higher-envelope.kadrs");
        cut.save(&path)?;
        let prior = fs::read(&path)?;
        assert_eq!(cut.project_schema_version(), IMPACT_FLASH_OFFSET_VERSION);
        let motion = stored_twin(&cut)?;
        cut.set_motion_transition(left, Some(motion))?;
        assert_eq!(cut.prior_project_schema_version(), IMPACT_FLASH_OFFSET_VERSION);
        assert_eq!(cut.project_schema_version(), TWIN_MIX_CURVE_VERSION);
        cut.save(&path)?;
        assert_eq!(Timeline::load(&path)?, cut);
        cut.set_motion_transition(left, None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, prior);
        Ok(())
    }

    #[test]
    fn reject_same_seam_stale_twin_atomically_and_only_block_v4_branch_row() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, [left, _, other, _]) = model(dir.path())?;
        cut.base.fps = 60;
        cut.set_transition_graph(left, 600, TransitionPreset::twin_drift())?;
        cut.set_transition(other, Some((TransitionKind::Dissolve, 600)))?;
        let old = cut.clone();
        let binding = stored_twin(&cut)?;
        cut.motion_transitions.insert(left, binding.clone()); // legally stored, stale/bypassed
        cut.validate()?;
        let with_twin = cut.clone();
        let max = TransitionPreset::weight_combine(WeightCombineOp::Max);
        assert!(cut.set_transition_graph(left, 600, max.clone()).is_err());
        assert_eq!(cut, with_twin);
        cut.set_motion_transition(left, None)?;
        cut.set_transition_graph(left, 600, max)?;
        let with_graph = cut.clone();
        assert!(cut
            .set_motion_transition(left, Some(binding.clone()))
            .is_err());
        assert_eq!(cut, with_graph);
        cut.motion_transitions.insert(left, binding);
        assert!(cut.validate().is_err()); // malformed wire cannot install both
        cut.motion_transitions.remove(&left);
        cut.set_transition(other, Some((TransitionKind::DipToBlack, 600)))?;

        let plan = MergePlan::compare(Some(&old), &old, &cut)?;
        let row = |key| plan.rows().iter().find(|r| r.key == key).unwrap().status;
        assert_eq!(row(MergeKey::Transition(left)), MergeStatus::Unsupported);
        assert_eq!(row(MergeKey::Transition(other)), MergeStatus::Incoming);
        assert!(plan.apply(&old, &[MergeKey::Transition(left)]).is_err());
        let kept = plan.apply(&old, &[MergeKey::Transition(other)])?;
        assert_eq!(kept.transition_graph(left), old.transition_graph(left));
        assert_eq!(kept.video_spans(), old.video_spans());
        Ok(())
    }

    #[test]
    fn real_media_v48_branch_recovery_and_portable_preserve_graph_and_nonclobber_preset(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tools = MediaTools::discover()?;
        let cancel = AtomicBool::new(false);
        let mut cut = Timeline::default();
        cut.base.width = 96;
        cut.base.height = 64;
        cut.base.fps = 24;
        let mut originals = Vec::new();
        for (tag, color) in [("outgoing", "blue"), ("incoming", "red")] {
            let path = dir.path().join(format!("{tag}.mp4"));
            let output = command(tools.ffmpeg())
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
                .arg(format!("color=c={color}:s=96x64:r=24:d=1"))
                .args(["-c:v", "libx264", "-threads", "1", "-an"])
                .arg(&path)
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            cut.append_video(tools.probe(&path)?)?;
            originals.push(path);
        }
        let id = cut.base.clips[0].id;
        cut.set_transition(id, Some((TransitionKind::Dissolve, 500)))?;
        let file = dir.path().join("original.kadrs");
        let anchor = cut
            .save_with_recovery_anchor(&file)?
            .context("original project")?;
        let baseline = fs::read(&file)?;
        let mut active = cut.clone();
        let min = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let max = TransitionPreset::weight_combine(WeightCombineOp::Max);
        let preset_file = dir.path().join("two-reveals.ktransition");
        min.save_new(&preset_file)?;
        let file_bytes = fs::read(&preset_file)?;
        assert!(max.save_new(&preset_file).is_err());
        assert_eq!(fs::read(&preset_file)?, file_bytes);
        assert_eq!(TransitionPreset::load(&preset_file)?, min);
        active.set_transition_graph(id, 500, min.clone())?;
        assert_eq!(active.project_schema_version(), 48);
        let store = BranchStore::for_project(&file)?;
        let head = store.snapshot("Old dissolve", &cut)?;
        let new = store.snapshot("New two masks", &active)?;
        assert_eq!(store.load(head.id)?.1, cut);
        assert_eq!(store.load(new.id)?.1, active);
        let journal = RecoveryStore::for_project(&file)?;
        journal.snapshot_anchored(&anchor, &active)?;
        let review = journal.review(false)?.context("v48 recovery anchor")?;
        assert_eq!(review.source, RecoverySource::Journal);
        assert_eq!(review.timeline, active);
        assert!(journal.recheck(&review)?);
        assert_eq!(fs::read(file)?, baseline);
        let pack = dir.path().join("Portable");
        assert_eq!(write_portable_copy(&active, &pack, &cancel)?.assets, 2);
        let moved = dir.path().join("Portable relocated");
        fs::rename(pack, &moved)?;
        for (index, original) in originals.iter().enumerate() {
            fs::rename(
                original,
                dir.path().join(format!("source-hidden-{index}.mp4")),
            )?;
        }
        let restored = Timeline::load(&verify_portable_copy(&moved, &cancel)?.project_file)?;
        assert_eq!(restored.transition_graph(id), Some(&min));
        assert_eq!(restored.video_spans(), active.video_spans());
        assert!(restored
            .base
            .clips
            .iter()
            .all(|c| c.media.path.starts_with(&moved)));
        Ok(())
    }
}

#[cfg(test)]
mod pip_chroma_timeline_tests {
    use super::*;
    use crate::{
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        effects::{Ease, Keyframe},
        foundation::graph::WeightCombineOp,
    };
    use serde_json::{json, Value};

    fn cut(root: &Path, fps: u32) -> Result<(Timeline, u64, u64)> {
        let mut t = Timeline::default();
        t.base.fps = fps;
        t.base.width = 320;
        t.base.height = 180;
        let left = t.append_video(Media {
            path: root.join("base-a.mp4"),
            duration_ms: 2000,
            has_audio: false,
        })?;
        t.append_video(Media {
            path: root.join("base-b.mp4"),
            duration_ms: 2000,
            has_audio: false,
        })?;
        let target = t.fresh_id()?;
        t.overlays.push(Overlay {
            id: target,
            media: Media {
                path: root.join("source-pip.mov"),
                duration_ms: 20_000,
                has_audio: false,
            },
            in_ms: 250,
            out_ms: 750,
            start_ms: 250,
            x: 0.21,
            y: 0.17,
            width: 0.5,
            opacity: 0.82,
        });
        Ok((t, left, target))
    }

    fn key(clip_id: u64) -> PipChromaKey {
        PipChromaKey {
            clip_id,
            rgb: [24, 222, 15],
            threshold_milli: 85,
            softness_milli: 71,
        }
    }

    #[test]
    fn chroma_needs_exact_static_ordinary_target_and_rejects_unsupported_effects_atomically(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut t, _, target) = cut(dir.path(), fps)?;
            let before = t.clone();
            assert_eq!(t.validate_pip_chroma_target(target)?.start_ms, 250);
            for transform in [
                (251, 750, 250),  // nonintegral source IN
                (250, 751, 250),  // nonintegral source OUT
                (250, 750, 251),  // nonintegral Program edge
                (0, 12_250, 250), // beyond bounded trim
            ] {
                let mut invalid = t.clone();
                (
                    invalid.overlays[0].in_ms,
                    invalid.overlays[0].out_ms,
                    invalid.overlays[0].start_ms,
                ) = transform;
                assert!(invalid.set_pip_chroma(Some(key(target))).is_err());
                assert!(invalid.pip_chroma.is_none());
            }
            t.set_pip_chroma(Some(key(target)))?;
            authorize_edit(&before, &t)?;
            assert_eq!(t.project_schema_version(), 49);
            assert_eq!(t.base, before.base);
            assert_eq!(t.overlays, before.overlays);
            let mut edited = t.clone();
            edited.overlays[0].x = 0.4;
            edited.overlays[0].width = 0.3;
            edited.overlays[0].start_ms = 500;
            authorize_edit(&t, &edited)?;
            edited.validate()?;
            assert!(t
                .set_color_grade(
                    target,
                    ColorGrade {
                        brightness: 0.1,
                        ..ColorGrade::default()
                    }
                )
                .is_err());
            let mut invalid = t.clone();
            invalid.visual_fx.insert(
                target,
                VisualFx {
                    mask: None,
                    keys: vec![Keyframe {
                        at_ms: 0,
                        x: 0.2,
                        y: 0.1,
                        opacity: 1.0,
                        ease: Ease::Linear,
                    }],
                },
            );
            assert!(invalid.validate().is_err());
            invalid = before.clone();
            invalid.native_v1 = Some(NativeV1::from_legacy(&invalid)?);
            assert!(invalid.set_pip_chroma(Some(key(target))).is_err());
            t.set_pip_chroma(None)?;
            assert_eq!(t, before);
        }
        let (mut old_clock, _, target) = cut(dir.path(), 30)?;
        assert!(old_clock.set_pip_chroma(Some(key(target))).is_err());
        Ok(())
    }

    #[test]
    fn chroma_hidden_is_dormant_locks_keep_reading_and_only_true_deletion_drops_owner() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (mut t, _, target) = cut(dir.path(), 60)?;
        let sibling = t.fresh_id()?;
        let mut next = t.overlays[0].clone();
        next.id = sibling;
        next.media.path = dir.path().join("matte-donor.mp4");
        t.overlays.push(next);
        let lane = t.add_track(TrackKind::Video, "Overlaid witness".into())?;
        t.set_overlay_track(sibling, lane)?;
        let matte = TrackMatte {
            target_id: target,
            donor_id: sibling,
            mode: TrackMatteMode::Luma,
            strength_per_mille: 800,
        };
        let mut with_matte = t.clone();
        with_matte.set_track_matte(Some(matte))?;
        assert!(with_matte.set_pip_chroma(Some(key(target))).is_err());
        t.set_pip_chroma(Some(key(target)))?;
        let active = t.clone();
        assert!(t.set_track_matte(Some(matte)).is_err());
        assert!(t.set_pip_chroma(Some(key(sibling))).is_err());
        assert_eq!(t, active);

        let mut hidden = active.clone();
        hidden.set_track_enabled(TrackKind::Video, hidden.overlay_track(target), false)?;
        authorize_edit(&active, &hidden)?;
        hidden.validate()?;
        assert_eq!(hidden.pip_chroma, Some(key(target)));
        assert!(hidden
            .set_pip_chroma(Some(PipChromaKey {
                softness_milli: 90,
                ..key(target)
            }))
            .is_err());
        hidden.set_pip_chroma(None)?;
        assert!(hidden.set_pip_chroma(Some(key(target))).is_err());

        let mut locked = active.clone();
        locked.set_edit_lock(Lane::Video(locked.overlay_track(target)), true)?;
        authorize_edit(&active, &locked)?;
        locked.validate()?;
        assert!(locked.set_pip_chroma(None).is_err());
        assert!(locked
            .set_pip_chroma(Some(PipChromaKey {
                threshold_milli: 91,
                ..key(target)
            }))
            .is_err());
        let path = dir.path().join("locked-key.kadrs");
        locked.save(&path)?;
        assert_eq!(Timeline::load(&path)?, locked);
        let mut illegal_deletion = locked.clone();
        illegal_deletion.overlays.retain(|clip| clip.id != target);
        assert!(authorize_edit(&locked, &illegal_deletion).is_err());

        let mut replacement = active.clone();
        replacement.overlays[0].media.path = dir.path().join("different-pip.mov");
        replacement.validate()?;
        assert!(authorize_edit(&active, &replacement).is_err());
        let mut deleted = active.clone();
        deleted.overlays.retain(|clip| clip.id != target);
        authorize_edit(&active, &deleted)?;
        deleted.repair_tracks_fx();
        deleted.validate()?;
        authorize_edit(&active, &deleted)?;
        assert!(deleted.pip_chroma.is_none());
        assert_eq!(deleted.overlays, active.overlays[1..]);
        Ok(())
    }

    #[test]
    fn v49_chroma_is_strict_and_clear_restores_old_bytes_without_a_mergeable_row() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, left, target) = cut(dir.path(), 60)?;
        t.set_transition_graph(
            left,
            500,
            TransitionPreset::weight_combine(WeightCombineOp::Max),
        )?;
        let file = dir.path().join("test.kadrs");
        t.save(&file)?;
        let v48_bytes = fs::read(&file)?;
        let old = t.clone();
        assert_eq!(old.project_schema_version(), 48);
        t.set_pip_chroma(Some(key(target)))?;
        let branch = MergePlan::compare(Some(&old), &old, &t)?;
        assert!(branch
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(branch.check_supported_branch_child().is_err());
        t.save(&file)?;
        let bytes = fs::read(&file)?;
        let wire: Value = serde_json::from_slice(&bytes)?;
        let payload = wire["timeline"]["pip_chroma"].clone();
        assert_eq!(wire["version"], 49);
        assert_eq!(Timeline::load(&file)?, t);
        let mut lower = wire.clone();
        lower["version"] = 48.into();
        let mut absent = wire.clone();
        absent["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("pip_chroma");
        let mut null = wire.clone();
        null["timeline"]["pip_chroma"] = Value::Null;
        let mut root = wire.clone();
        root["pip_chroma"] = payload.clone();
        let mut wrong_base = wire.clone();
        wrong_base["timeline"]["base"]["pip_chroma"] = payload.clone();
        let mut wrong_project = wire.clone();
        wrong_project["project"] = json!({"pip_chroma": payload});
        let legacy_v1 =
            json!({"version":1, "project": old.base, "timeline":{"pip_chroma":payload}});
        let mut orphan = wire.clone();
        orphan["timeline"]["overlays"] = json!([]);
        for corrupted in [
            lower,
            absent,
            null,
            root,
            wrong_base,
            wrong_project,
            legacy_v1,
            orphan,
        ] {
            fs::write(&file, serde_json::to_vec(&corrupted)?)?;
            assert!(Timeline::load(&file).is_err(), "{corrupted}");
        }
        t.set_pip_chroma(None)?;
        t.save(&file)?;
        assert_eq!(fs::read(&file)?, v48_bytes);
        Ok(())
    }

    #[test]
    fn same_target_rectangle_can_follow_or_precede_key_but_each_edit_is_independent() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut plain, _, target) = cut(dir.path(), fps)?;
            let sibling = plain.fresh_id()?;
            let mut next = plain.overlays[0].clone();
            next.id = sibling;
            next.media.path = dir.path().join("another-overlay.mp4");
            plain.overlays.push(next);
            let ellipse = Mask {
                shape: MaskShape::Ellipse,
                invert: true,
                ..Mask::default()
            };
            plain.visual_fx.insert(
                sibling,
                VisualFx {
                    mask: Some(ellipse),
                    ..VisualFx::default()
                },
            );
            plain.validate()?;
            let mut key_only = plain.clone();
            key_only.set_pip_chroma(Some(key(target)))?;
            authorize_edit(&plain, &key_only)?;
            assert_eq!(key_only.pip_chroma_rectangle(), None);
            assert_eq!(key_only.project_schema_version(), 49);

            let mut rectangle_only = plain.clone();
            let rectangle = Mask {
                center_x: 0.37,
                center_y: 0.64,
                width: 0.72,
                height: 0.51,
                feather: 0.23,
                ..Mask::default()
            };
            rectangle_only.visual_fx.insert(
                target,
                VisualFx {
                    mask: Some(rectangle),
                    ..VisualFx::default()
                },
            );
            authorize_edit(&plain, &rectangle_only)?;
            assert_eq!(rectangle_only.pip_chroma_rectangle(), None);
            assert_eq!(
                rectangle_only.project_schema_version(),
                plain.project_schema_version()
            );

            let mut mask_then_key = rectangle_only.clone();
            mask_then_key.set_pip_chroma(Some(key(target)))?;
            authorize_edit(&rectangle_only, &mask_then_key)?;
            let mut key_then_mask = key_only.clone();
            key_then_mask.visual_fx = rectangle_only.visual_fx.clone();
            authorize_edit(&key_only, &key_then_mask)?;
            assert!(authorize_edit(&plain, &mask_then_key).is_err());
            assert_eq!(key_then_mask, mask_then_key);
            assert_eq!(key_then_mask.pip_chroma_rectangle(), Some(rectangle));
            assert_eq!(key_then_mask.overlay_mask(sibling), Some(ellipse));
            assert_eq!(key_then_mask.overlays, plain.overlays);
            assert_eq!(key_then_mask.project_schema_version(), 50);
            key_then_mask.validate()?;

            let mut clear_key = key_then_mask.clone();
            clear_key.set_pip_chroma(None)?;
            authorize_edit(&key_then_mask, &clear_key)?;
            assert_eq!(clear_key, rectangle_only);
            let mut clear_mask = key_then_mask.clone();
            clear_mask
                .visual_fx
                .remove(&target)
                .context("same-target mask")?;
            authorize_edit(&key_then_mask, &clear_mask)?;
            assert_eq!(clear_mask, key_only);
            assert!(authorize_edit(&key_then_mask, &plain).is_err());

            let mut hidden = key_then_mask.clone();
            let lane = hidden.overlay_track(target);
            hidden.set_track_enabled(TrackKind::Video, lane, false)?;
            authorize_edit(&key_then_mask, &hidden)?;
            assert_eq!(hidden.pip_chroma_rectangle(), Some(rectangle));
            assert_eq!(hidden.project_schema_version(), 50);
            hidden.validate()?;
            let mut locked = hidden.clone();
            locked.set_edit_lock(Lane::Video(lane), true)?;
            authorize_edit(&hidden, &locked)?;
            locked.validate()?;
            assert!(locked.set_pip_chroma(None).is_err());
            let mut locked_remove_mask = locked.clone();
            locked_remove_mask.visual_fx.remove(&target);
            assert!(authorize_edit(&locked, &locked_remove_mask).is_err());

            // An unchanged key/rectangle must not change merge behavior for
            // unrelated supported rows. Changing either is already opaque.
            for outcome in [&clear_key, &clear_mask] {
                let preview = MergePlan::compare(Some(&key_then_mask), &key_then_mask, outcome)?;
                assert!(preview
                    .rows()
                    .iter()
                    .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
                assert!(preview.check_supported_branch_child().is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn combined_rectangle_rejects_invalid_mask_animation_and_fitted_work_without_touching_old_paths(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut plain, _, target) = cut(dir.path(), 60)?;
        let expected = Mask::default();
        let mut key_only = plain.clone();
        key_only.set_pip_chroma(Some(key(target)))?;
        for mask in [
            Mask {
                shape: MaskShape::Ellipse,
                ..expected
            },
            Mask {
                invert: true,
                ..expected
            },
            Mask {
                width: 0.0,
                ..expected
            },
            Mask {
                feather: f32::NAN,
                ..expected
            },
        ] {
            let fx = VisualFx {
                mask: Some(mask),
                ..VisualFx::default()
            };
            let mut bad_mask_first = plain.clone();
            bad_mask_first.visual_fx.insert(target, fx.clone());
            assert!(bad_mask_first.set_pip_chroma(Some(key(target))).is_err());
            assert_eq!(bad_mask_first.pip_chroma, None);
            let mut bad_key_first = key_only.clone();
            bad_key_first.visual_fx.insert(target, fx);
            assert!(authorize_edit(&key_only, &bad_key_first).is_err());
            assert!(bad_key_first.validate().is_err());
        }
        let mut animated = key_only.clone();
        animated.visual_fx.insert(
            target,
            VisualFx {
                mask: Some(expected),
                keys: vec![Keyframe {
                    at_ms: 0,
                    x: 0.1,
                    y: 0.2,
                    opacity: 1.0,
                    ease: Ease::Linear,
                }],
            },
        );
        assert!(authorize_edit(&key_only, &animated).is_err());

        // Exact fit box 1000x1000 at 60 fps, lengths 198 and 201
        // frames on the model's common integer-ms/native frame grid.
        plain.base.width = 1000;
        plain.base.height = 1000;
        let owner = &mut plain.overlays[0];
        (owner.x, owner.y, owner.width, owner.in_ms, owner.out_ms) = (0.0, 0.0, 1.0, 0, 3300);
        let mut budgeted = plain.clone();
        budgeted.visual_fx.insert(
            target,
            VisualFx {
                mask: Some(expected),
                ..VisualFx::default()
            },
        );
        budgeted.set_pip_chroma(Some(key(target)))?;
        budgeted.validate()?;
        let mut too_long = budgeted.clone();
        too_long.overlays[0].out_ms = 3350;
        assert!(authorize_edit(&budgeted, &too_long).is_err());
        assert!(too_long.validate().is_err());
        let mut big_mask_only = too_long.clone();
        big_mask_only.set_pip_chroma(None)?;
        big_mask_only.validate()?;
        assert!(big_mask_only.set_pip_chroma(Some(key(target))).is_err());
        let mut big_key_only = too_long;
        big_key_only.visual_fx.remove(&target);
        big_key_only.validate()?;
        assert_eq!(big_key_only.project_schema_version(), 49);
        Ok(())
    }

    #[test]
    fn v50_is_iff_both_are_stored_and_only_a_matching_rectangle_is_admitted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut plain, _, target) = cut(dir.path(), 60)?;
        let file = dir.path().join("rectangle-key.kadrs");
        let rectangle = Mask::default();
        plain.visual_fx.insert(
            target,
            VisualFx {
                mask: Some(rectangle),
                ..VisualFx::default()
            },
        );
        plain.save(&file)?;
        let mask_only = fs::read(&file)?;
        assert_eq!(Timeline::load(&file)?, plain);
        let mut combo = plain.clone();
        combo.set_pip_chroma(Some(key(target)))?;
        combo.save(&file)?;
        let bytes = fs::read(&file)?;
        assert_eq!(Timeline::load(&file)?, combo);
        let wire: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(wire["version"], 50);
        let target_field = target.to_string();
        let mut forged_49 = wire.clone();
        forged_49["version"] = 49.into();
        let mut no_key = wire.clone();
        no_key["timeline"]
            .as_object_mut()
            .context("wire timeline")?
            .remove("pip_chroma");
        let mut no_mask = wire.clone();
        no_mask["timeline"]["visual_fx"]
            .as_object_mut()
            .context("wire effects")?
            .remove(&target_field);
        let mut wrong_target = no_mask.clone();
        wrong_target["timeline"]["visual_fx"]["999"] =
            wire["timeline"]["visual_fx"][&target_field].clone();
        let mut ellipse = wire.clone();
        ellipse["timeline"]["visual_fx"][&target_field]["mask"]["shape"] = "Ellipse".into();
        let mut inverted = wire.clone();
        inverted["timeline"]["visual_fx"][&target_field]["mask"]["invert"] = true.into();
        for corrupt in [forged_49, no_key, no_mask, wrong_target, ellipse, inverted] {
            fs::write(&file, serde_json::to_vec(&corrupt)?)?;
            assert!(Timeline::load(&file).is_err(), "{corrupt}");
        }
        combo.set_pip_chroma(None)?;
        combo.save(&file)?;
        assert_eq!(fs::read(&file)?, mask_only);
        Ok(())
    }
}

#[cfg(test)]
mod impact_duck_offset_timeline_tests {
    use super::*;
    use crate::{
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        impact::ImpactPreset,
        impact_v2::ImpactChromaDirection,
        temporal_brush::BrushPoint,
    };
    use serde_json::{json, Value};

    fn fixture(dir: &Path) -> Result<Timeline> {
        let mut t = Timeline::default();
        t.base.width = 320;
        t.base.height = 180;
        t.base.fps = 60;
        t.append_video(Media {
            path: dir.join("v1.mp4"),
            duration_ms: 2_500,
            has_audio: true,
        })?;
        Ok(t)
    }

    fn pulse(id: u64, peak_sample: u64) -> Result<ImpactPulse> {
        ImpactPulse::from_preset(id, peak_sample, ImpactPreset::default())
    }

    fn chroma() -> ImpactChroma {
        ImpactChroma {
            amount: 6,
            direction: ImpactChromaDirection::Right,
            offset_samples: 513,
        }
    }

    #[test]
    fn legacy_impact_edits_keep_surviving_offsets_and_never_resurrect_owner_or_dormant_peak(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut t = fixture(dir.path())?;
        let first = pulse(41, 48_001)?;
        let dormant = pulse(42, 124_800)?;
        let offsets = [
            (first.id, ImpactDuckOffset::new(1)?),
            (dormant.id, ImpactDuckOffset::new(-9_600)?),
        ]
        .into();
        t.set_impact_state_with_duck_offsets(
            vec![dormant, first],
            [(first.id, chroma())].into(),
            offsets,
        )?;
        t.validate()?;
        assert_eq!(t.impact_pulses, [first, dormant]);
        assert_eq!(t.active_impact_pulses(), [first]);
        assert_eq!(t.active_impact_chroma(), [(first, chroma())]);
        assert!(
            t.impact_duck_offsets[&dormant.id].shifted_peak(dormant.peak_sample)
                < i128::from(t.impact_canvas_end_sample())
        );
        let before = t.clone();
        let mut impossible = before.impact_duck_offsets.clone();
        impossible.insert(999, ImpactDuckOffset::new(1)?);
        assert!(t
            .set_impact_state_with_duck_offsets(vec![first], BTreeMap::new(), impossible)
            .is_err());
        assert_eq!(t, before);
        t.set_impact_state(vec![dormant, first], BTreeMap::new())?;
        assert_eq!(t.impact_duck_offsets, before.impact_duck_offsets);
        t.set_impact_pulses(vec![first])?;
        assert_eq!(t.impact_duck_offsets.len(), 1);
        assert_eq!(t.impact_duck_offsets[&first.id].samples(), 1);
        t.set_impact_state(vec![first, dormant], BTreeMap::new())?;
        assert!(!t.impact_duck_offsets.contains_key(&dormant.id));
        t.set_impact_pulses(vec![dormant])?;
        assert!(t.impact_duck_offsets.is_empty());
        assert_eq!(t.project_schema_version(), IMPACT_VERSION);
        Ok(())
    }

    #[test]
    fn master_duck_offset_respects_edit_locks_not_v1_or_sync_and_cannot_drop_owner_early(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut t = fixture(dir.path())?;
        let first = pulse(41, 48_001)?;
        let second = pulse(42, 49_000)?;
        let pulses = vec![first, second];
        let chroma = [(first.id, chroma())].into();
        let initial = BTreeMap::from([(first.id, ImpactDuckOffset::new(-1)?)]);
        t.set_impact_state_with_duck_offsets(pulses.clone(), BTreeMap::new(), initial)?;
        let id = t.base.clips[0].id;
        t.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                id: 7,
                start_ms: 250,
                end_ms: 2200,
                mode: TemporalMode::Freeze { anchor_ms: 0 },
                points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                radius: 0.15,
                feather: 0.3,
                strength: 0.4,
            }],
        )?;
        t.set_temporal_impact(
            id,
            7,
            Some(TemporalImpactBinding {
                pulse_id: first.id,
                amount_permille: 800,
            }),
        )?;
        t.set_impact_state(pulses.clone(), chroma)?;
        t.set_edit_lock(Lane::V1, true)?;
        t.set_sync_lock(1, true)?;
        let before = t.clone();
        let proposed = [(first.id, ImpactDuckOffset::new(-9_600)?)].into();
        t.set_impact_state_with_duck_offsets(
            pulses.clone(),
            before.impact_chroma.clone(),
            proposed,
        )?;
        authorize_edit(&before, &t)?;
        let brush = before.temporal_impact(id, 7).context("real bound brush")?;
        assert_eq!(t.temporal_impact(id, 7), Some(brush));
        assert_eq!(t.impact_pulses, before.impact_pulses);
        assert_eq!(t.impact_chroma, before.impact_chroma);
        // No actual audio item uses A2; its edit protection still covers
        // newly authored changes to the master channel, not playback.
        t.set_edit_lock(Lane::Audio(1), true)?;
        t.validate()?;
        let locked = t.clone();
        let invalid = [(first.id, ImpactDuckOffset::new(9_600)?)].into();
        assert!(t
            .set_impact_state_with_duck_offsets(
                pulses.clone(),
                locked.impact_chroma.clone(),
                invalid
            )
            .is_err());
        assert!(t.set_impact_pulses(vec![second]).is_err());
        assert_eq!(t, locked);
        let mut orphan = t.clone();
        orphan.impact_pulses.retain(|p| p.id != first.id);
        let removal = authorize_edit(&t, &orphan).unwrap_err();
        assert!(removal.to_string().contains(IMPACT_DUCK_OFFSET_EDIT_LOCK));
        let mut smuggled_clear = t.clone();
        smuggled_clear.impact_duck_offsets.clear();
        smuggled_clear.set_edit_lock(Lane::Audio(1), false)?;
        assert!(authorize_edit(&t, &smuggled_clear).is_err());
        t.set_impact_pulses(vec![first])?;
        authorize_edit(&locked, &t)?;
        assert_eq!(t.impact_duck_offsets, locked.impact_duck_offsets);
        Ok(())
    }

    #[test]
    fn duck_offset_project_schema_rejects_untrusted_wires_and_v51_coexists_with_v50_rectangle(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut old, first) = (fixture(dir.path())?, pulse(41, 48_001)?);
        old.set_impact_state(vec![first], [(first.id, chroma())].into())?;
        let id = old.fresh_id()?;
        old.overlays.push(Overlay {
            id,
            media: Media {
                path: dir.path().join("pip.mp4"),
                duration_ms: 2000,
                has_audio: false,
            },
            in_ms: 250,
            out_ms: 750,
            start_ms: 250,
            x: 0.1,
            y: 0.2,
            width: 0.6,
            opacity: 0.8,
        });
        old.visual_fx.insert(
            id,
            VisualFx {
                mask: Some(Mask::default()),
                ..VisualFx::default()
            },
        );
        old.set_pip_chroma(Some(PipChromaKey {
            clip_id: id,
            rgb: [10, 150, 24],
            threshold_milli: 75,
            softness_milli: 40,
        }))?;
        let file = dir.path().join("project.kadrs");
        old.save(&file)?;
        let old_bytes = fs::read(&file)?;
        let old_wire: Value = serde_json::from_slice(&old_bytes)?;
        assert_eq!(old_wire["version"], 50);
        let mut new = old.clone();
        new.set_impact_state_with_duck_offsets(
            vec![first],
            old.impact_chroma.clone(),
            [(first.id, ImpactDuckOffset::new(-1)?)].into(),
        )?;
        authorize_edit(&old, &new)?;
        let opaque = MergePlan::compare(Some(&old), &old, &new)?;
        assert!(opaque
            .rows()
            .iter()
            .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
        assert!(opaque.check_supported_branch_child().is_err());
        new.save(&file)?;
        let bytes = fs::read(&file)?;
        let wire: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(wire["version"], 51);
        assert_eq!(wire["timeline"]["impact_duck_offsets"], json!({"41": -1}));
        assert_eq!(Timeline::load(&file)?, new);
        assert_eq!(new.pip_chroma_rectangle(), old.pip_chroma_rectangle());

        let mut retagged = wire.clone();
        retagged["version"] = 50.into();
        let mut forged = old_wire.clone();
        forged["version"] = 51.into();
        let field = json!({"41": 1});
        let mut root = wire.clone();
        root["impact_duck_offsets"] = field.clone();
        let mut base = wire.clone();
        base["timeline"]["base"]["impact_duck_offsets"] = field.clone();
        let mut unused = wire.clone();
        unused["project"] = json!({"impact_duck_offsets": field});
        let legacy =
            json!({"version":1, "project": old.base, "timeline":{"impact_duck_offsets":{"41":1}}});
        for invalid in [retagged, forged, root, base, unused, legacy] {
            fs::write(&file, serde_json::to_vec(&invalid)?)?;
            assert!(Timeline::load(&file).is_err(), "{invalid}");
        }
        let over_cap = Value::Object((1..=17).map(|n| (n.to_string(), 1.into())).collect());
        for bad in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"0":1}),
            json!({"041":1}),
            json!({"+41":1}),
            json!({"18446744073709551616":1}),
            json!({"41":0}),
            json!({"41":"-1"}),
            json!({"41":-1.0}),
            json!({"41":9601}),
            json!({"41":-9601}),
            json!({"42":1}),
            over_cap,
        ] {
            let mut malformed = wire.clone();
            malformed["timeline"]["impact_duck_offsets"] = bad;
            fs::write(&file, serde_json::to_vec(&malformed)?)?;
            assert!(Timeline::load(&file).is_err(), "{malformed}");
        }
        let text = String::from_utf8(bytes)?;
        let duplicate = text.replacen(r#""41": -1"#, r#""41": -1, "41": 1"#, 1);
        assert_ne!(duplicate, text);
        fs::write(&file, duplicate)?;
        assert!(Timeline::load(&file).is_err());
        new.set_impact_state_with_duck_offsets(
            vec![first],
            old.impact_chroma.clone(),
            BTreeMap::new(),
        )?;
        new.save(&file)?;
        assert_eq!(fs::read(&file)?, old_bytes);
        Ok(())
    }
}

#[cfg(test)]
mod frame_echo_timeline_tests {
    use super::*;
    use crate::{
        branches_compare::{MergeKey, MergePlan, MergeStatus},
        impact::ImpactPreset,
        temporal_brush::{frame_echo_frame_shadow, BrushPoint},
    };
    use serde_json::{json, Value};

    fn fixture(root: &Path, fps: u32) -> Result<(Timeline, u64, u64)> {
        let mut cut = Timeline::default();
        cut.base.width = 320;
        cut.base.height = 180;
        cut.base.fps = fps;
        let left = cut.append_video(Media {
            path: root.join("first.mp4"),
            duration_ms: 500,
            has_audio: false,
        })?;
        let target = cut.append_video(Media {
            path: root.join("target.mp4"),
            duration_ms: 2_500,
            has_audio: true,
        })?;
        cut.trim_video(1, 500, 1750)?;
        Ok((cut, left, target))
    }

    fn echo(
        fps: u32,
        start_frame: u64,
        end_frame: u64,
        delay_frames: u8,
    ) -> Result<TemporalStroke> {
        let mix_permille = 737;
        let (start_ms, end_ms) =
            frame_echo_frame_shadow(fps, start_frame, end_frame, delay_frames, mix_permille)?;
        Ok(TemporalStroke {
            id: 11,
            start_ms,
            end_ms,
            mode: TemporalMode::FrameEcho {
                fps,
                start_frame,
                end_frame,
                delay_frames,
                mix_permille,
                mix_end_permille: None,
            },
            points: vec![BrushPoint { x: 0.4, y: 0.55 }],
            radius: 0.15,
            feather: 0.29,
            strength: 0.7,
        })
    }

    #[test]
    fn echo_ramp_requires_v54_and_round_trips_without_rewriting_v52() -> Result<()> {
        use crate::branches::BranchStore;

        let dir = tempfile::tempdir()?;
        let (mut cut, _, target) = fixture(dir.path(), 60)?;
        let path = dir.path().join("linear echo.kadrs");
        let malformed = dir.path().join("invalid linear echo.kadrs");
        let legacy = echo(60, 32, 38, 4)?;
        cut.set_temporal_strokes(target, vec![legacy.clone()])?;
        cut.save(&path)?;
        let old_static = fs::read(&path)?;
        let legacy_wire: Value = serde_json::from_slice(&old_static)?;
        let slot = target.to_string();
        assert_eq!(legacy_wire["version"], 52);
        assert!(
            legacy_wire["timeline"]["temporal_strokes"][&slot][0]["mode"]["FrameEcho"]
                .get("mix_end_permille")
                .is_none()
        );

        let mut ramp = legacy.clone();
        if let TemporalMode::FrameEcho {
            mix_permille,
            mix_end_permille,
            ..
        } = &mut ramp.mode
        {
            *mix_permille = 0;
            *mix_end_permille = Some(1000);
        } else {
            unreachable!("The test fixture is a Frame Echo");
        }
        let mut active = cut.clone();
        active.set_temporal_strokes(target, vec![ramp.clone()])?;
        assert_eq!(active.video_spans(), cut.video_spans());
        assert_eq!(active.audio, cut.audio);
        let change = MergePlan::compare(Some(&cut), &cut, &active)?;
        assert!(change
            .rows()
            .iter()
            .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
        assert!(change.check_supported_branch_child().is_err());

        let branches = BranchStore::for_project(&path)?;
        let base = branches.snapshot("Static echo", &cut)?;
        let next = branches.snapshot("Linear echo", &active)?;
        assert_eq!(branches.load(base.id)?.1, cut);
        assert_eq!(branches.load(next.id)?.1, active);
        let restored = branches.restore(next.id, &cut)?;
        assert_eq!(restored.timeline, active);
        assert!(restored.safety_revision.is_some());
        assert_eq!(fs::read(&path)?, old_static);

        active.save(&path)?;
        let good = fs::read(&path)?;
        let wire: Value = serde_json::from_slice(&good)?;
        assert_eq!(wire["version"], 54);
        assert_eq!(
            wire["timeline"]["temporal_strokes"][&slot][0]["mode"]["FrameEcho"]["mix_end_permille"],
            1000
        );
        assert_eq!(Timeline::load(&path)?.temporal_strokes_for(target), &[ramp]);

        for version in [52_u32, 53] {
            let mut bad = wire.clone();
            bad["version"] = version.into();
            fs::write(&malformed, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&malformed).is_err());
        }
        let mut absent = legacy_wire;
        absent["version"] = 54.into();
        fs::write(&malformed, serde_json::to_vec(&absent)?)?;
        assert!(Timeline::load(&malformed).is_err());
        for endpoint in [json!(null), json!(0), json!(1001), json!(0.7)] {
            let mut bad = wire.clone();
            bad["timeline"]["temporal_strokes"][&slot][0]["mode"]["FrameEcho"]
                ["mix_end_permille"] = endpoint;
            fs::write(&malformed, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&malformed).is_err());
        }
        assert_eq!(fs::read(&path)?, good);
        active.set_temporal_strokes(target, vec![legacy])?;
        active.save(&path)?;
        assert_eq!(fs::read(&path)?, old_static);
        Ok(())
    }

    #[test]
    fn echo_exact_trim_program_clock_and_exclusive_out_require_real_visible_donor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut original, left, target) = fixture(dir.path(), fps)?;
            let source_in = u64::from(fps / 2);
            let one_real_donor = echo(fps, source_in + 2, source_in + 5, 4)?;
            let no_donor = echo(fps, source_in + 2, source_in + 4, 4)?;
            let unchanged = original.clone();
            assert!(original
                .set_temporal_strokes(target, vec![no_donor])
                .is_err());
            assert_eq!(original, unchanged);
            original.validate_temporal_frame_echo_target(target, &one_real_donor)?;
            assert_eq!(
                frame_echo_donor(source_in + 2, source_in + 5, source_in + 3, source_in, 4),
                None
            );
            assert_eq!(
                frame_echo_donor(source_in + 2, source_in + 5, source_in + 4, source_in, 4),
                Some(source_in)
            );

            let freeze = TemporalStroke {
                id: 29,
                start_ms: 0,
                end_ms: 400,
                mode: TemporalMode::Freeze { anchor_ms: 0 },
                ..one_real_donor.clone()
            };
            original.set_temporal_strokes(left, vec![freeze.clone()])?;
            let old = original.clone();
            original.set_temporal_strokes(target, vec![one_real_donor.clone()])?;
            assert_eq!(original.temporal_strokes_for(left), &[freeze]);
            assert_eq!(
                original.temporal_frame_echo_binding(),
                Some((target, &one_real_donor))
            );
            assert_eq!(
                original.project_schema_version(),
                TEMPORAL_FRAME_ECHO_VERSION
            );
            authorize_edit(&old, &original)?;
            let installed = original.clone();
            assert!(original.trim_video(1, 501, 1750).is_err());
            assert!(original.set_gap_before(target, 1).is_err());
            assert!(original
                .set_transition(left, Some((TransitionKind::Dissolve, 125)))
                .is_err());
            assert_eq!(original, installed);
            original.set_temporal_strokes(target, Vec::new())?;
            assert_eq!(original, old);
        }
        Ok(())
    }

    #[test]
    fn echo_protected_owner_and_active_fit_budget_leave_legacy_edits_and_bypass_unchanged(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, left, target) = fixture(dir.path(), 120)?;
        let stroke = echo(120, 63, 73, 4)?;
        cut.set_temporal_strokes(target, vec![stroke.clone()])?;
        let snapshot = cut.clone();
        let other_exact = {
            let (start_ms, end_ms) = crate::temporal_brush::half_speed_frame_shadow(120, 4, 10)?;
            TemporalStroke {
                id: 29,
                start_ms,
                end_ms,
                mode: TemporalMode::HalfSpeedFrames {
                    fps: 120,
                    start_frame: 4,
                    end_frame: 10,
                },
                ..stroke.clone()
            }
        };
        assert!(cut.set_temporal_strokes(left, vec![other_exact]).is_err());
        assert!(cut.remove_video(1).is_err());
        assert!(cut.split_video(1, 750).is_err());
        assert!(cut
            .set_color_grade(
                target,
                ColorGrade {
                    brightness: 0.11,
                    ..ColorGrade::default()
                }
            )
            .is_err());
        assert_eq!(cut, snapshot);

        let mut raw = snapshot.clone();
        raw.base.clips[1].media.path = dir.path().join("./target.mp4");
        assert_eq!(
            raw.base.clips[1].media.path,
            snapshot.base.clips[1].media.path
        );
        assert_ne!(
            raw.base.clips[1].media.path.as_os_str(),
            snapshot.base.clips[1].media.path.as_os_str()
        );
        raw.set_edit_lock(Lane::V1, true)?;
        assert!(authorize_edit(&snapshot, &raw).is_err());

        let mut locked = snapshot.clone();
        locked.set_edit_lock(Lane::V1, true)?;
        authorize_edit(&snapshot, &locked)?;
        locked.validate()?;
        assert!(locked.set_temporal_strokes(target, Vec::new()).is_err());
        let mut synced = snapshot.clone();
        synced.set_sync_lock(1, true)?;
        assert!(synced.set_temporal_strokes(target, Vec::new()).is_err());

        let mut large = snapshot.clone();
        large.base.width = 1920;
        large.base.height = 1080;
        assert!(
            large.validate().is_err(),
            "150 × 1920 × 1080 > 200 M pixels"
        );
        let zero = TemporalStroke {
            strength: 0.0,
            ..stroke
        };
        large.temporal_strokes.insert(target, vec![zero.clone()]);
        large.validate()?;
        assert!(large
            .active_temporal_strokes(&large.base.clips[1])
            .is_empty());
        assert_eq!(large.temporal_frame_echo_binding(), Some((target, &zero)));
        large.base.height = 1920;
        assert!(large.validate().is_err());
        Ok(())
    }

    #[test]
    fn echo_v52_is_strict_and_retains_independent_v51_duck_offsets_and_v50_pip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut before, _, target) = fixture(dir.path(), 60)?;
        let pip = before.fresh_id()?;
        before.overlays.push(Overlay {
            id: pip,
            media: Media {
                path: dir.path().join("pip.mp4"),
                duration_ms: 1000,
                has_audio: false,
            },
            in_ms: 0,
            out_ms: 500,
            start_ms: 0,
            x: 0.2,
            y: 0.1,
            width: 0.5,
            opacity: 0.6,
        });
        before.visual_fx.insert(
            pip,
            VisualFx {
                mask: Some(Mask::default()),
                ..VisualFx::default()
            },
        );
        before.set_pip_chroma(Some(PipChromaKey {
            clip_id: pip,
            rgb: [100, 50, 200],
            threshold_milli: 70,
            softness_milli: 40,
        }))?;
        let pulse = ImpactPulse::from_preset(8, 24_001, ImpactPreset::default())?;
        before.set_impact_state_with_duck_offsets(
            vec![pulse],
            BTreeMap::new(),
            [(pulse.id, ImpactDuckOffset::new(-1)?)].into(),
        )?;
        let file = dir.path().join("echo.kadrs");
        before.save(&file)?;
        let before_bytes = fs::read(&file)?;
        let before_wire: Value = serde_json::from_slice(&before_bytes)?;
        assert_eq!(before_wire["version"], 51);

        let mut active = before.clone();
        active.set_temporal_strokes(target, vec![echo(60, 32, 38, 4)?])?;
        let merge = MergePlan::compare(Some(&before), &before, &active)?;
        assert!(merge
            .rows()
            .iter()
            .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
        assert!(merge.check_supported_branch_child().is_err());
        active.save(&file)?;
        let wire: Value = serde_json::from_slice(&fs::read(&file)?)?;
        assert_eq!(wire["version"], 52);
        assert_eq!(wire["timeline"]["impact_duck_offsets"], json!({"8":-1}));
        assert_eq!(Timeline::load(&file)?, active);
        assert_eq!(active.pip_chroma_rectangle(), before.pip_chroma_rectangle());

        let mut old_tag = wire.clone();
        old_tag["version"] = 51.into();
        let mut missing = before_wire.clone();
        missing["version"] = 52.into();
        let mut nested = before_wire;
        nested["timeline"]["base"]["temporal_strokes"] =
            wire["timeline"]["temporal_strokes"].clone();
        let mut shape = wire.clone();
        shape["timeline"]["temporal_strokes"][target.to_string()][0]["mode"]["FrameEcho"]
            ["delay_frames"] = 0.into();
        for bad in [old_tag, missing, nested, shape] {
            fs::write(&file, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&file).is_err(), "{bad}");
        }
        active.set_temporal_strokes(target, Vec::new())?;
        active.save(&file)?;
        assert_eq!(fs::read(&file)?, before_bytes);
        Ok(())
    }
}

#[cfg(test)]
mod impact_flash_offset_project_tests {
    use super::*;
    use crate::{impact::ImpactPreset, impact_v2::ImpactChromaDirection};
    use serde_json::json;

    fn real_state(dir: &Path) -> Result<(Timeline, ImpactPulse, ImpactPulse)> {
        let mut t = Timeline::default();
        t.base.width = 320;
        t.base.height = 180;
        t.base.fps = 60;
        t.append_video(Media {
            path: dir.join("v1.mp4"),
            duration_ms: 2_500,
            has_audio: true,
        })?;
        let p = ImpactPulse::from_preset(41, 48_001, ImpactPreset::default())?;
        let q = ImpactPulse::from_preset(42, 124_800, ImpactPreset::default())?;
        t.set_impact_state_with_duck_offsets(
            vec![p, q],
            [(
                p.id,
                ImpactChroma {
                    amount: 5,
                    direction: ImpactChromaDirection::Right,
                    offset_samples: -997,
                },
            )]
            .into(),
            [(p.id, ImpactDuckOffset::new(1_739)?)].into(),
        )?;
        Ok((t, p, q))
    }

    fn set_flash(t: &mut Timeline, offsets: BTreeMap<u64, ImpactFlashOffset>) -> Result<()> {
        t.set_impact_state_with_offsets(
            t.impact_pulses.clone(),
            t.impact_chroma.clone(),
            t.impact_duck_offsets.clone(),
            offsets,
        )
    }

    #[test]
    fn only_real_offsets_raise_version_and_bare_old_file_bytes_return_on_clear() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, p, q) = real_state(dir.path())?;
        let path = dir.path().join("test.kadrs");
        t.save(&path)?;
        let old = fs::read(&path)?;
        assert_eq!(t.project_schema_version(), IMPACT_DUCK_OFFSET_VERSION);
        assert!(Timeline::load(&path)?.impact_flash_offsets.is_empty());
        let before = t.clone();
        let offsets = [
            (p.id, ImpactFlashOffset::new(19)?),
            (q.id, ImpactFlashOffset::new(-9_600)?),
        ]
        .into();
        set_flash(&mut t, offsets)?;
        assert_eq!(t.active_impact_pulses(), vec![p]);
        assert_eq!(t.project_schema_version(), 55);
        t.save(&path)?;
        assert_eq!(Timeline::load(&path)?, t);
        let wire: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(
            wire["timeline"]["impact_flash_offsets"],
            json!({"41":19,"42":-9600})
        );
        set_flash(&mut t, Default::default())?;
        assert_eq!(t, before);
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, old);
        Ok(())
    }

    #[test]
    fn rejects_raw_malformed_and_misplaced_maps_including_legacy_envelopes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, p, _) = real_state(dir.path())?;
        let path = dir.path().join("test.kadrs");
        set_flash(&mut t, [(p.id, ImpactFlashOffset::new(19)?)].into())?;
        t.save(&path)?;
        let good = fs::read_to_string(&path)?;
        let wire: serde_json::Value = serde_json::from_str(&good)?;
        for (ver, off) in [
            (55, json!({})),
            (55, json!(null)),
            (55, json!({"41":0})),
            (55, json!({"41":19.0})),
            (55, json!({"41":9601})),
            (55, json!({"041":19})),
            (55, json!({"999":19})),
            (55, json!({"0":19})),
            (54, json!({"41":19})),
            (51, json!({"41":19})),
            (9, json!({"41":19})),
            (1, json!({"41":19})),
        ] {
            let mut bad = wire.clone();
            bad["version"] = json!(ver);
            bad["timeline"]["impact_flash_offsets"] = off;
            fs::write(&path, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&path).is_err(), "v{ver}: {bad}");
        }
        let mut too_many = wire.clone();
        too_many["timeline"]["impact_flash_offsets"] =
            serde_json::Value::Object((1..=17).map(|id| (id.to_string(), json!(1))).collect());
        fs::write(&path, serde_json::to_vec(&too_many)?)?;
        assert!(Timeline::load(&path).is_err());
        let double_key = good.replace("\"41\": 19", "\"41\": 19, \"41\": -1");
        assert_ne!(good, double_key);
        fs::write(&path, double_key)?;
        assert!(Timeline::load(&path).is_err());
        for where_ in ["root", "base", "project", "absent"] {
            let mut bad = wire.clone();
            bad["timeline"]
                .as_object_mut()
                .unwrap()
                .remove("impact_flash_offsets");
            match where_ {
                "root" => bad["impact_flash_offsets"] = json!({"41":19}),
                "base" => bad["timeline"]["base"]["impact_flash_offsets"] = json!({"41":19}),
                "project" => bad["project"] = json!({"impact_flash_offsets":{"41":19}}),
                _ => (),
            }
            fs::write(&path, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&path).is_err(), "{where_}");
        }
        Ok(())
    }

    #[test]
    fn locked_picture_rejects_offset_changes_and_deletes_but_audio_lock_does_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, p, q) = real_state(dir.path())?;
        t.set_edit_lock(Lane::Audio(0), true)?;
        let before = t.clone();
        set_flash(&mut t, [(p.id, ImpactFlashOffset::new(19)?)].into())?;
        authorize_edit(&before, &t)?;
        assert_eq!(before.impact_duck_offsets, t.impact_duck_offsets);
        assert_eq!(before.impact_chroma, t.impact_chroma);
        for lane in [Lane::V1, Lane::Video(0)] {
            t.set_edit_lock(lane, true)?;
            let locked = t.clone();
            assert!(set_flash(&mut t, Default::default()).is_err());
            assert!(set_flash(&mut t, [(p.id, ImpactFlashOffset::new(-1)?)].into()).is_err());
            assert!(t.set_impact_pulses(vec![q]).is_err());
            assert_eq!(t, locked);
            let mut raw = locked.clone();
            raw.impact_pulses.retain(|e| e.id != p.id);
            assert!(locked
                .authorize_impact_flash_offset_edit(&raw)
                .unwrap_err()
                .to_string()
                .contains(IMPACT_FLASH_OFFSET_EDIT_LOCK));
            let mut raw = locked.clone();
            raw.impact_flash_offsets.clear();
            raw.set_edit_lock(lane, false)?;
            assert!(authorize_edit(&locked, &raw)
                .unwrap_err()
                .to_string()
                .contains(IMPACT_FLASH_OFFSET_EDIT_LOCK));
            t.set_edit_lock(lane, false)?;
        }
        t.set_impact_pulses(vec![p])?;
        assert_eq!(t.impact_flash_offsets[&p.id].samples(), 19);
        t.set_edit_lock(Lane::Audio(0), false)?;
        t.set_impact_pulses(vec![q])?;
        assert!(t.impact_flash_offsets.is_empty());
        t.set_impact_pulses(vec![p, q])?;
        assert!(t.impact_flash_offsets.is_empty());
        Ok(())
    }

    #[test]
    fn version_55_retains_a_v54_echo_and_branch_sidecar_support() -> Result<()> {
        use crate::temporal_brush::BrushPoint;
        let dir = tempfile::tempdir()?;
        let (mut t, p, _) = real_state(dir.path())?;
        let clip = t.base.clips[0].id;
        t.set_temporal_strokes(
            clip,
            vec![TemporalStroke {
                id: 9,
                start_ms: 0,
                end_ms: 1000,
                mode: TemporalMode::FrameEcho {
                    fps: 60,
                    start_frame: 0,
                    end_frame: 60,
                    delay_frames: 3,
                    mix_permille: 100,
                    mix_end_permille: Some(300),
                },
                points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                radius: 0.15,
                feather: 0.3,
                strength: 0.4,
            }],
        )?;
        let path = dir.path().join("test.kadrs");
        assert_eq!(t.project_schema_version(), 54);
        t.save(&path)?;
        let old = fs::read(&path)?;
        let brush = t.temporal_strokes.clone();
        set_flash(&mut t, [(p.id, ImpactFlashOffset::new(-19)?)].into())?;
        t.save(&path)?;
        assert_eq!(t.project_schema_version(), 55);
        let decoded = Timeline::load(&path)?;
        assert_eq!(decoded, t);
        assert_eq!(decoded.temporal_strokes, brush);
        let store = crate::branches::BranchStore::for_project(&path)?;
        let rev = store.snapshot("Combined effects", &decoded)?;
        assert_eq!(store.load(rev.id)?.1, decoded);
        set_flash(&mut t, Default::default())?;
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, old);
        Ok(())
    }
}

#[cfg(test)]
mod impact_x_project_tests {
    use super::*;
    use serde_json::{json, Value};

    fn base(dir: &Path, fps: u32) -> Result<(Timeline, ImpactPulse, ImpactPulse)> {
        let mut cut = Timeline::default();
        cut.base.width = 640;
        cut.base.height = 360;
        cut.base.fps = fps;
        // Model fixtures have no physical-media/proof claims.
        cut.append_video(Media {
            path: dir.join("source.mov"),
            duration_ms: 2_000,
            has_audio: false,
        })?;
        let a = ImpactPulse {
            id: 41,
            peak_sample: 24_000,
            attack_samples: 1_000,
            hold_samples: 800,
            decay_samples: 4_800,
            intensity: 1.0,
            flash: 0.0,
            duck: 0.0,
        };
        let b = ImpactPulse {
            id: 42,
            peak_sample: 72_000,
            ..a
        };
        cut.set_impact_pulses(vec![a, b])?;
        Ok((cut, a, b))
    }

    #[test]
    fn x_only_uses_unshifted_program_envelope_and_deleted_owner_never_rebinds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut cut, a, b) = base(dir.path(), fps)?;
            let previous_version = cut.project_schema_version();
            let x = ImpactXDisplacement::new(a.id, -100)?;
            assert_eq!(
                impact_x_displacement::validate_scope(&cut)?,
                u64::from(fps) * 2
            );
            assert!(cut.active_impact_pulses().is_empty());
            assert!(cut.active_impact_chroma().is_empty());
            cut.set_impact_x_displacement(Some(x))?;
            assert_eq!(cut.project_schema_version(), 57);
            assert_eq!(cut.impact_x_pulse(), Some((x, a)));
            let end = cut.impact_canvas_end_sample();
            for dormant in [
                ImpactPulse {
                    intensity: 0.0,
                    ..a
                },
                ImpactPulse {
                    peak_sample: end,
                    ..a
                },
                ImpactPulse {
                    peak_sample: end + 1,
                    ..a
                },
            ] {
                cut.set_impact_pulses(vec![dormant, b])?;
                assert_eq!(cut.impact_x_displacement, Some(x));
                assert_eq!(cut.impact_x_pulse(), None);
            }
            cut.set_impact_pulses(vec![
                ImpactPulse {
                    peak_sample: end - 1,
                    ..a
                },
                b,
            ])?;
            assert_eq!(cut.impact_x_pulse().unwrap().1.peak_sample, end - 1);
            cut.set_impact_pulses(vec![b])?;
            assert_eq!(cut.impact_x_displacement, None);
            assert_eq!(cut.project_schema_version(), previous_version);
            cut.set_impact_pulses(vec![a, b])?;
            assert_eq!(cut.impact_x_displacement, None);
        }
        Ok(())
    }

    #[test]
    fn save_load_v57_branch_and_clear_restore_v55_exactly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, a, b) = base(dir.path(), 60)?;
        let a = ImpactPulse {
            flash: 0.5,
            duck: 0.2,
            ..a
        };
        cut.set_impact_state_with_offsets(
            vec![a, b],
            BTreeMap::new(),
            [(a.id, ImpactDuckOffset::new(-63)?)].into(),
            [(a.id, ImpactFlashOffset::new(19)?)].into(),
        )?;
        let path = dir.path().join("x.kadrs");
        cut.save(&path)?;
        assert_eq!(cut.project_schema_version(), 55);
        let before = fs::read(&path)?;
        let x = ImpactXDisplacement::new(a.id, 95)?;
        cut.set_impact_x_displacement(Some(x))?;
        cut.save(&path)?;
        let wire: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(wire["version"], 57);
        assert_eq!(
            wire["timeline"]["impact_x_displacement"],
            json!({"pulse_id":41,"permille":95})
        );
        let restored = Timeline::load(&path)?;
        assert_eq!(restored, cut);
        assert_eq!(restored.impact_x_pulse(), Some((x, a)));
        let store = crate::branches::BranchStore::for_project(&path)?;
        let rev = store.snapshot("X and other Impact channels", &restored)?;
        assert_eq!(store.load(rev.id)?.1, restored);
        cut.set_impact_x_displacement(None)?;
        cut.save(&path)?;
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn strict_v57_location_legacy_retag_duplicate_and_no_clobber() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, a, _) = base(dir.path(), 60)?;
        let path = dir.path().join("valid.kadrs");
        let probe = dir.path().join("bad.kadrs");
        cut.set_impact_x_displacement(Some(ImpactXDisplacement::new(a.id, 19)?))?;
        cut.save(&path)?;
        let raw = fs::read_to_string(&path)?;
        let wire: Value = serde_json::from_str(&raw)?;
        let reject = |bad: Value| -> Result<()> {
            fs::write(&probe, serde_json::to_vec(&bad)?)?;
            assert!(Timeline::load(&probe).is_err(), "{bad}");
            Ok(())
        };
        for version in [1, 13, 31, 54, 55, 56, 58] {
            let mut bad = wire.clone();
            bad["version"] = json!(version);
            reject(bad)?;
        }
        for shape in [
            json!(null),
            json!([]),
            json!({"pulse_id":900,"permille":19}),
            json!({"pulse_id":41,"permille":0}),
        ] {
            let mut bad = wire.clone();
            bad["timeline"]["impact_x_displacement"] = shape;
            reject(bad)?;
        }
        let mut no_binding = wire.clone();
        no_binding["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("impact_x_displacement");
        reject(no_binding)?;
        // Keep the valid field too, so no v57 "missing" check can mask a
        // failure to detect the wrong storage location.
        let binding = wire["timeline"]["impact_x_displacement"].clone();
        for wrong in [
            vec!["impact_x_displacement"],
            vec!["timeline", "base", "impact_x_displacement"],
            vec!["project", "impact_x_displacement"],
        ] {
            let mut bad = wire.clone();
            let mut node = &mut bad;
            for key in wrong {
                node = &mut node[key];
            }
            *node = binding.clone();
            reject(bad)?;
        }
        reject(json!({"version":1,"project":{"impact_x_displacement":binding}}))?;
        reject(json!({"version":1,"timeline":{"impact_x_displacement":binding}}))?;

        let repeated = raw.replacen(
            r#""impact_x_displacement": {"#,
            r#""impact_x_displacement":{"pulse_id":41,"permille":1},"impact_x_displacement": {"#,
            1,
        );
        assert_ne!(repeated, raw);
        fs::write(&probe, repeated)?;
        assert!(Timeline::load(&probe).is_err());

        let mut orphan = cut.clone();
        orphan.impact_pulses.clear();
        assert!(orphan.save(&path).is_err());
        assert_eq!(fs::read_to_string(&path)?, raw);
        Ok(())
    }

    #[test]
    fn lock_blocks_only_x_ownership_and_timing_in_all_edit_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, a, b) = base(dir.path(), 60)?;
        let x = ImpactXDisplacement::new(a.id, 19)?;
        cut.set_edit_lock(Lane::Audio(0), true)?;
        cut.set_impact_x_displacement(Some(x))?;
        for lane in [Lane::V1, Lane::Video(0)] {
            cut.set_edit_lock(lane, true)?;
            let old = cut.clone();
            assert!(cut.set_impact_x_displacement(None).is_err());
            assert!(cut
                .set_impact_x_displacement(Some(ImpactXDisplacement::new(b.id, 19)?))
                .is_err());
            assert!(cut.set_impact_pulses(vec![b]).is_err());
            for changed in [
                ImpactPulse {
                    peak_sample: a.peak_sample + 1,
                    ..a
                },
                ImpactPulse {
                    attack_samples: a.attack_samples + 1,
                    ..a
                },
                ImpactPulse {
                    hold_samples: a.hold_samples + 1,
                    ..a
                },
                ImpactPulse {
                    decay_samples: a.decay_samples + 1,
                    ..a
                },
                ImpactPulse {
                    intensity: 0.9,
                    ..a
                },
            ] {
                assert!(cut.set_impact_pulses(vec![changed, b]).is_err());
                let mut raw = old.clone();
                raw.impact_pulses[0] = changed;
                raw.set_edit_lock(lane, false)?;
                assert!(authorize_edit(&old, &raw).is_err());
            }
            assert_eq!(cut, old);
            let independent = ImpactPulse { flash: 0.7, ..a };
            cut.set_impact_pulses(vec![independent, b])?;
            assert_eq!(cut.impact_x_pulse(), Some((x, independent)));
            cut.set_impact_pulses(vec![a, b])?;
            cut.set_edit_lock(lane, false)?;
        }
        cut.set_impact_x_displacement(None)?;
        Ok(())
    }

    #[test]
    fn unsupported_shape_and_ordinary_edits_fail_transactionally_with_x() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (plain, a, _) = base(dir.path(), 24)?;
        let x = ImpactXDisplacement::new(a.id, 19)?;
        for incompatible in [
            (|t: &mut Timeline| t.base.fps = 30) as fn(&mut Timeline),
            |t| t.base.width = 639,
            |t| t.base.width = 62,
            |t| {
                t.base.width = 1280;
                t.base.height = 722;
            },
            |t| t.base.clips[0].in_ms = 125,
            |t| {
                t.base.clips[0].out_ms = 1999;
                t.base.clips[0].media.duration_ms = 1999;
            },
            |t| t.base.clips[0].blur_frames = 2,
        ] {
            let mut cut = plain.clone();
            incompatible(&mut cut);
            let before = cut.clone();
            assert!(cut.set_impact_x_displacement(Some(x)).is_err());
            assert_eq!(cut, before);
        }
        let mut cut = plain;
        cut.audio.push(AudioClip {
            id: 10,
            path: dir.path().join("a1.wav"),
            source_duration_ms: 1300,
            in_ms: 50,
            out_ms: 1010,
            start_ms: 200,
            gain: 0.5,
            track: 0,
        });
        cut.set_impact_x_displacement(Some(x))?;
        let before = cut.clone();
        assert!(cut.trim_video(0, 125, 2000).is_err());
        assert!(cut.set_gap_before(cut.base.clips[0].id, 125).is_err());
        assert!(cut
            .set_primary_retime(cut.base.clips[0].id, Retime::Forward { speed: 2.0 })
            .is_err());
        assert!(cut
            .append_video(Media {
                path: dir.path().join("other.mp4"),
                duration_ms: 2_000,
                has_audio: false
            })
            .is_err());
        assert_eq!(cut, before);
        let mut bad = cut.clone();
        bad.audio[0].start_ms = 1500;
        assert!(bad.validate().is_err());
        assert!(authorize_edit(&before, &bad).is_err());
        Ok(())
    }

    #[test]
    fn old_hold_v56_remains_valid_but_cannot_stack_with_x() -> Result<()> {
        use crate::foundation::graph::{HoldRect, OutgoingHold};
        let dir = tempfile::tempdir()?;
        let (mut cut, a, _) = base(dir.path(), 60)?;
        cut.append_video(Media {
            path: dir.path().join("second.mp4"),
            duration_ms: 2_000,
            has_audio: false,
        })?;
        let left = cut.base.clips[0].id;
        let mut graph = TransitionPreset::keyframed_mix();
        cut.set_transition_graph(left, 500, graph.clone())?;
        graph.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 1000,
                y0: 1000,
                x1: 9000,
                y1: 9000,
            },
        }))?;
        cut.set_transition_graph(left, 500, graph)?;
        assert_eq!(cut.project_schema_version(), 56);
        let path = dir.path().join("old-hold.kadrs");
        cut.save(&path)?;
        let bytes = fs::read(&path)?;
        let mut restored = Timeline::load(&path)?;
        assert_eq!(restored, cut);
        assert!(restored
            .set_impact_x_displacement(Some(ImpactXDisplacement::new(a.id, 42)?))
            .is_err());
        assert_eq!(restored, cut);
        restored.save(&path)?;
        assert_eq!(fs::read(&path)?, bytes);
        Ok(())
    }
}

#[cfg(test)]
mod motion_stabilize_project_tests {
    use super::*;
    use crate::branches_compare::{MergeKey, MergePlan, MergeStatus};
    use serde_json::{json, Value};

    fn fixture(root: &Path, fps: u32) -> Result<(Timeline, StabilizeBinding)> {
        let mut cut = Timeline::default();
        cut.base.width = 128;
        cut.base.height = 96;
        cut.base.fps = fps;
        let clip_id = cut.append_video(Media {
            path: root.join("original.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        cut.audio.push(AudioClip {
            id: 11,
            path: root.join("A1.wav"),
            source_duration_ms: 1_000,
            in_ms: 125,
            out_ms: 725,
            start_ms: 125,
            gain: 0.75,
            track: 0,
        });
        let mut vectors = vec![[0, 0]; (2 * fps) as usize];
        vectors[2] = [12, -8];
        let binding = StabilizeBinding::new(
            clip_id,
            fps,
            128,
            96,
            RelinkFingerprint {
                bytes: 42,
                sha256: "a1".repeat(32),
            },
            vectors,
            600,
            1000,
            120,
        )?;
        Ok((cut, binding))
    }

    #[test]
    fn exact_v58_roundtrip_branch_opaque_and_clear_old_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (before, binding) = fixture(dir.path(), fps)?;
            let path = dir.path().join(format!("stabilize-{fps}.kadrs"));
            before.save(&path)?;
            let original = fs::read(&path)?;
            let mut cut = before.clone();
            cut.set_motion_stabilize(Some(binding.clone()))?;
            authorize_edit(&before, &cut)?;
            assert_eq!(motion_stabilize::validate_scope(&cut)?, u64::from(fps) * 2);
            assert_eq!(cut.project_schema_version(), 58);
            cut.save(&path)?;
            let wire: Value = serde_json::from_slice(&fs::read(&path)?)?;
            assert_eq!(wire["version"], 58);
            assert_eq!(
                wire["timeline"]["motion_stabilize"]["source"],
                json!({"bytes":42,"sha256":"a1".repeat(32)})
            );
            assert_eq!(
                wire["timeline"]["motion_stabilize"]
                    .as_object()
                    .unwrap()
                    .len(),
                9
            );
            assert_eq!(Timeline::load(&path)?, cut);
            let store = crate::branches::BranchStore::for_project(&path)?;
            let rev = store.snapshot("Stabilize snapshot", &cut)?;
            assert_eq!(store.load(rev.id)?.1, cut);
            let merge = MergePlan::compare(Some(&before), &before, &cut)?;
            assert!(merge
                .rows()
                .iter()
                .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
            assert!(merge.check_supported_branch_child().is_err());
            // The model never probes these paths. Clear remains possible
            // even when an actual original is absent or has been moved.
            let previous = cut.clone();
            cut.set_motion_stabilize(None)?;
            authorize_edit(&previous, &cut)?;
            cut.save(&path)?;
            assert_eq!(fs::read(&path)?, original);
        }
        Ok(())
    }

    #[test]
    fn relocated_portable_resolves_only_existing_locators_and_preserves_binding() -> Result<()> {
        use crate::catalog_assets::sha256_hex;
        use crate::catalog_portable::{verify_portable_copy, write_portable_copy};
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir()?;
        let (mut cut, mut binding) = fixture(dir.path(), 60)?;
        // Real packer I/O, not certified H.264/WAV media. Exact physical
        // render and source reopen checks use the separate native fixtures.
        let source = b"bounded source bytes in a storage-only fixture";
        let a1 = b"separate A1 bytes in a storage-only fixture";
        binding.source = RelinkFingerprint {
            bytes: source.len() as u64,
            sha256: sha256_hex(source),
        };
        let v1_path = &cut.base.clips[0].media.path;
        let a1_path = &cut.audio[0].path;
        fs::write(v1_path, source)?;
        fs::write(a1_path, a1)?;
        cut.set_motion_stabilize(Some(binding.clone()))?;
        let v1_path = cut.base.clips[0].media.path.clone();
        let a1_path = cut.audio[0].path.clone();
        let packed = dir.path().join("pack");
        let moved = dir.path().join("moved");
        let stop = AtomicBool::new(false);
        let receipt = write_portable_copy(&cut, &packed, &stop)?;
        assert_eq!(receipt.assets, 2);
        let wire: Value = serde_json::from_slice(&fs::read(&receipt.project_file)?)?;
        assert_eq!(wire["version"], 58);
        assert!(Path::new(
            wire["timeline"]["base"]["clips"][0]["media"]["path"]
                .as_str()
                .unwrap()
        )
        .is_relative());
        assert!(Path::new(wire["timeline"]["audio"][0]["path"].as_str().unwrap()).is_relative());
        fs::rename(&packed, &moved)?;
        fs::remove_file(&v1_path)?;
        fs::remove_file(&a1_path)?;
        let verified = verify_portable_copy(&moved, &stop)?;
        let reopened = Timeline::load(&verified.project_file)?;
        assert_eq!(reopened.motion_stabilize, Some(binding));
        assert_eq!(motion_stabilize::validate_scope(&reopened)?, 120);
        assert_ne!(reopened.base.clips[0].media.path, v1_path);
        assert_ne!(reopened.audio[0].path, a1_path);
        assert_eq!(fs::read(&reopened.base.clips[0].media.path)?, source);
        assert_eq!(fs::read(&reopened.audio[0].path)?, a1);
        Ok(())
    }

    #[test]
    fn v58_misplaced_duplicate_and_retaged_wire_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut cut, binding) = fixture(dir.path(), 60)?;
        cut.set_motion_stabilize(Some(binding))?;
        let path = dir.path().join("good.kadrs");
        let bad = dir.path().join("bad.kadrs");
        cut.save(&path)?;
        let raw = fs::read_to_string(&path)?;
        let wire: Value = serde_json::from_str(&raw)?;
        let reject = |v: Value| -> Result<()> {
            fs::write(&bad, serde_json::to_vec(&v)?)?;
            assert!(Timeline::load(&bad).is_err(), "{v}");
            Ok(())
        };
        for version in [1, 24, 55, 56, 57, 59] {
            let mut wrong = wire.clone();
            wrong["version"] = json!(version);
            reject(wrong)?;
        }
        for (field, val) in [
            (
                "source",
                json!({"bytes":42,"sha256":"a1".repeat(32),"path":"copy.mov"}),
            ),
            ("clip_id", json!(999)),
            ("fps", json!(24)),
        ] {
            let mut wrong = wire.clone();
            wrong["timeline"]["motion_stabilize"][field] = val;
            reject(wrong)?;
        }
        let binding = wire["timeline"]["motion_stabilize"].clone();
        for wrong in [
            vec!["motion_stabilize"],
            vec!["timeline", "base", "motion_stabilize"],
            vec!["project", "motion_stabilize"],
        ] {
            let mut invalid = wire.clone();
            let mut node = &mut invalid;
            for key in wrong {
                node = &mut node[key];
            }
            *node = binding.clone();
            reject(invalid)?;
        }
        let mut invalid = wire.clone();
        invalid["timeline"]["motion_stabilize"] = Value::Null;
        reject(invalid)?;
        let mut invalid = wire.clone();
        invalid["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("motion_stabilize");
        reject(invalid)?;
        let duplicated = raw.replacen(
            r#""motion_stabilize": {"#,
            r#""motion_stabilize":null,"motion_stabilize": {"#,
            1,
        );
        assert_ne!(raw, duplicated);
        fs::write(&bad, duplicated)?;
        assert!(Timeline::load(&bad).is_err());
        let mut raw_cut = cut.clone();
        raw_cut.motion_stabilize.as_mut().unwrap().clip_id = 999;
        assert!(raw_cut.save(&path).is_err());
        assert_eq!(fs::read_to_string(&path)?, raw);
        Ok(())
    }

    #[test]
    fn source_clock_legacy_x_lock_and_compound_changes_never_slip_through() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (plain, binding) = fixture(dir.path(), 60)?;
        let mut cut = plain.clone();
        cut.set_edit_lock(Lane::V1, true)?;
        assert!(cut.set_motion_stabilize(Some(binding.clone())).is_err());
        cut.set_edit_lock(Lane::V1, false)?;
        cut.set_edit_lock(Lane::Audio(0), true)?;
        cut.set_motion_stabilize(Some(binding.clone()))?;
        assert!(cut.validate().is_ok());
        let old = cut.clone();
        cut.set_edit_lock(Lane::V1, true)?;
        assert!(cut.set_motion_stabilize(None).is_err());
        let mut compound = cut.clone();
        compound.set_edit_lock(Lane::V1, false)?;
        compound.motion_stabilize = None;
        assert!(authorize_edit(&cut, &compound).is_err());
        cut.set_edit_lock(Lane::V1, false)?;
        assert!(cut.trim_video(0, 50, 2000).is_err());
        assert!(cut.set_gap_before(binding.clip_id, 50).is_err());
        assert_eq!(cut, old);
        let mut unrelated = plain.clone();
        unrelated.motion_stabilize = Some(binding.clone());
        unrelated.audio[0].gain = 0.25;
        assert!(authorize_edit(&plain, &unrelated).is_err());
        let mut unrelated = old.clone();
        unrelated.motion_stabilize = None;
        unrelated.audio[0].gain = 0.25;
        assert!(authorize_edit(&old, &unrelated).is_err());
        let mut other = old.clone();
        other.base.clips[0].media.path = dir.path().join("other.mp4");
        assert!(authorize_edit(&old, &other).is_err());
        #[cfg(unix)]
        {
            let mut other = old.clone();
            other.base.clips[0].media.path =
                PathBuf::from(format!("{}/./original.mp4", dir.path().display()));
            assert_eq!(old, other);
            assert!(authorize_edit(&old, &other).is_err());
        }
        let mut foreign = binding.clone();
        foreign.source.sha256 = "cd".repeat(32);
        assert!(cut.set_motion_stabilize(Some(foreign)).is_err());

        let mut impact = plain.clone();
        impact.set_impact_pulses(vec![ImpactPulse {
            id: 41,
            peak_sample: 24000,
            attack_samples: 500,
            hold_samples: 1000,
            decay_samples: 3000,
            intensity: 1.0,
            flash: 0.0,
            duck: 0.0,
        }])?;
        impact.set_impact_x_displacement(Some(ImpactXDisplacement::new(41, -19)?))?;
        let path = dir.path().join("old-X.kadrs");
        impact.save(&path)?;
        assert_eq!(impact.project_schema_version(), 57);
        let bytes = fs::read(&path)?;
        let mut reopened = Timeline::load(&path)?;
        assert_eq!(reopened, impact);
        assert!(reopened.set_motion_stabilize(Some(binding)).is_err());
        reopened.save(&path)?;
        assert_eq!(fs::read(&path)?, bytes);
        Ok(())
    }
}
