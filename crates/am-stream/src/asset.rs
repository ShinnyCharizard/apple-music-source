//! Unified seekable stream asset for ALAC (Virtual WAV), AAC-LC (Virtual M4A),
//! and Dolby Atmos E-AC-3 (Virtual M4A carrying `dec3`), backed by one global
//! 32 MiB [`SegmentBudget`] and single-flight segment deduplication.

use crate::alac;
use crate::budget::{SegmentBudget, BUDGET};
use crate::cbcs;
use crate::fmp4::{self, Fragment, Init};
use crate::hls::{self, CbcsMedia, Master};
use crate::m4a::{M4aLayout, AAC_UNIT, EAC3_UNIT};
use crate::{Codec, Error, Result, SampleDecryptor, Want};
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, Condvar, Mutex};

const MAX_SEGMENT_BYTES: u64 = 32 * 1024 * 1024;

/// Pluggable HTTP byte-range reader so tests exercise range reads and CBCS without network.
pub trait RangeFetcher: Send + Sync {
    fn fetch_range(&self, url: &str, offset: u64, length: u64) -> Result<Vec<u8>>;
}

pub struct ReqwestRangeFetcher {
    client: reqwest::blocking::Client,
}

impl ReqwestRangeFetcher {
    pub fn new(client: reqwest::blocking::Client) -> Self {
        Self { client }
    }
}

impl RangeFetcher for ReqwestRangeFetcher {
    fn fetch_range(&self, url: &str, offset: u64, length: u64) -> Result<Vec<u8>> {
        if length == 0 || length > MAX_SEGMENT_BYTES {
            return Err(Error::Http(format!("invalid segment byte range length {length}")));
        }
        let end = offset
            .checked_add(length - 1)
            .ok_or_else(|| Error::Http("segment byte range overflow".into()))?;
        let header = format!("bytes={offset}-{end}");
        crate::retry("segment range", || {
            let mut resp = self
                .client
                .get(url)
                .header(reqwest::header::RANGE, &header)
                .send()
                .map_err(|e| Error::Http(e.to_string()))?;
            let status = resp.status().as_u16();
            if status != 200 && status != 206 {
                return Err(Error::Status(status));
            }
            let mut buf = Vec::with_capacity(length as usize);
            resp.by_ref()
                .take(MAX_SEGMENT_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(Error::Io)?;
            if buf.len() as u64 > MAX_SEGMENT_BYTES {
                return Err(Error::Http("segment exceeded 32 MiB limit".into()));
            }
            Ok(buf)
        })
    }
}

/// Factory creating fresh [`SampleDecryptor`] instances for on-demand segment decryption.
pub trait DecryptorFactory: Send + Sync {
    fn create(&self) -> Box<dyn SampleDecryptor + Send>;
}

/// Metadata reported back to the host upon opening a stream.
#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub codec: Codec,
    pub content_type: &'static str,
    pub sample_rate: u32,
    pub channels: u8,
    /// Only set for lossless ALAC. Must remain `None` for AAC and E-AC-3 (Tidal 0.3.2 rule).
    pub bit_depth: Option<u8>,
    pub duration_ms: u64,
    pub content_length: u64,
    pub segment_count: usize,
}

enum ContainerMode {
    /// Lossless ALAC decoded to exact integer PCM (`i16`/`i24`) in a 44-byte RIFF/WAVE wrapper.
    AlacWav,
    /// Plain non-fragmented M4A for AAC-LC (`mp4a`) or Dolby Atmos (`ec-3` with `dec3`).
    PlainM4a {
        layout: M4aLayout,
    },
}

type Flight = Arc<(Mutex<Option<Result<Arc<Vec<u8>>>>>, Condvar)>;

/// One open seekable Apple Music stream with exact byte layout and bounded memory usage.
pub struct StreamAsset {
    stream_id: u64,
    adam_id: String,
    media: CbcsMedia,
    init: Init,
    mode: ContainerMode,
    header: Vec<u8>,
    /// Start byte offset (relative to start of media payload after `header`) of each segment.
    segment_starts: Vec<u64>,
    /// Exact byte length of each segment in the virtual file.
    segment_lengths: Vec<u64>,
    info: StreamInfo,
    fetcher: Arc<dyn RangeFetcher>,
    decryptors: Arc<dyn DecryptorFactory>,
    budget: Arc<SegmentBudget>,
    flights: Mutex<HashMap<usize, Flight>>,
}

impl StreamAsset {
    /// Selects the highest matching variant from `master` according to `prefer_atmos`
    /// and stereo `quality` (`"hires"`, `"lossless"`, `"aac"`).
    pub fn select_variant(
        master: &Master,
        quality: &str,
        prefer_atmos: bool,
    ) -> Result<(Codec, String)> {
        let mut wants = Vec::new();
        if prefer_atmos {
            wants.push(Want::Atmos);
        }
        match quality {
            "aac" => wants.push(Want::Aac),
            "lossless" => {
                wants.push(Want::Alac { hi_res: false });
                wants.push(Want::Aac);
            }
            _ => {
                wants.push(Want::Alac { hi_res: true });
                wants.push(Want::Aac);
            }
        }
        for want in wants {
            match want {
                Want::Atmos => {
                    if let Some(v) = master.select_atmos() {
                        return Ok((Codec::Atmos, v.url));
                    }
                }
                Want::Alac { hi_res } => {
                    if let Some(v) = master.select_alac(hi_res) {
                        return Ok((Codec::Alac, v.url));
                    }
                }
                Want::Aac => {
                    if let Some(v) = master.select_aac() {
                        return Ok((Codec::Aac, v.url));
                    }
                }
            }
        }
        Err(Error::Unavailable(
            "No supported ALAC, Dolby Atmos (E-AC-3), or stereo AAC variant in master playlist."
                .into(),
        ))
    }

    /// Opens a seekable stream from a parsed [`CbcsMedia`], verifying init and segment 0
    /// (and the last segment for M4A timelines) before returning so errors surface immediately.
    pub fn open(
        adam_id: String,
        codec: Codec,
        media: CbcsMedia,
        fetcher: Arc<dyn RangeFetcher>,
        decryptors: Arc<dyn DecryptorFactory>,
        budget: Arc<SegmentBudget>,
    ) -> Result<Arc<Self>> {
        if media.ranges.is_empty() {
            return Err(Error::Playlist("media playlist has no segments".into()));
        }
        let (init_off, init_len) = media.init_range.unwrap_or((0, media.ranges[0].0));
        if init_len == 0 {
            return Err(Error::Mp4("empty init section".into()));
        }
        let init_bytes = fetcher.fetch_range(&media.file_url, init_off, init_len)?;
        let (_reader, init) = fmp4::Reader::new(Cursor::new(init_bytes))?;

        // Warm the track key in the background while preparing segment 0.
        if let Some(track_key) = media
            .keys()
            .into_iter()
            .find(|k| !k.eq_ignore_ascii_case(hls::PREFETCH_KEY))
        {
            let dec = decryptors.create();
            dec.warm_key(&adam_id, track_key);
        }

        let stream_id = budget.next_stream_id();
        let seg0_frag = fetch_and_decrypt_segment(&adam_id, &media, &init, 0, &*fetcher, &*decryptors)?;
        let last_idx = media.ranges.len() - 1;
        let last_frag = if last_idx == 0 {
            None
        } else {
            Some(fetch_and_decrypt_segment(
                &adam_id,
                &media,
                &init,
                last_idx,
                &*fetcher,
                &*decryptors,
            )?)
        };

        let (mode, header, segment_starts, segment_lengths, seg0_payload, last_payload, bit_depth, content_type) =
            match codec {
                Codec::Alac => {
                    let (pcm0, frames0) = alac::decode_fragment(&init, &seg0_frag)?;
                    let (pcm_last, frames_last) = match &last_frag {
                        Some(f) => {
                            let (p, n) = alac::decode_fragment(&init, f)?;
                            (Some(p), n)
                        }
                        None => (None, frames0),
                    };
                    let frame_bytes = u64::from(init.channels.max(1)) * u64::from(init.bits / 8);
                    let (starts, lengths, total_frames) = build_segment_timeline(
                        &media.durations,
                        init.sample_rate,
                        frames0,
                        frames_last,
                        frame_bytes,
                    )?;
                    let hdr = alac::wav_header(
                        init.sample_rate,
                        u16::from(init.channels.max(1)),
                        u16::from(init.bits),
                        total_frames,
                    )?;
                    (
                        ContainerMode::AlacWav,
                        hdr,
                        starts,
                        lengths,
                        pcm0,
                        pcm_last,
                        Some(init.bits),
                        "audio/wav",
                    )
                }
                Codec::Aac | Codec::Atmos => {
                    let layout = match codec {
                        Codec::Aac => M4aLayout::aac(&init)?,
                        Codec::Atmos => {
                            let first_sample_len = seg0_frag
                                .samples
                                .first()
                                .map(|s| s.range.len())
                                .ok_or_else(|| Error::Mp4("empty E-AC-3 segment 0".into()))?;
                            M4aLayout::eac3(&init, first_sample_len)?
                        }
                        Codec::Alac => unreachable!(),
                    };
                    let unit_samples = match codec {
                        Codec::Aac => AAC_UNIT,
                        Codec::Atmos => EAC3_UNIT,
                        Codec::Alac => unreachable!(),
                    };
                    let (data0, units0, _) = layout.pack_fragment(&seg0_frag)?;
                    let (data_last, units_last, last_unit_dur) = match &last_frag {
                        Some(f) => {
                            let (d, u, dur) = layout.pack_fragment(f)?;
                            (Some(d), u, dur)
                        }
                        None => (None, units0, unit_samples as u32),
                    };
                    let (starts, lengths, total_units, total_samples) = build_m4a_timeline(
                        media.ranges.len(),
                        units0,
                        units_last,
                        unit_samples,
                        u64::from(last_unit_dur),
                        layout.slot_bytes as u64,
                    )?;
                    let hdr = layout.header(total_units, total_samples)?;
                    (
                        ContainerMode::PlainM4a { layout },
                        hdr,
                        starts,
                        lengths,
                        data0,
                        data_last,
                        None, // Never state bit depth for AAC or E-AC-3 (Tidal 0.3.2 rule).
                        "audio/mp4",
                    )
                }
            };

        let payload_len: u64 = segment_lengths.iter().sum();
        let content_length = header.len() as u64 + payload_len;
        let info = StreamInfo {
            codec,
            content_type,
            sample_rate: init.sample_rate,
            channels: init.channels.max(1),
            bit_depth,
            duration_ms: media.duration_ms(),
            content_length,
            segment_count: media.ranges.len(),
        };

        budget.reading(stream_id, 0);
        budget.keep(stream_id, 0, Arc::new(seg0_payload));
        if let Some(last_bytes) = last_payload {
            budget.keep(stream_id, last_idx, Arc::new(last_bytes));
        }

        let asset = Arc::new(Self {
            stream_id,
            adam_id,
            media,
            init,
            mode,
            header,
            segment_starts,
            segment_lengths,
            info,
            fetcher,
            decryptors,
            budget,
            flights: Mutex::new(HashMap::new()),
        });
        if asset.media.ranges.len() > 1 {
            asset.prefetch(1);
        }
        Ok(asset)
    }

    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    pub fn content_length(&self) -> u64 {
        self.info.content_length
    }

    /// Reads an exact byte slice `[offset .. offset + len)` of the virtual container.
    pub fn read_range(self: &Arc<Self>, offset: u64, len: usize) -> Result<Vec<u8>> {
        if offset >= self.info.content_length || len == 0 {
            return Ok(Vec::new());
        }
        let avail = (self.info.content_length - offset).min(len as u64) as usize;
        let mut out = Vec::with_capacity(avail);
        let mut cursor = offset;
        let header_len = self.header.len() as u64;

        if cursor < header_len {
            let take = ((header_len - cursor) as usize).min(avail);
            let start = cursor as usize;
            out.extend_from_slice(&self.header[start..start + take]);
            cursor += take as u64;
        }

        while out.len() < avail {
            let media_pos = cursor - header_len;
            let seg_idx = self.segment_index_for_byte(media_pos);
            self.budget.reading(self.stream_id, seg_idx);
            let seg_data = self.segment(seg_idx)?;
            if seg_idx + 1 < self.media.ranges.len() {
                self.prefetch(seg_idx + 1);
            }
            let local_off = (media_pos - self.segment_starts[seg_idx]) as usize;
            let remaining = avail - out.len();
            let seg_avail = seg_data.len().saturating_sub(local_off);
            if seg_avail == 0 {
                // Pad any minor rounding mismatch at the end of a segment cleanly with silence.
                let pad = ((self.segment_lengths[seg_idx] as usize).saturating_sub(local_off))
                    .min(remaining);
                if pad == 0 {
                    break;
                }
                out.resize(out.len() + pad, 0);
                cursor += pad as u64;
                continue;
            }
            let take = seg_avail.min(remaining);
            out.extend_from_slice(&seg_data[local_off..local_off + take]);
            cursor += take as u64;
        }
        Ok(out)
    }

    pub fn close(&self) {
        self.budget.forget(self.stream_id);
    }

    fn segment_index_for_byte(&self, media_pos: u64) -> usize {
        match self.segment_starts.binary_search(&media_pos) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    fn segment(self: &Arc<Self>, index: usize) -> Result<Arc<Vec<u8>>> {
        if let Some(hit) = self.budget.get(self.stream_id, index) {
            return Ok(hit);
        }
        let (flight, owner) = {
            let mut flights = self.flights.lock().unwrap();
            if let Some(existing) = flights.get(&index) {
                (existing.clone(), false)
            } else {
                let created: Flight = Arc::new((Mutex::new(None), Condvar::new()));
                flights.insert(index, created.clone());
                (created, true)
            }
        };
        if !owner {
            let mut guard = flight.0.lock().unwrap();
            while guard.is_none() {
                guard = flight.1.wait(guard).unwrap();
            }
            return match guard.as_ref().unwrap() {
                Ok(data) => Ok(data.clone()),
                Err(e) => Err(Error::Decode(e.to_string())),
            };
        }

        let res = self.load_segment(index).map(Arc::new);
        if let Ok(ref data) = res {
            self.budget.keep(self.stream_id, index, data.clone());
        }
        {
            let mut flights = self.flights.lock().unwrap();
            flights.remove(&index);
        }
        let ret = match &res {
            Ok(data) => Ok(data.clone()),
            Err(e) => Err(Error::Decode(e.to_string())),
        };
        {
            let mut guard = flight.0.lock().unwrap();
            *guard = Some(res);
            flight.1.notify_all();
        }
        ret
    }

    fn prefetch(self: &Arc<Self>, index: usize) {
        if index >= self.media.ranges.len() || self.budget.contains(self.stream_id, index) {
            return;
        }
        if self.flights.lock().unwrap().contains_key(&index) {
            return;
        }
        let this = self.clone();
        let _ = std::thread::Builder::new()
            .name("apple-music-seg-prefetch".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let _ = this.segment(index);
            });
    }

    fn load_segment(&self, index: usize) -> Result<Vec<u8>> {
        let frag = fetch_and_decrypt_segment(
            &self.adam_id,
            &self.media,
            &self.init,
            index,
            &*self.fetcher,
            &*self.decryptors,
        )?;
        let expected_len = self.segment_lengths[index] as usize;
        let mut bytes = match &self.mode {
            ContainerMode::AlacWav => alac::decode_fragment(&self.init, &frag)?.0,
            ContainerMode::PlainM4a { layout } => layout.pack_fragment(&frag)?.0,
        };
        if bytes.len() > expected_len {
            bytes.truncate(expected_len);
        } else if bytes.len() < expected_len {
            bytes.resize(expected_len, 0);
        }
        Ok(bytes)
    }
}

fn fetch_and_decrypt_segment(
    adam_id: &str,
    media: &CbcsMedia,
    init: &Init,
    index: usize,
    fetcher: &dyn RangeFetcher,
    decryptors: &dyn DecryptorFactory,
) -> Result<Fragment> {
    let (off, len) = media.ranges[index];
    let raw = fetcher.fetch_range(&media.file_url, off, len)?;
    let mut reader = fmp4::Reader::resume(Cursor::new(raw), init.clone(), off);
    let mut frag = reader
        .next_fragment()?
        .ok_or_else(|| Error::Mp4(format!("segment {index} contains no moof+mdat")))?;
    if init.tenc.is_some() {
        let key_uri = media
            .key_for_description(frag.sample_description_index)
            .or_else(|| media.key_for(index))
            .ok_or_else(|| Error::Decrypt(format!("no FairPlay key URI for segment {index}")))?;
        let key_adam = hls::key_adam_id(adam_id, key_uri);
        let key_kind = if key_adam == "0" { "prefetch" } else { "track" };
        let mut dec = decryptors.create();
        for attempt in 0..2 {
            dec.open_key(key_adam, key_uri)
                .map_err(|e| Error::Decrypt(format!("{e} ({key_kind} seg={index})")))?;
            match cbcs::decrypt_fragment(&mut *dec, init, &mut frag) {
                Ok(()) => break,
                Err(Error::StaleKey) if attempt == 0 => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(frag)
}

fn build_segment_timeline(
    durations: &[f64],
    sample_rate: u32,
    frames0: u64,
    frames_last: u64,
    frame_bytes: u64,
) -> Result<(Vec<u64>, Vec<u64>, u64)> {
    let n = durations.len();
    let mut starts = Vec::with_capacity(n);
    let mut lengths = Vec::with_capacity(n);
    let mut byte_cursor = 0u64;
    let mut total_frames = 0u64;
    for (i, &dur) in durations.iter().enumerate() {
        let frames = if i == 0 {
            frames0
        } else if i + 1 == n {
            frames_last
        } else if dur > 0.0 {
            (dur * f64::from(sample_rate)).round() as u64
        } else {
            frames0
        };
        let bytes = frames
            .checked_mul(frame_bytes)
            .ok_or_else(|| Error::Decode("segment byte length overflow".into()))?;
        starts.push(byte_cursor);
        lengths.push(bytes);
        byte_cursor += bytes;
        total_frames += frames;
    }
    Ok((starts, lengths, total_frames))
}

fn build_m4a_timeline(
    segment_count: usize,
    units0: u64,
    units_last: u64,
    unit_samples: u64,
    last_unit_dur: u64,
    slot_bytes: u64,
) -> Result<(Vec<u64>, Vec<u64>, u64, u64)> {
    let mut starts = Vec::with_capacity(segment_count);
    let mut lengths = Vec::with_capacity(segment_count);
    let mut byte_cursor = 0u64;
    let mut total_units = 0u64;
    for i in 0..segment_count {
        let units = if i == 0 {
            units0
        } else if i + 1 == segment_count {
            units_last
        } else {
            units0
        };
        let bytes = units
            .checked_mul(slot_bytes)
            .ok_or_else(|| Error::Mp4("M4A segment length overflow".into()))?;
        starts.push(byte_cursor);
        lengths.push(bytes);
        byte_cursor += bytes;
        total_units += units;
    }
    let total_samples = if total_units == 0 {
        0
    } else {
        (total_units - 1) * unit_samples + last_unit_dur.clamp(1, unit_samples)
    };
    Ok((starts, lengths, total_units, total_samples))
}

/// Manages active open streams inside the worker under a single global 32 MiB budget.
pub struct StreamManager {
    budget: Arc<SegmentBudget>,
    streams: Mutex<HashMap<u64, Arc<StreamAsset>>>,
}

impl Default for StreamManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamManager {
    pub fn new() -> Self {
        Self {
            budget: SegmentBudget::new(BUDGET),
            streams: Mutex::new(HashMap::new()),
        }
    }

    pub fn budget(&self) -> Arc<SegmentBudget> {
        self.budget.clone()
    }

    pub fn insert(&self, asset: Arc<StreamAsset>) -> u64 {
        let id = asset.stream_id;
        let mut map = self.streams.lock().unwrap();
        // Bound open stream handles to 32 (oldest evicted first).
        if map.len() >= 32
            && let Some(&oldest) = map.keys().min()
            && let Some(removed) = map.remove(&oldest)
        {
            removed.close();
        }
        map.insert(id, asset);
        id
    }

    pub fn get(&self, id: u64) -> Option<Arc<StreamAsset>> {
        self.streams.lock().unwrap().get(&id).cloned()
    }

    pub fn close(&self, id: u64) {
        if let Some(asset) = self.streams.lock().unwrap().remove(&id) {
            asset.close();
        }
    }

    pub fn close_all(&self) {
        let mut map = self.streams.lock().unwrap();
        for (_, asset) in map.drain() {
            asset.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn variant_selection_prefers_atmos_then_alac_then_aac() {
        let base = Url::parse("https://cdn.example/master.m3u8").unwrap();
        let text = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=768000,CODECS=\"ec-3\",AUDIO=\"audio-atmos-2768\"
atmos.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4500000,CODECS=\"alac\",AUDIO=\"audio-alac-stereo-192000-24\"
hires.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1500000,CODECS=\"alac\",AUDIO=\"audio-alac-stereo-48000-24\"
lossless.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=256000,CODECS=\"mp4a.40.2\",AUDIO=\"audio-stereo-256\"
aac.m3u8
";
        let master = Master::parse(&base, text).unwrap();
        assert_eq!(
            StreamAsset::select_variant(&master, "hires", true).unwrap().0,
            Codec::Atmos
        );
        let (c, u) = StreamAsset::select_variant(&master, "hires", false).unwrap();
        assert_eq!(c, Codec::Alac);
        assert!(u.ends_with("hires.m3u8"));

        let (c, u) = StreamAsset::select_variant(&master, "lossless", false).unwrap();
        assert_eq!(c, Codec::Alac);
        assert!(u.ends_with("lossless.m3u8"));

        let (c, u) = StreamAsset::select_variant(&master, "aac", false).unwrap();
        assert_eq!(c, Codec::Aac);
        assert!(u.ends_with("aac.m3u8"));
    }
}
