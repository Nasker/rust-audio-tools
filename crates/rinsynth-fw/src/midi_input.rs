//! Transport-neutral MIDI input decoding.
//!
//! USB host, USB device and (later) DIN-5 adapters all reduce their wire
//! format to [`MidiMessage`] and hand it to [`dispatch`], so every input path
//! shares identical note, CC, program-change and clock semantics.

use crate::control;
use crate::midi_map::{self, MidiSource, SourceKind};
use rinsynth_model::event::SynthEvent;

// USB-MIDI Code Index Numbers (low nibble of packet byte 0)
const CIN_SYS_COMMON_1B: u8 = 0x5;
const CIN_NOTE_OFF: u8 = 0x8;
const CIN_NOTE_ON: u8 = 0x9;
const CIN_CONTROL: u8 = 0xB;
const CIN_PROGRAM: u8 = 0xC;
const CIN_PITCH_BEND: u8 = 0xE;
const CIN_SINGLE_BYTE: u8 = 0xF;

/// CC 70 (Sound Variation) selects a factory preset.
const CC_PRESET_SELECT: u8 = 70;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MidiMessage {
    NoteOn { channel: u8, note: u8, velocity: u8 },
    NoteOff { channel: u8, note: u8 },
    Control { channel: u8, cc: u8, value: u8 },
    ProgramChange { channel: u8, program: u8 },
    PitchBend { channel: u8, value: u16 },
    /// Timing Clock (0xF8, 24 PPQN).
    Clock,
    /// Transport: Start (0xFA) / Continue (0xFB) / Stop (0xFC).
    Start,
    Continue,
    Stop,
}

/// Decode one 4-byte USB-MIDI event packet. Unsupported or empty packets
/// return `None`.
pub fn decode_usb_packet(p: [u8; 4]) -> Option<MidiMessage> {
    let cin = p[0] & 0x0F;
    let (status, d1, d2) = (p[1], p[2] & 0x7F, p[3] & 0x7F);
    if p[0] == 0 {
        return None;
    }
    if cin == CIN_SINGLE_BYTE || cin == CIN_SYS_COMMON_1B {
        match status {
            0xF8 => return Some(MidiMessage::Clock),
            0xFA => return Some(MidiMessage::Start),
            0xFB => return Some(MidiMessage::Continue),
            0xFC => return Some(MidiMessage::Stop),
            _ => {}
        }
    }
    let channel = status & 0x0F;
    Some(match cin {
        CIN_NOTE_ON if d2 > 0 => MidiMessage::NoteOn { channel, note: d1, velocity: d2 },
        CIN_NOTE_ON | CIN_NOTE_OFF => MidiMessage::NoteOff { channel, note: d1 },
        CIN_CONTROL => MidiMessage::Control { channel, cc: d1, value: d2 },
        CIN_PROGRAM => MidiMessage::ProgramChange { channel, program: d1 },
        CIN_PITCH_BEND => MidiMessage::PitchBend { channel, value: ((d2 as u16) << 7) | d1 as u16 },
        _ => return None,
    })
}

/// Estimates tempo from Timing Clock ticks. The caller supplies a monotonic
/// microsecond clock so the policy stays platform-independent.
#[derive(Clone, Copy, Debug)]
pub struct ClockTracker {
    ticks: u8,
    last_us: i64,
    bpm_ema: f32,
}

impl ClockTracker {
    pub const fn new() -> Self {
        Self {
            ticks: 0,
            last_us: 0,
            bpm_ema: 120.0,
        }
    }

    /// Register one tick; returns a new tempo estimate every 1/16 note.
    pub fn tick(&mut self, now_us: i64) -> Option<f32> {
        let prev = self.last_us;
        // Reset window on first tick or after >2 s gap (stopped clock / new song)
        if prev == 0 || (now_us - prev) > 2_000_000 {
            self.last_us = now_us;
            self.ticks = 0;
            return None;
        }
        self.ticks += 1;
        // Measure every 6 ticks (1/16 note = 0.25 beat) for low jitter + fast lock
        if self.ticks < 6 {
            return None;
        }
        let dt_us = (now_us - prev) as f32;
        self.last_us = now_us;
        self.ticks = 0;
        if !(25_000.0..750_000.0).contains(&dt_us) {
            return None;
        }
        let inst_bpm = (15_000_000.0 / dt_us).clamp(20.0, 300.0);
        self.bpm_ema = if (self.bpm_ema - inst_bpm).abs() > 15.0 {
            inst_bpm
        } else {
            0.75 * self.bpm_ema + 0.25 * inst_bpm
        };
        Some(self.bpm_ema)
    }
}

impl Default for ClockTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Apply one decoded message to the transport-neutral control layer.
/// Each input adapter owns its own `ClockTracker`.
pub fn dispatch(msg: MidiMessage, clock: &mut ClockTracker, now_us: i64) {
    if midi_map::is_learning() {
        let capture = match msg {
            MidiMessage::Control { channel, cc, value } => Some((SourceKind::Cc, channel, cc, value)),
            MidiMessage::NoteOn { channel, note, velocity } => Some((SourceKind::Note, channel, note, velocity)),
            MidiMessage::PitchBend { channel, value } => Some((SourceKind::PitchBend, channel, 0, (value >> 7) as u8)),
            _ => None,
        };
        if let Some((kind, channel, number, value)) = capture {
            midi_map::record_learn(MidiSource { kind, channel: channel + 1, number }, value);
            return;
        }
    }
    let (ev, channel) = match msg {
        MidiMessage::Clock => {
            if let Some(bpm) = clock.tick(now_us) {
                control::set_clock_bpm(bpm);
            }
            control::push_rt_byte(0xF8);
            return;
        }
        MidiMessage::Start => {
            control::push_rt_byte(0xFA);
            return;
        }
        MidiMessage::Continue => {
            control::push_rt_byte(0xFB);
            return;
        }
        MidiMessage::Stop => {
            control::push_rt_byte(0xFC);
            return;
        }
        MidiMessage::ProgramChange { program, .. } => {
            control::record_program_change(program);
            return;
        }
        MidiMessage::NoteOn { channel, note, velocity } => (SynthEvent::note_on_midi(note, velocity), channel),
        MidiMessage::NoteOff { channel, note } => (SynthEvent::note_off(note), channel),
        MidiMessage::Control { channel, cc, value } => {
            if cc == CC_PRESET_SELECT {
                control::set_program_change(value);
            }
            (SynthEvent::control_change(cc, value), channel)
        }
        MidiMessage::PitchBend { channel, value } => (SynthEvent::pitch_bend_midi(value), channel),
    };
    control::push_midi_event_ch(ev, channel + 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_channel_voice_packets() {
        assert_eq!(
            decode_usb_packet([0x09, 0x93, 60, 100]),
            Some(MidiMessage::NoteOn { channel: 3, note: 60, velocity: 100 })
        );
        assert_eq!(
            decode_usb_packet([0x09, 0x90, 60, 0]),
            Some(MidiMessage::NoteOff { channel: 0, note: 60 })
        );
        assert_eq!(
            decode_usb_packet([0x08, 0x8F, 60, 64]),
            Some(MidiMessage::NoteOff { channel: 15, note: 60 })
        );
        assert_eq!(
            decode_usb_packet([0x0B, 0xB2, 74, 127]),
            Some(MidiMessage::Control { channel: 2, cc: 74, value: 127 })
        );
        assert_eq!(
            decode_usb_packet([0x0C, 0xC7, 5, 0]),
            Some(MidiMessage::ProgramChange { channel: 7, program: 5 })
        );
        assert_eq!(
            decode_usb_packet([0x0E, 0xE5, 0x00, 0x40]),
            Some(MidiMessage::PitchBend { channel: 5, value: 8192 })
        );
    }

    #[test]
    fn decodes_clock_and_ignores_empty_or_unsupported() {
        assert_eq!(decode_usb_packet([0x0F, 0xF8, 0, 0]), Some(MidiMessage::Clock));
        assert_eq!(decode_usb_packet([0x05, 0xF8, 0, 0]), Some(MidiMessage::Clock));
        assert_eq!(decode_usb_packet([0, 0, 0, 0]), None);
        assert_eq!(decode_usb_packet([0x04, 0xF0, 0x7E, 0x7F]), None);
    }

    #[test]
    fn clock_tracker_locks_to_tempo() {
        let mut clock = ClockTracker::new();
        // 120 BPM = 24 PPQN -> 20_833 us per tick.
        let tick_us = 20_833;
        let mut bpm = None;
        for i in 0..=48 {
            if let Some(b) = clock.tick(1_000_000 + i * tick_us) {
                bpm = Some(b);
            }
        }
        assert!((bpm.unwrap() - 120.0).abs() < 0.5);
    }
}
