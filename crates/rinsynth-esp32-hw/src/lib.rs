//! ESP32-S3 hardware adapters shared by RustInSynth firmwares.
//!
//! Thin I/O layers only — all policy lives in `rinsynth-fw` (host-testable)
//! or in each firmware binary. A firmware supplies its app-specific surface
//! (web page, command keys, preset JSON, engine) at runtime.

pub mod display;
pub mod input;
pub mod liveness;
pub mod midi_map_store;
pub mod ota;
pub mod status;
pub mod usb_device_midi;
pub mod usb_midi;
pub mod usb_role_store;
pub mod web;

pub fn i2s_std_config() -> esp_idf_hal::i2s::config::StdConfig {
    use esp_idf_hal::i2s::config::{
        Config, DataBitWidth, SlotMode, StdClkConfig, StdConfig, StdGpioConfig, StdSlotConfig,
    };
    use rinsynth_fw::audio::{DMA_BUFFER_COUNT, FRAMES, SAMPLE_RATE};

    StdConfig::new(
        Config::default()
            .dma_buffer_count(DMA_BUFFER_COUNT)
            .frames_per_buffer(FRAMES as u32),
        StdClkConfig::from_sample_rate_hz(SAMPLE_RATE),
        StdSlotConfig::philips_slot_default(DataBitWidth::Bits16, SlotMode::Stereo),
        StdGpioConfig::default(),
    )
}
