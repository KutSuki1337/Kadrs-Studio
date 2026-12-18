//! Persistent caption cues and optional title styling.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const MAX_CAPTION_CUES: usize = 512;
pub const MAX_CAPTION_TEXT_BYTES: usize = 2_048;
pub const MAX_CAPTION_END_MS: u64 = 604_800_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptionText {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

impl CaptionText {
    pub fn validate(&self) -> Result<()> {
        validate(self.start_ms, self.end_ms, &self.text)
    }

    pub(crate) fn into_cue(self, id: u64) -> CaptionCue {
        let mut cue = CaptionCue {
            id,
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            text: self.text,
        };
        cue.normalize_newlines();
        cue
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptionCue {
    pub id: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

impl CaptionCue {
    pub fn validate(&self) -> Result<()> {
        validate(self.start_ms, self.end_ms, &self.text)
    }

    pub(crate) fn normalize_newlines(&mut self) {
        if self.text.contains('\r') {
            self.text = self.text.replace("\r\n", "\n");
        }
    }
}

impl From<&CaptionCue> for CaptionText {
    fn from(cue: &CaptionCue) -> Self {
        Self {
            start_ms: cue.start_ms,
            end_ms: cue.end_ms,
            text: cue.text.clone(),
        }
    }
}

fn validate(start_ms: u64, end_ms: u64, text: &str) -> Result<()> {
    ensure!(start_ms < end_ms, "Caption end must be after its start");
    ensure!(
        end_ms <= MAX_CAPTION_END_MS,
        "Caption end must not exceed {MAX_CAPTION_END_MS} ms"
    );
    ensure!(
        text.len() <= MAX_CAPTION_TEXT_BYTES,
        "Caption text must be at most {MAX_CAPTION_TEXT_BYTES} UTF-8 bytes"
    );
    ensure!(!text.trim().is_empty(), "Caption text must not be blank");

    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        let allowed = !character.is_control()
            || matches!(character, '\n' | '\t')
            || (character == '\r' && chars.peek() == Some(&'\n'));
        ensure!(
            allowed,
            "Caption text contains an unsupported control character"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TitleFont {
    #[default]
    Sans,
    Mono,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TitleDecoration {
    #[default]
    None,
    Box,
    Outline,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleStyle {
    pub font: TitleFont,
    pub decoration: TitleDecoration,
    pub decoration_color: [u8; 3],
}
