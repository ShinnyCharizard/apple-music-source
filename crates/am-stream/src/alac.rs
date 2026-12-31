//! Exact bit-perfect ALAC fragment decoder (integer PCM `i16`/`i24`, no float conversion)
//! and 44-byte RIFF/WAVE header builder.

use crate::fmp4::{Fragment, Init};
use crate::{Error, Result};
use symphonia_codec_alac::AlacDecoder;
use symphonia_core::audio::{AudioBufferRef, Signal};
use symphonia_core::codecs::{CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_ALAC};
use symphonia_core::formats::Packet;

/// Decodes a decrypted ALAC fragment directly into packed little-endian integer PCM
/// (`16`-bit or `24`-bit) with zero floating-point conversion.
pub fn decode_fragment(init: &Init, frag: &Fragment) -> Result<(Vec<u8>, u64)> {
    let bits = match init.bits {
        16 | 24 => init.bits,
        other => {
            return Err(Error::Decode(format!(
                "unsupported ALAC bit depth: {other}"
            )));
        }
    };
    let mut params = CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_ALAC)
        .with_extra_data(init.codec_config.clone().into_boxed_slice());
    let mut decoder = AlacDecoder::try_new(&params, &DecoderOptions::default())
        .map_err(|e| Error::Decode(format!("ALAC decoder init failed: {e}")))?;

    let channels = usize::from(init.channels.max(1));
    let bytes_per_sample = usize::from(bits / 8);
    let mut out = Vec::new();
    let mut total_frames = 0u64;

    for sample in &frag.samples {
        let slice = frag
            .data
            .get(sample.range.clone())
            .ok_or_else(|| Error::Decode("ALAC sample range out of bounds".into()))?;
        let pkt = Packet::new_from_slice(0, 0, u64::from(sample.duration), slice);
        let decoded = decoder
            .decode(&pkt)
            .map_err(|e| Error::Decode(format!("ALAC decode failed: {e}")))?;
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        let spec_channels = decoded.spec().channels.count();
        if spec_channels != channels {
            return Err(Error::Decode(format!(
                "ALAC channel count changed ({spec_channels} != {channels})"
            )));
        }
        out.reserve(frames * channels * bytes_per_sample);
        match decoded {
            AudioBufferRef::S32(buf) => {
                // Symphonia's ALAC decoder outputs left-justified i32 samples in the top `bits`.
                let shift = 32 - u32::from(bits);
                for f in 0..frames {
                    for c in 0..channels {
                        let v = buf.chan(c)[f] >> shift;
                        if bits == 24 {
                            out.push((v & 0xff) as u8);
                            out.push(((v >> 8) & 0xff) as u8);
                            out.push(((v >> 16) & 0xff) as u8);
                        } else {
                            out.extend_from_slice(&(v as i16).to_le_bytes());
                        }
                    }
                }
            }
            AudioBufferRef::S16(buf) => {
                for f in 0..frames {
                    for c in 0..channels {
                        let v = buf.chan(c)[f];
                        if bits == 24 {
                            let s24 = i32::from(v) << 8;
                            out.push((s24 & 0xff) as u8);
                            out.push(((s24 >> 8) & 0xff) as u8);
                            out.push(((s24 >> 16) & 0xff) as u8);
                        } else {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                }
            }
            AudioBufferRef::S24(buf) => {
                for f in 0..frames {
                    for c in 0..channels {
                        let v = buf.chan(c)[f].inner();
                        if bits == 24 {
                            out.push((v & 0xff) as u8);
                            out.push(((v >> 8) & 0xff) as u8);
                            out.push(((v >> 16) & 0xff) as u8);
                        } else {
                            let s16 = (v >> 8) as i16;
                            out.extend_from_slice(&s16.to_le_bytes());
                        }
                    }
                }
            }
            _ => {
                return Err(Error::Decode(
                    "unexpected non-integer buffer from ALAC decoder".into(),
                ));
            }
        }
        total_frames += frames as u64;
    }

    Ok((out, total_frames))
}

/// Builds a standard 44-byte RIFF/WAVE header for exact-length seekable PCM playback.
pub fn wav_header(sample_rate: u32, channels: u16, bits: u16, total_frames: u64) -> Result<Vec<u8>> {
    let block_align = u64::from(channels) * u64::from(bits / 8);
    let data_bytes = total_frames
        .checked_mul(block_align)
        .ok_or_else(|| Error::Decode("WAV byte length overflow".into()))?;
    let riff_size = data_bytes
        .checked_add(36)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::Decode("WAV stream exceeds 4 GiB RIFF limit".into()))?;
    let byte_rate = u32::try_from(u64::from(sample_rate) * block_align)
        .map_err(|_| Error::Decode("WAV byte rate overflow".into()))?;

    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&riff_size.to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes()); // PCM
    header.extend_from_slice(&channels.to_le_bytes());
    header.extend_from_slice(&sample_rate.to_le_bytes());
    header.extend_from_slice(&byte_rate.to_le_bytes());
    header.extend_from_slice(&(block_align as u16).to_le_bytes());
    header.extend_from_slice(&bits.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_exact_44_byte_wav_header() {
        let hdr = wav_header(96_000, 2, 24, 96_000).unwrap();
        assert_eq!(hdr.len(), 44);
        assert_eq!(&hdr[0..4], b"RIFF");
        assert_eq!(&hdr[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(hdr[24..28].try_into().unwrap()), 96_000);
        assert_eq!(u16::from_le_bytes(hdr[34..36].try_into().unwrap()), 24);
        assert_eq!(
            u32::from_le_bytes(hdr[40..44].try_into().unwrap()),
            96_000 * 6
        );
    }
}
