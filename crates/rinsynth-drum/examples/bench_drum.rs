use rinsynth_drum::*;
use rinsynth_model::types::StereoSample;
use std::time::Instant;

fn main() {
    let mut e = DrumEngine::new(44100);
    // worst-case-ish: all 12 parts active at once
    for i in 0..PART_COUNT { e.trigger(Part::from_index(i).unwrap(), 127); }
    // longest decays
    for i in 0..PART_COUNT {
        e.set_part_param(Part::from_index(i).unwrap(), PartParam::Decay, 1.0);
        e.trigger(Part::from_index(i).unwrap(), 127);
    }
    // plus all three FX slots busy (the priciest combo)
    e.set_fx_kind(0, FxKind::Delay);
    e.set_fx_kind(1, FxKind::Reverb);
    e.set_fx_kind(2, FxKind::Distortion);

    let mut buf = [StereoSample::ZERO; 256];
    let n = 1720; // ~10 s
    let t = Instant::now();
    for _ in 0..n { e.process_block(&mut buf); }
    let el = t.elapsed();
    println!("avg {:.1} us/block ({} blocks, all parts + 3 FX)", el.as_micros() as f64 / n as f64, n);
}
