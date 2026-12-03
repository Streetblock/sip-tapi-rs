//! Headset input and output for the softphone's 8 kHz mono PCM stream.

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use tokio::sync::mpsc;

use crate::media::PHONE_RATE;

const VOICE_RATE: u32 = PHONE_RATE as u32;
const FRAME_SAMPLES: usize = PHONE_RATE / 50;
const QUEUE_FRAMES: usize = 6;
const PLAYBACK_PREFILL: usize = 2;

/// Keep this value on the user-session thread while the call is active.
pub struct Headset {
    _input: cpal::Stream,
    _output: cpal::Stream,
    microphone: Option<mpsc::Receiver<Vec<i16>>>,
    speaker: mpsc::Sender<Vec<i16>>,
}

impl Headset {
    /// Start capture and playback on the current system defaults.
    pub fn open() -> Result<Self> {
        let host = cpal::default_host();
        let input = host
            .default_input_device()
            .context("Kein Standardmikrofon verfügbar")?;
        let output = host
            .default_output_device()
            .context("Kein Standardlautsprecher verfügbar")?;
        let input_info = input
            .default_input_config()
            .context("Mikrofonformat konnte nicht gelesen werden")?;
        let output_info = output
            .default_output_config()
            .context("Lautsprecherformat konnte nicht gelesen werden")?;
        if input_info.channels() == 0
            || output_info.channels() == 0
            || input_info.sample_rate().0 == 0
            || output_info.sample_rate().0 == 0
        {
            bail!("Ungültige Kanalzahl oder Abtastrate des Headsets");
        }
        let (mic_tx, microphone) = mpsc::channel(QUEUE_FRAMES);
        let (speaker, speaker_rx) = mpsc::channel(QUEUE_FRAMES);
        let output = open_output(
            &output,
            &output_info.config(),
            output_info.sample_format(),
            speaker_rx,
        )?;
        let input = open_input(
            &input,
            &input_info.config(),
            input_info.sample_format(),
            mic_tx,
        )?;
        output.play().context("Lautsprecherstart fehlgeschlagen")?;
        input.play().context("Mikrofonstart fehlgeschlagen")?;
        Ok(Self {
            _input: input,
            _output: output,
            microphone: Some(microphone),
            speaker,
        })
    }

    /// Receive 20 ms frames, each containing 160 samples at 8 kHz.
    pub fn take_microphone(&mut self) -> Option<mpsc::Receiver<Vec<i16>>> {
        self.microphone.take()
    }

    /// Queue decoded 8 kHz mono samples with `try_send` to bound playback delay.
    pub fn speaker(&self) -> mpsc::Sender<Vec<i16>> {
        self.speaker.clone()
    }
}

fn open_input(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    microphone: mpsc::Sender<Vec<i16>>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => input_stream::<f32>(device, config, microphone),
        SampleFormat::I16 => input_stream::<i16>(device, config, microphone),
        SampleFormat::I32 => input_stream::<i32>(device, config, microphone),
        SampleFormat::U16 => input_stream::<u16>(device, config, microphone),
        _ => bail!("Nicht unterstütztes Mikrofonformat: {format:?}"),
    }
}

fn input_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    microphone: mpsc::Sender<Vec<i16>>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let mut resampler = CaptureRate::new(config.sample_rate.0);
    let mut frame = [0i16; FRAME_SAMPLES];
    let mut used = 0;
    device
        .build_input_stream(
            config,
            move |samples: &[T], _| {
                for channels in samples.chunks_exact(channels) {
                    let mono = channels
                        .iter()
                        .map(|&sample| f32::from_sample(sample))
                        .sum::<f32>()
                        / channels.len() as f32;
                    let mono = if mono.is_finite() { mono } else { 0.0 };
                    resampler.push(mono, |sample| {
                        // The conversion saturates at the signed PCM limits.
                        frame[used] = (sample * 32_768.0).round() as i16;
                        used += 1;
                        if used == FRAME_SAMPLES {
                            if let Ok(permit) = microphone.try_reserve() {
                                permit.send(frame.to_vec());
                            }
                            used = 0;
                        }
                    });
                }
            },
            |error| eprintln!("Mikrofon: {error}"),
            None,
        )
        .context("Mikrofonstream konnte nicht erstellt werden")
}

fn open_output(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    receiver: mpsc::Receiver<Vec<i16>>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => output_stream::<f32>(device, config, receiver),
        SampleFormat::I16 => output_stream::<i16>(device, config, receiver),
        SampleFormat::I32 => output_stream::<i32>(device, config, receiver),
        SampleFormat::U16 => output_stream::<u16>(device, config, receiver),
        _ => bail!("Nicht unterstütztes Lautsprecherformat: {format:?}"),
    }
}

fn output_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut receiver: mpsc::Receiver<Vec<i16>>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let mut resampler = PlaybackRate::new(config.sample_rate.0);
    let mut queued = Vec::new().into_iter();
    let mut buffering = true;
    device
        .build_output_stream(
            config,
            move |output: &mut [T], _| {
                let mut next_input = || loop {
                    if let Some(sample) = queued.next() {
                        return f32::from(sample) / 32_768.0;
                    }
                    if buffering && receiver.len() < PLAYBACK_PREFILL && !receiver.is_closed() {
                        return 0.0;
                    }
                    match receiver.try_recv() {
                        Ok(frame) => {
                            buffering = false;
                            queued = frame.into_iter();
                        }
                        Err(_) => {
                            buffering = true;
                            return 0.0;
                        }
                    }
                };
                for channels in output.chunks_exact_mut(channels) {
                    let sample = resampler.next(&mut next_input);
                    channels.fill(T::from_sample(sample));
                }
            },
            |error| eprintln!("Lautsprecher: {error}"),
            None,
        )
        .context("Lautsprecherstream konnte nicht erstellt werden")
}

/// Integrate over each output interval so downsampling averages the input
/// samples rather than dropping all but one sample in each interval.
struct CaptureRate {
    input_rate: u32,
    remaining: u32,
    weighted_sum: f64,
}

impl CaptureRate {
    fn new(input_rate: u32) -> Self {
        Self {
            input_rate,
            remaining: input_rate,
            weighted_sum: 0.0,
        }
    }

    fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
        let mut available = VOICE_RATE;
        while available > 0 {
            let overlap = available.min(self.remaining);
            self.weighted_sum += f64::from(sample) * f64::from(overlap);
            available -= overlap;
            self.remaining -= overlap;
            if self.remaining == 0 {
                emit((self.weighted_sum / f64::from(self.input_rate)) as f32);
                self.remaining = self.input_rate;
                self.weighted_sum = 0.0;
            }
        }
    }
}

struct PlaybackRate {
    output_rate: u64,
    phase: u64,
    current: f32,
    next: f32,
}

impl PlaybackRate {
    fn new(output_rate: u32) -> Self {
        Self {
            output_rate: u64::from(output_rate),
            phase: 0,
            current: 0.0,
            next: 0.0,
        }
    }

    fn next(&mut self, next_input: &mut impl FnMut() -> f32) -> f32 {
        let fraction = self.phase as f32 / self.output_rate as f32;
        let value = self.current + (self.next - self.current) * fraction;
        self.phase += u64::from(VOICE_RATE);
        while self.phase >= self.output_rate {
            self.phase -= self.output_rate;
            self.current = self.next;
            self.next = next_input();
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_averages_input_at_48_khz() {
        let mut input = CaptureRate::new(48_000);
        let mut output = Vec::new();
        for sample in [-1.0, 0.0, 1.0, -1.0, 0.0, 1.0] {
            input.push(sample, |sample| output.push(sample));
        }
        assert_eq!(output, [0.0]);
    }

    #[test]
    fn capture_produces_exact_frames_at_fractional_rates() {
        for rate in [44_100, 48_000] {
            let mut input = CaptureRate::new(rate);
            let mut count = 0;
            for _ in 0..rate {
                input.push(0.25, |sample| {
                    assert_eq!(sample, 0.25);
                    count += 1;
                });
            }
            assert_eq!(count, VOICE_RATE);
        }
    }

    #[test]
    fn playback_uses_8_khz_of_input_for_one_second_of_output() {
        for rate in [44_100_u32, 48_000] {
            let mut output = PlaybackRate::new(rate);
            let mut count = 0;
            let startup_samples = 2 * rate.div_ceil(VOICE_RATE);
            for frame in 0..rate {
                let sample = output.next(&mut || {
                    count += 1;
                    0.5
                });
                if frame >= startup_samples {
                    assert_eq!(sample, 0.5);
                }
            }
            assert_eq!(count, VOICE_RATE);
        }
    }
}
