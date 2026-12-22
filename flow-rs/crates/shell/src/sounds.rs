//! The start and stop sounds (`blip` and `playTransition` in overlay/main.ts):
//! a sine whose pitch glides exponentially, with an 8 ms fade-in and an
//! exponential fade-out. Synthesised once into an in-memory WAV and played
//! asynchronously; sounds are a nicety and never block or fail loudly.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use flow_core::types::OverlayPhase;

const RATE: u32 = 48_000;

/// One blip as samples: Web Audio's oscillator, frequency ramp and gain envelope.
pub fn synthesize(from: f32, to: f32, ms: f32, volume: f32) -> Vec<f32> {
    let rate = RATE as f64;
    let (from, to) = (from.max(1.0) as f64, to.max(1.0) as f64);
    let ramp = (ms as f64 / 1000.0).max(0.009);
    let volume = volume as f64;
    // osc.stop(t + ms / 1000 + 0.02)
    let n = ((ramp + 0.02) * rate).ceil() as usize;
    let mut phase = 0.0f64;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / rate;
        // exponentialRampToValueAtTime(to, t + ms / 1000)
        let freq = if t < ramp { from * (to / from).powf(t / ramp) } else { to };
        // setValueAtTime(0) → linearRamp(volume, 8 ms) → exponentialRamp(0.0001, ms)
        let gain = if t < 0.008 {
            volume * t / 0.008
        } else if t < ramp {
            volume * (0.0001 / volume).powf((t - 0.008) / (ramp - 0.008))
        } else {
            0.0001
        };
        out.push((phase.sin() * gain) as f32);
        phase = (phase + std::f64::consts::TAU * freq / rate) % std::f64::consts::TAU;
    }
    out
}

/// 16-bit mono PCM WAV.
pub fn wav(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
    }
    out
}

/// Synthesised sounds by parameters. Playback reads the buffer asynchronously,
/// so each lives for the rest of the process (there are three).
static CACHE: LazyLock<Mutex<HashMap<[u32; 4], &'static [u8]>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Plays a blip gliding from `from` Hz to `to` Hz over `ms`, at `volume`
/// (0.05 in the TS default).
pub fn blip(from: f32, to: f32, ms: f32, volume: f32) {
    let key = [from.to_bits(), to.to_bits(), ms.to_bits(), volume.to_bits()];
    let sound = {
        let Ok(mut cache) = CACHE.lock() else { return };
        *cache.entry(key).or_insert_with(|| Box::leak(wav(&synthesize(from, to, ms, volume)).into_boxed_slice()))
    };
    play(sound);
}

/// The sound for a phase change, if any: up for listening, down for
/// transcribing, low for an error.
pub fn transition_sound(previous: OverlayPhase, next: OverlayPhase) -> Option<(f32, f32, f32, f32)> {
    if next == OverlayPhase::Listening && previous != OverlayPhase::Listening {
        Some((520.0, 780.0, 90.0, 0.05))
    } else if previous == OverlayPhase::Listening && next == OverlayPhase::Transcribing {
        Some((700.0, 480.0, 90.0, 0.05))
    } else if next == OverlayPhase::Error {
        Some((300.0, 200.0, 180.0, 0.06))
    } else {
        None
    }
}

/// `playTransition`
pub fn play_transition(previous: OverlayPhase, next: OverlayPhase) {
    if let Some((from, to, ms, volume)) = transition_sound(previous, next) {
        blip(from, to, ms, volume);
    }
}

#[cfg(windows)]
fn play(sound: &'static [u8]) {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;
    // SAFETY: with SND_MEMORY the "name" is the WAV image, which is 'static.
    let ok = unsafe { PlaySoundW(PCWSTR(sound.as_ptr().cast()), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT) };
    if !ok.as_bool() {
        log::debug!(target: "overlay", "sound did not play");
    }
}

#[cfg(target_os = "linux")]
fn play(sound: &'static [u8]) {
    linux::play(sound);
}

#[cfg(not(any(windows, target_os = "linux")))]
fn play(_sound: &'static [u8]) {}

/// Playback on the default output device. Each sound opens its own stream on a
/// short-lived thread, so nothing is held (or heard by the sound server)
/// between sounds.
#[cfg(target_os = "linux")]
mod linux {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{BufferSize, FromSample, SampleFormat, SizedSample, SupportedBufferSize};
    use crossbeam_channel::{Sender, bounded};

    use super::RATE;

    /// How long the device may take to ask for the whole sound beyond its length.
    const PATIENCE: Duration = Duration::from_secs(2);
    /// Lets the device play what it has buffered before the stream is closed.
    const DRAIN: Duration = Duration::from_millis(250);

    /// The newest sound's number. A new sound cuts off the previous one, as
    /// `PlaySound` does.
    static NEWEST: AtomicU64 = AtomicU64::new(0);

    pub(super) fn play(sound: &'static [u8]) {
        let number = NEWEST.fetch_add(1, Ordering::Relaxed) + 1;
        let thread = std::thread::Builder::new().name("flow-sound".into()).spawn(move || {
            if let Err(err) = play_now(sound, number) {
                log::debug!(target: "overlay", "sound did not play: {err}");
            }
        });
        if let Err(err) = thread {
            log::debug!(target: "overlay", "sound did not play: {err}");
        }
    }

    fn play_now(sound: &[u8], number: u64) -> Result<(), cpal::Error> {
        let Some(device) = cpal::default_host().default_output_device() else {
            log::debug!(target: "overlay", "no output device for sounds");
            return Ok(());
        };
        let config = device.default_output_config()?;
        let format = config.sample_format();
        // PulseAudio's own default is two seconds, too long for a beep.
        let buffer_size = match *config.buffer_size() {
            SupportedBufferSize::Range { min, max } => {
                BufferSize::Fixed((config.sample_rate() / 50).clamp(min, max.max(min)))
            }
            SupportedBufferSize::Unknown => BufferSize::Default,
        };
        let config = cpal::StreamConfig { buffer_size, ..config.config() };
        let samples = resample(&wav_samples(sound), RATE, config.sample_rate);
        let length = Duration::from_secs_f64(samples.len() as f64 / f64::from(config.sample_rate.max(1)));
        let (done, finished) = bounded(1);
        let voice = Voice { samples, next: 0, number, done: Some(done) };
        let stream = match format {
            SampleFormat::F32 => open::<f32>(&device, config, voice)?,
            SampleFormat::F64 => open::<f64>(&device, config, voice)?,
            SampleFormat::I16 => open::<i16>(&device, config, voice)?,
            SampleFormat::U16 => open::<u16>(&device, config, voice)?,
            SampleFormat::I24 => open::<cpal::I24>(&device, config, voice)?,
            SampleFormat::I32 => open::<i32>(&device, config, voice)?,
            SampleFormat::U8 => open::<u8>(&device, config, voice)?,
            other => {
                log::debug!(target: "overlay", "sounds do not support {other} output");
                return Ok(());
            }
        };
        stream.play()?;
        if finished.recv_timeout(length + PATIENCE).is_ok() {
            std::thread::sleep(length + DRAIN);
        }
        Ok(())
    }

    /// A sound being played, on the device's audio thread.
    struct Voice {
        samples: Vec<f32>,
        next: usize,
        number: u64,
        /// Reports once that every sample was handed over.
        done: Option<Sender<()>>,
    }

    impl Voice {
        /// Fills interleaved frames with the sound on every channel, then silence.
        fn fill<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], channels: usize) {
            if NEWEST.load(Ordering::Relaxed) != self.number {
                self.next = self.samples.len();
            }
            for frame in out.chunks_mut(channels.max(1)) {
                let sample = self.samples.get(self.next).copied().unwrap_or(0.0);
                self.next += 1;
                frame.fill(T::from_sample(sample));
            }
            if self.next >= self.samples.len()
                && let Some(done) = self.done.take()
            {
                let _ = done.try_send(());
            }
        }
    }

    fn open<T: SizedSample + FromSample<f32>>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        mut voice: Voice,
    ) -> Result<cpal::Stream, cpal::Error> {
        let channels = usize::from(config.channels);
        device.build_output_stream::<T, _, _>(
            config,
            move |out, _| voice.fill(out, channels),
            |err| log::debug!(target: "overlay", "sound output: {err}"),
            None,
        )
    }

    /// The samples of a WAV made by [`super::wav`].
    fn wav_samples(wav: &[u8]) -> Vec<f32> {
        let data = wav.get(44..).unwrap_or_default();
        data.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32767.0).collect()
    }

    /// Linear interpolation: the sounds are sines far below either rate.
    fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
        if from == to || to == 0 {
            return samples.to_vec();
        }
        let step = f64::from(from) / f64::from(to);
        let n = (samples.len() as f64 / step).ceil() as usize;
        let at = |i: usize| samples.get(i).copied().unwrap_or(0.0);
        (0..n)
            .map(|i| {
                let pos = i as f64 * step;
                let (i, t) = (pos as usize, pos.fract() as f32);
                at(i) * (1.0 - t) + at(i + 1) * t
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn voice(samples: &[f32], number: u64) -> (Voice, crossbeam_channel::Receiver<()>) {
            let (done, finished) = bounded(1);
            (Voice { samples: samples.to_vec(), next: 0, number, done: Some(done) }, finished)
        }

        /// One test, as the voices share the counter.
        #[test]
        fn fills_every_channel_then_silence_and_yields_to_a_newer_sound() {
            let number = NEWEST.fetch_add(1, Ordering::Relaxed) + 1;
            let (mut v, finished) = voice(&[0.5, -0.5, 0.25], number);
            let mut out = [9.0f32; 4];
            v.fill(&mut out, 2);
            assert_eq!(out, [0.5, 0.5, -0.5, -0.5]);
            assert!(finished.try_recv().is_err());
            v.fill(&mut out, 2);
            assert_eq!(out, [0.25, 0.25, 0.0, 0.0]);
            assert!(finished.try_recv().is_ok());

            let (mut old, finished) = voice(&[0.5; 100], number);
            NEWEST.fetch_add(1, Ordering::Relaxed);
            old.fill(&mut out, 1);
            assert_eq!(out, [0.0; 4]);
            assert!(finished.try_recv().is_ok());
        }

        #[test]
        #[ignore = "plays the start sound; needs an output device"]
        fn plays_on_the_default_device() {
            let sound = super::super::wav(&super::super::synthesize(520.0, 780.0, 90.0, 0.05));
            assert!(cpal::default_host().default_output_device().is_some());
            let start = std::time::Instant::now();
            let number = NEWEST.fetch_add(1, Ordering::Relaxed) + 1;
            play_now(&sound, number).expect("plays");
            // Not the patience: the device took every sample.
            assert!(start.elapsed() < PATIENCE, "{:?}", start.elapsed());
        }

        #[test]
        fn wav_samples_round_trip() {
            let read = wav_samples(&super::super::wav(&[0.0, 0.5, -0.5]));
            assert_eq!(read.len(), 3);
            assert!((read[1] - 0.5).abs() < 1e-4 && (read[2] + 0.5).abs() < 1e-4);
            assert!(wav_samples(b"RIFF").is_empty());
        }

        #[test]
        fn resampling_keeps_length_and_level() {
            let blip = super::super::synthesize(520.0, 780.0, 90.0, 0.05);
            assert_eq!(resample(&blip, RATE, RATE), blip);
            let out = resample(&blip, RATE, 44_100);
            let expected = blip.len() as f64 * 44_100.0 / f64::from(RATE);
            assert!((out.len() as f64 - expected).abs() <= 1.0);
            let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(peak <= 0.05 + 1e-6 && peak > 0.045, "peak {peak}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blip_follows_the_envelope() {
        let s = synthesize(520.0, 780.0, 90.0, 0.05);
        assert_eq!(s.len(), (0.11f64 * 48_000.0).ceil() as usize);
        let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak <= 0.05 + 1e-6 && peak > 0.04, "peak {peak}");
        // Silent at the start, fully faded by the end of the ramp.
        assert_eq!(s[0], 0.0);
        assert!(s[(0.095 * 48_000.0) as usize..].iter().all(|v| v.abs() <= 0.0001 + 1e-7));
    }

    #[test]
    fn pitch_glides_up_for_listening() {
        let s = synthesize(520.0, 780.0, 90.0, 0.05);
        // Zero crossings early vs late: the later part is higher.
        let crossings = |a: &[f32]| a.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        let early = crossings(&s[480..1920]);
        let late = crossings(&s[2400..3840]);
        assert!(late > early, "{early} vs {late}");
    }

    #[test]
    fn transitions_match_main_ts() {
        use OverlayPhase::*;
        assert_eq!(transition_sound(Hidden, Listening), Some((520.0, 780.0, 90.0, 0.05)));
        assert_eq!(transition_sound(Listening, Listening), None);
        assert_eq!(transition_sound(Listening, Transcribing), Some((700.0, 480.0, 90.0, 0.05)));
        assert_eq!(transition_sound(Hidden, Transcribing), None);
        assert_eq!(transition_sound(Transcribing, Error), Some((300.0, 200.0, 180.0, 0.06)));
        assert_eq!(transition_sound(Listening, Done), None);
    }

    #[test]
    fn wav_header_is_valid() {
        let w = wav(&[0.0, 0.5, -0.5]);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()), 36 + 6);
        assert_eq!(&w[36..40], b"data");
        assert_eq!(w.len(), 44 + 6);
    }
}
