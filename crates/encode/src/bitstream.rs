//! H.264 / HEVC elementary-stream helpers and the AAC config. Pure,
//! unit-tested.
//!
//! The hardware encoder emits Annex B (start codes, in-band parameter sets).
//! MP4 wants length-prefixed NAL units with the parameter sets stored once
//! in the sample entry (avcC / hvcC).

use crate::settings::Codec;

/// Splits an Annex B buffer into NAL unit payloads (without start codes).
pub struct NalUnits<'a> {
    data: &'a [u8],
    pos: usize,
}

pub fn nal_units(data: &[u8]) -> NalUnits<'_> {
    let pos = find_start_code(data, 0).unwrap_or(data.len());
    NalUnits { data, pos }
}

/// Index just past the next `00 00 01` at or after `from`.
fn find_start_code(d: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 3 <= d.len() {
        if d[i + 2] > 1 {
            i += 3; // cannot be part of a start code ending at i+2
        } else if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            return Some(i + 3);
        } else {
            i += 1;
        }
    }
    None
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        while self.pos < self.data.len() {
            let start = self.pos;
            let next = find_start_code(self.data, start);
            let mut end = next.map_or(self.data.len(), |n| n - 3);
            // Trailing zeros belong to the next (4-byte) start code.
            while end > start && self.data[end - 1] == 0 {
                end -= 1;
            }
            self.pos = next.unwrap_or(self.data.len());
            if end > start {
                return Some(&self.data[start..end]);
            }
        }
        None
    }
}

fn nal_type(codec: Codec, nal: &[u8]) -> u8 {
    match codec {
        Codec::H264 => nal[0] & 0x1F,
        Codec::Hevc => (nal[0] >> 1) & 0x3F,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NalKind {
    Vps,
    Sps,
    Pps,
    Aud,
    Keyframe,
    Other,
}

fn classify(codec: Codec, nal: &[u8]) -> NalKind {
    let t = nal_type(codec, nal);
    match codec {
        Codec::H264 => match t {
            7 => NalKind::Sps,
            8 => NalKind::Pps,
            9 => NalKind::Aud,
            5 => NalKind::Keyframe,
            _ => NalKind::Other,
        },
        Codec::Hevc => match t {
            32 => NalKind::Vps,
            33 => NalKind::Sps,
            34 => NalKind::Pps,
            35 => NalKind::Aud,
            16..=23 => NalKind::Keyframe, // IRAP
            _ => NalKind::Other,
        },
    }
}

/// Parameter sets seen in the stream (the first of each kind is kept).
#[derive(Debug, Default, Clone)]
pub struct ParamSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl ParamSets {
    pub fn complete(&self, codec: Codec) -> bool {
        self.sps.is_some() && self.pps.is_some() && (codec == Codec::H264 || self.vps.is_some())
    }

    /// The MP4 decoder configuration record (avcC or hvcC payload).
    pub fn decoder_config(&self, codec: Codec) -> Option<Vec<u8>> {
        match codec {
            Codec::H264 => avcc(self.sps.as_deref()?, self.pps.as_deref()?),
            Codec::Hevc => hvcc(
                self.vps.as_deref()?,
                self.sps.as_deref()?,
                self.pps.as_deref()?,
            ),
        }
    }
}

/// Appends one Annex B access unit to `out` as MP4 sample data (4-byte
/// big-endian lengths), dropping access unit delimiters and parameter sets
/// (they go in the sample entry). The first parameter set of each kind is
/// stored in `params`. Returns whether the access unit is a keyframe.
pub fn annexb_to_mp4(
    codec: Codec,
    input: &[u8],
    out: &mut Vec<u8>,
    params: &mut ParamSets,
) -> bool {
    let mut key = false;
    for nal in nal_units(input) {
        let slot = match classify(codec, nal) {
            NalKind::Vps => &mut params.vps,
            NalKind::Sps => &mut params.sps,
            NalKind::Pps => &mut params.pps,
            NalKind::Aud => continue,
            kind => {
                key |= kind == NalKind::Keyframe;
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
                continue;
            }
        };
        if slot.is_none() {
            *slot = Some(nal.to_vec());
        }
    }
    key
}

/// AVCDecoderConfigurationRecord (ISO/IEC 14496-15 §5.3.3).
fn avcc(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 {
        return None;
    }
    let mut v = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    v.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    v.extend_from_slice(sps);
    v.push(1);
    v.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    v.extend_from_slice(pps);
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        // High profiles: chroma 4:2:0, 8-bit, no SPS extensions.
        v.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]);
    }
    Some(v)
}

/// Removes emulation-prevention bytes (`00 00 03` → `00 00`).
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// HEVCDecoderConfigurationRecord (ISO/IEC 14496-15 §8.3.3). Profile, tier
/// and level are copied from the SPS; chroma/bit depth are fixed to what
/// the encoder is configured for (Main, 4:2:0, 8-bit).
fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let rbsp = unescape(sps);
    // 2-byte NAL header, 1 byte (vps id, max_sub_layers_minus1, nesting),
    // then 12 bytes of general profile_tier_level.
    if rbsp.len() < 15 {
        return None;
    }
    let sub_layers = (rbsp[2] >> 1) & 0x7;
    let nesting = rbsp[2] & 1;
    let ptl = &rbsp[3..15];
    let mut v = Vec::with_capacity(64 + vps.len() + sps.len() + pps.len());
    v.push(1);
    v.extend_from_slice(ptl); // profile byte, 4 compat, 6 constraint, level
    v.extend_from_slice(&[0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00]);
    v.push(((sub_layers + 1) << 3) | (nesting << 2) | 3);
    v.push(3);
    for (t, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        v.push(0x80 | t);
        v.extend_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        v.extend_from_slice(nal);
    }
    Some(v)
}

/// AudioSpecificConfig for AAC-LC.
pub fn aac_audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let idx = RATES.iter().position(|&r| r == sample_rate).unwrap_or(3) as u8;
    let ch = (channels.min(7)) as u8;
    [(2 << 3) | (idx >> 1), ((idx & 1) << 7) | (ch << 3)]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 6] = [0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9];
    const PPS: [u8; 4] = [0x68, 0xEB, 0xE3, 0xCB];

    fn annexb(nals: &[&[u8]], four_byte: bool) -> Vec<u8> {
        let mut v = Vec::new();
        for n in nals {
            if four_byte {
                v.push(0);
            }
            v.extend_from_slice(&[0, 0, 1]);
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn splits_both_start_code_lengths() {
        for four in [false, true] {
            let data = annexb(&[&[0x09, 0xF0], &SPS, &[0x65, 1, 2, 3]], four);
            let nals: Vec<&[u8]> = nal_units(&data).collect();
            assert_eq!(
                nals,
                vec![&[0x09, 0xF0][..], &SPS[..], &[0x65, 1, 2, 3][..]]
            );
        }
    }

    #[test]
    fn keyframe_converts_and_captures_params() {
        let data = annexb(&[&[0x09, 0xF0], &SPS, &PPS, &[0x65, 0xAA, 0xBB]], true);
        let mut out = Vec::new();
        let mut ps = ParamSets::default();
        assert!(annexb_to_mp4(Codec::H264, &data, &mut out, &mut ps));
        assert_eq!(out, vec![0, 0, 0, 3, 0x65, 0xAA, 0xBB]);
        assert!(ps.complete(Codec::H264));
        assert!(!ps.complete(Codec::Hevc));
        let avcc = ps.decoder_config(Codec::H264).unwrap();
        assert_eq!(&avcc[..6], &[1, 0x64, 0x00, 0x1F, 0xFF, 0xE1]);
        assert_eq!(&avcc[6..8], &[0, 6]);
        assert_eq!(&avcc[avcc.len() - 4..], &[0xFD, 0xF8, 0xF8, 0]);
    }

    #[test]
    fn non_idr_is_not_key() {
        // A trailing zero byte belongs to the stream, not the NAL unit.
        let data = annexb(&[&[0x41, 0x9A, 0x80, 0x00]], false);
        let mut out = Vec::new();
        assert!(!annexb_to_mp4(
            Codec::H264,
            &data,
            &mut out,
            &mut ParamSets::default()
        ));
        assert_eq!(out, vec![0, 0, 0, 3, 0x41, 0x9A, 0x80]);
    }

    #[test]
    fn unescapes_emulation_prevention() {
        assert_eq!(unescape(&[0, 0, 3, 1, 0, 0, 3]), vec![0, 0, 1, 0, 0]);
    }

    #[test]
    fn hevc_config_from_parameter_sets() {
        let vps = [0x40, 0x01, 0x0C];
        // NAL header 42 01, then 0x01 (vps 0, 0 sub-layers, nesting 1),
        // PTL: Main profile (0x01), compat 0x60000000, constraints, level 93.
        let sps = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x5D, 0xA0,
        ];
        let pps = [0x44, 0x01, 0xC1];
        let mut data = Vec::new();
        for n in [&vps[..], &sps[..], &pps[..], &[0x26, 0x01, 0xAF][..]] {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(n);
        }
        let mut out = Vec::new();
        let mut ps = ParamSets::default();
        assert!(annexb_to_mp4(Codec::Hevc, &data, &mut out, &mut ps)); // type 19 = IDR
        let c = ps.decoder_config(Codec::Hevc).unwrap();
        assert_eq!(c[0], 1);
        assert_eq!(c[1], 0x01); // profile
        assert_eq!(c[12], 0x5D); // level 93 (3.1)
        assert_eq!(c[21], (1 << 3) | (1 << 2) | 3);
        assert_eq!(c[22], 3); // arrays
        assert_eq!(c[23], 0x80 | 32);
    }

    #[test]
    fn aac_config() {
        assert_eq!(aac_audio_specific_config(48000, 2), [0x11, 0x90]);
        assert_eq!(aac_audio_specific_config(44100, 2), [0x12, 0x10]);
        assert_eq!(aac_audio_specific_config(48000, 1), [0x11, 0x88]);
    }
}
