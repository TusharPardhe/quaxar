//! Protocol public key surface used by transaction builders and signing helpers.

use crate::{KeyType, encode_node_public_base58};

pub const PUBLIC_KEY_LENGTH: usize = 33;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey([u8; PUBLIC_KEY_LENGTH]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicKeyError {
    InvalidLength,
    UnknownKeyType,
}

impl PublicKey {
    pub fn from_slice(slice: &[u8]) -> Result<Self, PublicKeyError> {
        if slice.len() != PUBLIC_KEY_LENGTH {
            return Err(PublicKeyError::InvalidLength);
        }

        let mut bytes = [0u8; PUBLIC_KEY_LENGTH];
        bytes.copy_from_slice(slice);
        let key = Self(bytes);
        key.key_type().ok_or(PublicKeyError::UnknownKeyType)?;
        Ok(key)
    }

    pub const fn from_bytes(bytes: [u8; PUBLIC_KEY_LENGTH]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; PUBLIC_KEY_LENGTH] {
        &self.0
    }

    pub fn to_bytes(self) -> [u8; PUBLIC_KEY_LENGTH] {
        self.0
    }

    pub const fn key_type(&self) -> Option<KeyType> {
        match self.0[0] {
            0x02 | 0x03 => Some(KeyType::Secp256k1),
            0xED => Some(KeyType::Ed25519),
            _ => None,
        }
    }

    pub fn to_node_public_base58(self) -> String {
        encode_node_public_base58(self.0)
    }

    pub fn to_hex(self) -> String {
        basics::str_hex::str_hex(self.0)
    }
}

impl AsRef<[u8]> for PublicKey {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl std::fmt::Display for PublicKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

/// Known invalid Ed25519 key encodings rejected by [`is_weak_ed25519_key`]
/// (rippled `kEd25519SmallOrderPoints`, ae2c8c62c4). Each entry is a 33-byte
/// key: the 0xED prefix and the 32-byte little-endian y-coordinate.
pub const ED25519_SMALL_ORDER_POINTS: [[u8; PUBLIC_KEY_LENGTH]; 10] = {
    const fn point(prefix: [u8; 2], fill: u8, last: u8) -> [u8; PUBLIC_KEY_LENGTH] {
        let mut key = [fill; PUBLIC_KEY_LENGTH];
        key[0] = prefix[0];
        key[1] = prefix[1];
        key[PUBLIC_KEY_LENGTH - 1] = last;
        key
    }
    const A: [u8; PUBLIC_KEY_LENGTH] = [
        0xED, 0x26, 0xE8, 0x95, 0x8F, 0xC2, 0xB2, 0x27, 0xB0, 0x45, 0xC3, 0xF4, 0x89, 0xF2, 0xEF,
        0x98, 0xF0, 0xD5, 0xDF, 0xAC, 0x05, 0xD3, 0xC6, 0x33, 0x39, 0xB1, 0x38, 0x02, 0x88, 0x6D,
        0x53, 0xFC, 0x05,
    ];
    const B: [u8; PUBLIC_KEY_LENGTH] = [
        0xED, 0xC7, 0x17, 0x6A, 0x70, 0x3D, 0x4D, 0xD8, 0x4F, 0xBA, 0x3C, 0x0B, 0x76, 0x0D, 0x10,
        0x67, 0x0F, 0x2A, 0x20, 0x53, 0xFA, 0x2C, 0x39, 0xCC, 0xC6, 0x4E, 0xC7, 0xFD, 0x77, 0x92,
        0xAC, 0x03, 0x7A,
    ];
    let mut a_neg = A;
    a_neg[PUBLIC_KEY_LENGTH - 1] = 0x85;
    let mut b_neg = B;
    b_neg[PUBLIC_KEY_LENGTH - 1] = 0xFA;
    [
        point([0xED, 0x01], 0x00, 0x00),
        point([0xED, 0x01], 0x00, 0x80),
        point([0xED, 0xEC], 0xFF, 0x7F),
        point([0xED, 0xEC], 0xFF, 0xFF),
        point([0xED, 0x00], 0x00, 0x00),
        point([0xED, 0x00], 0x00, 0x80),
        A,
        B,
        a_neg,
        b_neg,
    ]
};

/// rippled `isWeakEd25519Key` (ae2c8c62c4): true when the key is an Ed25519
/// encoding (33 bytes, 0xED prefix) that is one of the known small-order
/// encodings or whose y-coordinate is not fully reduced (y >= p = 2^255 - 19).
/// False for every non-Ed25519 key.
pub fn is_weak_ed25519_key(key: &[u8]) -> bool {
    if key.len() != PUBLIC_KEY_LENGTH || key[0] != 0xED {
        return false;
    }
    if ED25519_SMALL_ORDER_POINTS
        .iter()
        .any(|point| point.as_slice() == key)
    {
        return true;
    }
    // p = 2^255 - 19, big-endian.
    const P: [u8; 32] = [
        0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xed,
    ];
    // Byte-reverse y to big-endian and clear the x-sign bit.
    let mut y = [0u8; 32];
    for (index, byte) in key[1..].iter().rev().enumerate() {
        y[index] = *byte;
    }
    y[0] &= 0x7f;
    y >= P
}

#[cfg(test)]
mod weak_ed25519_tests {
    use super::{ED25519_SMALL_ORDER_POINTS, is_weak_ed25519_key};

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex"))
            .collect()
    }

    /// rippled PublicKey_test::testWeakEd25519Keys: the ten small-order
    /// encodings and the non-canonical y >= p encodings are weak; ordinary
    /// keys and non-Ed25519 keys are not.
    #[test]
    fn weak_ed25519_keys_match_rippled() {
        for point in ED25519_SMALL_ORDER_POINTS {
            assert!(is_weak_ed25519_key(&point), "{point:02X?}");
        }
        // The eight-torsion points from the rippled table, spelled out.
        for text in [
            "ED0100000000000000000000000000000000000000000000000000000000000000",
            "ED0100000000000000000000000000000000000000000000000000000000000080",
            "EDECFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF7F",
            "EDECFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            "ED0000000000000000000000000000000000000000000000000000000000000000",
            "ED0000000000000000000000000000000000000000000000000000000000000080",
            "ED26E8958FC2B227B045C3F489F2EF98F0D5DFAC05D3C63339B13802886D53FC05",
            "EDC7176A703D4DD84FBA3C0B760D10670F2A2053FA2C39CCC64EC7FD7792AC037A",
            "ED26E8958FC2B227B045C3F489F2EF98F0D5DFAC05D3C63339B13802886D53FC85",
            "EDC7176A703D4DD84FBA3C0B760D10670F2A2053FA2C39CCC64EC7FD7792AC03FA",
        ] {
            assert!(is_weak_ed25519_key(&hex(text)), "{text}");
        }
        // y = p (little-endian ED FF..FF 7F) and y = p + 1 are not reduced;
        // the sign bit does not matter.
        assert!(is_weak_ed25519_key(&hex(
            "EDEDFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF7F"
        )));
        assert!(is_weak_ed25519_key(&hex(
            "EDEEFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF7F"
        )));
        assert!(is_weak_ed25519_key(&hex(
            "EDEDFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"
        )));
        // y = p - 2 is reduced and not a listed small-order encoding.
        assert!(!is_weak_ed25519_key(&hex(
            "EDEBFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF7F"
        )));
        // An ordinary Ed25519 key, a secp256k1 key, and wrong lengths.
        assert!(!is_weak_ed25519_key(&hex(
            "ED9434799226374926EDA3B54B1B461B4ABF7237962EAE18528FEA67595397FA32"
        )));
        assert!(!is_weak_ed25519_key(&hex(
            "0330E7FC9D56BB25D6893BA3F317AE5BCF33B3291BD63DB32654A313222F7FD020"
        )));
        assert!(!is_weak_ed25519_key(&hex("ED01")));
        assert!(!is_weak_ed25519_key(&[]));
        let mut prefixed = ED25519_SMALL_ORDER_POINTS[0];
        prefixed[0] = 0x02;
        assert!(!is_weak_ed25519_key(&prefixed));
    }
}
