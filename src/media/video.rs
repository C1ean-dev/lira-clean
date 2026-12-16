//! H.264 High access units for the screen picture track.

const MAGIC: &[u8] = b"LIRAAVC\x01";
const INTERFRAME: &[u8] = b"LIRAAVC\x02";
const SVC: &[u8] = b"LIRAVP9\x01";
const HEADER: usize = MAGIC.len() + 4;
pub const SHARE_MAX_WIDTH: u16 = 1280;
pub const SHARE_MAX_HEIGHT: u16 = 720;
// Preserve o limite de bytes por pacote do transporte.
const MAX_PICTURE: usize = 640 * 480 * 3;

pub struct AvcPicture<'a> {
    pub width: u16,
    pub height: u16,
    pub annex_b: &'a [u8],
    pub sequence: Option<u64>,
    pub keyframe: bool,
    /// VP9 L1T2: 0 is independently selectable; 1 depends only on the current base.
    pub temporal_layer: Option<u8>,
}

fn valid_size(width: u16, height: u16) -> bool {
    (16..=SHARE_MAX_WIDTH).contains(&width)
        && (16..=SHARE_MAX_HEIGHT).contains(&height)
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
}

fn high_profile(annex_b: &[u8]) -> bool {
    annex_b.starts_with(&[0, 0, 0, 1])
        && annex_b.get(4).is_some_and(|nal| nal & 31 == 7)
        && annex_b.get(5) == Some(&100)
}

impl<'a> AvcPicture<'a> {
    pub fn read(bytes: &'a [u8]) -> Option<Self> {
        if let Some(rest) = bytes.strip_prefix(SVC) {
            let (dimensions, rest) = rest.split_first_chunk::<4>()?;
            let (number, rest) = rest.split_first_chunk::<8>()?;
            let (&layer, rest) = rest.split_first()?;
            let (&keyframe, data) = rest.split_first()?;
            let width = u16::from_be_bytes([dimensions[0], dimensions[1]]);
            let height = u16::from_be_bytes([dimensions[2], dimensions[3]]);
            let first = *data.first()?;
            // Profile 0, shown frame, no show_existing_frame; keyframe flag
            // must agree with the compressed header, not just the envelope.
            return (valid_size(width, height)
                && bytes.len() <= MAX_PICTURE
                && layer <= 1
                && keyframe <= 1
                && first & 0xfb == 0x83
                && (first & 4 == 0) == (keyframe == 1)
                && (keyframe == 0 || (layer == 0 && data.get(1..4) == Some(&[0x49, 0x83, 0x42]))))
            .then_some(Self {
                width,
                height,
                annex_b: data,
                sequence: Some(u64::from_be_bytes(*number)),
                keyframe: keyframe == 1,
                temporal_layer: Some(layer),
            });
        }
        let (rest, interframe) = if let Some(rest) = bytes.strip_prefix(INTERFRAME) {
            (rest, true)
        } else {
            (bytes.strip_prefix(MAGIC)?, false)
        };
        let (dimensions, payload) = rest.split_first_chunk::<4>()?;
        let width = u16::from_be_bytes([dimensions[0], dimensions[1]]);
        let height = u16::from_be_bytes([dimensions[2], dimensions[3]]);
        let (sequence, keyframe, annex_b) = if interframe {
            let (number, payload) = payload.split_first_chunk::<8>()?;
            let (&flags, annex_b) = payload.split_first()?;
            if flags > 1 {
                return None;
            }
            (Some(u64::from_be_bytes(*number)), flags == 1, annex_b)
        } else {
            (None, true, payload)
        };
        (valid_size(width, height)
            && bytes.len() <= MAX_PICTURE
            && annex_b.starts_with(&[0, 0, 0, 1])
            && if keyframe {
                high_profile(annex_b)
            } else {
                annex_b.len() > 4
            })
        .then_some(Self {
            width,
            height,
            annex_b,
            sequence,
            keyframe,
            temporal_layer: None,
        })
    }

    pub(super) fn is_interframe(bytes: &[u8]) -> bool {
        bytes.starts_with(INTERFRAME) || bytes.starts_with(SVC)
    }

    pub fn wrap_svc(
        width: u16,
        height: u16,
        compressed: &[u8],
        base: u64,
        layer: u8,
    ) -> Option<Vec<u8>> {
        let keyframe = compressed.first()? & 4 == 0;
        let mut bytes = Vec::with_capacity(22 + compressed.len());
        bytes.extend_from_slice(SVC);
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&base.to_be_bytes());
        bytes.extend_from_slice(&[layer, u8::from(keyframe)]);
        bytes.extend_from_slice(compressed);
        AvcPicture::read(&bytes)?;
        Some(bytes)
    }

    pub fn wrap(width: u16, height: u16, annex_b: &[u8]) -> Option<Vec<u8>> {
        Self::pack(width, height, annex_b, None, true)
    }

    pub fn wrap_interframe(
        width: u16,
        height: u16,
        annex_b: &[u8],
        sequence: u64,
        keyframe: bool,
    ) -> Option<Vec<u8>> {
        Self::pack(width, height, annex_b, Some(sequence), keyframe)
    }

    fn pack(
        width: u16,
        height: u16,
        annex_b: &[u8],
        sequence: Option<u64>,
        keyframe: bool,
    ) -> Option<Vec<u8>> {
        let header = HEADER + if sequence.is_some() { 9 } else { 0 };
        if !valid_size(width, height)
            || annex_b.len() > MAX_PICTURE - header
            || !annex_b.starts_with(&[0, 0, 0, 1])
            || (keyframe && !high_profile(annex_b))
        {
            return None;
        }
        let mut packet = Vec::with_capacity(header + annex_b.len());
        packet.extend_from_slice(if sequence.is_some() {
            INTERFRAME
        } else {
            MAGIC
        });
        packet.extend_from_slice(&width.to_be_bytes());
        packet.extend_from_slice(&height.to_be_bytes());
        if let Some(sequence) = sequence {
            packet.extend_from_slice(&sequence.to_be_bytes());
            packet.push(u8::from(keyframe));
        }
        packet.extend_from_slice(annex_b);
        Some(packet)
    }
}

/// Dimensões de um fluxo H.264 Annex-B a partir do SPS (ex.: tela
/// recebida da sala do Lira, que pode passar de 640×480). `None` sem
/// SPS válido ou fora de 16×16..3840×2160.
pub fn h264_dimensions(annex_b: &[u8]) -> Option<[u16; 2]> {
    let sps = annex_b_nals(annex_b).find(|nal| nal.first().is_some_and(|b| b & 31 == 7))?;
    parse_sps_dimensions(sps)
}

fn annex_b_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..].starts_with(&[0, 0, 0, 1]) {
            starts.push((index, index + 4));
            index += 4;
        } else if data[index..].starts_with(&[0, 0, 1]) {
            starts.push((index, index + 3));
            index += 3;
        } else {
            index += 1;
        }
    }
    let bounds: Vec<(usize, usize)> = starts
        .iter()
        .enumerate()
        .map(|(i, &(_, from))| {
            let to = starts.get(i + 1).map_or(data.len(), |&(at, _)| at);
            (from, to)
        })
        .collect();
    bounds
        .into_iter()
        .filter_map(move |(from, to)| data.get(from..to))
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.bytes.get(self.bit / 8)?;
        let value = u32::from(byte >> (7 - self.bit % 8) & 1);
        self.bit += 1;
        Some(value)
    }

    fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = value << 1 | self.bit()?;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1_u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()? as i32;
        Some(if code % 2 == 0 {
            -code / 2
        } else {
            (code + 1) / 2
        })
    }
}

fn parse_sps_dimensions(nal: &[u8]) -> Option<[u16; 2]> {
    // RBSP: remove os bytes de emulação (00 00 03 -> 00 00).
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal.get(1..)? {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }
    let mut reader = BitReader {
        bytes: &rbsp,
        bit: 0,
    };
    let profile = reader.bits(8)?;
    reader.bits(8)?; // constraint flags
    reader.bits(8)?; // level
    reader.ue()?; // sps id
    let mut chroma_format = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format = reader.ue()?;
        if chroma_format == 3 {
            reader.bit()?; // separate_colour_plane
        }
        reader.ue()?; // bit_depth_luma_minus8
        reader.ue()?; // bit_depth_chroma_minus8
        reader.bit()?; // qpprime_y_zero_transform_bypass
        if reader.bit()? == 1 {
            // seq_scaling_matrix_present: pula as listas presentes.
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if reader.bit()? == 1 {
                    let size = if list < 6 { 16 } else { 64 };
                    let mut last = 8;
                    let mut next = 8;
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + reader.se()?).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    reader.ue()?; // log2_max_frame_num_minus4
    match reader.ue()? {
        // pic_order_cnt_type
        0 => {
            reader.ue()?;
        }
        1 => {
            reader.bit()?;
            reader.se()?;
            reader.se()?;
            for _ in 0..reader.ue()? {
                reader.se()?;
            }
        }
        _ => {}
    }
    reader.ue()?; // max_num_ref_frames
    reader.bit()?; // gaps_in_frame_num_value_allowed
    let width_mbs = reader.ue()?.checked_add(1)?;
    let height_map = reader.ue()?.checked_add(1)?;
    let frame_mbs_only = reader.bit()? == 1;
    if !frame_mbs_only {
        reader.bit()?; // mb_adaptive_frame_field
    }
    reader.bit()?; // direct_8x8_inference
    let (mut crop_x, mut crop_y) = (0_u32, 0_u32);
    if reader.bit()? == 1 {
        let (left, right, top, bottom) = (reader.ue()?, reader.ue()?, reader.ue()?, reader.ue()?);
        let (sub_x, sub_y) = match chroma_format {
            0 => (1, 1),
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        crop_x = (left + right) * sub_x;
        crop_y = (top + bottom) * sub_y * if frame_mbs_only { 1 } else { 2 };
    }
    let width = width_mbs.checked_mul(16)?.checked_sub(crop_x)?;
    let height = height_map
        .checked_mul(16 * if frame_mbs_only { 1 } else { 2 })?
        .checked_sub(crop_y)?;
    if !(16..=3840).contains(&width) || !(16..=2160).contains(&height) {
        return None;
    }
    Some([width as u16, height as u16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sps_dimensions_from_real_encoder_output() {
        // SPS gerado pelo libx264 para 1280x720 (High profile).
        let sps: [u8; 26] = [
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x00, 0x20, 0xf1, 0x83, 0x19, 0x60,
        ];
        let mut annex_b = vec![0, 0, 0, 1];
        annex_b.extend_from_slice(&sps);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);
        assert_eq!(h264_dimensions(&annex_b), Some([1280, 720]));
        assert_eq!(h264_dimensions(&[]), None);
        assert_eq!(h264_dimensions(&[0, 0, 0, 1, 0x65, 0x88]), None);
        assert_eq!(h264_dimensions(&[0, 0, 0, 1, 0x67, 0x64]), None);
    }
}
