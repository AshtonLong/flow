//! Notices that the user has finished speaking, for a recording no key is held for.

use flow_core::types::SAMPLE_RATE;

/// 20 ms.
const FRAME: usize = SAMPLE_RATE as usize / 50;
/// Speech this long comes first: a click or a cough is not something said.
const MIN_SPEECH: usize = SAMPLE_RATE as usize * 3 / 10;
/// Quiet for this long after it. People stop to think for a second or so.
const PAUSE: usize = SAMPLE_RATE as usize * 2;
/// The quietest speech, as an RMS level: what noise suppression leaves is below it.
const FLOOR: f32 = 0.008;
/// The same, next to the loudest sound of late. In a steady noise nothing is
/// this much quieter, and the recording goes on until the user ends it.
const QUIET: f32 = 0.12;
/// How much of the loudest level is left a frame later: half after about three seconds.
const FADE: f32 = 0.995;

#[derive(Default)]
pub struct Pause {
    loudest: f32,
    /// Samples of speech, and of quiet since the last of it.
    speech: usize,
    quiet: usize,
}

impl Pause {
    /// Takes in more audio. True once the user has spoken and then paused.
    pub fn hear(&mut self, pcm: &[f32]) -> bool {
        for frame in pcm.chunks(FRAME) {
            let level = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
            self.loudest = level.max(self.loudest * FADE);
            if level > FLOOR && level > self.loudest * QUIET {
                self.speech += frame.len();
                self.quiet = 0;
            } else {
                self.quiet += frame.len();
            }
        }
        self.speech >= MIN_SPEECH && self.quiet >= PAUSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: usize = SAMPLE_RATE as usize;

    /// A tone, in the chunks a microphone delivers; whether it was over at some point.
    fn hear(pause: &mut Pause, level: f32, samples: usize) -> bool {
        let tone: Vec<f32> = (0..samples).map(|i| (i as f32 * 0.3).sin() * level).collect();
        tone.chunks(700).any(|chunk| pause.hear(chunk))
    }

    #[test]
    fn is_over_after_speech_and_a_pause() {
        let mut pause = Pause::default();
        assert!(!hear(&mut pause, 0.001, 10 * SECOND), "nothing said yet");
        assert!(!hear(&mut pause, 0.2, SECOND));
        assert!(!hear(&mut pause, 0.001, SECOND), "only thinking");
        assert!(!hear(&mut pause, 0.05, SECOND), "goes on, more quietly");
        assert!(hear(&mut pause, 0.001, 2 * SECOND + FRAME));
    }

    #[test]
    fn a_click_is_not_speech_and_noise_is_not_a_pause() {
        let mut pause = Pause::default();
        assert!(!hear(&mut pause, 0.5, SECOND / 10));
        assert!(!hear(&mut pause, 0.001, 5 * SECOND));
        assert!(!hear(&mut pause, 0.2, SECOND));
        assert!(!hear(&mut pause, 0.04, 5 * SECOND));
    }

    #[test]
    fn does_not_cut_into_real_speech() {
        let jfk = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/fixtures/jfk.wav");
        let speech = crate::test_mode::read_wav(std::path::Path::new(jfk)).unwrap();
        for gain in [0.3, 1.0] {
            let mut pause = Pause::default();
            let audio: Vec<f32> = speech.iter().map(|s| s * gain).collect();
            assert!(!audio.chunks(700).any(|chunk| pause.hear(chunk)), "at {gain}");
            assert!(hear(&mut pause, 0.001, 2 * SECOND + FRAME));
        }
    }
}
