//! Virtual plain (non-fragmented) M4A builder for segmented AAC-LC (`mp4a`) and
//! Dolby Atmos E-AC-3 (`ec-3` carrying `dec3`).
//!
//! Why plain M4A instead of fragmented MP4: Symphonia's `isomp4` demuxer walks every
//! `moof` of a fragmented MP4 before the first sound. Laying decrypted access units
//! into a plain M4A lets the host decoder open immediately and seek directly by segment:
//! - AAC-LC (`mp4a`, 1024 samples/AU): fixed slot `channels * 768` bytes with zero
//!   padding after each access unit (same technique as Tidal 0.3.2 `aac.rs`).
//! - Dolby Atmos E-AC-3 (`ec-3`, 1536 samples/AU): Apple serves CBR E-AC-3 (e.g.
//!   768 kbps -> exact 3072-byte syncframes, 448 kbps -> 1792-byte syncframes).
//!   strict E-AC-3 frame validation forbids trailing zero-padding on E-AC-3 packets,
//!   so E-AC-3 uses exact frame size slots (`pad = false`) verified against each frame.

use crate::fmp4::{Fragment, Init};
use crate::{Error, Result};

/// Samples per access unit for AAC-LC.
pub const AAC_UNIT: u64 = 1024;
/// Maximum AAC-LC access unit size per channel (6144 bits = 768 bytes).
pub const AAC_CHANNEL_MAX: usize = 768;
/// Samples per access unit for E-AC-3 / Dolby Atmos.
pub const EAC3_UNIT: u64 = 1536;

#[derive(Clone, Debug)]
pub struct M4aLayout {
    pub codec: [u8; 4],
    pub unit_samples: u64,
    pub slot_bytes: usize,
    pub allow_padding: bool,
    /// Clear `stsd` full box (starts with 4-byte size + `b"stsd"`), carrying `esds` or `dec3`.
    pub clear_stsd: Vec<u8>,
    pub sample_rate: u32,
    pub priming: u32,
}

impl M4aLayout {
    /// Builds an AAC-LC layout using the clear `esds` box extracted from `init`.
    pub fn aac(init: &Init) -> Result<Self> {
        let channels = usize::from(init.channels.max(1));
        if !(1..=8).contains(&channels) || init.sample_rate == 0 {
            return Err(Error::Mp4("invalid AAC stream parameters".into()));
        }
        let clear_stsd = build_clear_mp4a_stsd(init.sample_rate, init.channels, &init.codec_config);
        Ok(Self {
            codec: *b"mp4a",
            unit_samples: AAC_UNIT,
            slot_bytes: channels * AAC_CHANNEL_MAX,
            allow_padding: true,
            clear_stsd,
            sample_rate: init.sample_rate,
            priming: u32::try_from(init.priming).unwrap_or(0),
        })
    }

    /// Builds a Dolby Atmos E-AC-3 layout using the original `dec3` box and exact CBR frame size.
    pub fn eac3(init: &Init, exact_frame_bytes: usize) -> Result<Self> {
        if !(6..=65_536).contains(&exact_frame_bytes) || init.sample_rate == 0 {
            return Err(Error::Mp4(format!(
                "invalid E-AC-3 frame size ({exact_frame_bytes}) or sample rate ({})",
                init.sample_rate
            )));
        }
        if init.codec_config.is_empty() {
            return Err(Error::Mp4("E-AC-3 stream missing dec3 configuration".into()));
        }
        let clear_stsd = build_clear_ec3_stsd(init.sample_rate, init.channels, &init.codec_config);
        Ok(Self {
            codec: *b"ec-3",
            unit_samples: EAC3_UNIT,
            slot_bytes: exact_frame_bytes,
            allow_padding: false,
            clear_stsd,
            sample_rate: init.sample_rate,
            priming: u32::try_from(init.priming).unwrap_or(0),
        })
    }

    /// Packs every decrypted sample of `frag` into its fixed slot.
    pub fn pack_fragment(&self, frag: &Fragment) -> Result<(Vec<u8>, u64, u32)> {
        if frag.samples.is_empty() {
            return Err(Error::Mp4("empty audio fragment".into()));
        }
        let mut out = Vec::with_capacity(frag.samples.len() * self.slot_bytes);
        let mut last_dur = self.unit_samples as u32;
        for sample in &frag.samples {
            let bytes = frag
                .data
                .get(sample.range.clone())
                .ok_or_else(|| Error::Mp4("sample range outside fragment mdat".into()))?;
            if bytes.is_empty() || bytes.len() > self.slot_bytes {
                return Err(Error::Mp4(format!(
                    "sample size {} exceeds slot {}",
                    bytes.len(),
                    self.slot_bytes
                )));
            }
            if !self.allow_padding && bytes.len() != self.slot_bytes {
                return Err(Error::Mp4(format!(
                    "E-AC-3 frame size {} differs from CBR slot {}",
                    bytes.len(),
                    self.slot_bytes
                )));
            }
            out.extend_from_slice(bytes);
            if self.allow_padding && bytes.len() < self.slot_bytes {
                out.resize(out.len() + (self.slot_bytes - bytes.len()), 0);
            }
            last_dur = if sample.duration > 0 {
                sample.duration
            } else {
                self.unit_samples as u32
            };
        }
        Ok((out, frag.samples.len() as u64, last_dur))
    }

    /// Builds everything before the first sample byte of a plain M4A holding `units`
    /// access units lasting `total_samples` timescale ticks in total.
    pub fn header(&self, units: u64, total_samples: u64) -> Result<Vec<u8>> {
        let count = u32::try_from(units)
            .ok()
            .filter(|&c| c > 0)
            .ok_or_else(|| Error::Mp4("M4A unit count out of range".into()))?;
        let duration = u32::try_from(total_samples)
            .map_err(|_| Error::Mp4("M4A duration exceeds u32".into()))?;
        let slot = u32::try_from(self.slot_bytes)
            .map_err(|_| Error::Mp4("M4A slot size exceeds u32".into()))?;
        let media = units
            .checked_mul(u64::from(slot))
            .and_then(|n| u32::try_from(n + 8).ok())
            .ok_or_else(|| Error::Mp4("M4A media size exceeds 4 GiB".into()))?;
        let last = total_samples
            .checked_sub((units - 1) * self.unit_samples)
            .filter(|&l| (1..=self.unit_samples).contains(&l))
            .unwrap_or(self.unit_samples) as u32;

        const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
        let rate = self.sample_rate;
        let ftyp = boxed(b"ftyp", &[b"M4A ", &words(&[0]), b"M4A mp42isom"]);
        let heard = duration.saturating_sub(self.priming).max(1);
        let mvhd = boxed(
            b"mvhd",
            &[
                &words(&[0, 0, 0, rate, heard, 0x10000, 0x0100_0000, 0, 0]),
                &words(&MATRIX),
                &words(&[0, 0, 0, 0, 0, 0, 2]),
            ],
        );
        let tkhd = boxed(
            b"tkhd",
            &[
                &words(&[7, 0, 0, 1, 0, heard, 0, 0, 0, 0x0100_0000]),
                &words(&MATRIX),
                &words(&[0, 0]),
            ],
        );
        let edts = if self.priming > 0 && duration > self.priming {
            boxed(
                b"edts",
                &[&boxed(
                    b"elst",
                    &[&words(&[0, 1, heard, self.priming, 0x10000])],
                )],
            )
        } else {
            Vec::new()
        };
        let mdhd = boxed(b"mdhd", &[&words(&[0, 0, 0, rate, duration, 0x55c4_0000])]);
        let hdlr = boxed(b"hdlr", &[&words(&[0, 0]), b"soun", &words(&[0, 0, 0]), b"\0"]);
        let smhd = boxed(b"smhd", &[&words(&[0, 0])]);
        let dinf = boxed(
            b"dinf",
            &[&boxed(b"dref", &[&words(&[0, 1]), &boxed(b"url ", &[&words(&[1])])])],
        );
        let stts = if u64::from(last) == self.unit_samples {
            boxed(b"stts", &[&words(&[0, 1, count, self.unit_samples as u32])])
        } else if count == 1 {
            boxed(b"stts", &[&words(&[0, 1, 1, last])])
        } else {
            boxed(
                b"stts",
                &[&words(&[0, 2, count - 1, self.unit_samples as u32, 1, last])],
            )
        };
        let stsc = boxed(b"stsc", &[&words(&[0, 1, 1, count, 1])]);
        let stsz = boxed(b"stsz", &[&words(&[0, slot, count])]);

        let build_moov = |first_sample_offset: u32| {
            let stco = boxed(b"stco", &[&words(&[0, 1, first_sample_offset])]);
            let stbl = boxed(b"stbl", &[&self.clear_stsd, &stts, &stsc, &stsz, &stco]);
            let minf = boxed(b"minf", &[&smhd, &dinf, &stbl]);
            let mdia = boxed(b"mdia", &[&mdhd, &hdlr, &minf]);
            boxed(b"moov", &[&mvhd, &boxed(b"trak", &[&tkhd, &edts, &mdia])])
        };
        let first = ftyp.len() + build_moov(0).len() + 8;
        let mut out = ftyp;
        out.extend(build_moov(first as u32));
        out.extend_from_slice(&media.to_be_bytes());
        out.extend_from_slice(b"mdat");
        Ok(out)
    }
}

fn boxed(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(kind);
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn audio_sample_entry_prefix(sample_rate: u32, channels: u8) -> Vec<u8> {
    let mut entry = Vec::with_capacity(28);
    entry.extend_from_slice(&[0u8; 6]); // reserved
    entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&[0u8; 8]); // reserved
    entry.extend_from_slice(&u16::from(channels.max(1)).to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes()); // sampleSize
    entry.extend_from_slice(&[0u8; 4]); // pre_defined + reserved
    entry.extend_from_slice(&(sample_rate << 16).to_be_bytes()); // 16.16 fixed-point rate
    entry
}

/// Builds a clear `stsd` box containing one `ec-3` sample entry with its `dec3` child box.
/// Note: strict E-AC-3 decoders inspect `extra_data` starting with `b"dec3"`.
/// Symphonia's `isomp4` passes the `dec3` box payload or box depending on version;
/// keeping the standard MP4 `dec3` child box inside `ec-3` matches every standard M4A file.
fn build_clear_ec3_stsd(sample_rate: u32, channels: u8, dec3_payload: &[u8]) -> Vec<u8> {
    let prefix = audio_sample_entry_prefix(sample_rate, channels);
    let dec3 = boxed(b"dec3", &[dec3_payload]);
    let ec3 = boxed(b"ec-3", &[&prefix, &dec3]);
    boxed(b"stsd", &[&words(&[0, 1]), &ec3])
}

/// Builds a clear `stsd` box containing one `mp4a` sample entry with a minimal `esds` box
/// wrapping the AAC `AudioSpecificConfig` (`codec_config`).
fn build_clear_mp4a_stsd(sample_rate: u32, channels: u8, asc: &[u8]) -> Vec<u8> {
    let prefix = audio_sample_entry_prefix(sample_rate, channels);
    // ES_Descriptor -> DecoderConfigDescriptor (0x04) -> DecSpecificInfo (0x05, asc) -> SLConfig (0x06)
    let dsi_len = asc.len() as u8;
    let dcd_len = 13 + 2 + dsi_len;
    let es_len = 3 + 2 + dcd_len + 3;
    let mut esds_body = Vec::with_capacity(4 + 2 + usize::from(es_len));
    esds_body.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    esds_body.extend_from_slice(&[0x03, es_len, 0x00, 0x01, 0x00]); // ES_DescrTag, ES_ID=1
    esds_body.extend_from_slice(&[
        0x04, dcd_len, // DecoderConfigDescrTag
        0x40,    // objectTypeIndication = Audio ISO/IEC 14496-3 (AAC)
        0x15,    // streamType = AudioStream (5 << 2 | 1)
        0x00, 0x00, 0x00, // bufferSizeDB
        0x00, 0x03, 0xe8, 0x00, // maxBitrate (~256 kbps)
        0x00, 0x03, 0xe8, 0x00, // avgBitrate
    ]);
    esds_body.extend_from_slice(&[0x05, dsi_len]);
    esds_body.extend_from_slice(asc);
    esds_body.extend_from_slice(&[0x06, 0x01, 0x02]); // SLConfigDescrTag

    let esds = boxed(b"esds", &[&esds_body]);
    let mp4a = boxed(b"mp4a", &[&prefix, &esds]);
    boxed(b"stsd", &[&words(&[0, 1]), &mp4a])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_aac_and_eac3_virtual_m4a_headers() {
        let aac_init = Init {
            sample_rate: 44_100,
            channels: 2,
            codec: *b"mp4a",
            codec_config: vec![0x12, 0x10],
            priming: 2112,
            ..Init::default()
        };
        let aac = M4aLayout::aac(&aac_init).unwrap();
        let hdr = aac.header(10, 10 * AAC_UNIT).unwrap();
        assert_eq!(&hdr[4..8], b"ftyp");
        assert_eq!(&hdr[hdr.len() - 4..], b"mdat");

        let ec3_init = Init {
            sample_rate: 48_000,
            channels: 6,
            codec: *b"ec-3",
            codec_config: vec![0x18, 0x00, 0x20, 0x0f, 0x00],
            ..Init::default()
        };
        let ec3 = M4aLayout::eac3(&ec3_init, 3072).unwrap();
        assert!(!ec3.allow_padding);
        let hdr = ec3.header(5, 5 * EAC3_UNIT).unwrap();
        assert_eq!(&hdr[4..8], b"ftyp");
        assert!(hdr.windows(4).any(|w| w == b"ec-3"));
        assert!(hdr.windows(4).any(|w| w == b"dec3"));
        assert_eq!(&hdr[hdr.len() - 4..], b"mdat");
    }
}
