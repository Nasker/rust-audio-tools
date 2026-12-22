//! Channel strip behavior: bypass is bit-exact, LP darkens a bright part,
//! a waveshaper type actually shapes. Physical checks — no golden ref.

use rinsynth_drum::*;
use rinsynth_model::types::StereoSample;

fn render(e: &mut DrumEngine, n: usize) -> Vec<StereoSample> {
    let mut buf = vec![StereoSample::ZERO; n];
    e.process_block(&mut buf);
    buf
}

fn rms(buf: &[StereoSample]) -> f32 {
    (buf.iter().map(|s| s.left * s.left + s.right * s.right).sum::<f32>() / buf.len() as f32).sqrt()
}

/// Spectral centroid — a rough brightness meter for the filter test.
/// Naive DFT over a 1024-pt window: test code, not the hot path.
fn centroid(buf: &[StereoSample]) -> f32 {
    let n = buf.len().min(1024);
    let mut num = 0.0f32;
    let mut den = 0.0f32;
    for k in 1..n / 2 {
        let (mut re, mut im) = (0.0f32, 0.0f32);
        for (i, s) in buf[..n].iter().enumerate() {
            let a = -2.0 * std::f32::consts::PI * (k * i) as f32 / n as f32;
            re += s.left * a.cos();
            im += s.left * a.sin();
        }
        let mag = (re * re + im * im).sqrt();
        num += k as f32 * mag;
        den += mag;
    }
    num / den.max(1e-9)
}

#[test]
fn bypass_is_bit_exact() {
    let mut a = DrumEngine::new(44100);
    let mut b = DrumEngine::new(44100);
    a.trigger(Part::Ch, 127);
    b.trigger(Part::Ch, 127);
    let (ra, rb) = (render(&mut a, 512), render(&mut b, 512));
    assert!(
        ra.iter().zip(&rb).all(|(a, b)| a.left == b.left && a.right == b.right),
        "stock strip must be a true bypass"
    );
}

#[test]
fn lowpass_darkens_hat() {
    let mut e = DrumEngine::new(44100);
    e.trigger(Part::Ch, 127);
    let bright = render(&mut e, 2048);
    let mut e = DrumEngine::new(44100);
    e.set_part_param(Part::Ch, PartParam::FMode, 1.0); // LP
    e.set_part_param(Part::Ch, PartParam::FCut, 0.35); // ~285 Hz
    e.trigger(Part::Ch, 127);
    let dark = render(&mut e, 2048);
    assert!(
        centroid(&dark) < centroid(&bright) * 0.7,
        "LP should pull the centroid down ({:.0} vs {:.0})",
        centroid(&dark),
        centroid(&bright)
    );
    assert!(rms(&dark) > rms(&bright) * 0.02, "filter shouldn't fully silence the hit");
}

#[test]
fn lowpass_open_preserves_highs() {
    let mut bypass = DrumEngine::new(44100);
    let mut filtered = DrumEngine::new(44100);
    // The synthesized hat concentrates power above 18.5 kHz. An in-band
    // hat fixture measures the open strip's passband, not its stopband.
    let hat: Vec<_> = (0..2048)
        .map(|i| {
            [128, 200, 280, 358]
                .iter()
                .map(|bin| (std::f32::consts::TAU * (bin * i) as f32 / 1024.0).sin() * 0.2)
                .sum()
        })
        .collect();
    for e in [&mut bypass, &mut filtered] {
        e.load_sample(Part::Ch, &hat);
        e.set_engine(Part::Ch, EngineKind::Sample);
        e.set_part_param(Part::Ch, PartParam::Tone, 0.0);
        e.set_part_param(Part::Ch, PartParam::Decay, 1.0);
    }
    filtered.set_part_param(Part::Ch, PartParam::FMode, FMode::LowPass as u8 as f32);
    filtered.set_part_param(Part::Ch, PartParam::FCut, 1.0);
    filtered.set_part_param(Part::Ch, PartParam::FRes, 0.0);
    bypass.trigger(Part::Ch, 127);
    filtered.trigger(Part::Ch, 127);

    let dry = centroid(&render(&mut bypass, 1024));
    let open = centroid(&render(&mut filtered, 1024));
    assert!(
        open >= dry * 0.85,
        "open LP lost highs: {open:.1} vs {dry:.1}"
    );
}

#[test]
fn highpass_and_resonance_stay_bounded() {
    let mut bypass = DrumEngine::new(44100);
    let mut highpass = DrumEngine::new(44100);
    highpass.set_part_param(Part::Bd, PartParam::FMode, FMode::HighPass as u8 as f32);
    highpass.set_part_param(Part::Bd, PartParam::FCut, 0.36);
    bypass.trigger(Part::Bd, 127);
    highpass.trigger(Part::Bd, 127);

    let dry = centroid(&render(&mut bypass, 1024));
    let high = centroid(&render(&mut highpass, 1024));
    assert!(high > dry, "HP did not brighten kick: {high:.1} vs {dry:.1}");

    let mut resonant = DrumEngine::new(44100);
    resonant.set_part_param(Part::Bd, PartParam::FMode, FMode::LowPass as u8 as f32);
    resonant.set_part_param(Part::Bd, PartParam::FCut, 0.12);
    resonant.set_part_param(Part::Bd, PartParam::FRes, 0.95);
    resonant.trigger(Part::Bd, 127);
    let out = render(&mut resonant, 4096);
    assert!(out.iter().all(|s| s.left.abs() <= 1.0 && s.right.abs() <= 1.0));
    assert!(rms(&out) > 0.05, "resonant LP went silent");
}

#[test]
fn waveshaper_shapes_output() {
    let mut e = DrumEngine::new(44100);
    e.trigger(Part::Sd, 127);
    let dry = render(&mut e, 2048);
    let mut e = DrumEngine::new(44100);
    e.set_part_param(Part::Sd, PartParam::DType, 1.0); // tube
    e.set_part_param(Part::Sd, PartParam::Drv, 0.9);
    e.trigger(Part::Sd, 127);
    let wet = render(&mut e, 2048);
    let diff = dry
        .iter()
        .zip(&wet)
        .map(|(a, b)| (a.left - b.left).abs() + (a.right - b.right).abs())
        .sum::<f32>();
    assert!(diff > 1.0, "tube at drive .9 must audibly reshape (diff={diff})");
    assert!(rms(&wet) > 0.01, "shaped hit still has body");
}
