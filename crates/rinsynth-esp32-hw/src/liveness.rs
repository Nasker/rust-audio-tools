//! Render-liveness watchdog — shared across all firmwares.
//!
//! `CONFIG_ESP_TASK_WDT_CHECK_IDLE_TASK_CPU1` is intentionally off: the
//! render loop on Core 1 legitimately starves IDLE1, and the WDT backtrace
//! itself stalls audio ~20 ms. That leaves a wedged render task invisible —
//! a silent box that never recovers. This monitor watches the
//! `control::render_blocks` heartbeat the audio task publishes; when the
//! counter stops advancing for more than ~5 s outside OTA (flash erases
//! legitimately stall XIP), it reboots — same recovery path as a panic.
//!
//! The monitor arms only after the first observed block, so boot-time
//! stalls before the audio task starts (e.g. the ~60 s first-boot SPIFFS
//! format inside `wait_storage_ready`) never trip it.
//!
//! Spawned once from `web::start`; no per-firmware code required.

use std::time::Duration;

use rinsynth_fw::control;

/// Stall threshold: ~5 s of no rendered block while not in OTA.
const STALL_MS: u32 = 5_000;
const POLL_MS: u64 = 500;

pub fn start() {
    std::thread::Builder::new()
        .name("liveness".into())
        .stack_size(3 * 1024)
        .spawn(monitor)
        .expect("liveness monitor");
}

fn monitor() {
    let mut last = control::render_blocks();
    // Armed once the audio task has demonstrably produced a block — a
    // counter stuck at its boot value may just mean audio hasn't started.
    let mut armed = false;
    let mut stalled_ms = 0u32;
    loop {
        std::thread::sleep(Duration::from_millis(POLL_MS));
        let blk = control::render_blocks();
        if blk != last {
            last = blk;
            armed = true;
            stalled_ms = 0;
            continue;
        }
        if !armed || crate::ota::is_active() {
            continue;
        }
        stalled_ms += POLL_MS as u32;
        if stalled_ms >= STALL_MS {
            log::error!(
                "liveness: render stalled >{}s at loop stage {} — rebooting",
                STALL_MS / 1000,
                control::loop_stage()
            );
            unsafe { esp_idf_sys::esp_restart() }
        }
    }
}
