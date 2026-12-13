//! ESP32-S3 hardware adapters shared by RustInSynth firmwares.
//!
//! Thin I/O layers only — all policy lives in `rinsynth-fw` (host-testable)
//! or in each firmware binary. A firmware supplies its app-specific surface
//! (web page, command keys, preset JSON, engine) at runtime.

pub mod display;
pub mod input;
pub mod ota;
pub mod status;
pub mod usb_device_midi;
pub mod usb_midi;
pub mod usb_role_store;
pub mod web;
