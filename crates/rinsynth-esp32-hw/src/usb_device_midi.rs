//! Class-compliant USB-MIDI device — the computer sees the app's
//! `WebApp::usb_name` (default "RUST IN SYNTH").
//! Active only when the persisted USB role is `Device`.
//!
//! The C shim (`components/rin_usb_device`) owns TinyUSB descriptors and
//! installation. Its TinyUSB task (Core 0) invokes [`on_rx`] when OUT
//! packets arrive; they go through the shared `midi_input` decoder into the
//! same lock-free queue as USB-host MIDI, so the audio core is untouched.

use esp_idf_sys::{esp_err_t, esp_timer_get_time, ESP_OK};
use log::info;
use rinsynth_fw::midi_input::{decode_usb_packet, dispatch, ClockTracker};

extern "C" {
    fn rin_usbd_midi_start(
        rx_cb: Option<extern "C" fn()>,
        product: *const core::ffi::c_char,
    ) -> esp_err_t;
    fn rin_usbd_midi_mounted() -> bool;
    fn rin_usbd_midi_read(packet: *mut u8) -> bool;
}

// Only touched from the TinyUSB task (single consumer by construction).
static mut CLOCK: ClockTracker = ClockTracker::new();

/// True while a computer has configured the MIDI interface.
pub fn mounted() -> bool {
    unsafe { rin_usbd_midi_mounted() }
}

extern "C" fn on_rx() {
    let mut pkt = [0u8; 4];
    unsafe {
        let clock = &mut *(&raw mut CLOCK);
        let now = esp_timer_get_time();
        while rin_usbd_midi_read(pkt.as_mut_ptr()) {
            if let Some(msg) = decode_usb_packet(pkt) {
                dispatch(msg, clock, now);
            }
        }
    }
}

/// Install TinyUSB on the OTG port. Its service task is pinned to Core 0
/// by `CONFIG_TINYUSB_TASK_AFFINITY_CPU0` in sdkconfig.defaults.
pub fn start() {
    let name = crate::web::app().and_then(|a| a.usb_name);
    let name_c = name.map(|n| std::ffi::CString::new(n).unwrap_or_default());
    let err = unsafe {
        rin_usbd_midi_start(
            Some(on_rx),
            name_c.as_ref().map_or(core::ptr::null(), |c| c.as_ptr()),
        )
    };
    if err != ESP_OK {
        log::error!("usb-dev: TinyUSB install failed: {}", err);
        return;
    }
    info!("usb-dev: class-compliant USB-MIDI device ready, waiting for host...");
}
