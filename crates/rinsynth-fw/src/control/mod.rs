//! Transport-neutral event delivery and immutable preset catalog.
//!
//! Core 0 adapters may enqueue under a producer mutex. The audio task claims
//! each receiver once and consumes without locking. Preset and clock requests
//! remain latest-value mailboxes, preserving the existing delivery semantics.
//! The app-typed command ring (e.g. `SynthCommand`) lives in each firmware,
//! built on `queue::Queue`.

pub mod presets;
pub mod queue;
pub mod state;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use queue::{Consumer, Queue};
use rinsynth_model::event::{SynthEvent, SynthEventKind};
pub use state::*;

const EVENT_RING_CAP: usize = 128;

#[derive(Clone, Copy, Debug)]
pub struct RoutedEvent {
    pub event: SynthEvent,
    pub channel: u8,
}

static EVENTS: Queue<RoutedEvent, EVENT_RING_CAP> = Queue::new(RoutedEvent {
    event: SynthEvent {
        kind: SynthEventKind::NoteOff,
        note: 0,
        velocity: 0.0,
    },
    channel: 0,
});
static SEEN: AtomicBool = AtomicBool::new(false);
static EVENT_COUNT: AtomicUsize = AtomicUsize::new(0);
static PENDING_PROG: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Pending BPM estimated from incoming USB-MIDI Timing Clock (0xF8, 24 PPQN).
/// `u32::MAX` means no new clock update since last audio-task poll.
static PENDING_CLOCK_BPM: AtomicU32 = AtomicU32::new(u32::MAX);

/// Realtime MIDI bytes (0xF8 clock / 0xFA start / 0xFB continue / 0xFC stop)
/// for apps that run a sequencer. Pushed by input adapters alongside the
/// BPM estimator; sibling synths never drain it — dead-cheap to leave on.
static RT_QUEUE: Queue<u8, 64> = Queue::new(0);

pub fn push_rt_byte(b: u8) {
    RT_QUEUE.push(b);
}

pub type RtReceiver = Consumer<'static, u8, 64>;

pub fn rt_receiver() -> Option<RtReceiver> {
    RT_QUEUE.take_consumer()
}

pub struct EventReceiver(Consumer<'static, RoutedEvent, EVENT_RING_CAP>);

impl EventReceiver {
    pub fn pop(&mut self) -> Option<SynthEvent> {
        self.pop_routed().map(|r| r.event)
    }

    pub fn pop_routed(&mut self) -> Option<RoutedEvent> {
        self.0.pop()
    }
}

pub fn event_receiver() -> Option<EventReceiver> {
    EVENTS.take_consumer().map(EventReceiver)
}

pub fn dropped_events() -> usize {
    EVENTS.dropped()
}

/// Realtime bytes dropped on a full RT queue — clock/transport loss shows
/// up here when the consumer can't keep up.
pub fn dropped_rt_bytes() -> usize {
    RT_QUEUE.dropped()
}

/// Enqueue a note/control event and mark live input, cancelling the boot demo.
/// Overflow still drops new events; NoteOff recovery is a separate policy change.
pub fn push_event(ev: SynthEvent) {
    SEEN.store(true, Ordering::Relaxed);
    EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
    EVENTS.push(RoutedEvent { event: ev, channel: 0 });
}

/// USB traffic cancels the demo on NoteOn only; browser input cancels on any event.
pub fn push_midi_event(ev: SynthEvent) {
    push_midi_event_ch(ev, 0);
}

pub fn push_midi_event_ch(ev: SynthEvent, channel: u8) {
    if matches!(ev.kind, SynthEventKind::NoteOn) {
        SEEN.store(true, Ordering::Relaxed);
    }
    EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
    EVENTS.push(RoutedEvent { event: ev, channel });
}

pub fn record_program_change(prog: u8) {
    set_program_change(prog);
    EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn midi_seen() -> bool {
    SEEN.load(Ordering::Relaxed)
}
pub fn event_count() -> usize {
    EVENT_COUNT.load(Ordering::Relaxed)
}

/// Latest request wins; selecting a preset alone does not cancel the boot demo.
pub fn set_program_change(prog: u8) {
    PENDING_PROG.store(prog as usize, Ordering::Release);
}
pub fn take_program_change() -> Option<u8> {
    let value = PENDING_PROG.swap(usize::MAX, Ordering::AcqRel);
    (value != usize::MAX).then_some(value as u8)
}

pub fn set_clock_bpm(bpm: f32) {
    PENDING_CLOCK_BPM.store(bpm.to_bits(), Ordering::Release);
}
pub fn take_clock_bpm() -> Option<f32> {
    let bits = PENDING_CLOCK_BPM.swap(u32::MAX, Ordering::AcqRel);
    (bits != u32::MAX).then_some(f32::from_bits(bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_mailboxes_and_demo_cancellation_keep_existing_semantics() {
        let mut receiver = event_receiver().unwrap();
        set_program_change(2);
        record_program_change(7);
        assert_eq!(take_program_change(), Some(7));
        assert_eq!(take_program_change(), None);
        assert_eq!(event_count(), 1);
        assert!(!midi_seen());
        push_midi_event(SynthEvent::note_off(60));
        assert!(!midi_seen());
        push_event(SynthEvent::note_off(61));
        assert!(midi_seen());
        assert_eq!(event_count(), 3);
        assert_eq!(receiver.pop().unwrap().note, 60);
        assert_eq!(receiver.pop().unwrap().note, 61);
        push_midi_event_ch(SynthEvent::note_on_midi(62, 127), 16);
        let routed = receiver.pop_routed().unwrap();
        assert_eq!(routed.channel, 16);
        assert_eq!(routed.event.note, 62);
        assert!(receiver.pop().is_none());
        set_clock_bpm(120.0);
        set_clock_bpm(132.5);
        assert_eq!(take_clock_bpm(), Some(132.5));
        assert_eq!(take_clock_bpm(), None);
    }
}
