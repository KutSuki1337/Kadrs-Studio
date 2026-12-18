//! Persistent settings for vector-based V1 Motion Blur.
//! The existing Motion Trail and the compositor's frame history are separate.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlurQuality {
    Fast,
    #[default]
    Balanced,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotionBlur {
    /// Effect strength: zero disables the effect, 100 is full strength.
    pub amount: u16,
    /// Exposure angle in degrees, from 1 to 360.
    pub shutter_degrees: u16,
    pub quality: BlurQuality,
}

impl Default for MotionBlur {
    fn default() -> Self {
        Self {
            amount: 0,
            shutter_degrees: 180,
            quality: BlurQuality::default(),
        }
    }
}

impl MotionBlur {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.amount <= 100, "Motion Blur amount must be 0–100");
        ensure!(
            (1..=360).contains(&self.shutter_degrees),
            "Motion Blur shutter angle must be 1–360 degrees"
        );
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        self.amount != 0
    }
}
