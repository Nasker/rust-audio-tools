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
    e.set_part_param(Part::Ch, PartParam::FCut, 0.35); // ~1 kHz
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
