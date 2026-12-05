#[path = "../../src/state/manifest.rs"]
mod manifest;

use basics::base64::base64_encode;
use manifest::{
    MIN_MANIFEST_COUNT, Manifest, ManifestCache, ManifestDisposition, ManifestRateLimitCapPolicy,
    PROBATION_MULTIPLIER, deserialize_manifest, load_validator_token,
};
use protocol::{
    HashPrefix, KeyType, PublicKey, SField, STObject, SecretKey, Serializer, derive_public_key,
    get_field_by_symbol, sf_generic, sign,
};

use quaxar_core::{DatabaseCon, WALLET_DB_INIT, WALLET_DB_NAME};
use tempfile::TempDir;

fn signing_bytes(st: &STObject) -> Vec<u8> {
    let mut serializer = Serializer::default();
    serializer.add32_prefix(HashPrefix::Manifest);
    st.add_without_signing_fields(&mut serializer);
    serializer.data().to_vec()
}

fn set_signature(
    st: &mut STObject,
    public_key: &PublicKey,
    secret_key: &SecretKey,
    field: &'static SField,
) {
    let signature =
        sign(public_key, secret_key, &signing_bytes(st)).expect("signature should be created");
    st.set_field_vl(field, &signature);
}

fn serialize(st: &STObject) -> Vec<u8> {
    st.get_serializer().data().to_vec()
}

fn secret(key_type: KeyType, fill: u8) -> SecretKey {
    let mut bytes = [fill; 32];
    if matches!(key_type, KeyType::Secp256k1) {
        bytes[31] = fill.max(1);
    }
    SecretKey::from_bytes(bytes)
}

#[allow(clippy::too_many_arguments)]
fn build_manifest_object(
    master_type: KeyType,
    master_fill: u8,
    signing_type: KeyType,
    signing_fill: u8,
    sequence: u32,
    domain: Option<&str>,
    include_signing_key: bool,
    include_signing_signature: bool,
) -> (STObject, PublicKey, SecretKey, PublicKey, SecretKey) {
    build_manifest_object_from_secrets(
        master_type,
        secret(master_type, master_fill),
        signing_type,
        secret(signing_type, signing_fill),
        sequence,
        domain,
        include_signing_key,
        include_signing_signature,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_manifest_object_from_secrets(
    master_type: KeyType,
    master_secret: SecretKey,
    signing_type: KeyType,
    signing_secret: SecretKey,
    sequence: u32,
    domain: Option<&str>,
    include_signing_key: bool,
    include_signing_signature: bool,
) -> (STObject, PublicKey, SecretKey, PublicKey, SecretKey) {
    let master_public =
        derive_public_key(master_type, &master_secret).expect("master public key should derive");
    let signing_public =
        derive_public_key(signing_type, &signing_secret).expect("signing public key should derive");

    let mut st = STObject::new(sf_generic());
    st.set_field_u32(get_field_by_symbol("sfSequence"), sequence);
    st.set_field_vl(get_field_by_symbol("sfPublicKey"), master_public.as_bytes());
    if let Some(domain) = domain {
        st.set_field_vl(get_field_by_symbol("sfDomain"), domain.as_bytes());
    }
    if include_signing_key {
        st.set_field_vl(
            get_field_by_symbol("sfSigningPubKey"),
            signing_public.as_bytes(),
        );
    }
    if include_signing_signature {
        set_signature(
            &mut st,
            &signing_public,
            &signing_secret,
            get_field_by_symbol("sfSignature"),
        );
    }
    set_signature(
        &mut st,
        &master_public,
        &master_secret,
        get_field_by_symbol("sfMasterSignature"),
    );

    (
        st,
        master_public,
        master_secret,
        signing_public,
        signing_secret,
    )
}

fn build_manifest(
    master_type: KeyType,
    master_fill: u8,
    signing_type: KeyType,
    signing_fill: u8,
    sequence: u32,
    domain: Option<&str>,
) -> Manifest {
    let (st, ..) = build_manifest_object(
        master_type,
        master_fill,
        signing_type,
        signing_fill,
        sequence,
        domain,
        true,
        true,
    );
    deserialize_manifest(&serialize(&st)).expect("manifest should deserialize")
}

/// A distinct secret valid for both Ed25519 and secp256k1 for any `index`:
/// a fixed nonzero prefix keeps it far below the secp256k1 group order, and
/// the big-endian index in the last bytes keeps every key unique. Single-byte
/// fill patterns cannot express more than 255 keys and some fills (0xFF..)
/// are invalid secp256k1 scalars.
fn indexed_secret(domain_byte: u8, index: u32) -> SecretKey {
    let mut bytes = [0u8; 32];
    bytes[0] = 0x01;
    bytes[1] = domain_byte;
    bytes[28..].copy_from_slice(&index.to_be_bytes());
    SecretKey::from_bytes(bytes)
}

fn build_indexed_manifest(index: u32) -> Manifest {
    let (st, ..) = build_manifest_object_from_secrets(
        KeyType::Ed25519,
        indexed_secret(0xA0, index),
        KeyType::Secp256k1,
        indexed_secret(0xB0, index),
        1,
        None,
        true,
        true,
    );
    deserialize_manifest(&serialize(&st)).expect("manifest should deserialize")
}

fn build_revocation(master_type: KeyType, master_fill: u8) -> Manifest {
    let (st, ..) = build_manifest_object(
        master_type,
        master_fill,
        KeyType::Secp256k1,
        88,
        u32::MAX,
        None,
        false,
        false,
    );
    deserialize_manifest(&serialize(&st)).expect("revocation should deserialize")
}

#[test]
fn deserialize_and_verify_manifest_rules() {
    for (master_type, signing_type) in [
        (KeyType::Ed25519, KeyType::Secp256k1),
        (KeyType::Secp256k1, KeyType::Ed25519),
    ] {
        let manifest = build_manifest(master_type, 11, signing_type, 21, 7, Some("example.com"));
        assert_eq!(manifest.sequence, 7);
        assert_eq!(manifest.domain, "example.com");
        assert!(manifest.signing_key.is_some());
        assert!(manifest.verify());
        assert_eq!(
            manifest.hash(),
            Some(
                deserialize_manifest(&manifest.serialized)
                    .expect("manifest should round-trip")
                    .hash()
                    .expect("hash should exist")
            )
        );
        assert!(manifest.get_signature().is_some());
        assert!(manifest.get_master_signature().is_some());

        let (mut bad_version, ..) =
            build_manifest_object(master_type, 12, signing_type, 22, 8, None, true, true);
        bad_version.set_field_u16(get_field_by_symbol("sfVersion"), 1);
        assert!(deserialize_manifest(&serialize(&bad_version)).is_none());

        let (mut bad_sig, master_public, ..) = build_manifest_object(
            master_type,
            13,
            signing_type,
            23,
            9,
            Some("example.com"),
            true,
            true,
        );
        bad_sig.set_field_u32(get_field_by_symbol("sfSequence"), 10);
        let bad_sig =
            deserialize_manifest(&serialize(&bad_sig)).expect("tampered manifest should parse");
        assert_eq!(bad_sig.master_key, master_public);
        assert!(!bad_sig.verify());
    }
}

#[test]
fn deserialize_manifest_rejects_invalid_domain_and_revocation_shapes() {
    let (empty_domain, ..) = build_manifest_object(
        KeyType::Ed25519,
        31,
        KeyType::Secp256k1,
        41,
        3,
        Some(""),
        true,
        true,
    );
    assert!(deserialize_manifest(&serialize(&empty_domain)).is_none());

    let (short_domain, ..) = build_manifest_object(
        KeyType::Ed25519,
        32,
        KeyType::Secp256k1,
        42,
        4,
        Some("a.b"),
        true,
        true,
    );
    assert!(deserialize_manifest(&serialize(&short_domain)).is_none());

    let revocation = build_revocation(KeyType::Ed25519, 33);
    assert!(revocation.revoked());
    assert!(revocation.signing_key.is_none());
    assert!(revocation.verify());

    let (bad_revocation_key, ..) = build_manifest_object(
        KeyType::Ed25519,
        34,
        KeyType::Secp256k1,
        44,
        u32::MAX,
        None,
        true,
        false,
    );
    assert!(deserialize_manifest(&serialize(&bad_revocation_key)).is_none());

    let (bad_revocation_sig, ..) = build_manifest_object(
        KeyType::Ed25519,
        35,
        KeyType::Secp256k1,
        45,
        u32::MAX,
        None,
        false,
        true,
    );
    assert!(deserialize_manifest(&serialize(&bad_revocation_sig)).is_none());
}

/// Mainnet 2026-10-21 05:14 UTC: `save_to_wallet` held the read lock while
/// its `include` callback (ValidatorList::listed) re-read the cache. With a
/// writer (apply_manifest) queued in between, std's writer-preferring RwLock
/// blocked the recursive read forever, freezing validation, overlay and
/// consensus. The callback must run with the lock released.
#[test]
fn manifest_cache_save_include_may_reread_cache_while_a_writer_waits() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let dir = TempDir::new().expect("wallet tempdir");
    let wallet = DatabaseCon::new_at_path(dir.path(), WALLET_DB_NAME, &[], WALLET_DB_INIT)
        .expect("wallet database");
    let first = build_manifest(KeyType::Ed25519, 73, KeyType::Secp256k1, 83, 1, None);
    let second = build_manifest(KeyType::Secp256k1, 74, KeyType::Ed25519, 84, 1, None);
    let cache = Arc::new(ManifestCache::new());
    assert_eq!(
        cache.apply_manifest(first.clone()),
        ManifestDisposition::Accepted
    );

    let (done_tx, done_rx) = mpsc::channel();
    let saver_cache = Arc::clone(&cache);
    let first_master = first.master_key;
    std::thread::spawn(move || {
        let writer_cache = Arc::clone(&saver_cache);
        let writer = std::sync::Mutex::new(Some(second));
        let result = saver_cache.save_to_wallet(&wallet, "ValidatorManifests", |public_key| {
            if let Some(manifest) = writer.lock().expect("writer slot").take() {
                // Queue a writer, give it time to block on the lock, then
                // re-read the cache exactly as ValidatorList::listed does.
                let writer_cache = Arc::clone(&writer_cache);
                std::thread::spawn(move || {
                    let _ = writer_cache.apply_manifest(manifest);
                });
                std::thread::sleep(Duration::from_millis(100));
            }
            saver_cache.get_master_key(public_key) == first_master
        });
        let _ = done_tx.send(result);
    });

    let result = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("save_to_wallet must not deadlock on a recursive read behind a writer");
    assert!(result.is_ok());
}

#[test]
fn manifest_cache_wallet_round_trip_preserves_validator_and_publisher_entries() {
    let dir = TempDir::new().expect("wallet tempdir");
    let wallet = DatabaseCon::new_at_path(dir.path(), WALLET_DB_NAME, &[], WALLET_DB_INIT)
        .expect("wallet database");
    let validator = build_manifest(KeyType::Ed25519, 71, KeyType::Secp256k1, 81, 1, None);
    let publisher = build_manifest(KeyType::Secp256k1, 72, KeyType::Ed25519, 82, 2, None);

    let cache = ManifestCache::new();
    assert_eq!(
        cache.apply_manifest(validator.clone()),
        ManifestDisposition::Accepted
    );
    assert_eq!(
        cache.apply_manifest(publisher.clone()),
        ManifestDisposition::Accepted
    );
    cache
        .save_to_wallet(&wallet, "ValidatorManifests", |public_key| {
            *public_key == validator.master_key
        })
        .expect("save validator manifests");
    cache
        .save_to_wallet(&wallet, "PublisherManifests", |public_key| {
            *public_key == publisher.master_key
        })
        .expect("save publisher manifests");

    let restored = ManifestCache::new();
    restored
        .load_from_wallet(&wallet, "ValidatorManifests")
        .expect("load validator manifests");
    restored
        .load_from_wallet(&wallet, "PublisherManifests")
        .expect("load publisher manifests");

    for manifest in [&validator, &publisher] {
        assert_eq!(
            restored.get_sequence(&manifest.master_key),
            Some(manifest.sequence)
        );
        assert_eq!(
            restored.get_master_key(&manifest.signing_key.expect("signing key")),
            manifest.master_key
        );
    }
}

#[test]
fn manifest_cache_accepts_updates_and_rejects_alias_conflicts() {
    let cache = ManifestCache::new();

    let a0 = build_manifest(KeyType::Ed25519, 51, KeyType::Secp256k1, 61, 0, None);
    let a1 = build_manifest(KeyType::Ed25519, 51, KeyType::Secp256k1, 62, 1, None);
    let a2 = build_manifest(KeyType::Ed25519, 51, KeyType::Secp256k1, 62, 2, None);
    let a_revoked = build_revocation(KeyType::Ed25519, 51);

    let sequence0 = cache.sequence();
    assert_eq!(
        cache.apply_manifest(a0.clone()),
        ManifestDisposition::Accepted
    );
    assert!(cache.sequence() > sequence0);
    assert_eq!(cache.apply_manifest(a0.clone()), ManifestDisposition::Stale);
    assert_eq!(
        cache.get_signing_key(&a0.master_key),
        a0.signing_key.expect("signing key")
    );
    assert_eq!(
        cache.get_master_key(&a0.signing_key.expect("signing key")),
        a0.master_key
    );
    assert_eq!(cache.get_sequence(&a0.master_key), Some(0));
    assert_eq!(cache.get_domain(&a0.master_key), Some(String::new()));
    assert_eq!(
        cache.get_manifest(&a0.master_key),
        Some(a0.serialized.clone())
    );

    assert_eq!(
        cache.apply_manifest(a1.clone()),
        ManifestDisposition::Accepted
    );
    assert_eq!(cache.apply_manifest(a1.clone()), ManifestDisposition::Stale);
    assert_eq!(
        cache.apply_manifest(a2.clone()),
        ManifestDisposition::BadEphemeralKey
    );
    assert_eq!(
        cache.get_signing_key(&a1.master_key),
        a1.signing_key.expect("signing key")
    );
    assert_eq!(
        cache.get_master_key(&a0.signing_key.expect("signing key")),
        a0.signing_key.expect("signing key")
    );

    assert!(!cache.revoked(&a1.master_key));
    assert_eq!(
        cache.apply_manifest(a_revoked.clone()),
        ManifestDisposition::Accepted
    );
    assert_eq!(
        cache.apply_manifest(a_revoked.clone()),
        ManifestDisposition::Stale
    );
    assert_eq!(cache.apply_manifest(a1.clone()), ManifestDisposition::Stale);
    assert!(cache.revoked(&a1.master_key));
    assert_eq!(cache.get_signing_key(&a1.master_key), a1.master_key);
    assert_eq!(
        cache.get_master_key(&a1.signing_key.expect("signing key")),
        a1.signing_key.expect("signing key")
    );
    assert_eq!(cache.get_sequence(&a1.master_key), None);
    assert_eq!(cache.get_domain(&a1.master_key), None);
    assert_eq!(cache.get_manifest(&a1.master_key), None);

    let b0 = build_manifest(KeyType::Ed25519, 71, KeyType::Secp256k1, 81, 0, None);
    let mut b1 = build_manifest(KeyType::Ed25519, 71, KeyType::Secp256k1, 82, 1, None);
    let b2 = build_manifest(KeyType::Ed25519, 71, KeyType::Ed25519, 83, 2, None);
    b1.serialized.push(0);
    assert!(deserialize_manifest(&b1.serialized).is_none());

    assert_eq!(
        cache.apply_manifest(b0.clone()),
        ManifestDisposition::Accepted
    );

    let (mut bad_signature_object, ..) = build_manifest_object(
        KeyType::Ed25519,
        71,
        KeyType::Secp256k1,
        82,
        1,
        None,
        true,
        true,
    );
    bad_signature_object.set_field_u32(get_field_by_symbol("sfSequence"), 2);
    let bad_signature_manifest = deserialize_manifest(&serialize(&bad_signature_object))
        .expect("tampered manifest should parse");
    assert_eq!(
        cache.apply_manifest(bad_signature_manifest),
        ManifestDisposition::Invalid
    );
    assert_eq!(
        cache.apply_manifest(b2.clone()),
        ManifestDisposition::Accepted
    );

    let c0 = build_manifest(KeyType::Ed25519, 83, KeyType::Ed25519, 84, 47, None);
    assert_eq!(cache.apply_manifest(c0), ManifestDisposition::BadMasterKey);
}

#[test]
fn manifest_cache_known_master_snapshot_excludes_a_key_first_admitted_in_message() {
    let cache = ManifestCache::new();
    let known = build_manifest(KeyType::Ed25519, 70, KeyType::Secp256k1, 80, 1, None);
    let first_seen = build_manifest(KeyType::Ed25519, 71, KeyType::Secp256k1, 81, 1, None);

    assert_eq!(
        cache.apply_manifest(known.clone()),
        ManifestDisposition::Accepted
    );
    let before_message = cache.known_master_keys();
    assert!(before_message.contains(&known.master_key));
    assert!(!before_message.contains(&first_seen.master_key));

    assert_eq!(
        cache.apply_manifest_with_policy(first_seen.clone(), ManifestRateLimitCapPolicy::Capped),
        ManifestDisposition::AcceptedProbation
    );
    assert!(
        !before_message.contains(&first_seen.master_key),
        "relay eligibility must retain the pre-message cache state"
    );
}

#[test]
fn capped_manifest_gossip_fills_probation_and_listing_frees_a_slot() {
    // rippled 3.5.0 (3d0dfea2bf): new unlisted keys wait in a probation tier
    // of 4 x max_untrusted_count. Once it is full, a key that has not
    // validated is refused before its signature is checked.
    let cache = ManifestCache::new();
    cache.set_max_untrusted_count(MIN_MANIFEST_COUNT);
    let probation = MIN_MANIFEST_COUNT * PROBATION_MULTIPLIER;
    let mut first_master = None;

    for index in 1..=probation {
        let manifest = build_indexed_manifest(index as u32);
        if index == 1 {
            first_master = Some(manifest.master_key);
        }
        assert_eq!(
            cache.apply_manifest_with_policy(manifest, ManifestRateLimitCapPolicy::Capped),
            ManifestDisposition::AcceptedProbation
        );
    }

    let overflow = build_indexed_manifest(probation as u32 + 1);
    assert_eq!(
        cache.apply_manifest_with_policy(overflow.clone(), ManifestRateLimitCapPolicy::Capped),
        ManifestDisposition::UntrustedCapacity
    );

    cache.promote_to_trusted(&first_master.expect("first manifest master key"));
    assert_eq!(
        cache.apply_manifest_with_policy(overflow, ManifestRateLimitCapPolicy::Capped),
        ManifestDisposition::AcceptedProbation
    );

    // Configured, wallet, and listed manifests are deliberately uncapped.
    let uncapped = build_indexed_manifest(probation as u32 + 2);
    assert_eq!(
        cache.apply_manifest_with_policy(uncapped, ManifestRateLimitCapPolicy::Uncapped),
        ManifestDisposition::Accepted
    );
}

#[test]
fn validator_token_loader_trims_and_decodes_cpp_vector() {
    let token_blob = vec![
        "    eyJ2YWxpZGF0aW9uX3NlY3JldF9rZXkiOiI5ZWQ0NWY4NjYyNDFjYzE4YTI3NDdiNT".to_owned(),
        " \tQzODdjMDYyNTkwNzk3MmY0ZTcxOTAyMzFmYWE5Mzc0NTdmYTlkYWY2IiwibWFuaWZl     ".to_owned(),
        "\tc3QiOiJKQUFBQUFGeEllMUZ0d21pbXZHdEgyaUNjTUpxQzlnVkZLaWxHZncxL3ZDeE".to_owned(),
        "\t hYWExwbGMyR25NaEFrRTFhZ3FYeEJ3RHdEYklENk9NU1l1TTBGREFscEFnTms4U0tG\t  \t".to_owned(),
        "bjdNTzJmZGtjd1JRSWhBT25ndTlzQUtxWFlvdUorbDJWMFcrc0FPa1ZCK1pSUzZQU2".to_owned(),
        "hsSkFmVXNYZkFpQnNWSkdlc2FhZE9KYy9hQVpva1MxdnltR21WcmxIUEtXWDNZeXd1".to_owned(),
        "NmluOEhBU1FLUHVnQkQ2N2tNYVJGR3ZtcEFUSGxHS0pkdkRGbFdQWXk1QXFEZWRGdj".to_owned(),
        "VUSmEydzBpMjFlcTNNWXl3TFZKWm5GT3I3QzBrdzJBaVR6U0NqSXpkaXRROD0ifQ==".to_owned(),
    ];

    let token = load_validator_token(token_blob).expect("validator token should decode");
    assert_eq!(
        token.manifest,
        "JAAAAAFxIe1FtwmimvGtH2iCcMJqC9gVFKilGfw1/vCxHXXLplc2GnMhAkE1agqXxBwDwDbID6OMSYuM0FDAlpAgNk8SKFn7MO2fdkcwRQIhAOngu9sAKqXYouJ+l2V0W+sAOkVB+ZRS6PShlJAfUsXfAiBsVJGesaadOJc/aAZokS1vymGmVrlHPKWX3Yywu6in8HASQKPugBD67kMaRFGvmpATHlGKJdvDFlWPYy5AqDedFv5TJa2w0i21eq3MYywLVJZnFOr7C0kw2AiTzSCjIzditQ8="
    );
    assert_eq!(
        token.validation_secret.to_hex(),
        "9ED45F866241CC18A2747B54387C0625907972F4E7190231FAA937457FA9DAF6"
    );

    let reencoded = base64_encode(token.manifest.as_bytes());
    assert!(!reencoded.is_empty());
    assert!(load_validator_token(vec!["bad token".to_owned()]).is_none());
}

#[test]
fn create_token_json_wrapped_format_round_trips_through_loader() {
    // Mirrors what `quaxar validator-keys create-token` emits: a signed manifest
    // STObject, base64-wrapped inside a JSON object carrying the hex ephemeral
    // (validation) secret key, then base64-encoded as the [validator_token] value.
    // This locks the CLI output format to what `load_validator_token` accepts.
    let (st, _master_pub, _master_sec, _signing_pub, signing_sec) = build_manifest_object(
        KeyType::Secp256k1,
        11,
        KeyType::Secp256k1,
        21,
        1,
        None,
        true,
        true,
    );
    let serialized_manifest = serialize(&st);
    let manifest_b64 = base64_encode(&serialized_manifest);
    let token_json = serde_json::json!({
        "validation_secret_key": signing_sec.as_bytes().iter().map(|b| format!("{b:02X}")).collect::<String>(),
        "manifest": manifest_b64,
    })
    .to_string();
    let token = base64_encode(token_json.as_bytes());

    let loaded = load_validator_token(vec![token]).expect("create-token format should decode");
    assert_eq!(loaded.manifest, manifest_b64);
    let manifest = deserialize_manifest(&basics::base64::base64_decode(&loaded.manifest))
        .expect("decoded manifest should deserialize");
    assert!(
        manifest.verify(),
        "round-tripped manifest signatures must verify"
    );
}

#[path = "manifest_tiers.rs"]
mod manifest_tiers;
