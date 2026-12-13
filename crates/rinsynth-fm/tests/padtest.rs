#[test]
fn warm_pad_sustain_level() {
    use rinsynth_fm::{factory_bank, FmEngine};
    use rinsynth_model::event::SynthEvent;
    let mut e = FmEngine::new(6, 44100);
    let p = &factory_bank()[5];
    e.apply_preset(p);
    for n in [60u8, 64, 67, 72, 76] {
        e.receive_event(SynthEvent::note_on_midi(n, 108));
    }
    let mut peak_sus = 0.0f32;
    for i in 0..(44100 * 3) {
        let s = e.next_sample_stereo();
        if i > 44100 * 2 {
            peak_sus = peak_sus.max(s.left.abs());
        }
    }
    eprintln!("sustain peak={peak_sus} voices={}", e.active_voice_count());
    assert!(peak_sus > 0.01, "sustain is near-silent");
}
