use rinsynth_drum::*;
use rinsynth_model::types::StereoSample;

fn rms(buf: &[StereoSample]) -> f32 {
    (buf.iter().map(|s| s.left * s.left + s.right * s.right).sum::<f32>() / buf.len() as f32).sqrt()
}

#[test]
fn send_fx_audibly_changes_output() {
    // baseline: clap + long decay, no FX
    let mut dry = DrumEngine::new(44100);
    dry.set_part_param(Part::Cp, PartParam::Decay, 0.8);
    dry.trigger(Part::Cp, 127);
    let mut b1 = [StereoSample::ZERO; 44100 / 4];
    dry.process_block(&mut b1);

    // same hit, send=1 into a reverb slot
    let mut wet = DrumEngine::new(44100);
    wet.set_part_param(Part::Cp, PartParam::Decay, 0.8);
    wet.set_part_param(Part::Cp, PartParam::Send, 1.0);
    wet.set_fx_kind(0, FxKind::Reverb);
    wet.trigger(Part::Cp, 127);
    let mut b2 = [StereoSample::ZERO; 44100 / 4];
    wet.process_block(&mut b2);

    println!("dry rms={} wet rms={}", rms(&b1), rms(&b2));
    // the wet version should carry extra tail energy late in the block
    let tail_dry = rms(&b1[8000..]);
    let tail_wet = rms(&b2[8000..]);
    println!("tail dry={} tail wet={}", tail_dry, tail_wet);
    assert!(tail_wet > tail_dry * 1.2, "reverb added no audible tail");
}
