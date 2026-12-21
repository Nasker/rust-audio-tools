//! Audio policies shared by firmware render loops.
//!
//! Scheduling, rendering and governor updates allocate nothing.

pub mod governor;
pub mod render;

pub const SAMPLE_RATE: u32 = 44_100;
/// Boot render rate; runtime half-rate mode uses half as many synth frames.
pub const SYNTH_RATE: u32 = 44_100;
pub const FRAMES: usize = 128;
/// Integer microsecond deadline for one output block.
pub const BLOCK_US: i64 = (FRAMES as i64 * 1_000_000) / SAMPLE_RATE as i64;
pub const BLOCKS_PER_SEC: u32 = SAMPLE_RATE / FRAMES as u32;
/// DMA descriptors: playing, queued as a cushion, and being filled.
pub const DMA_BUFFER_COUNT: u32 = 3;
pub const MAX_VOICES: usize = 6;
