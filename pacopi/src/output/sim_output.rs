//! Host-side [`PacopiOutput`] backend.
//!
//! Two uses:
//!
//! * the live simulator, where [`SimOutput::null`] is a no-op sink and the
//!   server's audio thread turns the same 12-bit codes into a WAV stream;
//! * offline rendering, where [`SimOutput::capture`] keeps the samples so the
//!   `sim --render` path can write a file that is bit-identical to the stream.

use super::{OutputState, PacopiOutput};
use crate::dsp::dac_to_i16;

/// Captures (or ignores) the engine's 12-bit output.
#[derive(Clone, Debug, Default)]
pub struct SimOutput {
    captured: Option<std::vec::Vec<i16>>,
    blocks: usize,
    samples: usize,
}

impl SimOutput {
    /// A sink for the live server.
    pub fn null() -> Self {
        Self::default()
    }

    /// A sink that keeps every sample for an offline WAV.
    pub fn capture() -> Self {
        Self {
            captured: Some(std::vec::Vec::new()),
            blocks: 0,
            samples: 0,
        }
    }

    pub fn blocks(&self) -> usize {
        self.blocks
    }

    pub fn samples(&self) -> usize {
        self.samples
    }

    /// Take the captured PCM, leaving the sink empty.
    pub fn take(&mut self) -> std::vec::Vec<i16> {
        self.captured.take().unwrap_or_default()
    }

    /// Borrow the captured PCM.
    pub fn captured(&self) -> &[i16] {
        self.captured.as_deref().unwrap_or(&[])
    }
}

impl PacopiOutput for SimOutput {
    fn apply(&mut self, _state: &OutputState) {}

    fn write_block(&mut self, codes: &[u16]) {
        self.blocks += 1;
        self.samples += codes.len();
        if let Some(samples) = self.captured.as_mut() {
            samples.reserve(codes.len());
            for code in codes {
                samples.push(dac_to_i16(*code));
            }
        }
    }
}

/// A 44-byte canonical WAV header for mono 16-bit PCM at 48 kHz.
///
/// A streaming response cannot know the final length, so `data_len` may be
/// `None`; browsers accept `0xFFFF_FFFF`/`0` as "until the connection closes".
pub fn wav_header(sample_rate: u32, data_len: Option<u32>) -> [u8; 44] {
    let len = data_len.unwrap_or(0xFFFF_FFFF);
    let riff = len.saturating_add(36);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    h[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&len.to_le_bytes());
    h
}

/// Encode a PCM block into a caller-provided buffer of at least two bytes per sample.
pub(crate) fn encode_pcm_le<'a>(samples: &[i16], buffer: &'a mut [u8]) -> &'a [u8] {
    let bytes = &mut buffer[..samples.len() * 2];
    for (sample, dst) in samples.iter().zip(bytes.as_chunks_mut::<2>().0) {
        *dst = sample.to_le_bytes();
    }
    bytes
}

/// Write mono 16-bit PCM to a `.wav` file.
pub fn write_wav(path: &std::path::Path, sample_rate: u32, samples: &[i16]) -> std::io::Result<()> {
    use std::io::{self, Write};
    if samples.len() > ((u32::MAX - 36) / 2) as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PCM exceeds WAV size limit",
        ));
    }
    let data_len = samples.len() as u32 * 2;
    let mut file = std::fs::File::create(path)?;
    file.write_all(&wav_header(sample_rate, Some(data_len)))?;
    let mut bytes = [0; 4096];
    for block in samples.chunks(bytes.len() / 2) {
        file.write_all(encode_pcm_le(block, &mut bytes))?;
    }
    file.flush()
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::dsp::SAMPLE_RATE;
    use std::vec;

    #[test]
    fn a_null_sink_counts_but_keeps_nothing() {
        let mut sink = SimOutput::null();
        sink.write_block(&[0, 2048, 4095]);
        assert_eq!(sink.blocks(), 1);
        assert_eq!(sink.samples(), 3);
        assert!(sink.captured().is_empty());
    }

    #[test]
    fn a_capture_sink_keeps_left_aligned_pcm() {
        let mut sink = SimOutput::capture();
        sink.write_block(&[2048, 2049, 2047]);
        assert_eq!(sink.captured(), &[0, 16, -16]);
        let taken = sink.take();
        assert_eq!(taken, vec![0, 16, -16]);
        assert!(sink.captured().is_empty());
    }

    #[test]
    fn the_wav_header_is_well_formed() {
        let h = wav_header(48_000, Some(96_000));
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(h[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(h[22..24].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(h[24..28].try_into().unwrap()),
            SAMPLE_RATE as u32
        );
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 96_000);
        assert_eq!(u16::from_le_bytes(h[34..36].try_into().unwrap()), 16);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 96_000);
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 96_036);
    }

    #[test]
    fn pcm_encoding_writes_only_the_requested_samples() {
        let mut bytes = [0xAA; 8];
        let encoded = encode_pcm_le(&[0x1234, -2, i16::MIN], &mut bytes);
        assert_eq!(encoded, &[0x34, 0x12, 0xFE, 0xFF, 0x00, 0x80]);
        assert_eq!(&bytes[6..], &[0xAA, 0xAA]);
    }

    #[test]
    fn a_streaming_header_uses_unknown_lengths() {
        let h = wav_header(48_000, None);
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), u32::MAX);
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), u32::MAX);
    }
}
