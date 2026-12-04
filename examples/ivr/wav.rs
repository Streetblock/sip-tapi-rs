use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

const MAX_SAMPLE_RATE: u32 = 48_000;
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn read_wave(path: &Path) -> Result<(u32, Vec<i16>)> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES as u64 + 1).read_to_end(&mut bytes))
        .with_context(|| format!("could not read WAV prompt {}", path.display()))?;
    ensure!(
        bytes.len() <= MAX_FILE_BYTES,
        "WAV prompt file is too large"
    );
    decode_wave(&bytes).with_context(|| format!("invalid WAV prompt {}", path.display()))
}

fn decode_wave(bytes: &[u8]) -> Result<(u32, Vec<i16>)> {
    let [b'R', b'I', b'F', b'F', a, b, c, d, rest @ ..] = bytes else {
        bail!("expected a RIFF file");
    };
    let size = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
    let mut chunks = rest
        .get(..size)
        .context("truncated RIFF body")?
        .strip_prefix(b"WAVE")
        .context("expected a WAVE file")?;
    let (mut format, mut audio) = (None, None);

    while !chunks.is_empty() {
        let [a, b, c, d, e, f, g, h, rest @ ..] = chunks else {
            bail!("truncated WAV chunk header");
        };
        let size = u32::from_le_bytes([*e, *f, *g, *h]) as usize;
        let body = rest.get(..size).context("truncated WAV chunk")?;
        chunks = rest[body.len()..]
            .get(size % 2..)
            .context("missing WAV chunk padding")?;
        match &[*a, *b, *c, *d] {
            b"fmt " => ensure!(format.replace(body).is_none(), "duplicate WAV format chunk"),
            b"data" => ensure!(audio.replace(body).is_none(), "duplicate WAV data chunk"),
            _ => {}
        }
    }

    let sample_rate = pcm_sample_rate(format.context("missing WAV format chunk")?)?;
    let audio = audio.context("missing WAV data chunk")?;
    ensure!(!audio.is_empty(), "WAV prompt has no samples");
    ensure!(audio.len().is_multiple_of(2), "WAV sample is truncated");
    let samples = audio
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Ok((sample_rate, samples))
}

fn pcm_sample_rate(format: &[u8]) -> Result<u32> {
    let [1, 0, 1, 0, a, b, c, d, e, f, g, h, 2, 0, 16, 0, ..] = format else {
        bail!("WAV prompt must be signed 16-bit mono PCM");
    };
    let sample_rate = u32::from_le_bytes([*a, *b, *c, *d]);
    ensure!(
        (8_000..=MAX_SAMPLE_RATE).contains(&sample_rate),
        "WAV sample rate must be between 8000 and {MAX_SAMPLE_RATE} Hz"
    );
    let bytes_per_second = u32::from_le_bytes([*e, *f, *g, *h]);
    ensure!(bytes_per_second == sample_rate * 2, "invalid WAV byte rate");
    Ok(sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_signed_samples_after_a_padded_chunk() -> Result<()> {
        let bytes = b"RIFF2\x00\x00\x00WAVEJUNK\x01\x00\x00\x00x\x00\
            fmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\
            \x80\x3e\x00\x00\x02\x00\x10\x00data\x04\x00\x00\x00\x00\x80\xff\x7f";
        assert_eq!(decode_wave(bytes)?, (8000, vec![i16::MIN, i16::MAX]));
        assert!(decode_wave(&bytes[..bytes.len() - 1]).is_err());
        Ok(())
    }
}
