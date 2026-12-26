//! H.264 / HEVC NAL unit helpers shared by the encoder (keyframe detection)
//! and the MP4 muxer (parameter set extraction, length-prefixed samples).

/// Byte-stream container format of a compressed access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalFormat {
    /// Start-code separated NAL units (`00 00 01` or `00 00 00 01`).
    AnnexB,
    /// NAL units prefixed with a 4-byte big-endian length.
    LengthPrefixed,
}

/// Detects whether `data` starts with an Annex-B start code. Hardware Media
/// Foundation encoders normally emit Annex-B; length-prefixed (AVCC) samples
/// are accepted for robustness.
pub fn detect_format(data: &[u8]) -> NalFormat {
    if data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]) {
        NalFormat::AnnexB
    } else {
        NalFormat::LengthPrefixed
    }
}

/// Splits an access unit into NAL units (without start codes or length
/// prefixes), auto-detecting the format.
pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    split_nals_with(data, detect_format(data))
}

/// Splits an access unit in the given format.
pub fn split_nals_with(data: &[u8], format: NalFormat) -> Vec<&[u8]> {
    match format {
        NalFormat::AnnexB => split_annex_b(data),
        NalFormat::LengthPrefixed => split_length_prefixed(data),
    }
}

/// Visits every Annex-B NAL unit (without start codes) with zero allocations.
/// Stops early when `visit` returns `false`.
pub fn for_each_annex_b_nal<'a>(data: &'a [u8], mut visit: impl FnMut(&'a [u8]) -> bool) {
    let len = data.len();
    let mut i = 0usize;
    let mut current_start: Option<usize> = None;
    while i + 2 < len {
        let b2 = data[i + 2];
        if b2 > 1 {
            i += 3;
            continue;
        }
        let sc_len = if data[i] == 0 && data[i + 1] == 0 {
            if b2 == 1 {
                3
            } else if i + 3 < len && data[i + 3] == 1 {
                4
            } else {
                0
            }
        } else {
            0
        };
        if sc_len != 0 {
            if let Some(nal_start) = current_start {
                let mut nal_end = i;
                while nal_end > nal_start && data[nal_end - 1] == 0 {
                    nal_end -= 1;
                }
                if nal_end > nal_start && !visit(&data[nal_start..nal_end]) {
                    return;
                }
            }
            current_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }
    if let Some(nal_start) = current_start {
        if len > nal_start {
            let _ = visit(&data[nal_start..len]);
        }
    }
}

/// Visits every 4-byte length-prefixed NAL unit with zero allocations.
/// Stops early on malformed data or when `visit` returns `false`.
pub fn for_each_length_prefixed_nal<'a>(data: &'a [u8], mut visit: impl FnMut(&'a [u8]) -> bool) {
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > data.len() {
            break;
        }
        if !visit(&data[pos..pos + len]) {
            return;
        }
        pos += len;
    }
}

/// Visits every NAL unit (Annex-B or 4-byte length-prefixed) with zero allocations.
/// Stops early when `visit` returns `false`.
pub fn for_each_nal<'a>(data: &'a [u8], visit: impl FnMut(&'a [u8]) -> bool) {
    match detect_format(data) {
        NalFormat::AnnexB => for_each_annex_b_nal(data, visit),
        NalFormat::LengthPrefixed => for_each_length_prefixed_nal(data, visit),
    }
}

/// Splits an Annex-B byte stream into NAL units.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    for_each_annex_b_nal(data, |nal| {
        out.push(nal);
        true
    });
    out
}

/// Splits 4-byte length-prefixed NAL units. Stops at the first malformed entry.
pub fn split_length_prefixed(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    for_each_length_prefixed_nal(data, |nal| {
        out.push(nal);
        true
    });
    out
}

/// NAL unit type. For H.264 this is the low 5 bits of the first byte; for
/// HEVC it is bits 1..6 of the two-byte NAL unit header.
pub fn nal_unit_type(nal: &[u8], hevc: bool) -> Option<u8> {
    let first = *nal.first()?;
    if hevc {
        Some((first >> 1) & 0x3F)
    } else {
        Some(first & 0x1F)
    }
}

/// H.264 NAL types.
pub const H264_SPS: u8 = 7;
/// H.264 picture parameter set.
pub const H264_PPS: u8 = 8;
/// H.264 IDR slice.
pub const H264_IDR: u8 = 5;

/// HEVC NAL types.
pub const HEVC_VPS: u8 = 32;
/// HEVC sequence parameter set.
pub const HEVC_SPS: u8 = 33;
/// HEVC picture parameter set.
pub const HEVC_PPS: u8 = 34;

/// True when the access unit contains an IDR (or HEVC IRAP) picture, i.e. a
/// point where decoding can start.
pub fn is_keyframe(data: &[u8], hevc: bool) -> bool {
    let mut found = false;
    for_each_nal(data, |nal| match nal_unit_type(nal, hevc) {
        Some(t) if hevc && matches!(t, 16..=21) => {
            found = true;
            false
        }
        Some(t) if !hevc && t == H264_IDR => {
            found = true;
            false
        }
        // First VCL slice NAL decides the picture type; stop scanning P-frames.
        Some(t) if hevc && t <= 31 => false,
        Some(t) if !hevc && (1..=4).contains(&t) => false,
        _ => true,
    });
    found
}

/// True when the access unit carries parameter sets (SPS/PPS; VPS for HEVC).
pub fn has_parameter_sets(data: &[u8], hevc: bool) -> bool {
    let mut has_vps = !hevc;
    let mut has_sps = false;
    let mut has_pps = false;
    for_each_nal(data, |nal| {
        match nal_unit_type(nal, hevc) {
            Some(t) if hevc && t == HEVC_VPS => has_vps = true,
            Some(t) if hevc && t == HEVC_SPS => has_sps = true,
            Some(t) if hevc && t == HEVC_PPS => has_pps = true,
            Some(t) if !hevc && t == H264_SPS => has_sps = true,
            Some(t) if !hevc && t == H264_PPS => has_pps = true,
            // Parameter sets precede VCL slice NALs in an access unit.
            Some(t) if hevc && t <= 31 => return false,
            Some(t) if !hevc && (1..=5).contains(&t) => return false,
            _ => {}
        }
        !(has_vps && has_sps && has_pps)
    });
    has_vps && has_sps && has_pps
}

/// Rewrites an access unit as 4-byte length-prefixed NAL units (MP4 sample
/// format for `avcC` / `hvcC` with `lengthSizeMinusOne == 3`).
pub fn to_length_prefixed(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 8);
    for_each_nal(data, |nal| {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
        true
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    #[test]
    fn splits_annex_b_with_three_and_four_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS with 4-byte start code
            0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS with 3-byte start code
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR
        ];
        assert_eq!(detect_format(&stream), NalFormat::AnnexB);
        let nals = split_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0x00, 0x1E]);
        assert_eq!(nals[1], &[0x68, 0xCE, 0x3C, 0x80]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84, 0x00]);
        assert_eq!(nal_unit_type(nals[0], false), Some(7));
        assert_eq!(nal_unit_type(nals[2], false), Some(5));
        assert!(is_keyframe(&stream, false));
        assert!(has_parameter_sets(&stream, false));
    }

    #[test]
    fn handles_length_prefixed_access_units() {
        let mut au = Vec::new();
        for nal in [&[0x67u8, 0x64, 0x00, 0x1F][..], &[0x68, 0xEE, 0x3C, 0x80][..], &[0x65, 0x01, 0x02][..]] {
            au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            au.extend_from_slice(nal);
        }
        assert_eq!(detect_format(&au), NalFormat::LengthPrefixed);
        let nals = split_nals(&au);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0][0], 0x67);
        assert!(is_keyframe(&au, false));
        // Converting to length-prefixed again is idempotent.
        assert_eq!(to_length_prefixed(&au), au);
        // Malformed trailing data is ignored.
        let broken = [&au[..], &[0, 0, 0, 50, 1, 2]].concat();
        assert_eq!(split_nals(&broken).len(), 3);
    }

    #[test]
    fn converts_annex_b_to_length_prefixed() {
        let stream = annex_b(&[&[0x67, 1, 2], &[0x68, 3], &[0x65, 4, 5, 6]]);
        let lp = to_length_prefixed(&stream);
        assert_eq!(&lp[..4], &[0, 0, 0, 3]);
        assert_eq!(&lp[4..7], &[0x67, 1, 2]);
        assert_eq!(&lp[7..11], &[0, 0, 0, 2]);
        assert_eq!(&lp[11..13], &[0x68, 3]);
        assert_eq!(&lp[13..17], &[0, 0, 0, 4]);
        assert_eq!(split_nals(&lp).len(), 3);
    }

    #[test]
    fn hevc_types_and_keyframes() {
        // HEVC NAL header: first byte = (type << 1), second byte = layer/tid.
        let vps = [0x40u8, 0x01, 0x0C];
        let sps = [0x42, 0x01, 0x01];
        let pps = [0x44, 0x01, 0xC1];
        let idr = [0x26, 0x01, 0xAF]; // type 19 (IDR_W_RADL)
        let trail = [0x02, 0x01, 0xD0]; // type 1
        let key = annex_b(&[&vps, &sps, &pps, &idr]);
        let p = annex_b(&[&trail]);
        assert_eq!(nal_unit_type(&vps, true), Some(32));
        assert_eq!(nal_unit_type(&sps, true), Some(33));
        assert_eq!(nal_unit_type(&pps, true), Some(34));
        assert_eq!(nal_unit_type(&idr, true), Some(19));
        assert!(is_keyframe(&key, true));
        assert!(!is_keyframe(&p, true));
        assert!(has_parameter_sets(&key, true));
        assert!(!has_parameter_sets(&p, true));
        // H.264 interpretation of the same bytes must not report a keyframe.
        assert!(!is_keyframe(&p, false));
    }

    #[test]
    fn empty_and_tiny_inputs() {
        assert!(split_nals(&[]).is_empty());
        assert!(split_nals(&[0, 0, 1]).is_empty());
        assert!(!is_keyframe(&[], false));
        assert_eq!(nal_unit_type(&[], false), None);
        assert!(to_length_prefixed(&[]).is_empty());
    }
}
