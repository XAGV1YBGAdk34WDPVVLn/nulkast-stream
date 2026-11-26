//! Pure-Rust FLV video/audio tag builder & H.264 Annex-B -> AVCC converter
//! compliant with Twitch RTMP/RTMPS ingest specifications.

/// Split an H.264 Annex-B byte stream (`00 00 01` or `00 00 00 01` start codes)
/// into individual raw NAL units (without start codes).
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();
    let mut i = 0;

    let mut start_opt: Option<usize> = None;

    while i < len {
        let start_code_len = if i + 3 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else if i + 2 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if start_code_len > 0 {
            if let Some(start) = start_opt {
                if i > start {
                    nalus.push(&data[start..i]);
                }
            }
            i += start_code_len;
            start_opt = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = start_opt {
        if len > start {
            nalus.push(&data[start..len]);
        }
    }

    nalus
}

/// Extract the first SPS (NAL type 7) and PPS (NAL type 8) from an Annex-B stream.
pub fn extract_sps_pps(annex_b: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    for nalu in split_annex_b_nalus(annex_b) {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        match nal_type {
            7 if sps.is_none() => sps = Some(nalu.to_vec()),
            8 if pps.is_none() => pps = Some(nalu.to_vec()),
            _ => {}
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }

    match (sps, pps) {
        (Some(s), Some(p)) if s.len() >= 4 => Some((s, p)),
        _ => None,
    }
}

/// Build an FLV AVC Sequence Header tag body (`AVCDecoderConfigurationRecord`)
/// from raw SPS and PPS NAL units. Returns `None` if SPS/PPS are malformed.
pub fn build_avc_sequence_header(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() || sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return None;
    }
    let mut out = Vec::with_capacity(16 + sps.len() + pps.len());

    // FLV VideoTagHeader:
    // FrameType = 1 (keyframe) << 4 | CodecID = 7 (AVC) => 0x17
    out.push(0x17);
    // AVCPacketType = 0 (AVC sequence header)
    out.push(0x00);
    // CompositionTime = 0 (3 bytes, big-endian)
    out.extend_from_slice(&[0x00, 0x00, 0x00]);

    // AVCDecoderConfigurationRecord (ISO/IEC 14496-15):
    out.push(0x01); // configurationVersion
    out.push(sps[1]); // AVCProfileIndication
    out.push(sps[2]); // profile_compatibility
    out.push(sps[3]); // AVCLevelIndication
    out.push(0xFF); // 6 bits reserved (111111) + 2 bits lengthSizeMinusOne (3 => 4-byte lengths)

    // numOfSequenceParameterSets (3 bits reserved 111 + 5 bits count = 1 => 0xE1)
    out.push(0xE1);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);

    // numOfPictureParameterSets = 1
    out.push(0x01);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);

    Some(out)
}

/// Convert an Annex-B encoded H.264 access unit into an FLV AVC NALU tag body.
/// Strips SPS/PPS/AUD NALUs (which belong in the sequence header or aren't needed)
/// and prefixes each remaining NALU with its 4-byte big-endian length.
/// Returns `(flv_tag_body, is_keyframe)`.
pub fn build_avc_nalu_tag(annex_b: &[u8], cts_ms: i32) -> Option<(Vec<u8>, bool)> {
    let nalus = split_annex_b_nalus(annex_b);
    let mut is_keyframe = false;
    let mut payload_len = 0usize;
    let mut filtered: Vec<&[u8]> = Vec::with_capacity(nalus.len());

    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        match nal_type {
            5 => {
                is_keyframe = true;
                payload_len += 4 + nalu.len();
                filtered.push(nalu);
            }
            // Skip SPS(7), PPS(8), AUD(9) in per-frame NALU payload
            7 | 8 | 9 => {}
            _ => {
                payload_len += 4 + nalu.len();
                filtered.push(nalu);
            }
        }
    }

    if filtered.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(5 + payload_len);
    // FrameType: 1 = keyframe (0x17), 2 = interframe (0x27)
    out.push(if is_keyframe { 0x17 } else { 0x27 });
    // AVCPacketType = 1 (AVC NALU)
    out.push(0x01);
    // CompositionTime (24-bit signed big-endian)
    let cts = cts_ms.clamp(-8_388_608, 8_388_607);
    out.push(((cts >> 16) & 0xFF) as u8);
    out.push(((cts >> 8) & 0xFF) as u8);
    out.push((cts & 0xFF) as u8);

    for nalu in filtered {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }

    Some((out, is_keyframe))
}

/// Build an FLV AAC Sequence Header tag body for AAC-LC 48 kHz Stereo.
/// AudioSpecificConfig for AAC-LC (objectType=2), 48 kHz (index=3), Stereo (ch=2):
///   00010_0011_0010_000 = 0x11 0x90
pub fn build_aac_sequence_header_48k_stereo() -> Vec<u8> {
    // SoundFormat=10 (AAC) << 4 | SoundRate=3 (44kHz/AAC) << 2 | SoundSize=1 (16-bit) << 1 | SoundType=1 (stereo)
    // = 0xAF
    // AACPacketType = 0 (AAC sequence header)
    vec![0xAF, 0x00, 0x11, 0x90]
}

/// Build an FLV AAC Raw Frame tag body from a raw AAC-LC frame (without ADTS header).
pub fn build_aac_raw_tag(raw_aac_frame: &[u8]) -> Vec<u8> {
    // Strip 7-byte ADTS header if the encoder emitted one (syncword 0xFFF)
    let payload = if raw_aac_frame.len() > 7
        && raw_aac_frame[0] == 0xFF
        && (raw_aac_frame[1] & 0xF0) == 0xF0
    {
        let protection_absent = (raw_aac_frame[1] & 0x01) != 0;
        let header_len = if protection_absent { 7 } else { 9 };
        if raw_aac_frame.len() > header_len {
            &raw_aac_frame[header_len..]
        } else {
            raw_aac_frame
        }
    } else {
        raw_aac_frame
    };

    let mut out = Vec::with_capacity(2 + payload.len());
    out.push(0xAF);
    out.push(0x01); // AAC raw
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_3_and_4_byte_annex_b_start_codes() {
        let stream = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, // SPS
            0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, // IDR
        ];
        let nalus = split_annex_b_nalus(&stream);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], &[0x67, 0x64, 0x00, 0x2A]);
        assert_eq!(nalus[1], &[0x68, 0xEE, 0x3C, 0x80]);
        assert_eq!(nalus[2], &[0x65, 0x88, 0x84]);
    }

    #[test]
    fn builds_valid_avc_sequence_header_and_keyframe_tag() {
        let stream = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80,
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21,
        ];
        let (sps, pps) = extract_sps_pps(&stream).expect("must find SPS and PPS");
        let seq = build_avc_sequence_header(&sps, &pps).expect("valid SPS/PPS");
        assert!(build_avc_sequence_header(&[0x67, 0x64], &pps).is_none());
        assert_eq!(seq[0], 0x17); // keyframe + AVC
        assert_eq!(seq[1], 0x00); // sequence header
        assert_eq!(seq[5], 0x01); // avcC version 1
        assert_eq!(seq[6], 0x64); // High profile
        assert_eq!(seq[8], 0x2A); // Level 4.2

        let (tag, is_key) = build_avc_nalu_tag(&stream, 0).expect("must build NALU tag");
        assert!(is_key);
        assert_eq!(tag[0], 0x17);
        assert_eq!(tag[1], 0x01);
        // 4-byte length prefix = 4 bytes for [0x65, 0x88, 0x84, 0x21]
        assert_eq!(&tag[5..9], &[0x00, 0x00, 0x00, 0x04]);
        assert_eq!(&tag[9..13], &[0x65, 0x88, 0x84, 0x21]);
    }

    #[test]
    fn builds_aac_header_and_strips_adts() {
        let hdr = build_aac_sequence_header_48k_stereo();
        assert_eq!(hdr, vec![0xAF, 0x00, 0x11, 0x90]);

        let adts_frame = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x3F, 0xFC, 0xDE, 0xAD, 0xBE];
        let tag = build_aac_raw_tag(&adts_frame);
        assert_eq!(tag, vec![0xAF, 0x01, 0xDE, 0xAD, 0xBE]);
    }
}
