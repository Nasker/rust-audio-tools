//! `rinsynth-fm` — 4-operator FM synthesis engine.
//!
//! Pure Rust, host-testable, no ESP-IDF dependencies. Drop-in engine for
//! `rinsynth-fw`'s `BlockRenderer` (`next_sample_stereo`) and `Governor`
//! (`set_voice_cap` / `active_voice_count` / `shed_voice`).
//!
//! Voices hold no heap state; the engine allocates once in `new` (sine LUT +
//! voice pool) before the real-time loop starts.

pub mod engine;
pub mod presets;

pub use engine::{FmEngine, FmParam};
pub use presets::{factory_bank, FmPreset, OpParams};
