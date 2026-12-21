//! Signing helpers mirroring `xrpl/protocol/Sign.*`.

use basics::base_uint::Uint256;
use ed25519_dalek::{Signer, Verifier};
use secp256k1::{Message, Secp256k1, ecdsa::Signature as EcdsaSignature};
use sha2::{Digest, Sha512};

use crate::{
    AccountID, HashPrefix, KeyType, PublicKey, SField, STObject, SecretKey, Serializer,
    get_field_by_symbol,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignError {
    KeyTypeMismatch,
    InvalidSecretKey,
    InvalidPublicKey,
}

pub fn sign(
    public_key: &PublicKey,
    secret_key: &SecretKey,
    message: &[u8],
) -> Result<Vec<u8>, SignError> {
    match public_key.key_type() {
        Some(KeyType::Secp256k1) => sign_secp256k1(public_key, secret_key, message),
        Some(KeyType::Ed25519) => Ok(sign_ed25519(public_key, secret_key, message)),
        None => Err(SignError::InvalidPublicKey),
    }
}

pub fn sign_digest(
    public_key: &PublicKey,
    secret_key: &SecretKey,
    digest: Uint256,
) -> Result<Vec<u8>, SignError> {
    match public_key.key_type() {
        Some(KeyType::Secp256k1) => sign_secp256k1_digest(public_key, secret_key, *digest.data()),
        Some(KeyType::Ed25519) => Err(SignError::KeyTypeMismatch),
        None => Err(SignError::InvalidPublicKey),
    }
}

pub fn verify(public_key: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    match public_key.key_type() {
        Some(KeyType::Secp256k1) => verify_secp256k1(public_key, message, signature),
        Some(KeyType::Ed25519) => verify_ed25519(public_key, message, signature),
        None => false,
    }
}

pub fn verify_digest(
    public_key: &PublicKey,
    digest: Uint256,
    signature: &[u8],
    must_be_fully_canonical: bool,
) -> bool {
    if public_key.key_type() != Some(KeyType::Secp256k1) {
        return false;
    }

    let Ok(public_key) = secp256k1::PublicKey::from_slice(public_key.as_bytes()) else {
        return false;
    };
    let Ok(mut signature_imp) = EcdsaSignature::from_der(signature) else {
        return false;
    };

    signature_imp.normalize_s();
    if must_be_fully_canonical && signature_imp.serialize_der().as_ref() != signature {
        return false;
    }

    let message = Message::from_digest(*digest.data());
    Secp256k1::verification_only()
        .verify_ecdsa(message, &signature_imp, &public_key)
        .is_ok()
}

pub fn sign_st_object(
    object: &mut STObject,
    prefix: HashPrefix,
    public_key: &PublicKey,
    secret_key: &SecretKey,
    sig_field: &'static SField,
) -> Result<(), SignError> {
    object.set_field_vl(
        get_field_by_symbol("sfSigningPubKey"),
        public_key.as_bytes(),
    );
    let mut serializer = Serializer::default();
    serializer.add32_prefix(prefix);
    object.add_without_signing_fields(&mut serializer);
    let signature = sign(public_key, secret_key, serializer.data())?;
    object.set_field_vl(sig_field, &signature);
    Ok(())
}

pub fn verify_st_object(
    object: &STObject,
    prefix: HashPrefix,
    public_key: &PublicKey,
    sig_field: &'static SField,
) -> bool {
    if !object.is_field_present(sig_field) {
        return false;
    }

    let mut serializer = Serializer::default();
    serializer.add32_prefix(prefix);
    object.add_without_signing_fields(&mut serializer);
    verify(
        public_key,
        serializer.data(),
        &object.get_field_vl(sig_field),
    )
}

pub fn build_multi_signing_data(object: &STObject, signing_id: AccountID) -> Serializer {
    build_multi_signing_data_with_prefix(object, signing_id, HashPrefix::TxMultiSign)
}

pub fn build_multi_signing_data_with_prefix(
    object: &STObject,
    signing_id: AccountID,
    prefix: HashPrefix,
) -> Serializer {
    let mut serializer = start_multi_signing_data_with_prefix(object, prefix);
    finish_multi_signing_data(signing_id, &mut serializer);
    serializer
}

pub fn start_multi_signing_data(object: &STObject) -> Serializer {
    start_multi_signing_data_with_prefix(object, HashPrefix::TxMultiSign)
}

pub fn start_multi_signing_data_with_prefix(object: &STObject, prefix: HashPrefix) -> Serializer {
    let mut serializer = Serializer::default();
    serializer.add32_prefix(prefix);
    object.add_without_signing_fields(&mut serializer);
    serializer
}

pub fn finish_multi_signing_data(signing_id: AccountID, serializer: &mut Serializer) {
    serializer.add_bit_string(signing_id);
}

fn sign_secp256k1(
    public_key: &PublicKey,
    secret_key: &SecretKey,
    message: &[u8],
) -> Result<Vec<u8>, SignError> {
    let digest = sha512_half(message);
    sign_secp256k1_digest(public_key, secret_key, digest)
}

fn sign_secp256k1_digest(
    public_key: &PublicKey,
    secret_key: &SecretKey,
    digest: [u8; 32],
) -> Result<Vec<u8>, SignError> {
    let secret = secp256k1::SecretKey::from_byte_array(*secret_key.as_bytes())
        .map_err(|_| SignError::InvalidSecretKey)?;
    let secp = Secp256k1::new();
    let derived = secp256k1::PublicKey::from_secret_key(&secp, &secret).serialize();
    if derived != *public_key.as_bytes() {
        return Err(SignError::KeyTypeMismatch);
    }

    let message = Message::from_digest(digest);
    Ok(secp.sign_ecdsa(message, &secret).serialize_der().to_vec())
}

fn sign_ed25519(public_key: &PublicKey, secret_key: &SecretKey, message: &[u8]) -> Vec<u8> {
    let signing_key = ed25519_dalek::SigningKey::from_bytes(secret_key.as_bytes());
    let mut derived = [0u8; crate::PUBLIC_KEY_LENGTH];
    derived[0] = 0xED;
    derived[1..].copy_from_slice(&signing_key.verifying_key().to_bytes());
    assert_eq!(
        derived,
        *public_key.as_bytes(),
        "ed25519 public key must match secret key"
    );
    signing_key.sign(message).to_bytes().to_vec()
}

fn verify_secp256k1(public_key: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    let digest = sha512_half(message);
    verify_digest(public_key, Uint256::from_array(digest), signature, true)
}

fn verify_ed25519(public_key: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    if public_key.as_bytes()[0] != 0xED {
        return false;
    }

    let Ok(verifying_key) = ed25519_dalek::VerifyingKey::from_bytes(
        &public_key.as_bytes()[1..]
            .try_into()
            .expect("ed25519 public key width"),
    ) else {
        return false;
    };
    let Ok(signature) = ed25519_dalek::Signature::from_slice(signature) else {
        return false;
    };
    verifying_key.verify(message, &signature).is_ok()
}

fn sha512_half(message: &[u8]) -> [u8; 32] {
    let digest = Sha512::digest(message);
    let mut half = [0u8; 32];
    half.copy_from_slice(&digest[..32]);
    half
}

#[cfg(test)]
mod tests {
    use basics::base_uint::Uint256;

    use crate::{HashPrefix, STObject, get_field_by_symbol};

    use super::{
        AccountID, KeyType, SecretKey, build_multi_signing_data, finish_multi_signing_data, sign,
        sign_digest, sign_st_object, start_multi_signing_data, verify, verify_digest,
        verify_st_object,
    };

    #[test]
    fn secp256k1_sign_and_verify_round_trip() {
        let secret = SecretKey::from_bytes([7u8; 32]);
        let public =
            crate::derive_public_key(KeyType::Secp256k1, &secret).expect("valid secp256k1 key");
        let signature = sign(&public, &secret, b"sign me").expect("signature");
        assert!(verify(&public, b"sign me", &signature));
        assert!(!verify(&public, b"tampered", &signature));
    }

    #[test]
    fn secp256k1_sign_digest_and_verify_digest_round_trip() {
        let secret = SecretKey::from_bytes([5u8; 32]);
        let public =
            crate::derive_public_key(KeyType::Secp256k1, &secret).expect("valid secp256k1 key");
        let digest =
            Uint256::from_hex("2A2B2C2D2E2F30313233343536373839404142434445464748494A4B4C4D4E4F")
                .expect("digest hex should parse");
        let signature = sign_digest(&public, &secret, digest).expect("digest signature");

        assert!(verify_digest(&public, digest, &signature, true));
        assert!(!verify_digest(
            &public,
            Uint256::from_hex("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
                .expect("digest hex should parse"),
            &signature,
            true,
        ));
    }

    #[test]
    fn ed25519_sign_and_verify_round_trip() {
        let secret = SecretKey::from_bytes([9u8; 32]);
        let public =
            crate::derive_public_key(KeyType::Ed25519, &secret).expect("valid ed25519 key");
        let signature = sign(&public, &secret, b"sign me").expect("signature");
        assert!(verify(&public, b"sign me", &signature));
        assert!(!verify(&public, b"tampered", &signature));
    }

    #[test]
    fn verify_digest_normalizes_high_s_only_when_requested() {
        let public = crate::PublicKey::from_bytes([
            0x03, 0x1E, 0xE9, 0x9D, 0x2B, 0x78, 0x6A, 0xB3, 0xB0, 0x99, 0x13, 0x25, 0xF2, 0xDE,
            0x84, 0x89, 0x24, 0x6A, 0x6A, 0x3F, 0xDB, 0x70, 0x0F, 0x6D, 0x05, 0x11, 0xB1, 0xD8,
            0x0C, 0xF5, 0xF4, 0xCD, 0x43,
        ]);
        let digest =
            Uint256::from_hex("A4965CA63B7D8562736CEEC36DFA5A11BF426EB65BE8EA3F7A49AE363032DA0D")
                .expect("digest hex should parse");
        let signature = basics::string_utilities::str_unhex(
            "3046022100839C1FBC5304DE944F697C9F4B1D01D1FAEBA32D751C0F7ACB21AC8A0F436A72022100E89BD46BB3A5A62ADC679F659B7CE876D83EE297C7A5587B2011C4FCC72EAB45",
        )
        .expect("signature hex should decode");

        assert!(!verify_digest(&public, digest, &signature, true));
        assert!(verify_digest(&public, digest, &signature, false));
    }

    // rippled 8e03be8a4d replaced its custom DER parser and canonicality
    // check with libsecp256k1's strict parser and `normalize`. The accepted
    // set did not change; these cases pin it down for quaxar.
    fn der_from_compact(compact: &[u8; 64]) -> Vec<u8> {
        fn int(bytes: &[u8]) -> Vec<u8> {
            let first = bytes
                .iter()
                .position(|b| *b != 0)
                .unwrap_or(bytes.len() - 1);
            let mut v = bytes[first..].to_vec();
            if v[0] & 0x80 != 0 {
                v.insert(0, 0);
            }
            let mut out = vec![0x02, v.len() as u8];
            out.extend(v);
            out
        }
        let mut body = int(&compact[..32]);
        body.extend(int(&compact[32..]));
        let mut der = vec![0x30, body.len() as u8];
        der.extend(body);
        der
    }

    fn secp256k1_fixture() -> (crate::PublicKey, Uint256, Vec<u8>) {
        let secret = SecretKey::from_bytes([0x5Au8; 32]);
        let public =
            crate::derive_public_key(KeyType::Secp256k1, &secret).expect("valid secp256k1 key");
        let digest =
            Uint256::from_hex("0F1E2D3C4B5A69788796A5B4C3D2E1F00F1E2D3C4B5A69788796A5B4C3D2E1F0")
                .expect("digest hex should parse");
        let signature = sign_digest(&public, &secret, digest).expect("digest signature");
        (public, digest, signature)
    }

    #[test]
    fn verify_digest_rejects_non_strict_der_of_a_valid_signature() {
        let (public, digest, good) = secp256k1_fixture();
        assert!(verify_digest(&public, digest, &good, false));
        assert!(verify_digest(&public, digest, &good, true));

        // 30 <len> 02 <lenR> <R> 02 <lenS> <S>
        const SEQ_LEN: usize = 1;
        const R_LEN: usize = 3;
        const R_OFF: usize = 4;
        let s_len = R_OFF + good[R_LEN] as usize + 1;
        let s_off = s_len + 1;

        type Mutation = Box<dyn Fn(&mut Vec<u8>)>;
        let cases: Vec<(&str, Mutation)> = vec![
            (
                "R has an extra leading zero",
                Box::new(move |b| {
                    b.insert(R_OFF, 0);
                    b[R_LEN] += 1;
                    b[SEQ_LEN] += 1;
                }),
            ),
            (
                "S has an extra leading zero",
                Box::new(move |b| {
                    b.insert(s_off, 0);
                    b[s_len] += 1;
                    b[SEQ_LEN] += 1;
                }),
            ),
            ("trailing byte after the sequence", Box::new(|b| b.push(0))),
            (
                "trailing byte inside the sequence",
                Box::new(|b| {
                    b.push(0);
                    b[SEQ_LEN] += 1;
                }),
            ),
            (
                "long-form sequence length",
                Box::new(|b| b.insert(SEQ_LEN, 0x81)),
            ),
            (
                "long-form R length",
                Box::new(|b| {
                    b.insert(R_LEN, 0x81);
                    b[SEQ_LEN] += 1;
                }),
            ),
            (
                "long-form S length",
                Box::new(move |b| {
                    b.insert(s_len, 0x81);
                    b[SEQ_LEN] += 1;
                }),
            ),
            (
                "indefinite sequence length",
                Box::new(|b| {
                    b[SEQ_LEN] = 0x80;
                    b.extend([0, 0]);
                }),
            ),
            (
                "sequence length one too small",
                Box::new(|b| b[SEQ_LEN] -= 1),
            ),
            (
                "sequence length one too large",
                Box::new(|b| b[SEQ_LEN] += 1),
            ),
        ];
        for (name, mutate) in cases {
            let mut bad = good.clone();
            mutate(&mut bad);
            assert!(!verify_digest(&public, digest, &bad, false), "{name}");
            assert!(!verify_digest(&public, digest, &bad, true), "{name}");
        }
    }

    #[test]
    fn verify_digest_accepts_high_s_only_when_not_fully_canonical() {
        let (public, digest, good) = secp256k1_fixture();
        let parsed = secp256k1::ecdsa::Signature::from_der(&good).expect("valid DER");
        let compact = parsed.serialize_compact();

        // S' = n - S: the same signature with a high S.
        const ORDER: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFE, 0xBA, 0xAE, 0xDC, 0xE6, 0xAF, 0x48, 0xA0, 0x3B, 0xBF, 0xD2, 0x5E, 0x8C,
            0xD0, 0x36, 0x41, 0x41,
        ];
        let mut high = compact;
        let mut borrow = 0i16;
        for i in (0..32).rev() {
            let diff = ORDER[i] as i16 - compact[32 + i] as i16 - borrow;
            borrow = i16::from(diff < 0);
            high[32 + i] = diff.rem_euclid(256) as u8;
        }
        let high_der = der_from_compact(&high);
        assert_ne!(high_der, good);
        assert!(!verify_digest(&public, digest, &high_der, true));
        assert!(verify_digest(&public, digest, &high_der, false));
    }

    #[test]
    fn verify_digest_rejects_malformed_der() {
        let (public, digest, _) = secp256k1_fixture();
        let r = "5990e0584b2b238e1dfaad8d6ed69ecc1a4a13ac85fc0b31d0df395eb1ba6105";
        let s = "2d5876262c288beb511d061691bf26777344b702b00f8fe28621fe4e566695ed";
        let order = "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141";
        let cases = [
            String::new(),
            "30".into(),
            "3000".into(),
            "30050201FF0200".into(),
            "3006020101020202".into(),
            "3006020701020102".into(),
            "3006020100020102".into(),
            "3006020101020100".into(),
            format!("30240200 0220{s}"),
            format!("30240220{r}0200"),
            format!("31440220{r}0220{s}"),
            format!("30450220{r}0220{s}"),
            format!("30430220{r}0220{s}"),
            format!("30450220{r}0220{s}00"),
            format!("30440220{r}0220{s}00"),
            format!("30440120{r}0220{s}"),
            format!("30440220{r}0120{s}"),
            format!("3044022089{}0220{s}", &r[2..]),
            format!("30440220{r}0220fd{}", &s[2..]),
            format!("3045022100{r}0220{s}"),
            format!("30450220{r}022100{s}"),
            format!("3026022100{order}020101"),
            format!("3026020101022100{order}"),
            format!(
                "304702230100000000000000000000000000000000000000000000000000000000000000000220{s}"
            ),
        ];
        for hex in cases {
            let sig = basics::string_utilities::str_unhex(&hex.replace(' ', ""))
                .expect("case hex should decode");
            assert!(!verify_digest(&public, digest, &sig, false), "{hex}");
            assert!(!verify_digest(&public, digest, &sig, true), "{hex}");
        }
    }

    #[test]
    fn verify_rejects_ed25519_s_at_or_above_the_group_order() {
        let secret = SecretKey::from_bytes([0x3Cu8; 32]);
        let public =
            crate::derive_public_key(KeyType::Ed25519, &secret).expect("valid ed25519 key");
        let good = sign(&public, &secret, b"https://xrpl.org").expect("signature");
        assert!(verify(&public, b"https://xrpl.org", &good));

        // L in little-endian, the encoding of S.
        let mut order = [0u8; 32];
        let be = basics::string_utilities::str_unhex(
            "1000000000000000000000000000000014DEF9DEA2F79CD65812631A5CF5D3ED",
        )
        .expect("order hex");
        for (dst, src) in order.iter_mut().zip(be.iter().rev()) {
            *dst = *src;
        }

        // S + L is congruent to S; RFC 8032 requires rejecting it.
        let mut plus_l = good.clone();
        let mut carry = 0u16;
        for i in 0..32 {
            let sum = plus_l[32 + i] as u16 + order[i] as u16 + carry;
            plus_l[32 + i] = sum as u8;
            carry = sum >> 8;
        }
        assert!(!verify(&public, b"https://xrpl.org", &plus_l));

        let mut equal_l = good.clone();
        equal_l[32..].copy_from_slice(&order);
        assert!(!verify(&public, b"https://xrpl.org", &equal_l));

        assert!(!verify(&public, b"https://xrpl.org", &good[..63]));
        let mut longer = good.clone();
        longer.push(0);
        assert!(!verify(&public, b"https://xrpl.org", &longer));
        assert!(!verify(&public, b"https://xrpl.org", &[]));
    }

    #[test]
    fn sign_st_object_sets_signing_fields() {
        let mut object = STObject::new(get_field_by_symbol("sfTransaction"));
        object.set_field_u16(get_field_by_symbol("sfTransactionType"), 0);
        object.set_account_id(get_field_by_symbol("sfAccount"), AccountID::from_u64(1));
        object.set_field_u32(get_field_by_symbol("sfSequence"), 1);
        object.set_field_amount(
            get_field_by_symbol("sfFee"),
            crate::STAmount::from_xrp_amount(crate::XRPAmount::from_drops(10)),
        );

        let secret = SecretKey::from_bytes([3u8; 32]);
        let public =
            crate::derive_public_key(KeyType::Secp256k1, &secret).expect("valid secp256k1 key");
        sign_st_object(
            &mut object,
            HashPrefix::TxSign,
            &public,
            &secret,
            get_field_by_symbol("sfTxnSignature"),
        )
        .expect("sign object");

        assert_eq!(
            object.get_field_vl(get_field_by_symbol("sfSigningPubKey")),
            public.as_bytes().to_vec()
        );
        assert!(verify_st_object(
            &object,
            HashPrefix::TxSign,
            &public,
            get_field_by_symbol("sfTxnSignature")
        ));
    }

    #[test]
    fn multi_signing_data_appends_signer_account() {
        let object = STObject::new(get_field_by_symbol("sfTransaction"));
        let signer = AccountID::from_u64(9);
        let start = start_multi_signing_data(&object);
        let mut finished = start.clone();
        finish_multi_signing_data(signer, &mut finished);
        let combined = build_multi_signing_data(&object, signer);
        assert_eq!(finished.data(), combined.data());
        assert!(finished.size() > start.size());
    }
}
