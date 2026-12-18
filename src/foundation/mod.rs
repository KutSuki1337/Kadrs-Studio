//! Versioned, user-media-independent primitives for future editing engines.
//! Existing editor renderers are not silently switched to these modules.
pub mod clock;
pub mod graph;
pub mod impact;
pub mod motion;
pub mod temporal_cache;
