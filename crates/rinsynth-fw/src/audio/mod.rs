//! Audio policies shared by firmware render loops.
//!
//! Scheduling, rendering and governor updates allocate nothing.

pub mod governor;
pub mod render;

pub const SAMPLE_RATE: u32 = 44_100;
/// Boot render rate; runtime half-rate mode uses half as many synth frames.
pub const SYNTH_RATE: u32 = 44_100;
pub const FRAMES: usize = 256;
/// Integer microsecond deadline retained from the original audio runtime.
pub const BLOCK_US: i64 = 5805;
pub const MAX_VOICES: usize = 6;
