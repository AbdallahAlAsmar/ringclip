//! Zero-re-encode, GOP-aligned MP4 stream-copy trimmer.
//!
//! Reads the `moov` sample tables from an existing `.mp4` file (as produced by
//! `ringclip-muxer` or any standard H.264/HEVC + AAC writer), snaps the start
//! time backward to the nearest video keyframe (`stss`), slices every track's
//! compressed samples without decoding or re-encoding, and writes a fresh
//! playable `.mp4` through [`crate::write_mp4`].

use crate::{AudioTrack, MuxError, MuxSummary, VideoTrack, invalid, write_mp4};
use ringclip_core::{EncodedSample, SampleRef, UNITS_PER_SEC, VideoCodec};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

/// Result of trimming an `.mp4` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimSummary {
    /// Mux summary of the output file.
    pub mux: MuxSummary,
    /// Actual start time in milliseconds (snapped back to the keyframe).
    pub snapped_start_ms: u64,
    /// Actual end time in milliseconds.
    pub actual_end_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct BoxHdr {
    kind: [u8; 4],
    payload_start: u64,
    end: u64,
}

fn read_u16_be(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32_be(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn read_u64_be(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn iter_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let kind: [u8; 4] = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (size, hdr) = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let s = read_u64_be(data, pos + 8).unwrap_or(0) as usize;
            (s, 16)
        } else if size32 == 0 {
            (data.len() - pos, 8)
        } else {
            (size32 as usize, 8)
        };
        if size < hdr || pos + size > data.len() {
            break;
        }
        out.push((kind, &data[pos + hdr..pos + size]));
        pos += size;
    }
    out
}

fn find_box<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    iter_boxes(data)
        .into_iter()
        .find(|(k, _)| k == target)
        .map(|(_, body)| body)
}

fn read_top_box_header<R: Read + Seek>(r: &mut R, pos: u64, file_len: u64) -> Result<Option<BoxHdr>, MuxError> {
    if pos + 8 > file_len {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(pos))?;
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr)?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (size, hdr_len) = if size32 == 1 {
        if pos + 16 > file_len {
            return Err(invalid("truncated 64-bit MP4 box header"));
        }
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext)?;
        (u64::from_be_bytes(ext), 16u64)
    } else if size32 == 0 {
        (file_len - pos, 8u64)
    } else {
        (size32, 8u64)
    };
    if size < hdr_len || pos + size > file_len {
        return Err(invalid("invalid MP4 box size"));
    }
    Ok(Some(BoxHdr {
        kind,
        payload_start: pos + hdr_len,
        end: pos + size,
    }))
}

#[derive(Clone)]
struct ParsedSample {
    offset: u64,
    size: u32,
    pts_100ns: i64,
    duration_100ns: i64,
    keyframe: bool,
}

enum ParsedKind {
    Video {
        codec: VideoCodec,
        width: u32,
        height: u32,
    },
    Audio {
        sample_rate: u32,
        channels: u16,
        asc: Option<Vec<u8>>,
        name: Option<String>,
    },
}

struct ParsedTrack {
    kind: ParsedKind,
    timescale: u32,
    samples: Vec<ParsedSample>,
}

fn parse_stts(body: &[u8]) -> Option<Vec<(u32, u32)>> {
    if body.len() < 8 {
        return None;
    }
    let count = read_u32_be(body, 4)? as usize;
    let mut out = Vec::with_capacity(count);
    let mut off = 8;
    for _ in 0..count {
        let sc = read_u32_be(body, off)?;
        let sd = read_u32_be(body, off + 4)?;
        out.push((sc, sd));
        off += 8;
    }
    Some(out)
}

fn parse_stss(body: &[u8]) -> Vec<u32> {
    if body.len() < 8 {
        return Vec::new();
    }
    let count = read_u32_be(body, 4).unwrap_or(0) as usize;
    let mut out = Vec::with_capacity(count);
    let mut off = 8;
    for _ in 0..count {
        if let Some(n) = read_u32_be(body, off) {
            out.push(n);
        }
        off += 4;
    }
    out
}

fn parse_stsc(body: &[u8]) -> Option<Vec<(u32, u32, u32)>> {
    if body.len() < 8 {
        return None;
    }
    let count = read_u32_be(body, 4)? as usize;
    let mut out = Vec::with_capacity(count);
    let mut off = 8;
    for _ in 0..count {
        out.push((
            read_u32_be(body, off)?,
            read_u32_be(body, off + 4)?,
            read_u32_be(body, off + 8)?,
        ));
        off += 12;
    }
    Some(out)
}

fn parse_stsz(body: &[u8]) -> Option<Vec<u32>> {
    if body.len() < 12 {
        return None;
    }
    let default_size = read_u32_be(body, 4)?;
    let count = read_u32_be(body, 8)? as usize;
    if default_size != 0 {
        return Some(vec![default_size; count]);
    }
    let mut out = Vec::with_capacity(count);
    let mut off = 12;
    for _ in 0..count {
        out.push(read_u32_be(body, off)?);
        off += 4;
    }
    Some(out)
}

fn parse_chunk_offsets(stbl: &[u8]) -> Option<Vec<u64>> {
    if let Some(stco) = find_box(stbl, b"stco") {
        if stco.len() < 8 {
            return None;
        }
        let count = read_u32_be(stco, 4)? as usize;
        let mut out = Vec::with_capacity(count);
        let mut off = 8;
        for _ in 0..count {
            out.push(read_u32_be(stco, off)? as u64);
            off += 4;
        }
        return Some(out);
    }
    if let Some(co64) = find_box(stbl, b"co64") {
        if co64.len() < 8 {
            return None;
        }
        let count = read_u32_be(co64, 4)? as usize;
        let mut out = Vec::with_capacity(count);
        let mut off = 8;
        for _ in 0..count {
            out.push(read_u64_be(co64, off)?);
            off += 8;
        }
        return Some(out);
    }
    None
}

fn parse_mdhd_timescale(mdhd: &[u8]) -> Option<u32> {
    if mdhd.len() < 16 {
        return None;
    }
    let version = mdhd[0];
    if version == 1 {
        read_u32_be(mdhd, 20)
    } else {
        read_u32_be(mdhd, 12)
    }
}

fn parse_edts_delay_ms(trak: &[u8]) -> i64 {
    let Some(edts) = find_box(trak, b"edts") else {
        return 0;
    };
    let Some(elst) = find_box(edts, b"elst") else {
        return 0;
    };
    if elst.len() < 8 {
        return 0;
    }
    let version = elst[0];
    let count = read_u32_be(elst, 4).unwrap_or(0) as usize;
    if count == 0 {
        return 0;
    }
    if version == 1 {
        if elst.len() < 28 {
            return 0;
        }
        let seg_dur = read_u64_be(elst, 8).unwrap_or(0);
        let media_time = read_u64_be(elst, 16).unwrap_or(0) as i64;
        if media_time == -1 { seg_dur as i64 } else { 0 }
    } else {
        if elst.len() < 20 {
            return 0;
        }
        let seg_dur = read_u32_be(elst, 8).unwrap_or(0);
        let media_time = read_u32_be(elst, 12).unwrap_or(0) as i32;
        if media_time == -1 { seg_dur as i64 } else { 0 }
    }
}

fn parse_esds_asc(esds: &[u8]) -> Option<Vec<u8>> {
    // Scan descriptor tags inside esds (skipping 4-byte full-box header).
    let mut i = 4usize;
    let read_len = |data: &[u8], pos: &mut usize| -> Option<usize> {
        let mut val = 0usize;
        for _ in 0..4 {
            let b = *data.get(*pos)?;
            *pos += 1;
            val = (val << 7) | ((b & 0x7F) as usize);
            if b & 0x80 == 0 {
                return Some(val);
            }
        }
        Some(val)
    };
    while i < esds.len() {
        let tag = esds[i];
        i += 1;
        let len = read_len(esds, &mut i)?;
        match tag {
            0x03 => {
                // ES_Descriptor: skip es_id (2) + flags (1)
                if i + 3 > esds.len() {
                    return None;
                }
                i += 3;
            }
            0x04 => {
                // DecoderConfigDescriptor: skip fixed 13 bytes
                if i + 13 > esds.len() {
                    return None;
                }
                i += 13;
            }
            0x05 => {
                // DecoderSpecificInfo = AudioSpecificConfig
                return esds.get(i..i + len).map(|s| s.to_vec());
            }
            _ => {
                i = i.saturating_add(len);
            }
        }
    }
    None
}

fn parse_trak(trak: &[u8], mvhd_timescale: u32) -> Option<ParsedTrack> {
    let mdia = find_box(trak, b"mdia")?;
    let mdhd = find_box(mdia, b"mdhd")?;
    let timescale = parse_mdhd_timescale(mdhd)?;
    if timescale == 0 {
        return None;
    }
    let hdlr = find_box(mdia, b"hdlr")?;
    if hdlr.len() < 12 {
        return None;
    }
    let handler: [u8; 4] = [hdlr[8], hdlr[9], hdlr[10], hdlr[11]];
    let handler_name = hdlr
        .get(24..)
        .map(|s| {
            let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
            String::from_utf8_lossy(&s[..end]).trim().to_string()
        })
        .filter(|s| !s.is_empty());

    let minf = find_box(mdia, b"minf")?;
    let stbl = find_box(minf, b"stbl")?;
    let stsd = find_box(stbl, b"stsd")?;
    if stsd.len() < 16 {
        return None;
    }
    let (entry_kind, entry_body) = iter_boxes(&stsd[8..]).into_iter().next()?;
    let kind = match &handler {
        b"vide" => {
            let codec = if &entry_kind == b"hvc1" || &entry_kind == b"hev1" {
                VideoCodec::Hevc
            } else if &entry_kind == b"avc1" || &entry_kind == b"avc3" {
                VideoCodec::H264
            } else {
                return None;
            };
            let width = read_u16_be(entry_body, 24)? as u32;
            let height = read_u16_be(entry_body, 26)? as u32;
            ParsedKind::Video {
                codec,
                width,
                height,
            }
        }
        b"soun" => {
            if &entry_kind != b"mp4a" {
                return None;
            }
            let channels = read_u16_be(entry_body, 16)?;
            let sample_rate = (read_u32_be(entry_body, 24)? >> 16).max(1);
            let asc = entry_body
                .get(28..)
                .and_then(|sub| find_box(sub, b"esds"))
                .and_then(parse_esds_asc);
            ParsedKind::Audio {
                sample_rate,
                channels,
                asc,
                name: handler_name,
            }
        }
        _ => return None,
    };

    let stts = parse_stts(find_box(stbl, b"stts")?)?;
    let stsc = parse_stsc(find_box(stbl, b"stsc")?)?;
    let sizes = parse_stsz(find_box(stbl, b"stsz")?)?;
    let chunk_offsets = parse_chunk_offsets(stbl)?;
    let stss = find_box(stbl, b"stss").map(parse_stss).unwrap_or_default();
    let all_keys = matches!(kind, ParsedKind::Audio { .. }) || stss.is_empty();
    let mut key_set = vec![all_keys; sizes.len()];
    if !all_keys {
        for sample_1based in stss {
            if sample_1based >= 1 {
                let idx = (sample_1based - 1) as usize;
                if let Some(flag) = key_set.get_mut(idx) {
                    *flag = true;
                }
            }
        }
    }

    // Expand sample file offsets from stsc + stco/co64 + stsz.
    let mut offsets = vec![0u64; sizes.len()];
    let mut sample_idx = 0usize;
    let total_chunks = chunk_offsets.len();
    for (ci, &chunk_off) in chunk_offsets.iter().enumerate() {
        let chunk_1based = (ci + 1) as u32;
        let spc = stsc
            .iter()
            .rev()
            .find(|(first, _, _)| *first <= chunk_1based)
            .map(|(_, spc, _)| *spc as usize)
            .unwrap_or(1);
        let _ = total_chunks;
        let mut off = chunk_off;
        for _ in 0..spc {
            if sample_idx >= sizes.len() {
                break;
            }
            offsets[sample_idx] = off;
            off += sizes[sample_idx] as u64;
            sample_idx += 1;
        }
    }

    // Expand sample timestamps in 100 ns units from stts + optional edit delay.
    let delay_ms = parse_edts_delay_ms(trak);
    let delay_100ns = if mvhd_timescale > 0 {
        delay_ms as i128 * UNITS_PER_SEC as i128 / mvhd_timescale as i128
    } else {
        0
    } as i64;
    let mut ticks = 0u64;
    let mut samples = Vec::with_capacity(sizes.len());
    let mut s_idx = 0usize;
    for (run_count, run_delta) in stts {
        for _ in 0..run_count {
            if s_idx >= sizes.len() {
                break;
            }
            let pts_100ns =
                delay_100ns + (ticks as i128 * UNITS_PER_SEC as i128 / timescale as i128) as i64;
            let duration_100ns =
                (run_delta as i128 * UNITS_PER_SEC as i128 / timescale as i128) as i64;
            samples.push(ParsedSample {
                offset: offsets[s_idx],
                size: sizes[s_idx],
                pts_100ns,
                duration_100ns: duration_100ns.max(1),
                keyframe: key_set[s_idx],
            });
            ticks += run_delta as u64;
            s_idx += 1;
        }
    }
    if samples.is_empty() {
        return None;
    }
    Some(ParsedTrack {
        kind,
        timescale,
        samples,
    })
}

fn read_sample_ref(file: &mut File, s: &ParsedSample, origin_100ns: i64) -> Result<SampleRef, MuxError> {
    let mut data = vec![0u8; s.size as usize];
    file.seek(SeekFrom::Start(s.offset))?;
    file.read_exact(&mut data)?;
    Ok(Arc::new(EncodedSample::new(
        data,
        s.pts_100ns - origin_100ns,
        s.duration_100ns,
        s.keyframe,
    )))
}

/// Trims `src` to `[start_ms, end_ms]` by GOP-aligned stream copy (no re-encode)
/// and writes the resulting clip to `dst`.
pub fn trim_mp4(
    src: &Path,
    dst: &Path,
    start_ms: u64,
    end_ms: u64,
) -> Result<TrimSummary, MuxError> {
    if end_ms <= start_ms {
        return Err(invalid("trim end time must be after start time"));
    }
    let mut file = File::open(src)?;
    let file_len = file.metadata()?.len();
    let mut pos = 0u64;
    let mut moov_bytes: Option<Vec<u8>> = None;
    while let Some(hdr) = read_top_box_header(&mut file, pos, file_len)? {
        if &hdr.kind == b"moov" {
            let len = (hdr.end - hdr.payload_start) as usize;
            let mut buf = vec![0u8; len];
            file.seek(SeekFrom::Start(hdr.payload_start))?;
            file.read_exact(&mut buf)?;
            moov_bytes = Some(buf);
            break;
        }
        pos = hdr.end;
    }
    let moov = moov_bytes.ok_or_else(|| invalid("MP4 file has no moov atom"))?;
    let mvhd = find_box(&moov, b"mvhd").ok_or_else(|| invalid("MP4 file has no mvhd atom"))?;
    let mvhd_timescale = parse_mdhd_timescale(mvhd).unwrap_or(1_000);

    let mut video_track: Option<ParsedTrack> = None;
    let mut audio_tracks: Vec<ParsedTrack> = Vec::new();
    for (kind, body) in iter_boxes(&moov) {
        if &kind == b"trak" {
            if let Some(track) = parse_trak(body, mvhd_timescale) {
                match track.kind {
                    ParsedKind::Video { .. } if video_track.is_none() => video_track = Some(track),
                    ParsedKind::Audio { .. } => audio_tracks.push(track),
                    _ => {}
                }
            }
        }
    }
    let vtrack = video_track.ok_or_else(|| invalid("MP4 file has no supported H.264/HEVC video track"))?;
    let start_100ns = start_ms as i64 * 10_000;
    let end_100ns = end_ms as i64 * 10_000;

    // Snap start backward to the nearest keyframe so decoding begins cleanly.
    let mut v_lo = vtrack
        .samples
        .iter()
        .rposition(|s| s.keyframe && s.pts_100ns <= start_100ns)
        .unwrap_or(0);
    // Ensure we always start on an actual keyframe.
    if !vtrack.samples[v_lo].keyframe {
        v_lo = vtrack.samples.iter().position(|s| s.keyframe).unwrap_or(0);
    }
    let v_hi = vtrack
        .samples
        .iter()
        .position(|s| s.pts_100ns >= end_100ns)
        .unwrap_or(vtrack.samples.len())
        .max(v_lo + 1)
        .min(vtrack.samples.len());
    let origin_100ns = vtrack.samples[v_lo].pts_100ns;
    let end_actual_100ns = vtrack.samples[v_hi - 1].pts_100ns + vtrack.samples[v_hi - 1].duration_100ns;

    let mut video_samples: Vec<SampleRef> = Vec::with_capacity(v_hi - v_lo);
    for s in &vtrack.samples[v_lo..v_hi] {
        video_samples.push(read_sample_ref(&mut file, s, origin_100ns)?);
    }

    let (codec, width, height) = match vtrack.kind {
        ParsedKind::Video {
            codec,
            width,
            height,
        } => (codec, width, height),
        _ => unreachable!(),
    };
    let fps_num = (vtrack.timescale / 1_000).max(1);
    let mut audio_buffers: Vec<(ParsedKind, Vec<SampleRef>)> = Vec::with_capacity(audio_tracks.len());
    for at in audio_tracks {
        let mut samples = Vec::new();
        for s in &at.samples {
            if s.pts_100ns >= origin_100ns && s.pts_100ns < end_actual_100ns {
                samples.push(read_sample_ref(&mut file, s, origin_100ns)?);
            }
        }
        if !samples.is_empty() {
            audio_buffers.push((at.kind, samples));
        }
    }
    let audio_inputs: Vec<AudioTrack<'_>> = audio_buffers
        .iter()
        .map(|(k, samples)| match k {
            ParsedKind::Audio {
                sample_rate,
                channels,
                asc,
                name,
            } => AudioTrack {
                sample_rate: *sample_rate,
                channels: *channels,
                asc: asc.as_deref(),
                name: name.as_deref(),
                samples,
            },
            _ => unreachable!(),
        })
        .collect();
    let video_input = VideoTrack {
        codec,
        width,
        height,
        fps_num,
        fps_den: 1,
        samples: &video_samples,
    };
    // Write to a sibling temporary file first so trimming in place never corrupts src.
    let tmp = dst.with_extension("trim.tmp.mp4");
    let mux = write_mp4(&tmp, &video_input, &audio_inputs)?;
    if dst.exists() {
        let _ = std::fs::remove_file(dst);
    }
    std::fs::rename(&tmp, dst)?;
    Ok(TrimSummary {
        mux,
        snapped_start_ms: (origin_100ns.max(0) / 10_000) as u64,
        actual_end_ms: (end_actual_100ns.max(0) / 10_000) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_h264_and_aac_mp4_at_gop_boundary() {
        let dir = std::env::temp_dir().join(format!("ringclip-trim-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("src.mp4");
        let dst = dir.join("dst.mp4");

        // 4 seconds at 30 fps (120 frames), keyframe every 30 frames (1 s GOP).
        let sps = [0x67u8, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40];
        let pps = [0x68u8, 0xEE, 0x3C, 0x80];
        let mut video = Vec::new();
        let dur = UNITS_PER_SEC / 30;
        for i in 0..120i64 {
            let key = i % 30 == 0;
            let mut data = Vec::new();
            if key {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&sps);
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&pps);
                data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, i as u8]);
            } else {
                data.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, i as u8]);
            }
            video.push(Arc::new(EncodedSample::new(data, i * dur, dur, key)));
        }
        let a_dur = 1024 * UNITS_PER_SEC / 48_000;
        let audio: Vec<SampleRef> = (0..180i64)
            .map(|i| Arc::new(EncodedSample::new(vec![0xAA; 16], i * a_dur, a_dur, true)))
            .collect();

        let vt = VideoTrack {
            codec: VideoCodec::H264,
            width: 1280,
            height: 720,
            fps_num: 30,
            fps_den: 1,
            samples: &video,
        };
        let at = [AudioTrack {
            sample_rate: 48_000,
            channels: 2,
            asc: None,
            name: Some("System Audio"),
            samples: &audio,
        }];
        write_mp4(&src, &vt, &at).expect("write src");

        // Request 1.5s..3.0s -> should snap start back to 1.0s keyframe (frame 30).
        let trimmed = trim_mp4(&src, &dst, 1_500, 3_000).expect("trim");
        assert!(trimmed.snapped_start_ms <= 1_001 && trimmed.snapped_start_ms >= 999);
        assert_eq!(trimmed.mux.video_samples, 60);
        assert!(trimmed.mux.audio_samples > 0);
        assert!(dst.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
