//! Independent atomic synth readouts published by the audio task.
//!
//! Relaxed loads are intentional: fields are observational and do not publish
//! other memory. They are not a coherent multi-field snapshot. Preset metadata
//! is immutable and initialized separately before audio startup.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// Largest voice pool any firmware exposes — the user ceiling clamps to this;
/// each firmware's own governor still enforces its (possibly smaller) pool.
pub const MAX_VOICE_POOL: usize = 12;

/// UI-configured polyphony ceiling — the audio-loop governor reads this every
/// block and clamps its adaptive cap to it.
static USER_VOICE_CAP: AtomicUsize = AtomicUsize::new(5);
/// Live active-voice count and demo-riff completion flag updated by Core 1
/// for lock-free readout by the Core 0 OLED UI task.
static ACTIVE_VOICES: AtomicUsize = AtomicUsize::new(0);
static RIFF_DONE: AtomicBool = AtomicBool::new(false);
/// Live arpeggiator engaged state (written by the audio task, read by UI).
static ARP_ENABLED: AtomicBool = AtomicBool::new(false);
/// Runtime rate toggle — the render loop reads this every block to choose
/// between 256 direct frames (44.1 kHz) and 128 frames + Catmull-Rom 2x
/// upsample (22.05 kHz).
static SYNTH_HALF: AtomicBool = AtomicBool::new(false);
/// Live BPM (f32 bits) and active preset index for lock-free readout by
/// Web/OLED UI tasks on Core 0 (`usize::MAX` = post-riff Init+ patch).
static CURRENT_BPM_BITS: AtomicU32 = AtomicU32::new(0x42F0_0000); // 120.0f32
static CURRENT_PRESET_IDX: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Last completed monitor window's render timing (µs) + cap — for the /stats
/// endpoint on targets with no serial console. Firmwares that never publish
/// report zeros.
static RENDER_AVG_US: AtomicU32 = AtomicU32::new(0);
static RENDER_WORST_US: AtomicU32 = AtomicU32::new(0);
static RENDER_LATES: AtomicU32 = AtomicU32::new(0);
static RENDER_CAP: AtomicU32 = AtomicU32::new(0);
/// Set by the shared web stack once the HTTP/WS server is registered and
/// ready to serve the UI; read by physical UIs for the WEB status glyph.
static WEB_READY: AtomicBool = AtomicBool::new(false);
/// Render-loop heartbeat diagnostics (no serial console on target):
/// total blocks rendered + the loop section the task last entered —
/// a frozen pair localizes a stall without a debugger.
static RENDER_BLOCKS: AtomicU32 = AtomicU32::new(0);
static LOOP_STAGE: AtomicU32 = AtomicU32::new(0);
/// Last NVS op's raw esp_err_t codes packed `open<<16 | call<<8 | commit`
/// (ESP_OK = 0) — firmware blob persistence has no serial console either.
static NVS_SAVE_ERR: AtomicU32 = AtomicU32::new(0);
static NVS_LOAD_ERR: AtomicU32 = AtomicU32::new(0);
/// Failed I2S writes and app command-queue drops — silent-fault counters
/// for the /stats endpoint.
static TX_ERRORS: AtomicU32 = AtomicU32::new(0);
static CMD_DROPS: AtomicU32 = AtomicU32::new(0);

pub fn active_voices() -> usize {
    ACTIVE_VOICES.load(Ordering::Relaxed)
}
pub fn set_active_voices(n: usize) {
    ACTIVE_VOICES.store(n, Ordering::Relaxed);
}
pub fn riff_done() -> bool {
    RIFF_DONE.load(Ordering::Relaxed)
}
pub fn set_riff_done(done: bool) {
    RIFF_DONE.store(done, Ordering::Relaxed);
}
pub fn arp_enabled() -> bool {
    ARP_ENABLED.load(Ordering::Relaxed)
}
pub fn set_arp_enabled(on: bool) {
    ARP_ENABLED.store(on, Ordering::Relaxed);
}
pub fn user_voice_cap() -> usize {
    USER_VOICE_CAP.load(Ordering::Relaxed).clamp(1, MAX_VOICE_POOL)
}
pub fn set_user_voice_cap(n: u8) {
    USER_VOICE_CAP.store(n as usize, Ordering::Relaxed);
}
pub fn synth_half() -> bool {
    SYNTH_HALF.load(Ordering::Relaxed)
}
pub fn set_synth_half(on: bool) {
    SYNTH_HALF.store(on, Ordering::Relaxed);
}
pub fn current_bpm() -> f32 {
    f32::from_bits(CURRENT_BPM_BITS.load(Ordering::Relaxed))
}
pub fn set_current_bpm(bpm: f32) {
    CURRENT_BPM_BITS.store(bpm.clamp(20.0, 300.0).to_bits(), Ordering::Relaxed);
}
pub fn current_preset_index() -> usize {
    CURRENT_PRESET_IDX.load(Ordering::Relaxed)
}
/// Called by the audio task once per monitor window, just before its
/// accumulator reset — same numbers the `mon:` line prints.
pub fn set_render_stats(avg_us: u32, worst_us: u32, lates: u32, cap: u32) {
    RENDER_AVG_US.store(avg_us, Ordering::Relaxed);
    RENDER_WORST_US.store(worst_us, Ordering::Relaxed);
    RENDER_LATES.store(lates, Ordering::Relaxed);
    RENDER_CAP.store(cap, Ordering::Relaxed);
}
/// (avg_us, worst_us, lates, cap)
pub fn render_stats() -> (u32, u32, u32, u32) {
    (
        RENDER_AVG_US.load(Ordering::Relaxed),
        RENDER_WORST_US.load(Ordering::Relaxed),
        RENDER_LATES.load(Ordering::Relaxed),
        RENDER_CAP.load(Ordering::Relaxed),
    )
}
pub fn set_current_preset_index(idx: usize) {
    CURRENT_PRESET_IDX.store(idx, Ordering::Relaxed);
}
/// Blocks rendered so far — published every iteration; if it stops moving
/// the audio task is parked somewhere.
pub fn render_blocks() -> u32 {
    RENDER_BLOCKS.load(Ordering::Relaxed)
}
pub fn set_render_blocks(n: u32) {
    RENDER_BLOCKS.store(n, Ordering::Relaxed);
}
/// Marks the loop section the audio task is currently in (app-defined codes);
/// combined with `render_blocks` this identifies the blocking call.
pub fn loop_stage() -> u32 {
    LOOP_STAGE.load(Ordering::Relaxed)
}
pub fn set_loop_stage(n: u32) {
    LOOP_STAGE.store(n, Ordering::Relaxed);
}

/// Failed I2S writes — surfaced in /stats so DMA faults are visible
/// without a serial console.
pub fn note_tx_err() {
    TX_ERRORS.fetch_add(1, Ordering::Relaxed);
}
pub fn tx_errors() -> u32 {
    TX_ERRORS.load(Ordering::Relaxed)
}

/// App command-queue drops — a user's edit silently vanishing is a bug
/// worth seeing in /stats.
pub fn note_cmd_drop() {
    CMD_DROPS.fetch_add(1, Ordering::Relaxed);
}
pub fn cmd_drops() -> u32 {
    CMD_DROPS.load(Ordering::Relaxed)
}
pub fn web_ready() -> bool {
    WEB_READY.load(Ordering::Relaxed)
}
pub fn set_web_ready(ready: bool) {
    WEB_READY.store(ready, Ordering::Relaxed);
}
/// `open_err<<16 | call_err<<8 | commit_err` from the last NVS save/load.
pub fn nvs_save_err() -> u32 {
    NVS_SAVE_ERR.load(Ordering::Relaxed)
}
pub fn nvs_load_err() -> u32 {
    NVS_LOAD_ERR.load(Ordering::Relaxed)
}
pub fn set_nvs_err(save: bool, packed: u32) {
    (if save { &NVS_SAVE_ERR } else { &NVS_LOAD_ERR }).store(packed, Ordering::Relaxed);
}
