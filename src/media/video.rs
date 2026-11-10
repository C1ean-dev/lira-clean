//! H.264 High access units for the screen picture track.

const MAGIC: &[u8] = b"LIRAAVC\x01";
const INTERFRAME: &[u8] = b"LIRAAVC\x02";
const SVC: &[u8] = b"LIRAVP9\x01";
const HEADER: usize = MAGIC.len() + 4;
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
    (16..=640).contains(&width)
        && (16..=480).contains(&height)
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
