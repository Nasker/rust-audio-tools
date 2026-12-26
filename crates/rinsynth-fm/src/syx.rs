//! DX7 sysex (.syx) bulk-dump parser and legacy-preset converter.
//!
//! Packed voice format (128 bytes): 6 operator blocks of 17 bytes in DX7
//! OP6..OP1 order (block 0 → `Dx7Voice::ops[0]`, the msfa processing
//! index), then 26 global bytes. A 32-voice bulk dump is
//! F0 43 <ch> 09 00 20 | 4096 bytes | checksum | F7 (4104 total).
//!
//! Conversion math in `fm_preset_to_dx7` is approximate-but-monotonic —
//! legacy presets keep their character, not bit-exact levels.

use crate::dx7::{Dx7Op, Dx7Voice};
use crate::engine::RATIOS;
use crate::presets::FmPreset;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyxError {
    /// No parseable payload (no bulk header found, not a 128-byte voice).
    NoData,
    /// Found the F0 43 .. 09 00 20 header but not enough bytes follow.
    Truncated,
    /// Bulk dump checksum mismatch — data is corrupted.
    BadChecksum,
    /// Bulk dump payload not terminated by F7.
    BadTerminator,
}

/// Parse DX7 sysex data into voices. Accepts:
///   (a) 4104-byte bulk dumps (32 voices) — header scanned anywhere in
///       `data` to tolerate leading junk; checksum verified.
///   (b) raw 128-byte single voices (no header).
pub fn parse_syx(data: &[u8]) -> Result<Vec<Dx7Voice>, SyxError> {
    // (a) scan for the bulk header F0 43 <any> 09 <count-hi> <count-lo>
    // where count is a 14-bit MIDI value MSB-first: real dumps write
    // 20 00 (= 4096); some tools write it little-endian (00 20), so both
    // orders are accepted — the checksum still gates bad data.
    if data.len() >= 6 {
        for i in 0..=data.len() - 6 {
            if data[i] == 0xF0
                && data[i + 1] == 0x43
                && data[i + 3] == 0x09
                && ((data[i + 4] == 0x20 && data[i + 5] == 0x00)
                    || (data[i + 4] == 0x00 && data[i + 5] == 0x20))
            {
                if i + 4104 > data.len() {
                    return Err(SyxError::Truncated);
                }
                let payload = &data[i + 6..i + 4102];
                let sum: u32 = payload.iter().map(|&b| b as u32).sum();
                let checksum = (0u32.wrapping_sub(sum) & 0x7f) as u8;
                if data[i + 4102] != checksum {
                    return Err(SyxError::BadChecksum);
                }
                if data[i + 4103] != 0xF7 {
                    return Err(SyxError::BadTerminator);
                }
                return Ok((0..32)
                    .map(|v| parse_packed_voice(&payload[v * 128..v * 128 + 128]))
                    .collect());
            }
        }
    }
    // (b) raw single voice
    if data.len() == 128 {
        return Ok(vec![parse_packed_voice(data)]);
    }
    Err(SyxError::NoData)
}

/// Unpack one 128-byte packed voice. Op block 0 = DX7 OP6 = internal
/// index 0 (msfa processing order). Public as `unpack_voice` — the
/// firmware's persisted user bank stores this exact format.
pub fn unpack_voice(d: &[u8]) -> Dx7Voice {
    parse_packed_voice(d)
}

fn parse_packed_voice(d: &[u8]) -> Dx7Voice {
    debug_assert_eq!(d.len(), 128);
    let mut v = Dx7Voice::init_patch();
    for op in 0..6 {
        let off = op * 17;
        let o = &mut v.ops[op];
        o.rates = [d[off], d[off + 1], d[off + 2], d[off + 3]];
        o.levels = [d[off + 4], d[off + 5], d[off + 6], d[off + 7]];
        o.breakpoint = d[off + 8];
        o.left_depth = d[off + 9];
        o.right_depth = d[off + 10];
        o.left_curve = d[off + 11] & 3;
        o.right_curve = (d[off + 11] >> 2) & 3;
        o.rate_scale = d[off + 12] & 7;
        o.detune = (d[off + 12] >> 3) & 0x0f;
        o.ams = d[off + 13] & 3;
        o.kvs = (d[off + 13] >> 2) & 7;
        o.out_level = d[off + 14].min(99);
        o.mode = d[off + 15] & 1;
        o.coarse = (d[off + 15] >> 1) & 0x1f;
        o.fine = d[off + 16].min(99);
    }
    v.pitch_rates = [d[102], d[103], d[104], d[105]];
    v.pitch_levels = [d[106], d[107], d[108], d[109]];
    v.algorithm = d[110] & 0x1f;
    v.feedback = d[111] & 7;
    v.osc_key_sync = d[111] & 0x08 != 0;
    v.lfo_speed = d[112].min(99);
    v.lfo_delay = d[113].min(99);
    v.lfo_pmd = d[114].min(99);
    v.lfo_amd = d[115].min(99);
    v.lfo_wave = d[116] & 7; // 0..5 used; >5 falls into Lfo default arm
    v.lfo_key_sync = d[116] & 0x10 != 0;
    v.pitch_mod_sens = (d[116] >> 5) & 7;
    v.transpose = d[117].min(48);
    v.name.copy_from_slice(&d[118..128]);
    v.op_switch = 0x3f; // not part of packed data — all six ops on
    v.custom_flags = None;
    v.master_volume = 0.7;
    v
}

/// Pack a voice back into the 128-byte DX7 layout — the exact inverse of
/// `parse_packed_voice` (op_switch/custom_flags/category/master_volume are
/// metadata and are NOT encoded). Used by the firmware to persist its
/// user bank to flash and by the web editor to upload an edited patch.
pub fn pack_voice(v: &Dx7Voice) -> [u8; 128] {
    let mut d = [0u8; 128];
    for (op, o) in v.ops.iter().enumerate() {
        let off = op * 17;
        d[off..off + 4].copy_from_slice(&o.rates);
        d[off + 4..off + 8].copy_from_slice(&o.levels);
        d[off + 8] = o.breakpoint.min(99);
        d[off + 9] = o.left_depth.min(99);
        d[off + 10] = o.right_depth.min(99);
        d[off + 11] = (o.left_curve & 3) | ((o.right_curve & 3) << 2);
        d[off + 12] = (o.rate_scale & 7) | ((o.detune & 0x0f) << 3);
        d[off + 13] = (o.ams & 3) | ((o.kvs & 7) << 2);
        d[off + 14] = o.out_level.min(99);
        d[off + 15] = (o.mode & 1) | ((o.coarse & 0x1f) << 1);
        d[off + 16] = o.fine.min(99);
    }
    d[102..106].copy_from_slice(&v.pitch_rates);
    d[106..110].copy_from_slice(&v.pitch_levels);
    d[110] = v.algorithm & 0x1f;
    d[111] = (v.feedback & 7) | if v.osc_key_sync { 0x08 } else { 0 };
    d[112] = v.lfo_speed.min(99);
    d[113] = v.lfo_delay.min(99);
    d[114] = v.lfo_pmd.min(99);
    d[115] = v.lfo_amd.min(99);
    d[116] = (v.lfo_wave & 7)
        | if v.lfo_key_sync { 0x10 } else { 0 }
        | ((v.pitch_mod_sens & 7) << 5);
    d[117] = v.transpose.min(48);
    d[118..128].copy_from_slice(&v.name);
    d
}

// ---------------------------------------------------------------------------
// Legacy 4-op preset conversion
// ---------------------------------------------------------------------------

/// Custom flag rows reproducing the 4-op engine's 8 `ALGS` routings on
/// the DX7 kernel. Internal index 0 = our op3 (the feedback op),
/// index 3 = our op0 (bottom carrier); indices 4,5 are unused ops
/// (0x04 = out bus0 add — harmless: their gain stays under threshold).
pub const LEGACY_ALG_FLAGS: [[u8; 6]; 8] = [
    [0xc1, 0x11, 0x11, 0x14, 0x04, 0x04], // 0 Cascade
    [0xc1, 0x02, 0x14, 0x24, 0x04, 0x04], // 1 Pairs
    [0xc1, 0x05, 0x11, 0x14, 0x04, 0x04], // 2 Par-Mod
    [0xc1, 0x11, 0x14, 0x04, 0x04, 0x04], // 3 Stack+C
    [0xc1, 0x14, 0x14, 0x14, 0x04, 0x04], // 4 Bcast
    [0xc1, 0x14, 0x04, 0x04, 0x04, 0x04], // 5 Duo
    [0xc1, 0x04, 0x04, 0x14, 0x04, 0x04], // 6 Add+FM
    [0xc1, 0x04, 0x04, 0x04, 0x04, 0x04], // 7 Additive
];

/// engine.rs `env_secs`: normalized param → envelope seconds.
fn env_secs(p: f32) -> f32 {
    0.001 + p.clamp(0.0, 1.0) * p.clamp(0.0, 1.0) * 4.0
}

/// env.cc per-chunk step for a quantized rate (`(4 + q&3) << (8 + q>>2)`,
/// LG_N=6 folded in, sr_multiplier = 1<<24 at 44.1 kHz).
fn inc_for_rate(rate: u8) -> i32 {
    let qrate = ((rate as i32 * 41) >> 6).min(63);
    (4 + (qrate & 3)) << (8 + (qrate >> 2))
}

/// Approximate DX7 rate (0..99) for an envelope segment of `s` seconds,
/// inverting `Dx7Env::getsample`'s per-chunk step. `span` is the
/// log-domain distance the segment covers in 2^24 units: the attack's
/// exponential rise is ~span-independent (≈2.5 octaves of approach reach
/// ~92% of target), decay/release are linear falls of roughly 8 octaves.
/// Monotonic; rate 99 ≈ instant, low rates ≈ very slow.
fn rate_from_secs(s: f32, span: f32) -> u8 {
    let chunks = (s * 44100.0 / 64.0).max(0.5);
    let want_inc = (span * 16777216.0 / chunks).ln();
    let mut best = 99u8;
    let mut best_err = f32::MAX;
    for r in 0..100u8 {
        let d = (inc_for_rate(r) as f32).ln() - want_inc;
        if d.abs() < best_err {
            best_err = d.abs();
            best = r;
        }
    }
    best
}

/// Our ratio → DX7 (coarse, fine). 0.5→(0,0); integer n→(n,0);
/// X.5→(X,50); others → nearest integer coarse + residual fine.
/// `pub(crate)` — `dx7.rs`'s `Dx7Param::OpRatio` setter reuses the rule.
pub(crate) fn ratio_to_coarse_fine(ratio: f32) -> (u8, u8) {
    if ratio <= 0.75 {
        return (0, 0);
    }
    let c = ratio.floor();
    let frac = ratio - c;
    if frac < 0.05 {
        (c.min(31.0) as u8, 0)
    } else if (frac - 0.5).abs() < 0.05 {
        (c.min(31.0) as u8, 50)
    } else {
        let nearest = ratio.round().clamp(1.0, 31.0);
        let fine = ((ratio / nearest - 1.0) * 100.0).round().clamp(0.0, 99.0);
        (nearest as u8, fine as u8)
    }
}

/// Convert a legacy 4-op `FmPreset` into a `Dx7Voice` that keeps the
/// original routing via `custom_flags`.
///
/// Op mapping: our op i (0 = bottom carrier) → DX7 internal index 3-i,
/// so our op3 (feedback op) lands on index 0 = DX7 OP6, where the
/// feedback path lives. Internal indices 4,5 (DX7 OP1,OP2) are disabled
/// (out_level 0 + `op_switch` bits clear).
pub fn fm_preset_to_dx7(p: &FmPreset) -> Dx7Voice {
    let mut v = Dx7Voice::init_patch();
    for i in 0..4 {
        let src = &p.ops[i];
        let dst = &mut v.ops[3 - i];
        let (coarse, fine) = ratio_to_coarse_fine(RATIOS[src.ratio.min(15) as usize]);
        *dst = Dx7Op {
            rates: [
                rate_from_secs(env_secs(src.attack), 2.5),
                rate_from_secs(env_secs(src.decay), 8.0),
                30, // gentle drift toward L3 — matches msfa's typical voicing
                rate_from_secs(env_secs(src.release), 8.0),
            ],
            levels: [
                99,
                (99.0 * src.sustain.clamp(0.0, 1.0)).round() as u8, // L2 = sustain target
                (99.0 * src.sustain.clamp(0.0, 1.0)).round() as u8, // L3
                0,
            ],
            breakpoint: 39,
            left_depth: 0,
            right_depth: 0,
            left_curve: 0,
            right_curve: 0,
            rate_scale: 0,
            detune: 7,
            ams: 0,
            kvs: 2,
            out_level: (99.0 * src.level.clamp(0.0, 1.0).sqrt()).round() as u8,
            mode: 0,
            coarse,
            fine,
        };
    }
    // Disabled ops (internal 4,5 = DX7 OP1,OP2).
    v.ops[4] = Dx7Op::default();
    v.ops[4].out_level = 0;
    v.ops[5] = Dx7Op::default();
    v.ops[5].out_level = 0;

    v.custom_flags = Some(LEGACY_ALG_FLAGS[(p.algorithm as usize).min(7)]);
    v.legacy_alg = Some(p.algorithm.min(7)); // for UIs that name legacy routings
    v.category = p.category;
    v.algorithm = 0; // ignored while custom_flags is Some
    v.feedback = (p.feedback.clamp(0.0, 1.0) * 7.0).round() as u8;
    v.op_switch = 0x0f; // internal ops 0..3 on, 4,5 off
    v.transpose = 24;
    // Flat pitch EG (level 50 → zero offset), silent LFO.
    v.pitch_rates = [50, 50, 50, 50];
    v.pitch_levels = [50, 50, 50, 50];
    v.lfo_speed = 0;
    v.lfo_delay = 0;
    v.lfo_pmd = 0;
    v.lfo_amd = 0;
    v.lfo_wave = 0;
    v.lfo_key_sync = false;
    v.pitch_mod_sens = 0;
    v.osc_key_sync = false;
    let name = p.name.as_bytes();
    let n = name.len().min(10);
    v.name = [b' '; 10];
    v.name[..n].copy_from_slice(&name[..n]);
    v.master_volume = p.master_volume.clamp(0.0, 1.0);
    v
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a packed 128-byte voice; op block `first_op` gets marker
    /// values so we can verify OP6 → internal index 0 mapping.
    fn packed_voice(marker_op: usize) -> [u8; 128] {
        let mut d = [0u8; 128];
        for op in 0..6 {
            let off = op * 17;
            d[off] = 50;   // R1
            d[off + 1] = 40;
            d[off + 2] = 30;
            d[off + 3] = 20;
            d[off + 4] = 99; // L1
            d[off + 5] = 80;
            d[off + 6] = 60;
            d[off + 7] = 0; // L4
            d[off + 8] = 39;
            d[off + 9] = 10;
            d[off + 10] = 20;
            d[off + 11] = 0b1110; // lc=2, rc=3
            d[off + 12] = (9 << 3) | 5; // detune 9, rs 5
            d[off + 13] = (6 << 2) | 2; // kvs 6, ams 2
            d[off + 14] = 80; // out level
            d[off + 15] = (7 << 1) | 1; // coarse 7, fixed mode
            d[off + 16] = 42; // fine
        }
        // marker: give the chosen op unique rates
        let off = marker_op * 17;
        d[off] = 91;
        d[off + 1] = 92;
        d[off + 2] = 93;
        d[off + 3] = 94;
        // globals
        d[102..106].copy_from_slice(&[70, 71, 72, 73]); // pitch rates
        d[106..110].copy_from_slice(&[60, 61, 62, 63]); // pitch levels
        d[110] = 17;          // algorithm 18 (0-based 17)
        d[111] = 0b1011;      // fb=3, oks=1
        d[112] = 33;          // lfo speed
        d[113] = 44;          // lfo delay
        d[114] = 55;          // pmd
        d[115] = 66;          // amd
        d[116] = (5 << 5) | 0x10 | 4; // pms=5, lfo key sync, wave=4
        d[117] = 36;          // transpose
        d[118..128].copy_from_slice(b"TESTVOICE ");
        d
    }

    #[test]
    fn parses_raw_voice_and_maps_op_order() {
        let d = packed_voice(0); // OP6 block first
        let voices = parse_syx(&d).unwrap();
        assert_eq!(voices.len(), 1);
        let v = &voices[0];
        // Marker landed on internal index 0 (DX7 OP6).
        assert_eq!(v.ops[0].rates, [91, 92, 93, 94]);
        assert_eq!(v.ops[0].levels, [99, 80, 60, 0]);
        assert_eq!(v.ops[0].breakpoint, 39);
        assert_eq!(v.ops[0].left_depth, 10);
        assert_eq!(v.ops[0].right_depth, 20);
        assert_eq!(v.ops[0].left_curve, 2);
        assert_eq!(v.ops[0].right_curve, 3);
        assert_eq!(v.ops[0].rate_scale, 5);
        assert_eq!(v.ops[0].detune, 9);
        assert_eq!(v.ops[0].ams, 2);
        assert_eq!(v.ops[0].kvs, 6);
        assert_eq!(v.ops[0].out_level, 80);
        assert_eq!(v.ops[0].mode, 1);
        assert_eq!(v.ops[0].coarse, 7);
        assert_eq!(v.ops[0].fine, 42);
        // Non-marker op keeps generic values.
        assert_eq!(v.ops[1].rates, [50, 40, 30, 20]);
        // Globals.
        assert_eq!(v.pitch_rates, [70, 71, 72, 73]);
        assert_eq!(v.pitch_levels, [60, 61, 62, 63]);
        assert_eq!(v.algorithm, 17);
        assert_eq!(v.feedback, 3);
        assert!(v.osc_key_sync);
        assert_eq!(v.lfo_speed, 33);
        assert_eq!(v.lfo_delay, 44);
        assert_eq!(v.lfo_pmd, 55);
        assert_eq!(v.lfo_amd, 66);
        assert_eq!(v.lfo_wave, 4);
        assert!(v.lfo_key_sync);
        assert_eq!(v.pitch_mod_sens, 5);
        assert_eq!(v.transpose, 36);
        assert_eq!(&v.name, b"TESTVOICE ");
        assert_eq!(v.op_switch, 0x3f);
    }

    #[test]
    fn parses_bulk_dump() {
        let mut data = vec![0xF0, 0x43, 0x00, 0x09, 0x20, 0x00];
        let mut payload = vec![0u8; 4096];
        payload[..128].copy_from_slice(&packed_voice(0));
        payload[128..256].copy_from_slice(&packed_voice(2));
        // Give voice 1 a distinct name.
        payload[128 + 118..128 + 128].copy_from_slice(b"SECOND    ");
        let sum: u32 = payload.iter().map(|&b| b as u32).sum();
        let checksum = (0u32.wrapping_sub(sum) & 0x7f) as u8;
        data.extend_from_slice(&payload);
        data.push(checksum);
        data.push(0xF7);
        let voices = parse_syx(&data).unwrap();
        assert_eq!(voices.len(), 32);
        assert_eq!(voices[0].ops[0].rates[0], 91);
        assert_eq!(voices[1].ops[2].rates[0], 91); // marker at block 2 → idx 2
        assert_eq!(&voices[1].name, b"SECOND    ");
        assert_eq!(voices[2].ops[0].rates[0], 0); // empty voice slot
    }

    #[test]
    fn rejects_bad_checksum() {
        let mut data = vec![0xF0, 0x43, 0x00, 0x09, 0x20, 0x00];
        let payload = packed_voice(0).to_vec();
        let mut full = vec![0u8; 4096];
        full[..128].copy_from_slice(&payload);
        data.extend_from_slice(&full);
        data.push(0x55); // wrong checksum (unless sum says so — it won't)
        data.push(0xF7);
        assert_eq!(parse_syx(&data), Err(SyxError::BadChecksum));
    }

    #[test]
    fn tolerates_preamble_junk() {
        let mut data = vec![0x00, 0x12, 0x34, 0x56]; // junk
        data.extend_from_slice(&[0xF0, 0x43, 0x7f, 0x09, 0x00, 0x20]);
        let mut payload = vec![0u8; 4096];
        payload[..128].copy_from_slice(&packed_voice(0));
        let sum: u32 = payload.iter().map(|&b| b as u32).sum();
        data.extend_from_slice(&payload);
        data.push((0u32.wrapping_sub(sum) & 0x7f) as u8);
        data.push(0xF7);
        data.extend_from_slice(&[0xde, 0xad]); // trailing junk
        let voices = parse_syx(&data).unwrap();
        assert_eq!(voices.len(), 32);
        assert_eq!(voices[0].ops[0].rates[0], 91);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_syx(&[0; 64]), Err(SyxError::NoData));
        assert_eq!(parse_syx(&[]), Err(SyxError::NoData));
    }

    #[test]
    fn legacy_conversion_maps_ops_and_flags() {
        use crate::presets::{factory_bank, FmPreset, OpParams};
        // Hand-built preset: op3 is the feedback/top op.
        let p = FmPreset {
            name: "Conv Test",
            category: "Test",
            algorithm: 1, // Pairs
            feedback: 0.5,
            ops: [
                OpParams::new(1, 1.0, 0.5, 0.5, 0.5, 0.5),   // our op0 → idx3
                OpParams::new(3, 0.5, 0.2, 0.2, 0.2, 0.2),   // our op1 → idx2
                OpParams::new(5, 0.25, 0.0, 0.0, 0.0, 0.0),  // our op2 → idx1
                OpParams::new(9, 0.75, 0.1, 0.1, 0.1, 0.1),  // our op3 → idx0
            ],
            master_volume: 0.8,
        };
        let v = fm_preset_to_dx7(&p);
        assert_eq!(v.custom_flags, Some(LEGACY_ALG_FLAGS[1]));
        assert_eq!(v.op_switch, 0x0f);
        // our op3 (ratio idx 9 → RATIOS[9]=6.0) → DX7 idx 0 = OP6
        assert_eq!(v.ops[0].coarse, 6);
        assert_eq!(v.ops[0].fine, 0);
        // our op0 (ratio idx 1 → RATIOS[1]=1.0) → DX7 idx 3
        assert_eq!(v.ops[3].coarse, 1);
        // our op1 (ratio idx 3 → RATIOS[3]=2.0) → DX7 idx 2
        assert_eq!(v.ops[2].coarse, 2);
        // our op2 (ratio idx 5 → RATIOS[5]=3.0) → DX7 idx 1
        assert_eq!(v.ops[1].coarse, 3);
        assert_eq!(v.ops[0].out_level, (99.0 * 0.75f32.sqrt()).round() as u8);
        assert_eq!(v.ops[4].out_level, 0);
        assert_eq!(v.ops[5].out_level, 0);
        assert_eq!(v.feedback, 4); // round(0.5*7)=4
        assert_eq!(&v.name[..8], b"Conv Tes");

        // Every factory preset converts to something sane.
        for p in factory_bank() {
            let v = fm_preset_to_dx7(&p);
            assert!(v.custom_flags.is_some());
            for o in &v.ops[..4] {
                assert!(o.out_level <= 99);
            }
        }
    }

    #[test]
    fn ratio_mapping() {
        assert_eq!(ratio_to_coarse_fine(0.5), (0, 0));
        assert_eq!(ratio_to_coarse_fine(1.0), (1, 0));
        assert_eq!(ratio_to_coarse_fine(1.5), (1, 50));
        assert_eq!(ratio_to_coarse_fine(2.5), (2, 50));
        assert_eq!(ratio_to_coarse_fine(16.0), (16, 0));
        let (c, f) = ratio_to_coarse_fine(3.3);
        assert!((c as f32 * (1.0 + 0.01 * f as f32) - 3.3).abs() < 0.05);
    }
}
