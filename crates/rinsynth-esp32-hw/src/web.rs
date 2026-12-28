//! Wi-Fi SoftAP + STA (Mixed mode) + Captive Portal DNS + HTTP/WS server on Core 0.
//!
//! - Always brings up open SoftAP `rinsynth-esp32` (`192.168.71.1`).
//! - Runs a UDP port 53 DNS responder + HTTP 302 captive-portal handler so
//!   phones/tablets pop open the synth UI automatically and keep the Wi-Fi
//!   route pinned instead of falling back to mobile data.
//! - Optionally connects as a Wi-Fi Station (AP+STA `Mixed` mode) when an
//!   SSID/password is configured via the Web UI (persisted in NVS `"wifi"`).
//! - Streams real-time synth parameters, 4 oscillators, 8-slot ModMatrix,
//!   and preset changes over `/ws` (with `/cmd` HTTP fallback).

use std::ffi::{CStr, CString};
use std::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use esp_idf_hal::modem::Modem;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::handle::RawHandle;
use esp_idf_svc::log::{EspIdfLogFilter, EspIdfLogger};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, ClientConfiguration, Configuration as WifiConfig,
    EspWifi,
};
use esp_idf_sys::*;
use log::info;
use rinsynth_model::event::SynthEvent;
use std::collections::VecDeque;
use std::net::UdpSocket;
use std::sync::{Mutex, OnceLock};

use crate::midi_map_store;
use rinsynth_fw::{control, midi_map};
use rinsynth_fw::usb_role::UsbRole;

const AP_IP: [u8; 4] = [192, 168, 71, 1];
/// Raw httpd handle stored as usize so a background thread can queue WS work.
static HTTPD_HANDLE: AtomicUsize = AtomicUsize::new(0);
/// Must match `max_open_sockets` in the httpd config below.
const MAX_HTTPD_SESSIONS: usize = 12;
/// Preset catalog JSON — Mutex (not OnceLock) so an app can rebuild the
/// catalog at runtime, e.g. after a `.syx` upload appends voices.
static PRESETS_LIST_JSON: Mutex<String> = Mutex::new(String::new());
static PRESET_DETAILS_JSON: Mutex<Vec<String>> = Mutex::new(Vec::new());
static WIFI: Mutex<Option<EspWifi<'static>>> = Mutex::new(None);
static SAVED_SSID: Mutex<String> = Mutex::new(String::new());
static APP: OnceLock<&'static WebApp> = OnceLock::new();

/// Everything the shared web stack needs from a firmware: its HTML page,
/// SoftAP name, and a handler for app-specific `k=`/`v=` query commands.
/// Register once at boot via `init_app` before `start`.
pub struct WebApp {
    /// SoftAP SSID (e.g. "rinsynth-esp32").
    pub ap_ssid: &'static str,
    /// mDNS hostname → `<name>.local` (e.g. "rindrum" → rindrum.local).
    /// Per-device so several RustInSynth boxes can sit on one LAN; a
    /// `<name>-<mac>` delegate alias is also registered as a guaranteed-
    /// unique fallback. `None` → "rustinsynth" (legacy single-device).
    pub hostname: Option<&'static str>,
    /// HTML page served at `GET /`.
    pub index_html: &'static str,
    /// Handles one `;`-separated query segment the shared stack doesn't own
    /// (app param keys like "o1w", "mslot"). Return true if consumed.
    pub handle_cmd: fn(&str) -> bool,
    /// Optional `POST /syx` body handler. Receives the full URI (query may
    /// carry app flags, e.g. `?cat=`) and the whole request body (≤64 KB),
    /// returns (HTTP status, JSON body) — e.g. a DX7 sysex bulk-dump
    /// parser. `None` → POST /syx answers 404.
    pub syx_handler: Option<fn(&str, &[u8]) -> (u16, String)>,
    /// Optional `POST /sample` body handler for drum/sampler firmwares.
    /// Receives the full URI (query carries e.g. `?part=5`) + the body
    /// (≤256 KB — raw PCM shots, not a general sampler). `None` → 404.
    pub sample_handler: Option<fn(&str, &[u8]) -> (u16, String)>,
    /// Optional `GET /grid` handler returning the app's step-grid JSON
    /// (sequencer state mirror for the drum firmware's web editor).
    /// `None` → 404.
    pub grid_handler: Option<fn() -> String>,
    /// Optional `GET /dpreset` handler — named-snapshot presets. Receives the
    /// full URI (query carries `op=save|load|del&n=name`, or bare for list)
    /// and returns a JSON string. `None` → 404.
    pub preset_handler: Option<fn(&str) -> String>,
    /// Optional per-device SVG served at `GET /logo.svg`. `None` falls back
    /// to the shared `RUST IN SYNTH` logo in `assets/logo.svg`.
    pub logo_svg: Option<&'static [u8]>,
    /// USB-MIDI product/interface string when the OTG port runs in Device
    /// role ("RUST IN DRUM" shows as the port name in a DAW).
    /// `None` → "RUST IN SYNTH".
    pub usb_name: Option<&'static str>,
}

pub fn init_app(app: &'static WebApp) {
    let _ = APP.set(app);
}

/// The registered app descriptor — also read by `usb_device_midi` for the
/// per-device USB product name.
pub fn app() -> Option<&'static WebApp> {
    APP.get().copied()
}

/// Extract one `name=value` pair from a raw query segment — helper for
/// `WebApp::handle_cmd` implementations.
pub fn query_param<'a>(seg: &'a str, name: &str) -> Option<&'a str> {
    seg.split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// `parse::<f32>` accepts "NaN"/"inf"/"-inf" — non-finite values would
/// poison DSP params (clamps pass NaN through) and then get persisted
/// into kit/patch blobs, surviving reboots. All `v=` values must be finite.
pub fn query_param_f32(seg: &str, name: &str) -> Option<f32> {
    query_param(seg, name)?
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
}

// ---------------------------------------------------------------------------
// Remote log tail — headless boxes have no UART viewer, so the last few log
// records are kept in a ring and served at GET /log.
// ---------------------------------------------------------------------------

const LOG_TAIL_CAP: usize = 64;
static LOG_TAIL: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static TEE_LOGGER: TeeLogger = TeeLogger {
    inner: EspIdfLogger::new(EspIdfLogFilter::new()),
};

struct TeeLogger {
    inner: EspIdfLogger<EspIdfLogFilter>,
}

impl log::Log for TeeLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // ~120 B/line cap — a long format can't outgrow the small ring.
        let line = format!(
            "({}) {}: {:.160}",
            unsafe { esp_idf_sys::esp_log_timestamp() },
            record.target(),
            record.args()
        );
        let mut tail = LOG_TAIL.lock().unwrap_or_else(|e| e.into_inner());
        if tail.len() >= LOG_TAIL_CAP {
            tail.pop_front();
        }
        tail.push_back(line);
        drop(tail);
        self.inner.log(record);
    }

    fn flush(&self) {}
}

/// Install the tee logger — drop-in for `EspLogger::initialize_default()`;
/// every record still reaches UART and is now also mirrored into the ring.
pub fn init_log() {
    log::set_logger(&TEE_LOGGER).expect("init_log");
    log::set_max_level(log::LevelFilter::Info);
}

/// Newest-last tail of recent log records, oldest dropped past the cap.
pub fn log_tail() -> String {
    LOG_TAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Wi-Fi radio on/off state for the rotary double-click RF-EMI A/B test.
/// Independent of the WS `wstop` bounce — this one STAYS off until the
/// user toggles it back (no timer), so the ~10 Hz beacon clicks are easy
/// to compare. Stopping the radio kills the web UI until re-enabled.
static WIFI_RADIO_ON: AtomicBool = AtomicBool::new(true);

pub fn wifi_radio_on() -> bool {
    WIFI_RADIO_ON.load(Ordering::Relaxed)
}

/// Toggle the Wi-Fi radio. Returns the new state. The actual
/// `esp_wifi_stop/start` runs on a helper thread so the caller (UI task)
/// doesn't stall the OLED on the driver's internal waits.
pub fn toggle_wifi_radio() -> bool {
    let on = !wifi_radio_on();
    WIFI_RADIO_ON.store(on, Ordering::Relaxed);
    let _ = std::thread::Builder::new()
        .stack_size(3072)
        .spawn(move || unsafe {
            if on {
                esp_wifi_start();
                esp_wifi_connect();
            } else {
                esp_wifi_stop();
            }
        });
    on
}

/// Parse one or more `;`-separated query commands (Web UI batches slider
/// updates into a single WS frame to keep message rate bounded).
fn handle_query(q: &str) {
    for seg in q.split(';') {
        if !seg.is_empty() {
            handle_query_one(seg);
        }
    }
}

fn handle_query_one(q: &str) {
    // Shared keys: USB role, note injection for the web keyboard, and the
    // RF/power diagnostics below. Everything else is app-owned and routed
    // through WebApp::handle_cmd with the raw segment.
    let mut key = "";
    let mut val = "";
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "k" => key = v,
                "v" => val = v,
                _ => {}
            }
        }
    }
    if key == "usb" {
        // USB OTG role: `host`/`device` — persists to NVS and reboots.
        if let Some(role) = UsbRole::parse(val) {
            crate::usb_role_store::request(role);
        }
        return;
    }
    if key == "mslot" || key.is_empty() {
        let _ = app().map(|a| (a.handle_cmd)(q));
        return;
    }
    // Non-numeric or absent `v`: not a shared key shape — hand it to the
    // app's handler instead of dropping it (e.g. `k=fx&s=0&n=reverb`,
    // `k=save` carry no float payload at all).
    let Ok(v) = val.parse::<f32>() else {
        let _ = app().map(|a| (a.handle_cmd)(q));
        return;
    };
    match key {
        "on" => control::push_event(SynthEvent::note_on_midi(v as u8, 108)),
        "off" => control::push_event(SynthEvent::note_off(v as u8)),
        "wstop" => {
            // RF-interference diagnostic: bounce the radio for N seconds —
            // if the periodic click in the audio path vanishes while the
            // radio is down, it's TX-burst coupling, not a DSP artifact.
            // The radio restarts automatically; the UI may need a refresh.
            let secs = v.clamp(1.0, 60.0);
            let _ = std::thread::Builder::new()
                .stack_size(4096)
                .spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    unsafe {
                        esp_wifi_stop();
                        std::thread::sleep(std::time::Duration::from_secs_f32(secs));
                        esp_wifi_start();
                        esp_wifi_connect();
                    }
                });
        }
        "wpow" => {
            // TX power in quarter-dBm units (8 = 2 dBm .. 80 = 20 dBm).
            unsafe {
                esp_wifi_set_max_tx_power(v.clamp(4.0, 80.0) as i8);
            }
        }
        "dl" => {
            // Software download-mode entry: RTC_CNTL_FORCE_DOWNLOAD_BOOT
            // makes the NEXT reset boot into the UART downloader regardless
            // of GPIO0 — the BOOT button never needs touching. The flag is
            // cleared by the ROM after one download boot, so the following
            // reset boots the app normally again. Small delay lets this
            // HTTP response flush first.
            let _ = std::thread::Builder::new()
                .stack_size(2048)
                .spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    unsafe {
                        let reg = RTC_CNTL_OPTION1_REG as *mut u32;
                        let cur = core::ptr::read_volatile(reg);
                        core::ptr::write_volatile(
                            reg,
                            cur | (RTC_CNTL_FORCE_DOWNLOAD_BOOT_V
                                << RTC_CNTL_FORCE_DOWNLOAD_BOOT_S),
                        );
                        esp_restart();
                    }
                });
        }
        _ => {
            let _ = app().map(|a| (a.handle_cmd)(q));
        }
    }
}

// ---------------------------------------------------------------------------
// NVS Wi-Fi credentials load/save + AP+STA Mixed mode configuration
// ---------------------------------------------------------------------------

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = core::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

unsafe fn nvs_load_wifi() -> (String, String) {
    let mut h: nvs_handle_t = 0;
    if nvs_open(c"wifi".as_ptr(), nvs_open_mode_t_NVS_READWRITE, &mut h) != ESP_OK {
        return (String::new(), String::new());
    }
    let mut ssid_buf = [0u8; 33];
    let mut pass_buf = [0u8; 65];
    let mut slen = ssid_buf.len();
    let mut plen = pass_buf.len();
    let ssid = if nvs_get_str(h, c"ssid".as_ptr(), ssid_buf.as_mut_ptr() as *mut _, &mut slen) == ESP_OK {
        CStr::from_ptr(ssid_buf.as_ptr() as *const _).to_string_lossy().into_owned()
    } else {
        String::new()
    };
    let pass = if nvs_get_str(h, c"pass".as_ptr(), pass_buf.as_mut_ptr() as *mut _, &mut plen) == ESP_OK {
        CStr::from_ptr(pass_buf.as_ptr() as *const _).to_string_lossy().into_owned()
    } else {
        String::new()
    };
    nvs_close(h);
    (ssid, pass)
}

unsafe fn nvs_save_wifi(ssid: &str, pass: &str) {
    let mut h: nvs_handle_t = 0;
    if nvs_open(c"wifi".as_ptr(), nvs_open_mode_t_NVS_READWRITE, &mut h) != ESP_OK {
        return;
    }
    if let Ok(cs) = CString::new(ssid) {
        let _ = nvs_set_str(h, c"ssid".as_ptr(), cs.as_ptr());
    }
    if let Ok(cp) = CString::new(pass) {
        let _ = nvs_set_str(h, c"pass".as_ptr(), cp.as_ptr());
    }
    let _ = nvs_commit(h);
    nvs_close(h);
}

fn ap_config() -> AccessPointConfiguration {
    AccessPointConfiguration {
        ssid: app().map(|a| a.ap_ssid).unwrap_or("rinsynth").try_into().unwrap(),
        channel: 1,
        auth_method: AuthMethod::None,
        max_connections: 4,
        ..Default::default()
    }
}

fn configure_wifi_sta(ssid: &str, pass: &str) {
    if let Ok(mut guard) = SAVED_SSID.lock() {
        *guard = ssid.to_string();
    }
    let Ok(mut guard) = WIFI.lock() else { return };
    let Some(wifi) = guard.as_mut() else { return };
    if ssid.is_empty() {
        let _ = wifi.set_configuration(&WifiConfig::AccessPoint(ap_config()));
        let _ = wifi.start();
    } else {
        let Ok(ssid_hs) = ssid.try_into() else { return };
        let Ok(pass_hs) = pass.try_into() else { return };
        let auth = if pass.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        };
        let sta_cfg = ClientConfiguration {
            ssid: ssid_hs,
            password: pass_hs,
            auth_method: auth,
            ..Default::default()
        };
        if wifi
            .set_configuration(&WifiConfig::Mixed(sta_cfg, ap_config()))
            .is_ok()
        {
            let _ = wifi.start();
            let _ = wifi.connect();
            info!("web: connecting STA to '{}' (AP '{}' remains active)", ssid, app().map(|a| a.ap_ssid).unwrap_or("?"));
        }
    }
    unsafe {
        esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE);
    }
}

/// Retry the STA association forever: `configure_wifi_sta` issues a single
/// `esp_wifi_connect`, and a missed association leaves the board AP-only
/// until reboot — observed on roughly half of cold boots.
fn start_sta_watchdog() {
    let _ = std::thread::Builder::new()
        .name("sta-wdg".into())
        .stack_size(3072)
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(20));
            loop {
                let want_sta = SAVED_SSID.lock().map(|s| !s.is_empty()).unwrap_or(false);
                if want_sta {
                    let has_ip = WIFI
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref()?.sta_netif().get_ip_info().ok())
                        .map(|info| info.ip.to_string() != "0.0.0.0")
                        .unwrap_or(false);
                    if !has_ip {
                        info!("web: STA has no IP — retrying association");
                        unsafe {
                            esp_wifi_disconnect();
                            esp_wifi_connect();
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(20));
            }
        });
}

fn wifi_status_json() -> String {
    let ssid = SAVED_SSID.lock().map(|s| s.clone()).unwrap_or_default();
    let sta_ip = WIFI
        .lock()
        .ok()
        .and_then(|g| g.as_ref()?.sta_netif().get_ip_info().ok())
        .map(|info| info.ip.to_string())
        .unwrap_or_else(|| "0.0.0.0".to_string());
    format!(
        "{{\"ap\":\"192.168.71.1\",\"ssid\":\"{}\",\"ip\":\"{}\",\"usb\":\"{}\"}}",
        ssid,
        sta_ip,
        crate::usb_role_store::active().key(),
    )
}

// ---------------------------------------------------------------------------
// Captive Portal UDP Port 53 DNS Responder (resolves all A queries -> 192.168.71.1)
// ---------------------------------------------------------------------------

fn start_captive_dns() {
    let _ = std::thread::Builder::new()
        .name("captive_dns".into())
        .stack_size(4096)
        .spawn(|| {
            // AP netif only — on 0.0.0.0 this also answers unicast DNS on
            // the home LAN and replies with the unreachable AP address.
            let bind = std::net::SocketAddr::from((AP_IP, 53));
            let Ok(sock) = UdpSocket::bind(bind) else {
                log::warn!("web: could not bind UDP :53 for captive DNS");
                return;
            };
            let mut buf = [0u8; 512];
            loop {
                let Ok((len, src)) = sock.recv_from(&mut buf) else {
                    continue;
                };
                // Minimum DNS header (12 bytes) + question (5 bytes)
                if len < 17 || (buf[2] & 0x80) != 0 {
                    continue;
                }
                // Find end of first QNAME + QTYPE(2) + QCLASS(2)
                let mut pos = 12;
                while pos < len && buf[pos] != 0 {
                    let l = buf[pos] as usize;
                    if (l & 0xC0) == 0xC0 {
                        pos += 1;
                        break;
                    }
                    pos += 1 + l;
                }
                let q_end = pos + 5;
                if q_end > len || q_end + 16 > buf.len() {
                    continue;
                }
                // Build DNS response in place
                buf[2] = 0x81; // QR=1, RD=1
                buf[3] = 0x80; // RA=1, RCODE=0
                buf[4] = 0x00;
                buf[5] = 0x01; // QDCOUNT = 1
                buf[6] = 0x00;
                buf[7] = 0x01; // ANCOUNT = 1
                buf[8] = 0x00;
                buf[9] = 0x00; // NSCOUNT = 0
                buf[10] = 0x00;
                buf[11] = 0x00; // ARCOUNT = 0
                let ans: [u8; 16] = [
                    0xC0, 0x0C, // Name pointer to offset 12
                    0x00, 0x01, // Type A
                    0x00, 0x01, // Class IN
                    0x00, 0x00, 0x00, 0x3C, // TTL 60s
                    0x00, 0x04, // RDLENGTH 4
                    AP_IP[0], AP_IP[1], AP_IP[2], AP_IP[3],
                ];
                buf[q_end..q_end + 16].copy_from_slice(&ans);
                let _ = sock.send_to(&buf[..q_end + 16], src);
            }
        });
}

// ---------------------------------------------------------------------------
// Raw ESP-IDF HTTP + WebSocket handlers
// ---------------------------------------------------------------------------

unsafe extern "C" fn index_get(req: *mut httpd_req_t) -> esp_err_t {
    httpd_resp_set_type(req, c"text/html; charset=utf-8".as_ptr());
    {
        let page = app().map(|a| a.index_html).unwrap_or("");
        httpd_resp_send(req, page.as_ptr() as *const _, page.len() as isize)
    }
}

unsafe extern "C" fn captive_404(req: *mut httpd_req_t, _err: httpd_err_code_t) -> esp_err_t {
    httpd_resp_set_status(req, c"302 Found".as_ptr());
    httpd_resp_set_hdr(req, c"Location".as_ptr(), c"http://192.168.71.1/".as_ptr());
    httpd_resp_send(req, c"Redirecting to RustInSynth".as_ptr(), 26)
}

unsafe extern "C" fn presets_get(req: *mut httpd_req_t) -> esp_err_t {
    let body = PRESETS_LIST_JSON
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "[]".to_string());
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

unsafe extern "C" fn preset_get(req: *mut httpd_req_t) -> esp_err_t {
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    let idx = uri
        .split_once("i=")
        .and_then(|(_, s)| s.split('&').next())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    control::set_program_change(idx as u8);
    let body = PRESET_DETAILS_JSON
        .lock()
        .ok()
        .and_then(|g| g.get(idx).cloned())
        .unwrap_or_else(|| "{}".to_string());
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

/// `GET /patch` — the currently selected preset's detail JSON without the
/// `/preset?i=` program-change side effect. Lets a browser mirror edits made
/// from the physical UI or another client.
unsafe extern "C" fn patch_get(req: *mut httpd_req_t) -> esp_err_t {
    let idx = control::current_preset_index();
    let body = if idx == usize::MAX {
        "{}".to_string()
    } else {
        PRESET_DETAILS_JSON
            .lock()
            .ok()
            .and_then(|g| g.get(idx).cloned())
            .unwrap_or_else(|| "{}".to_string())
    };
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

unsafe extern "C" fn wifi_get(req: *mut httpd_req_t) -> esp_err_t {
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    if let Some((_, q)) = uri.split_once('?') {
        let mut ssid = None;
        let mut pass = String::new();
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "ssid" => ssid = Some(url_decode(v)),
                    "pass" => pass = url_decode(v),
                    _ => {}
                }
            }
        }
        if let Some(s) = ssid {
            nvs_save_wifi(&s, &pass);
            configure_wifi_sta(&s, &pass);
        }
    }
    let body = wifi_status_json();
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

unsafe extern "C" fn cmd_get(req: *mut httpd_req_t) -> esp_err_t {
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    if let Some((_, q)) = uri.split_once('?') {
        handle_query(q);
    }
    httpd_resp_send(req, c"ok".as_ptr(), 2)
}

/// POST /ota — stream a `.bin` app image into the next OTA slot. Audio is
/// muted for the whole transfer (`ota::is_active`); a complete, SHA-valid
/// image leaves the device `reboot-pending`, a failed one just unmutes.
/// Runs in the httpd task: the XIP erase stalls it creates can only pause
/// the transfer itself, never starve it.
unsafe extern "C" fn ota_post(req: *mut httpd_req_t) -> esp_err_t {
    let expected = (*req).content_len;
    let started = {
        let _flash = midi_map_store::flash_guard();
        crate::ota::begin(expected)
    };
    if started.is_err() {
        httpd_resp_send_err(
            req,
            httpd_err_code_t_HTTPD_400_BAD_REQUEST,
            c"ota busy".as_ptr(),
        );
        return ESP_FAIL;
    }
    let mut buf = [0u8; 4096];
    loop {
        let n = httpd_req_recv(req, buf.as_mut_ptr().cast(), buf.len());
        if n == HTTPD_SOCK_ERR_TIMEOUT as i32 {
            continue; // slow client — keep reading
        }
        if n <= 0 {
            break; // 0 = body complete, <0 = socket error → write side fails below
        }
        if crate::ota::write(&buf[..n as usize]).is_err() {
            httpd_resp_send_err(
                req,
                httpd_err_code_t_HTTPD_400_BAD_REQUEST,
                c"ota write failed".as_ptr(),
            );
            return ESP_FAIL;
        }
    }
    match crate::ota::finish() {
        Ok(_) => httpd_resp_send(req, c"ok".as_ptr(), 2),
        Err(_) => {
            httpd_resp_send_err(
                req,
                httpd_err_code_t_HTTPD_400_BAD_REQUEST,
                c"image rejected".as_ptr(),
            );
            ESP_FAIL
        }
    }
}

unsafe extern "C" fn ota_status_get(req: *mut httpd_req_t) -> esp_err_t {
    let body = crate::ota::status_json();
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

/// GET /log — newest-last tail of the log ring; headless UART substitute.
unsafe extern "C" fn logtail_get(req: *mut httpd_req_t) -> esp_err_t {
    let body = log_tail();
    httpd_resp_set_type(req, c"text/plain".as_ptr());
    httpd_resp_send(req, body.as_ptr().cast(), body.len() as isize)
}

/// GET /stats — render telemetry for targets with no serial console.
/// Zeros until the audio task's first monitor window publishes.
unsafe extern "C" fn stats_get(req: *mut httpd_req_t) -> esp_err_t {
    let (avg, worst, lates, cap) = control::render_stats();
    let rst = esp_idf_sys::esp_reset_reason() as i32;
    let rst_s = match rst as u32 {
        esp_idf_sys::esp_reset_reason_t_ESP_RST_POWERON => "POWERON",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_EXT => "EXT",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_SW => "SW",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_PANIC => "PANIC",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_INT_WDT => "INT_WDT",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_TASK_WDT => "TASK_WDT",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_WDT => "WDT",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_DEEPSLEEP => "DEEPSLEEP",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_BROWNOUT => "BROWNOUT",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_SDIO => "SDIO",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_USB => "USB",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_JTAG => "JTAG",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_EFUSE => "EFUSE",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_PWR_GLITCH => "PWR_GLITCH",
        esp_idf_sys::esp_reset_reason_t_ESP_RST_CPU_LOCKUP => "CPU_LOCKUP",
        _ => "UNKNOWN",
    };
    let pr = control::current_preset_index();
    // The NVS enumeration + SPIFFS walk below cost hundreds of flash-bus
    // transactions each — heavy enough that a 2 s /stats poll audibly
    // stalled the FM render (regression). They're opt-in via /stats?deep.
    let deep = core::ffi::CStr::from_ptr((*req).uri.as_ptr())
        .to_str()
        .unwrap_or("")
        .contains("deep");
    let mut nvs = esp_idf_sys::nvs_stats_t::default();
    let nvs_rc = if deep {
        esp_idf_sys::nvs_get_stats(core::ptr::null(), &mut nvs)
    } else {
        0
    };
    // Enumerate every NVS entry as "ns.key:type" — drum blobs keep turning
    // up missing/old after reboots while other namespaces persist.
    let mut keys = String::new();
    if deep {
        let mut it: esp_idf_sys::nvs_iterator_t = core::ptr::null_mut();
        let mut res = esp_idf_sys::nvs_entry_find(
            c"nvs".as_ptr(),
            core::ptr::null(),
            esp_idf_sys::nvs_type_t_NVS_TYPE_ANY,
            &mut it,
        );
        while res == esp_idf_sys::ESP_OK && !it.is_null() {
            let mut info = esp_idf_sys::nvs_entry_info_t::default();
            esp_idf_sys::nvs_entry_info(it, &mut info);
            let ns = core::ffi::CStr::from_ptr(info.namespace_name.as_ptr()).to_string_lossy();
            let k = core::ffi::CStr::from_ptr(info.key.as_ptr()).to_string_lossy();
            if !keys.is_empty() {
                keys.push(',');
            }
            keys.push_str(&format!("{ns}.{k}:{}", info.type_));
            res = esp_idf_sys::nvs_entry_next(&mut it);
        }
        if !it.is_null() {
            esp_idf_sys::nvs_release_iterator(it);
        }
    }
    // SPIFFS contents — file persistence is where drum kit/pats/samples live.
    // A 32-byte hex head of each .bin distinguishes "file absent" from
    // "file holds old/default content" without a console.
    let mut files = String::new();
    if deep {
        if let Ok(rd) = std::fs::read_dir("/spiffs") {
            for ent in rd.flatten() {
                let n = ent.file_name().to_string_lossy().to_string();
                let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                if !files.is_empty() {
                    files.push(',');
                }
                files.push_str(&format!("{n}:{sz}"));
                if n.ends_with(".bin") {
                    if let Ok(mut f) = std::fs::File::open(ent.path()) {
                        use std::io::{Read, Seek, SeekFrom};
                        let mut head = [0u8; 96];
                        if let Ok(nrd) = f.read(&mut head) {
                            files.push_str("|");
                            for b in &head[..nrd] {
                                files.push_str(&format!("{b:02x}"));
                            }
                        }
                        if sz > 96 {
                            let mut tail = [0u8; 16];
                            if f.seek(SeekFrom::End(-16)).is_ok() && f.read(&mut tail).is_ok() {
                                files.push_str("~");
                                for b in &tail {
                                    files.push_str(&format!("{b:02x}"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let body = format!(
        "{{\"avg\":{},\"worst\":{},\"lates\":{},\"voices\":{},\"cap\":{},\"block\":{},\"up\":{},\"rst\":{},\"rst_s\":\"{}\",\"pr\":{},\"blk\":{},\"stg\":{},\"iram\":{},\"psram\":{},\"xerr\":{},\"mdrp\":{},\"cdrp\":{},\"rtdr\":{},\"nvs\":[{},{},{},{},{},{}],\"nvsse\":{},\"nvsle\":{},\"keys\":\"{}\",\"fs\":\"{}\"}}",
        avg,
        worst,
        lates,
        control::active_voices(),
        cap,
        rinsynth_fw::audio::BLOCK_US,
        esp_idf_sys::esp_timer_get_time() / 1_000_000,
        rst,
        rst_s,
        if pr == usize::MAX { -1i64 } else { pr as i64 },
        control::render_blocks(),
        control::loop_stage(),
        esp_idf_sys::esp_get_free_internal_heap_size(),
        esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM),
        control::tx_errors(),
        control::dropped_events(),
        control::cmd_drops(),
        control::dropped_rt_bytes(),
        nvs_rc,
        nvs.used_entries,
        nvs.free_entries,
        nvs.available_entries,
        nvs.total_entries,
        nvs.namespace_count,
        control::nvs_save_err(),
        control::nvs_load_err(),
        keys,
        files
    );
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

unsafe extern "C" fn ota_reboot_post(req: *mut httpd_req_t) -> esp_err_t {
    if crate::ota::state() != crate::ota::State::RebootPending {
        httpd_resp_send_err(
            req,
            httpd_err_code_t_HTTPD_400_BAD_REQUEST,
            c"no pending update".as_ptr(),
        );
        return ESP_FAIL;
    }
    let r = httpd_resp_send(req, c"rebooting".as_ptr(), 9);
    crate::ota::reboot_later(600);
    r
}

/// Runs in the httpd task context (via `httpd_queue_work`): send a
/// server-initiated WS PING to `arg` (fd as pointer). A failed send means the
/// session is wedged — trigger an async close to free the slot. The client's
/// protocol-level PONG also refreshes the session's LRU counter so an active
/// WS is never the eviction victim.
unsafe extern "C" fn ws_ping_work(arg: *mut core::ffi::c_void) {
    let hd = HTTPD_HANDLE.load(Ordering::Acquire) as httpd_handle_t;
    if hd.is_null() {
        return;
    }
    let fd = arg as i32;
    // The fd may have been closed/reused since enumeration — only ping if it
    // still belongs to a WS session, never inject frames into HTTP traffic.
    if httpd_ws_get_fd_info(hd, fd) != httpd_ws_client_info_t_HTTPD_WS_CLIENT_WEBSOCKET {
        return;
    }
    let mut f: httpd_ws_frame_t = core::mem::zeroed();
    f.final_ = true;
    f.type_ = httpd_ws_type_t_HTTPD_WS_TYPE_PING;
    if httpd_ws_send_frame_async(hd, fd, &mut f) != ESP_OK {
        let _ = httpd_sess_trigger_close(hd, fd);
    }
}

/// Every 10 s enumerate httpd sessions and queue a WS PING for each live
/// WebSocket client. Combined with TCP keep-alive this bounds stale-session
/// lifetime (sleeping phones, dropped AP associations) to ~10-25 s, which is
/// what kept all server sockets occupied and froze the UI after a while.
fn start_ws_watchdog() {
    let _ = std::thread::Builder::new()
        .name("ws_ping".into())
        .stack_size(3072)
        .spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            let hd = HTTPD_HANDLE.load(Ordering::Acquire) as httpd_handle_t;
            if hd.is_null() {
                continue;
            }
            unsafe {
                let mut fds = [0i32; MAX_HTTPD_SESSIONS];
                let mut n = fds.len();
                if httpd_get_client_list(hd, &mut n, fds.as_mut_ptr()) != ESP_OK {
                    continue;
                }
                // DIAG: watch internal SRAM — lwIP pbufs live there; a leak
                // starves multi-buffer (large-frame) TX allocs first.
                log::info!(
                    "mon: heap int={} total={} | httpd sessions={}",
                    heap_caps_get_free_size(MALLOC_CAP_INTERNAL),
                    esp_get_free_heap_size(),
                    n
                );
                for &fd in &fds[..n] {
                    if httpd_ws_get_fd_info(hd, fd)
                        == httpd_ws_client_info_t_HTTPD_WS_CLIENT_WEBSOCKET
                    {
                        let _ = httpd_queue_work(
                            hd,
                            Some(ws_ping_work),
                            fd as *mut core::ffi::c_void,
                        );
                    }
                }
            }
        });
}

unsafe extern "C" fn ws_text_work(arg: *mut core::ffi::c_void) {
    let mut job = Box::from_raw(arg.cast::<(i32, Vec<u8>)>());
    let (fd, payload) = &mut *job;
    let hd = HTTPD_HANDLE.load(Ordering::Acquire) as httpd_handle_t;
    if hd.is_null()
        || httpd_ws_get_fd_info(hd, *fd) != httpd_ws_client_info_t_HTTPD_WS_CLIENT_WEBSOCKET
    {
        return;
    }
    let mut frame: httpd_ws_frame_t = core::mem::zeroed();
    frame.final_ = true;
    frame.type_ = httpd_ws_type_t_HTTPD_WS_TYPE_TEXT;
    frame.payload = payload.as_mut_ptr();
    frame.len = payload.len();
    let _ = httpd_ws_send_frame_async(hd, *fd, &mut frame);
}

fn broadcast_midi_text(text: &str) {
    let hd = HTTPD_HANDLE.load(Ordering::Acquire) as httpd_handle_t;
    if hd.is_null() {
        return;
    }
    let mut fds = [0i32; MAX_HTTPD_SESSIONS];
    let mut n = fds.len();
    unsafe {
        if httpd_get_client_list(hd, &mut n, fds.as_mut_ptr()) != ESP_OK {
            return;
        }
        for &fd in &fds[..n.min(fds.len())] {
            if httpd_ws_get_fd_info(hd, fd) != httpd_ws_client_info_t_HTTPD_WS_CLIENT_WEBSOCKET {
                continue;
            }
            let job = Box::into_raw(Box::new((fd, text.as_bytes().to_vec())));
            if httpd_queue_work(hd, Some(ws_text_work), job.cast()) != ESP_OK {
                drop(Box::from_raw(job));
            }
        }
    }
}

fn start_ws_midi_pusher() {
    if let Err(e) = midi_map_store::spawn_core0(c"ws_midi", 4096, || {
        let Some(mut receiver) = midi_map::feedback_receiver() else { return };
        loop {
            std::thread::sleep(std::time::Duration::from_millis(35));
            if let Some((src, value)) = midi_map::take_learn() {
                broadcast_midi_text(&format!(
                    "ml:{{\"k\":{},\"c\":{},\"n\":{},\"v\":{value}}}",
                    src.kind as u8, src.channel, src.number
                ));
            }
            let mut values = [(0, 0.0); 32];
            let mut count = 0;
            for _ in 0..64 {
                let Some(item) = receiver.pop() else { break };
                if let Some((_, norm)) = values[..count].iter_mut().find(|x| x.0 == item.target) {
                    *norm = item.norm;
                } else if count < values.len() {
                    values[count] = (item.target, item.norm);
                    count += 1;
                }
            }
            if count != 0 {
                let mut text = String::from("mv:");
                for (i, (target, norm)) in values[..count].iter().enumerate() {
                    if i != 0 {
                        text.push(';');
                    }
                    let _ = write!(text, "{target}={norm:.3}");
                }
                broadcast_midi_text(&text);
            }
        }
    }) {
        log::warn!("web: could not start MIDI feedback thread: {e}");
    }
}

unsafe extern "C" fn ws_get(req: *mut httpd_req_t) -> esp_err_t {
    if (*req).method == http_method_HTTP_GET as i32 {
        return ESP_OK; // completes the WebSocket handshake
    }
    let mut pkt: httpd_ws_frame_t = core::mem::zeroed();

    // Fetch frame header + payload length
    let ret = httpd_ws_recv_frame(req, &mut pkt, 0);
    if ret != ESP_OK {
        return ret;
    }

    // Reject oversized frames by closing the session so unread bytes never
    // corrupt the stream. 1 KiB headroom fits a full batch of ~60 params.
    if pkt.len > 1023 {
        return ESP_FAIL;
    }

    let mut buf = [0u8; 1024];
    if pkt.len > 0 {
        pkt.payload = buf.as_mut_ptr();
        let ret = httpd_ws_recv_frame(req, &mut pkt, pkt.len);
        if ret != ESP_OK {
            return ret;
        }
    }

    match pkt.type_ {
        x if x == httpd_ws_type_t_HTTPD_WS_TYPE_CLOSE => {
            // Client closed the WebSocket — return ESP_FAIL so httpd frees the socket!
            return ESP_FAIL;
        }
        x if x == httpd_ws_type_t_HTTPD_WS_TYPE_PING => {
            pkt.type_ = httpd_ws_type_t_HTTPD_WS_TYPE_PONG;
            let _ = httpd_ws_send_frame(req, &mut pkt);
            return ESP_OK;
        }
        x if x == httpd_ws_type_t_HTTPD_WS_TYPE_TEXT => {
            if let Ok(msg) = core::str::from_utf8(&buf[..pkt.len]) {
                if msg == "ping" {
                    let pong = b"pong";
                    let mut out: httpd_ws_frame_t = core::mem::zeroed();
                    out.final_ = true;
                    out.type_ = httpd_ws_type_t_HTTPD_WS_TYPE_TEXT;
                    out.payload = pong.as_ptr() as *mut u8;
                    out.len = pong.len();
                    let _ = httpd_ws_send_frame(req, &mut out);
                } else if let Some(rest) = msg.strip_prefix("preset:") {
                    let idx = rest.trim().parse::<usize>().unwrap_or(0);
                    control::set_program_change(idx as u8);
                    if let Some(body) = PRESET_DETAILS_JSON
                        .lock()
                        .ok()
                        .and_then(|g| g.get(idx).cloned())
                    {
                        let mut out: httpd_ws_frame_t = core::mem::zeroed();
                        out.final_ = true;
                        out.type_ = httpd_ws_type_t_HTTPD_WS_TYPE_TEXT;
                        out.payload = body.as_ptr() as *mut u8;
                        out.len = body.len();
                        let _ = httpd_ws_send_frame(req, &mut out);
                    }
                } else {
                    handle_query(msg);
                }
            }
        }
        _ => {}
    }
    ESP_OK
}

/// Pre-built preset directory & per-preset UI JSON handed over by the app.
/// Re-callable: the FM firmware rebuilds the catalog when a `.syx` upload
/// appends voices to the bank.
pub fn init_presets_json(list_json: String, details: Vec<String>) {
    if let Ok(mut g) = PRESETS_LIST_JSON.lock() {
        *g = list_json;
    }
    if let Ok(mut g) = PRESET_DETAILS_JSON.lock() {
        *g = details;
    }
}

/// Overwrite one entry of the preset-detail catalog. The FM firmware's
/// audio task calls this after live param edits so `/patch` reflects the
/// engine's *current* voice (edited values) rather than the stored bank
/// version — re-selecting the preset republishes the bank detail anyway.
/// Out-of-range indices are ignored.
pub fn set_preset_detail(index: usize, json: String) {
    if let Ok(mut g) = PRESET_DETAILS_JSON.lock() {
        if let Some(slot) = g.get_mut(index) {
            *slot = json;
        }
    }
}

/// POST /syx and POST /sample — stream a small binary body into a heap Vec
/// and hand it to the app's handler, which returns (status, JSON body).
/// /syx caps at 64 KB (bulk dumps); /sample at 256 KB (percussive shots,
/// not a general sampler). Runs in the httpd task like `ota_post`.
const SYX_MAX_BYTES: usize = 64 * 1024;
const SAMPLE_MAX_BYTES: usize = 256 * 1024;

unsafe extern "C" fn bin_post(req: *mut httpd_req_t) -> esp_err_t {
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    let is_sample = uri.starts_with("/sample");
    let max = if is_sample { SAMPLE_MAX_BYTES } else { SYX_MAX_BYTES };
    let have = if is_sample {
        app().and_then(|a| a.sample_handler).is_some()
    } else {
        app().and_then(|a| a.syx_handler).is_some()
    };
    if !have {
        httpd_resp_send_err(req, httpd_err_code_t_HTTPD_404_NOT_FOUND, c"no handler".as_ptr());
        return ESP_FAIL;
    };
    if (*req).content_len > max {
        httpd_resp_send_err(req, httpd_err_code_t_HTTPD_400_BAD_REQUEST, c"body too large".as_ptr());
        return ESP_FAIL;
    }
    let mut body = Vec::with_capacity((*req).content_len.min(max));
    let mut buf = [0u8; 4096];
    loop {
        let n = httpd_req_recv(req, buf.as_mut_ptr().cast(), buf.len());
        if n == HTTPD_SOCK_ERR_TIMEOUT as i32 {
            continue; // slow client — keep reading
        }
        if n <= 0 {
            break; // 0 = body complete, <0 = socket error
        }
        body.extend_from_slice(&buf[..n as usize]);
        if body.len() > max {
            httpd_resp_send_err(req, httpd_err_code_t_HTTPD_400_BAD_REQUEST, c"body too large".as_ptr());
            return ESP_FAIL;
        }
    }
    let (status, json) = if is_sample {
        app().and_then(|a| a.sample_handler).unwrap()(uri, &body)
    } else {
        app().and_then(|a| a.syx_handler).unwrap()(uri, &body)
    };
    let status_str = match status {
        200 => c"200 OK",
        400 => c"400 Bad Request",
        _ => c"500 Internal Server Error",
    };
    httpd_resp_set_status(req, status_str.as_ptr());
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, json.as_ptr() as *const _, json.len() as isize)
}

/// `GET /grid` — app-provided step-grid JSON (drum sequencer mirror).
unsafe extern "C" fn grid_get(req: *mut httpd_req_t) -> esp_err_t {
    let Some(handler) = app().and_then(|a| a.grid_handler) else {
        httpd_resp_send_err(req, httpd_err_code_t_HTTPD_404_NOT_FOUND, c"no grid handler".as_ptr());
        return ESP_FAIL;
    };
    let body = handler();
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

/// `GET /dpreset` — app-provided named-snapshot preset ops (list/save/load/del).
unsafe extern "C" fn dpreset_get(req: *mut httpd_req_t) -> esp_err_t {
    let Some(handler) = app().and_then(|a| a.preset_handler) else {
        httpd_resp_send_err(req, httpd_err_code_t_HTTPD_404_NOT_FOUND, c"no preset handler".as_ptr());
        return ESP_FAIL;
    };
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    let body = handler(uri);
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

unsafe fn midimap_response(req: *mut httpd_req_t, reply: Result<String, &'static str>) -> esp_err_t {
    let (status, body) = match reply {
        Ok(body) => (c"200 OK", body),
        Err(err) => (c"400 Bad Request", format!("{{\"ok\":false,\"err\":\"{err}\"}}")),
    };
    httpd_resp_set_status(req, status.as_ptr());
    httpd_resp_set_type(req, c"application/json".as_ptr());
    httpd_resp_send(req, body.as_ptr().cast(), body.len() as isize)
}

unsafe extern "C" fn midimap_get(req: *mut httpd_req_t) -> esp_err_t {
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    let query = uri.split_once('?').map_or("", |(_, q)| q);
    let name = query_param(query, "n").unwrap_or("");
    let reply = match query_param(query, "op") {
        None => Ok(midi_map_store::state_json()),
        Some("learn") => {
            let on = query_param(query, "on") == Some("1");
            midi_map::set_learning(on);
            Ok(format!("{{\"ok\":true,\"learning\":{on}}}"))
        }
        Some("load") => midi_map_store::load_layout(name),
        Some("save") => midi_map_store::save_layout(name),
        Some("del") => midi_map_store::delete_layout(name),
        Some("clear") => {
            midi_map_store::clear_live();
            Ok(midi_map_store::state_json())
        }
        _ => Err("unknown MIDI map operation"),
    };
    midimap_response(req, reply)
}

unsafe extern "C" fn midimap_post(req: *mut httpd_req_t) -> esp_err_t {
    let len = (*req).content_len;
    if len > 8192 {
        return midimap_response(req, Err("MIDI map body too large"));
    }
    let mut bytes = vec![0_u8; len];
    let mut offset = 0;
    while offset < len {
        let n = httpd_req_recv(req, bytes[offset..].as_mut_ptr().cast(), len - offset);
        if n <= 0 {
            return midimap_response(req, Err("incomplete MIDI map body"));
        }
        offset += n as usize;
    }
    let reply = std::str::from_utf8(&bytes)
        .map_err(|_| "invalid MIDI map UTF-8")
        .and_then(midi_map_store::update_live)
        .map(|n| format!("{{\"ok\":true,\"n\":{n}}}"));
    midimap_response(req, reply)
}

// Shared shell assets — the web chrome every firmware page links to (same
// visual identity; the device page only carries its tab content + theme vars).
unsafe extern "C" fn asset_get(req: *mut httpd_req_t) -> esp_err_t {
    let uri = CStr::from_ptr((*req).uri.as_ptr()).to_str().unwrap_or("");
    let (mime, body): (*const u8, &[u8]) = if uri.starts_with("/shell.css") {
        (c"text/css".as_ptr(), include_bytes!("../assets/shell.css").as_slice())
    } else if uri.starts_with("/shell.js") {
        (
            c"application/javascript".as_ptr(),
            include_bytes!("../assets/shell.js").as_slice(),
        )
    } else if uri.starts_with("/recorder.js") {
        (
            c"application/javascript".as_ptr(),
            include_bytes!("../assets/recorder.js").as_slice(),
        )
    } else {
        let logo = app()
            .and_then(|a| a.logo_svg)
            .unwrap_or(include_bytes!("../assets/logo.svg").as_slice());
        (c"image/svg+xml".as_ptr(), logo)
    };
    httpd_resp_set_type(req, mime);
    httpd_resp_set_hdr(req, c"Cache-Control".as_ptr(), c"max-age=300".as_ptr());
    httpd_resp_send(req, body.as_ptr() as *const _, body.len() as isize)
}

/// Flips true once the SPIFFS mount attempt returns — success or failure.
/// On a fresh chip, `format_if_mount_failed` formats ~9 MB inside that
/// call: ~30 s of flash-block erases, each suspending the shared octal
/// bus. The audio task waits on this so first-boot silence is clean
/// instead of a stalled render.
static STORAGE_READY: AtomicBool = AtomicBool::new(false);

pub fn storage_ready() -> bool {
    STORAGE_READY.load(Ordering::Relaxed)
}

/// Block until the mount/format completes or `timeout` passes — the bound
/// keeps a permanently-broken mount from ever muting the device.
pub fn wait_storage_ready(timeout: std::time::Duration) -> bool {
    let deadline = unsafe { esp_timer_get_time() } + timeout.as_micros() as i64;
    while !storage_ready() {
        if unsafe { esp_timer_get_time() } >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    true
}

/// Start the SoftAP (+ optional STA) + Captive DNS + HTTP/WS server on Core 0.
/// Mount the `storage` SPIFFS partition at `/spiffs` if the table has one —
/// firmwares use it for payload persistence (drum sample slots). Absent or
/// failed mounts only lose persistence, never boot.
fn mount_spiffs() {
    let label = c"storage";
    let conf = esp_vfs_spiffs_conf_t {
        base_path: c"/spiffs".as_ptr(),
        partition_label: label.as_ptr(),
        max_files: 24,
        format_if_mount_failed: true,
    };
    unsafe {
        match esp_vfs_spiffs_register(&conf) {
            ESP_OK => log::info!("spiffs: /spiffs mounted"),
            e => log::warn!("spiffs: mount failed ({e}) — persistence off"),
        }
    }
    STORAGE_READY.store(true, Ordering::Release);
}

pub fn start(modem: Modem<'static>) -> anyhow::Result<()> {

    // Render-liveness watchdog — one thread for every consumer; it only
    // reboots once the audio task has produced a block and then stopped.
    crate::liveness::start();

    let sysloop = EspSystemEventLoop::take()?;
    let nvs = EspDefaultNvsPartition::take()?;
    mount_spiffs();
    midi_map_store::load_boot_layout();
    let mut wifi = EspWifi::new(modem, sysloop, Some(nvs))?;
    wifi.set_configuration(&WifiConfig::AccessPoint(ap_config()))?;
    wifi.start()?;
    // The AP netif is created with the stock 192.168.4.1 — re-assign it to
    // AP_IP so the captive DNS answers, redirects and the OLED status string
    // actually describe the real interface address.
    unsafe {
        let ap = wifi.ap_netif().handle();
        let _ = esp_netif_dhcps_stop(ap);
        let ip_info = esp_netif_ip_info_t {
            ip: esp_ip4_addr_t {
                addr: u32::from_le_bytes(AP_IP),
            },
            netmask: esp_ip4_addr_t {
                addr: u32::from_le_bytes([255, 255, 255, 0]),
            },
            gw: esp_ip4_addr_t {
                addr: u32::from_le_bytes(AP_IP),
            },
        };
        esp!(esp_netif_set_ip_info(ap, &ip_info))?;
        esp!(esp_netif_dhcps_start(ap))?;
    }
    unsafe {
        esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE);
        // TX bursts (AP beacons ~10 Hz + traffic) couple into the DAC analog
        // path as an audible periodic click (confirmed: silent with radio
        // off). 2 dBm (~1.6 mW) was clean at desk range on the breadboard.
        // `wpow` can raise it at runtime up to 80 (20 dBm).
        esp_wifi_set_max_tx_power(8);
        // Wi-Fi config persists in NVS — re-assert the 11bgn protocol bitmap
        // explicitly so an earlier diagnostic b/g-only setting can't stick.
        let _ = esp_wifi_set_protocol(
            wifi_interface_t_WIFI_IF_AP,
            (WIFI_PROTOCOL_11B | WIFI_PROTOCOL_11G | WIFI_PROTOCOL_11N) as u8,
        );
    }
    if let Ok(mut g) = WIFI.lock() {
        *g = Some(wifi);
    }

    // Restore saved STA credentials from NVS if present
    let (saved_ssid, saved_pass) = unsafe { nvs_load_wifi() };
    if !saved_ssid.is_empty() {
        configure_wifi_sta(&saved_ssid, saved_pass.as_str());
    }
    start_sta_watchdog();

    start_captive_dns();

    // mDNS: <hostname>.local resolves on the SoftAP AND on the home LAN
    // once STA credentials connect — the captive DNS answers that name on
    // the AP anyway; this is what matters on a real LAN, where the plain
    // DNS responder is never reached. mdns attaches to both netifs and
    // re-announces when addresses change.
    #[cfg(esp_idf_comp_espressif__mdns_enabled)]
    unsafe {
        let base = app().and_then(|a| a.hostname).unwrap_or("rustinsynth");
        let base_c = CString::new(base).unwrap_or_default();
        let _ = mdns_init();
        let _ = mdns_hostname_set(base_c.as_ptr());
        let _ = mdns_instance_name_set(base_c.as_ptr());
        // Guaranteed-unique alias for same-model duplicates on one LAN:
        // rindrum-a3f2.local always reaches THIS box even when another
        // rindrum.local exists (mDNS has no auto-rename in esp-idf).
        let mut mac = [0u8; 6];
        esp_read_mac(mac.as_mut_ptr(), esp_mac_type_t_ESP_MAC_WIFI_STA);
        let uniq = format!("{base}-{:02x}{:02x}", mac[4], mac[5]);
        let uniq_c = CString::new(uniq.clone()).unwrap_or_default();
        let _ = mdns_delegate_hostname_add(uniq_c.as_ptr(), core::ptr::null());
        let _ = mdns_service_add(
            core::ptr::null_mut(),
            c"_http".as_ptr(),
            c"_tcp".as_ptr(),
            80,
            core::ptr::null_mut(),
            0,
        );
        info!("web: mDNS up as {base}.local + {uniq}.local (_http._tcp:80)");
    }

    unsafe {
        let cfg = httpd_config_t {
            task_priority: 6,
            // 12 KB: the OTA upload handler carries a 4 KB recv buffer on
            // its stack on top of the usual httpd/lwIP call depth.
            stack_size: 12288,
            core_id: 0,
            task_caps: MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT,
            server_port: 80,
            ctrl_port: 32768,
            max_open_sockets: MAX_HTTPD_SESSIONS as u16,
            max_uri_handlers: 27,
            max_resp_headers: 8,
            backlog_conn: 5,
            lru_purge_enable: true,
            recv_wait_timeout: 2,
            send_wait_timeout: 3,
            // TCP keep-alive on every accepted socket: dead peers (phone
            // slept/roamed mid-session) are detected in ~10+2x5 s and their
            // session slots freed instead of lingering forever.
            keep_alive_enable: true,
            keep_alive_idle: 10,
            keep_alive_interval: 5,
            keep_alive_count: 2,
            ..Default::default()
        };
        let mut srv: httpd_handle_t = core::ptr::null_mut();
        esp!(httpd_start(&mut srv, &cfg))?;
        HTTPD_HANDLE.store(srv as usize, Ordering::Release);
        start_ws_watchdog();
        start_ws_midi_pusher();

        let uris = [
            httpd_uri_t {
                uri: c"/".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(index_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/presets".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(presets_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/preset".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(preset_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/patch".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(patch_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/wifi".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(wifi_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/cmd".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(cmd_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/ota".as_ptr(),
                method: http_method_HTTP_POST,
                handler: Some(ota_post),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/syx".as_ptr(),
                method: http_method_HTTP_POST,
                handler: Some(bin_post),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/sample".as_ptr(),
                method: http_method_HTTP_POST,
                handler: Some(bin_post),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/grid".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(grid_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/dpreset".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(dpreset_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/shell.css".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(asset_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/shell.js".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(asset_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/recorder.js".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(asset_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/logo.svg".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(asset_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/ota/status".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(ota_status_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/stats".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(stats_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/midimap".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(midimap_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/midimap".as_ptr(),
                method: http_method_HTTP_POST,
                handler: Some(midimap_post),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/log".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(logtail_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/ota/reboot".as_ptr(),
                method: http_method_HTTP_POST,
                handler: Some(ota_reboot_post),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/ws".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(ws_get),
                is_websocket: true,
                // httpd reads the frame's first byte itself, then only calls
                // the handler for data frames UNLESS this flag is set. Without
                // it, a client PING/PONG (browsers auto-PONG our watchdog's
                // pings) leaves its remaining bytes in the socket, desyncs the
                // stream, and the next parse fails "not properly masked".
                handle_ws_control_frames: true,
                ..Default::default()
            },
            // Captive portal probe paths for Android / iOS / Windows
            httpd_uri_t {
                uri: c"/generate_204".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(index_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/hotspot-detect.html".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(index_get),
                ..Default::default()
            },
            httpd_uri_t {
                uri: c"/connecttest.txt".as_ptr(),
                method: http_method_HTTP_GET,
                handler: Some(index_get),
                ..Default::default()
            },
        ];
        for u in &uris {
            esp!(httpd_register_uri_handler(srv, u))?;
        }
        let _ = httpd_register_err_handler(
            srv,
            httpd_err_code_t_HTTPD_404_NOT_FOUND,
            Some(captive_404),
        );
        control::set_web_ready(true);
    }

    info!("web: SoftAP '{}' + Captive Portal ready at http://192.168.71.1", app().map(|a| a.ap_ssid).unwrap_or("?"));
    Ok(())
}
