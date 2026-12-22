//! Host-side sanity tests for the drum engine. No golden reference exists
//! for these models — the checks are physical: voices make sound when
//! triggered, decay roughly at the rate their params claim, spectra land
//! in the right band, the sequencer fires on exact sample offsets, and
//! choke groups cut each other.

use rinsynth_drum::{
    DrumEngine, EngineKind, FxKind, Part, PartParam, Transport, PATTERN_COUNT, STEPS,
};
use rinsynth_model::types::StereoSample;

const SR: u32 = 44100;

fn render(e: &mut DrumEngine, n: usize) -> Vec<StereoSample> {
    let mut buf = vec![StereoSample::ZERO; n];
    e.process_block(&mut buf);
    buf
}

fn rms(buf: &[StereoSample]) -> f32 {
    let s: f32 = buf
        .iter()
        .map(|x| x.left * x.left + x.right * x.right)
        .sum::<f32>();
    (s / (2 * buf.len()) as f32).sqrt()
}

fn peak(buf: &[StereoSample]) -> f32 {
    buf.iter()
        .map(|x| x.left.abs().max(x.right.abs()))
        .fold(0.0, f32::max)
}

/// Dominant frequency via zero crossings on the left channel.
fn dominant_hz(buf: &[StereoSample]) -> f32 {
    let mut crossings = 0usize;
    let mut last = buf[0].left;
    for s in buf.iter().skip(1) {
        if last <= 0.0 && s.left > 0.0 {
            crossings += 1;
        }
        last = s.left;
    }
    crossings as f32 * SR as f32 / buf.len() as f32
}

#[test]
fn every_part_makes_sound() {
    for i in 0..12 {
        let mut e = DrumEngine::new(SR);
        let part = Part::from_index(i).unwrap();
        e.trigger(part, 127);
        let buf = render(&mut e, SR as usize / 4);
        assert!(
            peak(&buf) > 0.05,
            "part {i} ({}) produced no output",
            rinsynth_drum::PART_NAMES[i]
        );
    }
}

#[test]
fn voices_decay_to_silence() {
    let mut e = DrumEngine::new(SR);
    e.set_part_param(Part::Bd, PartParam::Decay, 0.15); // ~short
    e.trigger(Part::Bd, 127);
    render(&mut e, SR as usize / 2); // let it decay
    let tail = render(&mut e, SR as usize / 4);
    assert!(rms(&tail) < 1e-3, "kick tail still sounding: {}", rms(&tail));
}

#[test]
fn kick_is_low() {
    let mut e = DrumEngine::new(SR);
    e.trigger(Part::Bd, 127);
    let buf = render(&mut e, SR as usize / 4);
    let f = dominant_hz(&buf);
    // Kick body should live in 35..150 Hz territory.
    assert!(f > 30.0 && f < 200.0, "kick dominant freq {f} Hz");
}

#[test]
fn hat_is_brighter_than_kick() {
    let mut e = DrumEngine::new(SR);
    e.trigger(Part::Bd, 127);
    let kick = render(&mut e, SR as usize / 4);
    let mut e = DrumEngine::new(SR);
    e.trigger(Part::Ch, 127);
    let hat = render(&mut e, SR as usize / 4);
    assert!(
        dominant_hz(&hat) > dominant_hz(&kick) * 4.0,
        "hat {}Hz vs kick {}Hz",
        dominant_hz(&hat),
        dominant_hz(&kick)
    );
}

#[test]
fn hats_choke_each_other() {
    let mut e = DrumEngine::new(SR);
    e.set_part_param(Part::Oh, PartParam::Decay, 1.0); // longest
    e.trigger(Part::Oh, 127);
    render(&mut e, SR as usize / 20); // OH ringing
    e.trigger(Part::Ch, 127);
    // OH's tail is collapsed by the choke: after ~50ms only CH's short
    // burst remains.
    render(&mut e, SR as usize / 10);
    let later = render(&mut e, SR as usize / 10);
    assert!(rms(&later) < 0.02, "open hat still ringing after choke");
}

#[test]
fn velocity_scales_level() {
    let render_vel = |vel| {
        let mut e = DrumEngine::new(SR);
        e.trigger(Part::Sd, vel);
        peak(&render(&mut e, SR as usize / 8))
    };
    let soft = render_vel(30);
    let hard = render_vel(127);
    assert!(hard > soft * 1.4, "vel127 {hard} vs vel30 {soft}");
}

#[test]
fn pan_pulls_stereo() {
    let mut e = DrumEngine::new(SR);
    e.set_part_param(Part::Rs, PartParam::Pan, 0.0); // hard left
    e.trigger(Part::Rs, 127);
    let buf = render(&mut e, SR as usize / 20);
    let l: f32 = buf.iter().map(|s| s.left.abs()).sum();
    let r: f32 = buf.iter().map(|s| s.right.abs()).sum();
    assert!(l > r * 5.0, "hard-left pan leaked right: l={l} r={r}");
}

#[test]
fn sample_voice_plays_back() {
    let mut e = DrumEngine::new(SR);
    let data: Vec<f32> = (0..4410)
        .map(|i| (i as f32 * 0.05).sin())
        .collect();
    e.load_sample(Part::Cb, &data);
    e.set_engine(Part::Cb, EngineKind::Sample);
    e.trigger(Part::Cb, 127);
    let buf = render(&mut e, 2000);
    assert!(peak(&buf) > 0.3);
}

#[test]
fn sample_voice_silent_without_data() {
    let mut e = DrumEngine::new(SR);
    e.set_engine(Part::Cb, EngineKind::Sample);
    e.trigger(Part::Cb, 127);
    let buf = render(&mut e, 2000);
    assert_eq!(peak(&buf), 0.0);
}

#[test]
fn sequencer_fires_on_schedule() {
    let mut e = DrumEngine::new(SR);
    e.seq.set_bpm(120.0); // 16th = 5512.5 samples
    e.seq.set_step(0, 0, 127); // BD on step 0
    e.seq.transport(Transport::Start);
    let buf = render(&mut e, 12000);
    // First hit must land at sample 0.
    assert!(buf[0].left.abs() > 0.0 || buf[1].left.abs() > 0.0);
    // ~125ms window should contain exactly one more hit at ~5512.
    let rms_1k: f32 = {
        let s: f32 = buf[5450..5600]
            .iter()
            .map(|x| x.left * x.left)
            .sum::<f32>();
        (s / 150.0).sqrt()
    };
    assert!(rms_1k > 0.01, "no second hit near step 1");
}

#[test]
fn sequencer_transport_and_pattern_bank() {
    let mut e = DrumEngine::new(SR);
    assert_eq!(PATTERN_COUNT, 8);
    assert_eq!(STEPS, 16);
    e.seq.set_step(1, 4, 100);
    assert_eq!(e.seq.step_vel(1, 4), 100);
    e.seq.pattern_idx = 3;
    assert_eq!(e.seq.step_vel(1, 4), 0); // other pattern unaffected
    e.seq.transport(Transport::Start);
    assert!(e.seq.playing());
    e.seq.transport(Transport::Stop);
    assert!(!e.seq.playing());
}

#[test]
fn send_fx_wets_the_bus() {
    let mut e = DrumEngine::new(SR);
    e.set_fx_kind(0, FxKind::Delay);
    e.set_fx_param(0, 0, 0.05); // short time
    e.set_fx_param(0, 1, 0.4); // feedback
    e.set_part_param(Part::Sd, PartParam::Send, 1.0);
    e.trigger(Part::Sd, 127);
    let buf = render(&mut e, SR as usize / 2);
    // With a delay send, energy persists past the dry decay.
    let late: f32 = buf[12000..]
        .iter()
        .map(|s| s.left.abs())
        .fold(0.0, f32::max);
    assert!(late > 0.005, "delay send produced no tail");
}

#[test]
fn master_drive_clips_softly() {
    let mut e = DrumEngine::new(SR);
    e.set_drive(1.0);
    for i in 0..12 {
        e.trigger(Part::from_index(i).unwrap(), 127);
    }
    let buf = render(&mut e, 4000);
    assert!(peak(&buf) <= 1.0, "soft clip leaked above 1.0");
}

#[test]
fn master_bus_preserves_stereo_image_under_limiting() {
    let make_bus = |loud_left| {
        let mut e = DrumEngine::new(SR);
        e.set_drive(0.85);
        for (part, pan, sample) in [(Part::Cb, 1.0, -0.035), (Part::Rs, 0.0, -1.0)] {
            e.load_sample(part, &[sample; 1024]);
            e.set_engine(part, EngineKind::Sample);
            e.set_part_param(part, PartParam::Pan, pan);
            e.set_part_param(part, PartParam::Level, 1.0);
            e.set_part_param(part, PartParam::Tone, 0.0);
            e.set_part_param(part, PartParam::Decay, 1.0);
            if part == Part::Cb || loud_left {
                e.trigger(part, 127);
            }
        }
        e
    };
    let mut linked = make_bus(true);
    let mut quiet_right_only = make_bus(false);
    let out = render(&mut linked, 512);
    let reference = render(&mut quiet_right_only, 512);
    assert!(out.iter().all(|s| s.left.abs() <= 1.0 && s.right.abs() <= 1.0));

    let left: f32 = out[256..].iter().map(|s| s.left.abs()).sum();
    let right: f32 = out[256..].iter().map(|s| s.right.abs()).sum();
    let reference_right: f32 = reference[256..].iter().map(|s| s.right.abs()).sum();
    assert!(
        left > right * 5.0,
        "hard-panned signal lost separation: {left} vs {right}"
    );
    assert!(
        right > 0.0 && right < reference_right * 0.97,
        "right channel did not follow the left channel's gain reduction: {right} vs {reference_right}"
    );
}

#[test]
fn midi_note_map_hits_all_parts() {
    let mut hit = [false; 12];
    for note in 0..128u8 {
        if let Some(p) = Part::from_midi_note(note) {
            hit[p as usize] = true;
        }
    }
    assert!(hit.iter().all(|&h| h), "unmapped parts: {hit:?}");
}
