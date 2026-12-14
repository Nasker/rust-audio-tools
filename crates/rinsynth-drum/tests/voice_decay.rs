use rinsynth_drum::{DrumEngine, Part, PART_COUNT, PART_NAMES};
use rinsynth_model::types::StereoSample;

#[test]
fn all_voices_silence_within_10s() {
    let mut e = DrumEngine::new(44100);
    let mut buf = [StereoSample::ZERO; 256];
    for i in 0..PART_COUNT {
        let p = Part::from_index(i).unwrap();
        e.trigger(p, 127);
        for _ in 0..(44100 * 10 / 256) {
            e.process_block(&mut buf);
        }
        assert_eq!(e.active_voices(), 0, "{} still active after 10 s", PART_NAMES[i]);
    }
}
