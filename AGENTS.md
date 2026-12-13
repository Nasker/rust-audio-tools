# audio-tools

Independent Rust audio workspace shared by sibling RustInSynth (desktop/plugin)
and rinsynth-esp32 (ESP32-S3 firmware) repositories.

## Boundaries

- `crates/rinsynth-model`: synth events, parameter specification, presets,
  modulation types and factory bank. No filesystem support by default.
  `fs` adds explicit-path persistence; `host-fs` adds desktop directory helpers.
- `crates/rinsynth-dsp`: oscillators, envelopes, filters, effects, arpeggiator,
  desktop voice engine and static-dispatch embedded engine. Depends on the model.
- `crates/rinsynth-fw`: host-testable firmware framework — shared audio consts,
  BlockRenderer/CPU governor, control queues (event ring, prog-change/clock
  mailboxes), control-state, preset storage, MIDI input, USB-role policy,
  OLED navigation. Pure Rust, workspace member; firmwares provide their own
  `SynthCommand`-typed ring + dispatch.
- `crates/rinsynth-esp32-hw`: ESP32-S3 hardware adapters (SH1106 OLED,
  encoder/buttons, WS2812 status, Wi-Fi SoftAP+STA+HTTP+WS with captive DNS
  and mDNS `rustinsynth.local`, USB-MIDI host/TinyUSB device, OTA streaming).
  ESP-only — excluded from the workspace, never compiled for host tests.
  Apps configure it through `web::WebApp` (page bytes, AP SSID, app `k=` cmd
  handler) + `web::init_presets_json`; the TinyUSB descriptor shim lives in
  its `components/rin_usb_device`. CAUTION: crate has its own `build.rs`
  calling `embuild::espidf::sysenv::output()` because component cfgs
  (`esp_idf_comp_espressif__mdns_enabled` etc.) only propagate to the crate
  whose build script emits them — without it mDNS silently compiles out.
- Both crates currently use std; portability does not imply no_std support.
- Keep hardware drivers, UI, transport queues and application lifecycle in consumers.
- Keep crate names/APIs stable during extraction. General-purpose primitives can
  be separated from synth-specific model dependencies incrementally, not wholesale.

## Verification

From this repository:

```sh
cargo test --workspace
cargo check --workspace --all-targets --all-features
```

Consumer compatibility (sibling layout):

```sh
cargo check --manifest-path ../RustInSynth/Cargo.toml --all-targets
cargo check --manifest-path ../RustInSynth/Cargo.toml --lib --features plugin
```

From `../rinsynth-esp32` (its toolchain/config must be active):

```sh
cargo +stable test --lib --target x86_64-unknown-linux-gnu
cargo build --release
```

`../rinsynth-fm-esp32` is the second framework consumer (FM firmware skeleton)
and builds the same way. `cargo test --workspace` does NOT cover
`rinsynth-esp32-hw` (workspace-excluded) — it is only compiled via a consumer's
xtensa build.

Host tests do not prove embedded timing safety. After DSP changes check hardware
render deadlines, voice headroom, heap and stack usage before declaring a release.
No allocations/locks in the per-sample hot path; retain inline voice storage,
static dispatch and IRAM placement. The ESP32 consumer retains the model crate's
opt-level=0 workaround for Xtensa serde-f32 code generation; DSP remains optimized.

## Dependency and history policy

Consumers currently use sibling path dependencies into this workspace. The
origin remote is `git@github.com:Nasker/rust-audio-tools.git`. Keep the local
checkout named `audio-tools` to preserve those paths. Reproducible releases should
pin both crates to the same tested Git revision once pushed; local development
can use Cargo patches. Do not push without explicit user approval. Do not maintain
a second editable copy in an application repository.

History was extracted from RustInSynth's `crates/` subtree at source commit
`d30718b` (split commit `d624512eac8d046b87ebb18fb3c682c6653c2600`). Historical
subtree commits have the crate directories at repository root; the extraction
setup moves them under `crates/`. Use `git log --follow` to trace file history.
The source repository's Unlicense is preserved in LICENSE.
