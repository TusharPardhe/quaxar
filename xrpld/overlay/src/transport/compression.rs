//! Wire-compression helpers matching the current overlay framing rules.

pub const HEADER_BYTES: usize = 6;
pub const HEADER_BYTES_COMPRESSED: usize = 10;

const _: () = assert!(
    HEADER_BYTES_COMPRESSED == HEADER_BYTES + std::mem::size_of::<u32>(),
    "a compressed header is the plain header plus the 32-bit inflated size"
);

/// rippled `compression::kMaxPayloadBytes`: the largest payload size a header
/// can express. `parse_message_header` masks the size field with this.
pub const MAX_PAYLOAD_BYTES: u32 = 0x03FF_FFFF;

/// rippled `compression::kMaxLZ4Expansion`: the greatest expansion ratio the
/// LZ4 block format can encode. A block spends at least one byte of input per
/// 255 bytes of output, so no valid block reaches it. 64-bit so a product
/// with a 32-bit wire size cannot wrap.
pub const MAX_LZ4_EXPANSION: u64 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CompressionAlgorithm {
    None = 0x00,
    Lz4 = 0x90,
}

impl CompressionAlgorithm {
    pub fn from_header_bits(bits: u8) -> Option<Self> {
        match bits {
            0x00 => Some(Self::None),
            0x90 => Some(Self::Lz4),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compressed {
    On,
    Off,
}

pub fn compress(payload: &[u8], algorithm: CompressionAlgorithm) -> Option<Vec<u8>> {
    match algorithm {
        CompressionAlgorithm::None => Some(payload.to_vec()),
        CompressionAlgorithm::Lz4 => Some(lz4_flex::block::compress(payload)),
    }
}

/// Inflate `payload`, which must produce exactly `decompressed_size` bytes, as
/// rippled `lz4Decompress` requires. Empty input or output fails.
pub fn decompress(
    payload: &[u8],
    decompressed_size: usize,
    algorithm: CompressionAlgorithm,
) -> Option<Vec<u8>> {
    match algorithm {
        CompressionAlgorithm::None => Some(payload.to_vec()),
        CompressionAlgorithm::Lz4 => {
            if payload.is_empty() || decompressed_size == 0 {
                return None;
            }
            lz4_flex::block::decompress(payload, decompressed_size)
                .ok()
                .filter(|inflated| inflated.len() == decompressed_size)
        }
    }
}
