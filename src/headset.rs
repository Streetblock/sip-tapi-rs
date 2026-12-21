//! Headset input and output for the softphone's mono PCM stream.

use anyhow::{Context, Result, bail, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use tokio::sync::mpsc;

use crate::media::PHONE_RATE;

const DEFAULT_SAMPLE_RATE: u32 = PHONE_RATE as u32;
const FRAMES_PER_SECOND: u32 = 50;
const QUEUE_FRAMES: usize = 6;
const PLAYBACK_PREFILL: usize = 2;

/// Keep this value on the user-session thread while the call is active.
pub struct Headset {
    _input: Option<cpal::Stream>,
    _output: cpal::Stream,
    microphone: Option<mpsc::Receiver<Vec<i16>>>,
    speaker: mpsc::Sender<Vec<i16>>,
}

impl Headset {
    /// Start capture and playback at 8 kHz on the current system defaults.
    pub fn open() -> Result<Self> {
        Self::open_at(DEFAULT_SAMPLE_RATE)
    }

    /// Start capture and playback with mono PCM at 8 kHz or 16 kHz.
    pub fn open_at(sample_rate: u32) -> Result<Self> {
        Self::open_streams(sample_rate, true)
    }

    /// Play mono PCM without querying or opening an input device.
    pub fn playback_only(sample_rate: u32) -> Result<Self> {
        Self::open_streams(sample_rate, false)
    }

    fn open_streams(sample_rate: u32, capture: bool) -> Result<Self> {
        ensure!(
            matches!(sample_rate, DEFAULT_SAMPLE_RATE | 16_000),
            "Nicht unterstützte PCM-Abtastrate: {sample_rate} Hz"
        );
        let host = cpal::default_host();
        let input = if capture {
            let device = host
                .default_input_device()
                .context("Kein Standardmikrofon verfügbar")?;
            let info = device
                .default_input_config()
                .context("Mikrofonformat konnte nicht gelesen werden")?;
            Some((device, info))
        } else {
            None
        };
        let output = host
            .default_output_device()
            .context("Kein Standardlautsprecher verfügbar")?;
        let output_info = output
            .default_output_config()
            .context("Lautsprecherformat konnte nicht gelesen werden")?;
        let valid =
            |info: &cpal::SupportedStreamConfig| info.channels() != 0 && info.sample_rate().0 != 0;
        ensure!(
            valid(&output_info) && input.as_ref().is_none_or(|(_, info)| valid(info)),
            "Ungültige Kanalzahl oder Abtastrate des Headsets"
        );
        let (speaker, speaker_rx) = mpsc::channel(QUEUE_FRAMES);
        let output = open_output(
            &output,
            &output_info.config(),
            output_info.sample_format(),
            sample_rate,
            speaker_rx,
        )?;
        let (input, microphone) = if let Some((device, info)) = input {
            let (mic_tx, microphone) = mpsc::channel(QUEUE_FRAMES);
            let stream = open_input(
                &device,
                &info.config(),
                info.sample_format(),
                sample_rate,
                mic_tx,
            )?;
            (Some(stream), Some(microphone))
        } else {
            (None, None)
        };
        output.play().context("Lautsprecherstart fehlgeschlagen")?;
        if let Some(stream) = &input {
            stream.play().context("Mikrofonstart fehlgeschlagen")?;
        }
        Ok(Self {
            _input: input,
            _output: output,
            microphone,
            speaker,
        })
    }

    /// Receive 20 ms frames at the configured PCM sample rate.
    pub fn take_microphone(&mut self) -> Option<mpsc::Receiver<Vec<i16>>> {
        self.microphone.take()
    }

    /// Queue decoded mono PCM at the configured rate with `try_send`.
    pub fn speaker(&self) -> mpsc::Sender<Vec<i16>> {
        self.speaker.clone()
    }
}

fn open_input(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    sample_rate: u32,
    microphone: mpsc::Sender<Vec<i16>>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => input_stream::<f32>(device, config, sample_rate, microphone),
        SampleFormat::I16 => input_stream::<i16>(device, config, sample_rate, microphone),
        SampleFormat::I32 => input_stream::<i32>(device, config, sample_rate, microphone),
        SampleFormat::U16 => input_stream::<u16>(device, config, sample_rate, microphone),
        _ => bail!("Nicht unterstütztes Mikrofonformat: {format:?}"),
    }
}

fn input_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_rate: u32,
    microphone: mpsc::Sender<Vec<i16>>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let mut resampler = CaptureRate::new(config.sample_rate.0, sample_rate);
    let mut frame = vec![0i16; (sample_rate / FRAMES_PER_SECOND) as usize];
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
                        if used == frame.len() {
                            if let Ok(permit) = microphone.try_reserve() {
                                permit.send(frame.clone());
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
    sample_rate: u32,
    receiver: mpsc::Receiver<Vec<i16>>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => output_stream::<f32>(device, config, sample_rate, receiver),
        SampleFormat::I16 => output_stream::<i16>(device, config, sample_rate, receiver),
        SampleFormat::I32 => output_stream::<i32>(device, config, sample_rate, receiver),
        SampleFormat::U16 => output_stream::<u16>(device, config, sample_rate, receiver),
        _ => bail!("Nicht unterstütztes Lautsprecherformat: {format:?}"),
    }
}

fn output_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_rate: u32,
    mut receiver: mpsc::Receiver<Vec<i16>>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let mut resampler = PlaybackRate::new(sample_rate, config.sample_rate.0);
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
    output_rate: u32,
    remaining: u32,
    weighted_sum: f64,
}

impl CaptureRate {
    fn new(input_rate: u32, output_rate: u32) -> Self {
        Self {
            input_rate,
            output_rate,
            remaining: input_rate,
            weighted_sum: 0.0,
        }
    }

    fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
        let mut available = self.output_rate;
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
    input_rate: u64,
    output_rate: u64,
    phase: u64,
    current: f32,
    next: f32,
}

impl PlaybackRate {
    fn new(input_rate: u32, output_rate: u32) -> Self {
        Self {
            input_rate: u64::from(input_rate),
            output_rate: u64::from(output_rate),
            phase: 0,
            current: 0.0,
            next: 0.0,
        }
    }

    fn next(&mut self, next_input: &mut impl FnMut() -> f32) -> f32 {
        let fraction = self.phase as f32 / self.output_rate as f32;
        let value = self.current + (self.next - self.current) * fraction;
        self.phase += self.input_rate;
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
        let mut input = CaptureRate::new(48_000, DEFAULT_SAMPLE_RATE);
        let mut output = Vec::new();
        for sample in [-1.0, 0.0, 1.0, -1.0, 0.0, 1.0] {
            input.push(sample, |sample| output.push(sample));
        }
        assert_eq!(output, [0.0]);
    }

    #[test]
    fn capture_produces_exact_frames_at_fractional_rates() {
        for pcm_rate in [DEFAULT_SAMPLE_RATE, 16_000] {
            for device_rate in [44_100, 48_000] {
                let mut input = CaptureRate::new(device_rate, pcm_rate);
                for _ in 0..FRAMES_PER_SECOND {
                    let mut count = 0;
                    for _ in 0..device_rate / FRAMES_PER_SECOND {
                        input.push(0.25, |sample| {
                            assert_eq!(sample, 0.25);
                            count += 1;
                        });
                    }
                    assert_eq!(count, pcm_rate / FRAMES_PER_SECOND);
                }
            }
        }
    }

    #[test]
    fn playback_consumes_one_second_of_pcm_for_one_second_of_output() {
        for pcm_rate in [DEFAULT_SAMPLE_RATE, 16_000] {
            for device_rate in [44_100_u32, 48_000] {
                let mut output = PlaybackRate::new(pcm_rate, device_rate);
                let mut count = 0;
                let startup_samples = 2 * device_rate.div_ceil(pcm_rate);
                for frame in 0..device_rate {
                    let sample = output.next(&mut || {
                        count += 1;
                        0.5
                    });
                    if frame >= startup_samples {
                        assert_eq!(sample, 0.5);
                    }
                }
                assert_eq!(count, pcm_rate);
            }
        }
    }
}
