//! Persistent model settings for perspective transitions.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectionDirection {
    #[default]
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectionEase {
    Linear,
    #[default]
    Smooth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionProjection {
    pub direction: ProjectionDirection,
    pub ease: ProjectionEase,
    pub strength: u16,
}

impl Default for TransitionProjection {
    fn default() -> Self {
        Self {
            direction: ProjectionDirection::default(),
            ease: ProjectionEase::default(),
            strength: 70,
        }
    }
}

impl TransitionProjection {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (25..=100).contains(&self.strength),
            "Perspective strength must be 25–100"
        );
        Ok(())
    }
}
