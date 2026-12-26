//! `rinsynth-fm` — 4-operator FM synthesis engine plus a DX7-compatible
//! 6-operator engine (`dx7`) with sysex parsing (`syx`).
//!
//! Pure Rust, host-testable, no ESP-IDF dependencies. Drop-in engine for
//! `rinsynth-fw`'s `BlockRenderer` (`next_sample_stereo`) and `Governor`
//! (`set_voice_cap` / `active_voice_count` / `shed_voice`).
//!
//! Voices hold no heap state; the engine allocates once in `new` (sine LUT +
//! voice pool) before the real-time loop starts.

pub mod dx7;
pub mod engine;
pub mod presets;
pub mod syx;

pub use dx7::{
    dx7_param_from_fm, dx7_ratio_index, factory_bank_dx7, Dx7Engine, Dx7Op, Dx7Param, Dx7Voice,
    DX7_ALGORITHMS,
};
pub use engine::{FmEngine, FmParam};
pub use presets::{factory_bank, FmPreset, OpParams};
pub use syx::{fm_preset_to_dx7, pack_voice, parse_syx, unpack_voice, SyxError, LEGACY_ALG_FLAGS};
