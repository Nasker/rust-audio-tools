//! Host-testable firmware policies and transport-neutral control services.
//!
//! Shared across all RustInSynth firmwares. ESP-IDF task and peripheral
//! adapters live in `rinsynth-esp32-hw`; app-specific command sets, OLED
//! screens and engine glue live in each firmware binary.

pub mod audio;
pub mod control;
pub mod midi_input;
pub mod midi_map;
pub mod ui_navigation;
pub mod usb_role;
