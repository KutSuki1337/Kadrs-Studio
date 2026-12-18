//! Nondestructive split audio from one ordinary forward V1 clip.
//!
//! The AudioClip remains the authored lane item and owns its editable source
//! range, timeline start and gain. This sidecar identifies the exact V1
//! source/stream and pins its picture span. Times are half-open milliseconds;
//! neither detaching nor restoring writes or extracts a separate media file.

use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

pub const MAX_DETACHED_AUDIO_LINKS: usize = 32;
pub const MAX_DETACHED_AUDIO_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetachedAudioLink {
    pub video_id: u64,
    /// Absolute FFmpeg input stream index; probed on detach and rechecked
    /// before rendering, never guessed from the file's stream count.
    pub stream_index: u32,
    pub anchor_start_ms: u64,
    pub anchor_end_ms: u64,
}

pub(crate) fn deserialize_detached_audio<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<u64, DetachedAudioLink>, D::Error> {
    struct Links;

    impl<'de> Visitor<'de> for Links {
        type Value = BTreeMap<u64, DetachedAudioLink>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a map of at most {MAX_DETACHED_AUDIO_LINKS} distinct detached audio items"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut links = BTreeMap::new();
            while let Some(id) = access.next_key::<u64>()? {
                if links.contains_key(&id) {
                    return Err(A::Error::custom(format!(
                        "Repeated detached audio item {id}"
                    )));
                }
                if links.len() >= MAX_DETACHED_AUDIO_LINKS {
                    return Err(A::Error::custom(format!(
                        "At most {MAX_DETACHED_AUDIO_LINKS} detached audio items are supported"
                    )));
                }
                links.insert(id, access.next_value()?);
            }
            Ok(links)
        }
    }

    deserializer.deserialize_map(Links)
}
