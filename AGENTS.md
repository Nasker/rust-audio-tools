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
  and mDNS `rustinsynth.local`, USB-MIDI host/TinyUSB device, OTA streaming,
  `/log` ring buffer + tee logger, render-liveness watchdog `liveness.rs`).
  ESP-only — excluded from the workspace, never compiled for host tests.
  Apps configure it through `web::WebApp` (page bytes, AP SSID, app `k=` cmd
  handler) + `web::init_presets_json`; `web::start` also spawns the
  liveness thread and `web::init_log` replaces `EspLogger` (UART + ring).
  The TinyUSB descriptor shim lives in its `components/rin_usb_device`.
  CAUTION: crate has its own `build.rs` calling
  `embuild::espidf::sysenv::output()` because component cfgs
  (`esp_idf_comp_espressif__mdns_enabled` etc.) only propagate to the crate
  whose build script emits them — without it mDNS silently compiles out.
- `crates/rinsynth-fm`: DX7-style 6-op engine (`dx7.rs`), SysEx +
  128-byte packed voice codec (`syx.rs`), factory bank (`lib.rs`).
- `crates/rinsynth-drum`: drum engine (`lib.rs` parts/mixer/sequencer glue,
  `sequencer.rs`, `fx.rs` send-FX loop, `models.rs`, `strip.rs`).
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

`../rinsynth-fm-esp32` (FM) and `../rinsynth-drum-esp32` (drum) are the other
framework consumers and build the same way. `cargo test --workspace` does NOT
cover `rinsynth-esp32-hw` (workspace-excluded) — it is only compiled via a
consumer's xtensa build.

Host tests do not prove embedded timing safety. After DSP changes check hardware
render deadlines, voice headroom, heap and stack usage before declaring a release.
No allocations/locks in the per-sample hot path; retain inline voice storage,
static dispatch and IRAM placement. The ESP32 consumer retains the model crate's
opt-level=0 workaround for Xtensa serde-f32 code generation; DSP remains optimized.

**Never serialize JSON on the render core** — `format!`/dtoa on ~1.5 KB
payloads + the mirror mutex once per `k=` command was the measured cause of
slider-drag underrun crackle on both the FM (`/patch`) and drum (`/grid`)
firmwares. The pattern everywhere now: capture a plain-data snapshot on the
render core (flat copy), queue it to a last-writer-wins mailbox, and let the
Core-0 worker serialize + publish. Give that worker real stack — a nested
`format!` build needs ~8 KB; the FM worker overflowed 4 KB and panic-looped.

## FM engine performance notes (rinsynth-fm, measured on hardware)

- Render timing without a UART: the FM firmware publishes its monitor window
  at `GET /stats` (`avg`/`worst`/`lates`/`voices`/`cap`, µs vs **2902 µs**
  block — 128-frame blocks, shared 3×128 I2S DMA). `up`/`rst`/`rst_s` tell a
  reboot from a network blip; `iram`/`psram` report free heaps;
  `xerr`/`mdrp`/`cdrp`/`rtdr` count silent drops (I2S write failures, MIDI
  ring drops, cmd ring drops, realtime-byte drops). NOTE: the monitor window
  is ~11 s (`BLOCKS_PER_SEC*11`), not ~1 s — wait between samples or you read
  stale values.
- Engine renders op-major in 64-sample chunks (`render_chunk`); u32 phase
  accumulators (1 turn = 2^32, free wrap), f32 outputs/env/LUT. Sample-major
  loops cost ~170 cyc/op/sample in OpState loads/stores — keep it chunked.
- Never use i64/u64 math on the per-sample path (LX7 has no 64-bit multiply;
  a Q31 oscillator was measured 15% slower — see RustInSynth/FIXEDPOINT_PLAN.md).
- Measured (pool 12, cap 8): idle ~90-310 µs; ~20 µs per sustained voice —
  12 sustained voices + chorus+delay ≈ 360 µs avg / 1385 µs worst. The
  limit is **extreme PMD** (LFO speed 99 + PMD 99 + PMS 7 ≈ 3× op cost via
  per-sample exp2 on all ops), not voice count: retrigger storms + max PMD
  → 4382 µs worst, governor sheds 12→8 as designed.
- FX chain is now **Distortion → Chorus → Delay → Reverb** (the
  subtractive's full chain). Flat costs: dist ≈ +180 µs, rev ≈ +105 µs.
  Measured: 8 voices + all 4 FX ≈ 1914 µs avg (works); 11-12 voices + all
  FX ≈ 2525 µs → governor sheds to ~8. Reverb's 12 `Vec`-backed filter
  tanks land in PSRAM (>1 KB allocs prefer SPIRAM) — under polyphony its
  real cost is octal-bus contention, not math.
- `Chorus::process_block` / `Delay::process_block` /
  `Distortion::process_block` (rinsynth-dsp) are the block equivalents of
  `process_stereo` (delay and distortion bit-exact, chorus ≤1e-6); the
  subtractive engine still uses the per-sample path.
- `tests/golden_chunked.rs` A/Bs against a frozen copy of the pre-chunk
  engine (`tests/ref_engine/`); strict bounds apply to the first 4096 samples
  because the reference's f32 phase drifts over long renders.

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
