//! Fixed-capacity MIDI routing, portable map files, and UI mailboxes.

use crate::control::queue::{Consumer, Queue};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use rinsynth_model::event::{SynthEvent, SynthEventKind};
use std::fmt::Write;
use std::sync::Mutex;

pub const MAX_MAPPINGS: usize = 64;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Cc = 0,
    Note = 1,
    PitchBend = 2,
}

impl SourceKind {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Cc),
            1 => Some(Self::Note),
            2 => Some(Self::PitchBend),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiSource {
    pub kind: SourceKind,
    /// Zero is omni; 1–16 are MIDI channels.
    pub channel: u8,
    pub number: u8,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Curve {
    Linear = 0,
    Exp = 1,
    Log = 2,
    Toggle = 3,
    Momentary = 4,
}

impl Curve {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Linear),
            1 => Some(Self::Exp),
            2 => Some(Self::Log),
            3 => Some(Self::Toggle),
            4 => Some(Self::Momentary),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MidiMapping {
    pub source: MidiSource,
    pub target: u16,
    pub min: f32,
    pub max: f32,
    pub invert: bool,
    pub curve: Curve,
}

const EMPTY_MAPPING: MidiMapping = MidiMapping {
    source: MidiSource {
        kind: SourceKind::Cc,
        channel: 0,
        number: 0,
    },
    target: 0,
    min: 0.0,
    max: 1.0,
    invert: false,
    curve: Curve::Linear,
};

#[derive(Clone, Copy, Debug)]
pub struct MidiMapTable {
    pub entries: [MidiMapping; MAX_MAPPINGS],
    pub len: u8,
    toggle_state: [bool; MAX_MAPPINGS],
    last_high: [bool; MAX_MAPPINGS],
}

impl MidiMapTable {
    pub const fn new() -> Self {
        Self {
            entries: [EMPTY_MAPPING; MAX_MAPPINGS],
            len: 0,
            toggle_state: [false; MAX_MAPPINGS],
            last_high: [false; MAX_MAPPINGS],
        }
    }

    pub fn slice(&self) -> &[MidiMapping] {
        &self.entries[..usize::from(self.len).min(MAX_MAPPINGS)]
    }

    pub fn push(&mut self, mut mapping: MidiMapping) -> bool {
        let i = usize::from(self.len);
        if i >= MAX_MAPPINGS || !mapping.min.is_finite() || !mapping.max.is_finite() {
            return false;
        }
        mapping.min = mapping.min.clamp(0.0, 1.0);
        mapping.max = mapping.max.clamp(0.0, 1.0);
        mapping.source.channel = mapping.source.channel.min(16);
        mapping.source.number = if mapping.source.kind == SourceKind::PitchBend {
            0
        } else {
            mapping.source.number.min(127)
        };
        self.entries[i] = mapping;
        self.toggle_state[i] = false;
        self.last_high[i] = false;
        self.len += 1;
        true
    }

    pub fn evaluate(
        &mut self,
        channel: u8,
        ev: &SynthEvent,
        mut on_match: impl FnMut(u16, f32),
    ) -> bool {
        let (kind, number, t, high, note_off) = match ev.kind {
            SynthEventKind::ControlChange { cc, value } => (
                SourceKind::Cc,
                cc,
                (value as f32 / 127.0).min(1.0),
                value >= 64,
                false,
            ),
            SynthEventKind::NoteOn => (
                SourceKind::Note,
                ev.note,
                ev.velocity.clamp(0.0, 1.0),
                true,
                false,
            ),
            SynthEventKind::NoteOff => (SourceKind::Note, ev.note, 0.0, false, true),
            SynthEventKind::PitchBend(v) => {
                let t = ((v + 1.0) * 0.5).clamp(0.0, 1.0);
                (SourceKind::PitchBend, 0, t, t >= 0.75, false)
            }
            _ => return false,
        };
        let mut matched = false;
        for i in 0..self.slice().len() {
            let e = self.entries[i];
            if e.source.kind != kind
                || (kind != SourceKind::PitchBend && e.source.number != number)
                || (e.source.channel != 0 && e.source.channel != channel)
            {
                continue;
            }
            matched = true;
            let endpoint = |high| if high ^ e.invert { e.max } else { e.min };
            let value = match e.curve {
                Curve::Momentary => endpoint(high),
                _ if note_off => continue,
                Curve::Toggle => {
                    if kind != SourceKind::Note {
                        let was_high = self.last_high[i];
                        self.last_high[i] = high;
                        if !high || was_high {
                            continue;
                        }
                    }
                    self.toggle_state[i] = !self.toggle_state[i];
                    endpoint(self.toggle_state[i])
                }
                curve => {
                    let t = if e.invert { 1.0 - t } else { t };
                    let shaped = match curve {
                        Curve::Exp => t * t,
                        Curve::Log => 1.0 - (1.0 - t) * (1.0 - t),
                        _ => t,
                    };
                    e.min + shaped * (e.max - e.min)
                }
            };
            on_match(e.target, value);
        }
        matched
    }
}

impl Default for MidiMapTable {
    fn default() -> Self {
        Self::new()
    }
}

pub fn to_json(table: &MidiMapTable) -> String {
    let mut out = String::with_capacity(8 + table.slice().len() * 68);
    out.push_str("{\"m\":[");
    for (i, e) in table.slice().iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"k\":{},\"c\":{},\"n\":{},\"t\":{},\"lo\":{:.3},\"hi\":{:.3},\"inv\":{},\"cv\":{}}}",
            e.source.kind as u8, e.source.channel, e.source.number, e.target,
            e.min, e.max, u8::from(e.invert), e.curve as u8
        );
    }
    out.push_str("]}");
    out
}

struct Json<'a>(&'a str);

impl<'a> Json<'a> {
    fn ws(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn eat(&mut self, token: char) -> bool {
        self.ws();
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: char) -> Option<()> {
        self.eat(token).then_some(())
    }

    fn key(&mut self) -> Option<&'a str> {
        self.expect('"')?;
        let (key, rest) = self.0.split_once('"')?;
        self.0 = rest;
        self.expect(':')?;
        Some(key)
    }

    fn number(&mut self) -> Option<&'a str> {
        self.ws();
        let bytes = self.0.as_bytes();
        let mut i = usize::from(bytes.first() == Some(&b'-'));
        match bytes.get(i)? {
            b'0' => i += 1,
            b'1'..=b'9' => {
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
            }
            _ => return None,
        }
        let digits = |i: &mut usize| {
            let start = *i;
            while bytes.get(*i).is_some_and(u8::is_ascii_digit) {
                *i += 1;
            }
            (*i != start).then_some(())
        };
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            digits(&mut i)?;
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            i += 1;
            if matches!(bytes.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            digits(&mut i)?;
        }
        let (number, rest) = self.0.split_at(i);
        self.0 = rest;
        Some(number)
    }

    fn mapping(&mut self) -> Option<MidiMapping> {
        self.expect('{')?;
        let mut e = EMPTY_MAPPING;
        let mut seen = 0u8;
        loop {
            let key = self.key()?;
            let value = self.number()?;
            let field = match key {
                "k" => {
                    e.source.kind = SourceKind::from_u8(value.parse().ok()?)?;
                    0
                }
                "c" => {
                    e.source.channel = value.parse::<i64>().ok()?.clamp(0, 16) as u8;
                    1
                }
                "n" => {
                    e.source.number = value.parse::<i64>().ok()?.clamp(0, 127) as u8;
                    2
                }
                "t" => {
                    e.target = value.parse().ok()?;
                    3
                }
                "lo" => {
                    e.min = value.parse().ok()?;
                    4
                }
                "hi" => {
                    e.max = value.parse().ok()?;
                    5
                }
                "inv" => {
                    e.invert = match value {
                        "0" => false,
                        "1" => true,
                        _ => return None,
                    };
                    6
                }
                "cv" => {
                    e.curve = Curve::from_u8(value.parse().ok()?)?;
                    7
                }
                _ => return None,
            };
            let bit = 1 << field;
            if seen & bit != 0 {
                return None;
            }
            seen |= bit;
            if self.eat('}') {
                return (seen == u8::MAX).then_some(e);
            }
            self.expect(',')?;
        }
    }
}

pub fn from_json(s: &str) -> Option<MidiMapTable> {
    let mut json = Json(s);
    json.expect('{')?;
    if json.key()? != "m" {
        return None;
    }
    json.expect('[')?;
    let mut table = MidiMapTable::new();
    if !json.eat(']') {
        loop {
            if !table.push(json.mapping()?) {
                return None;
            }
            if json.eat(']') {
                break;
            }
            json.expect(',')?;
        }
    }
    json.expect('}')?;
    json.ws();
    json.0.is_empty().then_some(table)
}

static PENDING_TABLE: Mutex<Option<MidiMapTable>> = Mutex::new(None);
static TABLE_DIRTY: AtomicBool = AtomicBool::new(false);

pub fn set_active_table(table: MidiMapTable) {
    let mut pending = PENDING_TABLE.lock().unwrap_or_else(|e| e.into_inner());
    *pending = Some(table);
    TABLE_DIRTY.store(true, Ordering::Release);
}

pub fn take_active_table() -> Option<MidiMapTable> {
    if !TABLE_DIRTY.swap(false, Ordering::AcqRel) {
        return None;
    }
    let mut pending = PENDING_TABLE.lock().unwrap_or_else(|e| e.into_inner());
    TABLE_DIRTY.store(false, Ordering::Relaxed);
    pending.take()
}

static LEARNING: AtomicBool = AtomicBool::new(false);
static LEARN_EVENT: AtomicU32 = AtomicU32::new(0);

pub fn set_learning(on: bool) {
    LEARNING.store(false, Ordering::Release);
    LEARN_EVENT.store(0, Ordering::Release);
    LEARNING.store(on, Ordering::Release);
}

pub fn is_learning() -> bool {
    LEARNING.load(Ordering::Acquire)
}

pub fn record_learn(src: MidiSource, val: u8) {
    if LEARNING
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        let packed = 1
            | ((src.kind as u32) << 1)
            | ((src.channel.min(16) as u32) << 3)
            | ((src.number.min(127) as u32) << 8)
            | ((val.min(127) as u32) << 15);
        LEARN_EVENT.store(packed, Ordering::Release);
    }
}

pub fn take_learn() -> Option<(MidiSource, u8)> {
    let event = LEARN_EVENT.swap(0, Ordering::AcqRel);
    if event == 0 {
        return None;
    }
    Some((
        MidiSource {
            kind: SourceKind::from_u8(((event >> 1) & 3) as u8)?,
            channel: ((event >> 3) & 31) as u8,
            number: ((event >> 8) & 127) as u8,
        },
        ((event >> 15) & 127) as u8,
    ))
}

#[derive(Clone, Copy, Debug)]
pub struct FeedbackItem {
    pub target: u16,
    pub norm: f32,
}

static FEEDBACK: Queue<FeedbackItem, 64> = Queue::new(FeedbackItem {
    target: 0,
    norm: 0.0,
});
pub type FeedbackReceiver = Consumer<'static, FeedbackItem, 64>;

pub fn push_feedback(target: u16, norm: f32) {
    if norm.is_finite() {
        FEEDBACK.push(FeedbackItem {
            target,
            norm: norm.clamp(0.0, 1.0),
        });
    }
}

pub fn feedback_receiver() -> Option<FeedbackReceiver> {
    FEEDBACK.take_consumer()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(kind: SourceKind, curve: Curve, target: u16) -> MidiMapping {
        MidiMapping {
            source: MidiSource {
                kind,
                channel: 0,
                number: 74,
            },
            curve,
            target,
            ..EMPTY_MAPPING
        }
    }

    fn response(table: &mut MidiMapTable, ch: u8, ev: SynthEvent) -> (bool, Vec<(u16, f32)>) {
        let mut out = Vec::new();
        let matched = table.evaluate(ch, &ev, |k, v| out.push((k, v)));
        (matched, out)
    }

    #[test]
    fn cc_fans_out_with_curves_ranges_and_channel_locking() {
        let mut table = MidiMapTable::new();
        let mut linear = mapping(SourceKind::Cc, Curve::Linear, 10);
        linear.min = 0.2;
        linear.max = 0.8;
        linear.invert = true;
        linear.source.channel = 16;
        assert!(table.push(linear));
        assert!(table.push(mapping(SourceKind::Cc, Curve::Exp, 11)));
        assert!(table.push(mapping(SourceKind::Cc, Curve::Log, 12)));
        let ev = SynthEvent::control_change(74, 32);
        let t = 32.0 / 127.0;
        let (matched, values) = response(&mut table, 16, ev);
        assert!(matched);
        assert_eq!(values.len(), 3);
        for ((target, actual), (key, expected)) in values.into_iter().zip([
            (10, 0.2 + (1.0 - t) * 0.6),
            (11, t * t),
            (12, 1.0 - (1.0 - t) * (1.0 - t)),
        ]) {
            assert_eq!(target, key);
            assert!((actual - expected).abs() < 1e-6);
        }
        assert_eq!(response(&mut table, 1, ev).1.len(), 2);
        assert_eq!(response(&mut table, 0, ev).1.len(), 2);
        assert!(!response(&mut table, 16, SynthEvent::control_change(75, 32)).0);
    }

    #[test]
    fn cc_toggle_edges_and_momentary() {
        let mut table = MidiMapTable::new();
        table.push(mapping(SourceKind::Cc, Curve::Toggle, 1));
        table.push(mapping(SourceKind::Cc, Curve::Momentary, 2));
        for (value, expected) in [
            (0, vec![(2, 0.0)]),
            (64, vec![(1, 1.0), (2, 1.0)]),
            (127, vec![(2, 1.0)]),
            (63, vec![(2, 0.0)]),
            (64, vec![(1, 0.0), (2, 1.0)]),
        ] {
            assert_eq!(
                response(&mut table, 1, SynthEvent::control_change(74, value)),
                (true, expected)
            );
        }
    }

    #[test]
    fn note_toggle_velocity_and_momentary_notoff() {
        let mut table = MidiMapTable::new();
        table.push(mapping(SourceKind::Note, Curve::Toggle, 1));
        let mut momentary = mapping(SourceKind::Note, Curve::Momentary, 2);
        momentary.invert = true;
        table.push(momentary);
        table.push(mapping(SourceKind::Note, Curve::Exp, 3));
        let on = SynthEvent::note_on(74, 0.5);
        let off = SynthEvent::note_off(74);
        assert_eq!(
            response(&mut table, 1, on),
            (true, vec![(1, 1.0), (2, 0.0), (3, 0.25)])
        );
        assert_eq!(response(&mut table, 1, off), (true, vec![(2, 1.0)]));
        assert_eq!(response(&mut table, 1, on).1[0], (1, 0.0));
        let mut toggle_only = MidiMapTable::new();
        toggle_only.push(mapping(SourceKind::Note, Curve::Toggle, 1));
        assert_eq!(response(&mut toggle_only, 1, off), (true, vec![]));
    }

    #[test]
    fn pitch_bend_continuous_and_binary_threshold() {
        let mut table = MidiMapTable::new();
        table.push(mapping(SourceKind::PitchBend, Curve::Linear, 1));
        table.push(mapping(SourceKind::PitchBend, Curve::Toggle, 2));
        table.push(mapping(SourceKind::PitchBend, Curve::Momentary, 3));
        let bend = |v| SynthEvent {
            kind: SynthEventKind::PitchBend(v),
            ..SynthEvent::note_off(0)
        };
        assert_eq!(response(&mut table, 1, bend(-1.0)).1, [(1, 0.0), (3, 0.0)]);
        assert_eq!(
            response(&mut table, 1, bend(0.5)).1,
            [(1, 0.75), (2, 1.0), (3, 1.0)]
        );
        assert_eq!(response(&mut table, 1, bend(1.0)).1, [(1, 1.0), (3, 1.0)]);
        assert_eq!(response(&mut table, 1, bend(0.0)).1, [(1, 0.5), (3, 0.0)]);
    }

    #[test]
    fn json_round_trips_empty_and_full_tables() {
        let mut table = MidiMapTable::new();
        assert_eq!(to_json(&table), r#"{"m":[]}"#);
        assert!(from_json(" { \"m\" : [ \n ] } ")
            .unwrap()
            .slice()
            .is_empty());
        for i in 0..MAX_MAPPINGS {
            let mut e = mapping(SourceKind::Cc, Curve::Log, i as u16);
            e.min = 0.125;
            e.max = 0.875;
            e.invert = i % 2 == 0;
            assert!(table.push(e));
        }
        assert!(!table.push(EMPTY_MAPPING));
        let json = to_json(&table);
        assert_eq!(from_json(&json).unwrap().slice(), table.slice());
        let overfull = format!(
            "{},{}]}}",
            &json[..json.len() - 2],
            &json[6..json.find("},").unwrap() + 1]
        );
        assert!(from_json(&overfull).is_none());
    }

    #[test]
    fn json_validates_numbers_and_clamps_ranges() {
        let good = r#"{"m":[{"cv":2,"lo":-1,"hi":1.5e0,"inv":1,"t":12,"n":150,"c":31,"k":0}]}"#;
        let e = from_json(good).unwrap().entries[0];
        assert_eq!(
            (e.source.channel, e.source.number, e.min, e.max),
            (16, 127, 0.0, 1.0)
        );
        for bad in ["", "{}", r#"{"m":{}}"#, r#"{"m":[{}]}"#, r#"{"m":[]}junk"#] {
            assert!(from_json(bad).is_none(), "{bad}");
        }
        for (old, new) in [
            ("1.5e0", "1e40"),
            ("1.5e0", "NaN"),
            ("\"cv\":2", "\"cv\":7"),
            ("\"k\":0", "\"k\":00"),
            ("\"k\":0", "\"t\":0"),
        ] {
            assert!(from_json(&good.replace(old, new)).is_none());
        }
    }

    #[test]
    fn learn_captures_one_event_and_auto_disarms() {
        let src = MidiSource {
            kind: SourceKind::Cc,
            channel: 16,
            number: 127,
        };
        set_learning(true);
        record_learn(src, 127);
        assert!(!is_learning());
        record_learn(src, 0);
        assert_eq!(take_learn(), Some((src, 127)));
        assert_eq!(take_learn(), None);
        set_learning(true);
        let msg = crate::midi_input::MidiMessage::PitchBend {
            channel: 6,
            value: 8192,
        };
        crate::midi_input::dispatch(msg, &mut crate::midi_input::ClockTracker::new(), 0);
        assert_eq!(
            take_learn(),
            Some((
                MidiSource {
                    kind: SourceKind::PitchBend,
                    channel: 7,
                    number: 0
                },
                64
            ))
        );
        set_learning(true);
        record_learn(src, 1);
        set_learning(false);
        assert_eq!(take_learn(), None);
    }

    #[test]
    fn active_table_mailbox_is_latest_wins() {
        let empty = MidiMapTable::new();
        set_active_table(empty);
        let mut table = empty;
        table.push(mapping(SourceKind::Cc, Curve::Linear, 42));
        set_active_table(table);
        assert_eq!(take_active_table().unwrap().slice(), table.slice());
        assert!(take_active_table().is_none());
    }
}
