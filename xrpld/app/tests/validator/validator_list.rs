use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use app::{
    ListDisposition, ManifestCache, ManifestDisposition, ManifestRateLimitCapPolicy,
    PublisherStatus, TrustChanges, ValidatorBlobInfo, ValidatorList, ValidatorListClock,
    deserialize_manifest, validator_list_collection_hash,
};
use basics::base_uint::Uint256;
use basics::base64::base64_encode;
use basics::chrono::{NetClockTimePoint, to_string};
use basics::str_hex::str_hex;
use protocol::{
    HashPrefix, JsonValue, KeyType, PublicKey, SField, STObject, STValidation, SecretKey,
    Serializer, StBase, VF_FULL_VALIDATION, calc_account_id, calc_node_id, derive_public_key,
    get_field_by_symbol, sign,
};

#[derive(Clone, Copy, Debug)]
struct FixedClock {
    now_ripple: u32,
}

impl ValidatorListClock for FixedClock {
    fn now_ripple(&self) -> u32 {
        self.now_ripple
    }
}

fn temp_data_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("xrpl-validator-list-parity-{name}"))
}

fn manifest_blob(
    master_secret: &SecretKey,
    master_type: KeyType,
    signing_secret: &SecretKey,
    signing_type: KeyType,
    sequence: u32,
) -> (String, PublicKey, PublicKey) {
    let master_public = derive_public_key(master_type, master_secret).expect("master key");
    let signing_public = derive_public_key(signing_type, signing_secret).expect("signing key");

    let mut object = STObject::new(protocol::sf_generic());
    object.set_field_u32(get_field_by_symbol("sfSequence"), sequence);
    object.set_field_vl(get_field_by_symbol("sfPublicKey"), master_public.as_bytes());
    object.set_field_vl(
        get_field_by_symbol("sfSigningPubKey"),
        signing_public.as_bytes(),
    );

    set_manifest_signature(
        &mut object,
        &signing_public,
        signing_secret,
        get_field_by_symbol("sfSignature"),
    );
    set_manifest_signature(
        &mut object,
        &master_public,
        master_secret,
        get_field_by_symbol("sfMasterSignature"),
    );

    let mut serializer = Serializer::default();
    object.add(&mut serializer);
    (
        base64_encode(serializer.data()),
        master_public,
        signing_public,
    )
}

fn set_manifest_signature(
    object: &mut STObject,
    public_key: &PublicKey,
    secret_key: &SecretKey,
    field: &'static SField,
) {
    let mut serializer = Serializer::default();
    serializer.add32_prefix(HashPrefix::Manifest);
    object.add_without_signing_fields(&mut serializer);
    let signature = sign(public_key, secret_key, serializer.data()).expect("manifest signature");
    object.set_field_vl(field, &signature);
}

fn sign_list(blob: &str, signing_public: &PublicKey, signing_secret: &SecretKey) -> String {
    let signature = sign(
        signing_public,
        signing_secret,
        &basics::base64::base64_decode(blob),
    )
    .expect("list signature");
    str_hex(signature)
}

fn build_validator_list_blob(
    sequence: u64,
    expiration: u64,
    validator_master: PublicKey,
    validator_manifest: &str,
) -> String {
    base64_encode(
        serde_json::json!({
            "sequence": sequence,
            "expiration": expiration,
            "validators": [{
                "validation_public_key": validator_master.to_hex(),
                "manifest": validator_manifest,
            }],
        })
        .to_string()
        .as_bytes(),
    )
}

#[test]
fn accepted_collection_is_persisted_and_discoverable_as_a_cached_site() {
    let clock = FixedClock { now_ripple: 40_000 };
    let data_path = temp_data_path("cache-persistence");
    let _ = std::fs::remove_dir_all(&data_path);
    std::fs::create_dir_all(&data_path).expect("cache directory");
    let list = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        &data_path,
        None,
    );

    let publisher_master_secret = SecretKey::from_bytes([41u8; 32]);
    let publisher_signing_secret = SecretKey::from_bytes([42u8; 32]);
    let (publisher_manifest, publisher_master, publisher_signing) = manifest_blob(
        &publisher_master_secret,
        KeyType::Ed25519,
        &publisher_signing_secret,
        KeyType::Secp256k1,
        1,
    );
    assert!(list.load(None, &[], &[publisher_master.to_hex()], None));

    let validator_master_secret = SecretKey::from_bytes([43u8; 32]);
    let validator_signing_secret = SecretKey::from_bytes([44u8; 32]);
    let (validator_manifest, validator_master, _) = manifest_blob(
        &validator_master_secret,
        KeyType::Ed25519,
        &validator_signing_secret,
        KeyType::Secp256k1,
        1,
    );
    let blob = build_validator_list_blob(
        1,
        u64::from(clock.now_ripple()) + 3600,
        validator_master,
        &validator_manifest,
    );
    let signature = sign_list(&blob, &publisher_signing, &publisher_signing_secret);
    let blobs = vec![ValidatorBlobInfo {
        blob,
        signature,
        manifest: None,
    }];
    assert_eq!(
        list.apply_lists(
            &publisher_manifest,
            1,
            &blobs,
            "https://vl.example/list".to_owned(),
            Some(validator_list_collection_hash(
                &publisher_manifest,
                1,
                &blobs
            )),
        )
        .best_disposition(),
        ListDisposition::Accepted
    );

    let cache_file = data_path.join(format!("cache.{}", publisher_master.to_hex()));
    let cached_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cache_file).expect("cached list file"))
            .expect("cached list json");
    assert_eq!(cached_json["refresh_interval"], serde_json::json!(24 * 60));
    assert_eq!(cached_json["version"], serde_json::json!(1));
    assert_eq!(
        cached_json["manifest"],
        serde_json::json!(publisher_manifest)
    );

    let restored = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        &data_path,
        None,
    );
    assert!(restored.load(None, &[], &[publisher_master.to_hex()], None));
    let cached = restored.load_lists();
    assert_eq!(cached.len(), 1);
    assert!(cached[0].starts_with("file://"));
    let _ = std::fs::remove_dir_all(&data_path);
}

#[test]
fn listing_a_capped_manifest_releases_its_untrusted_capacity_slot() {
    let clock = FixedClock { now_ripple: 50_000 };
    let validator_manifests = Arc::new(ManifestCache::new());
    let list = ValidatorList::new_with_shared_caches(
        Arc::clone(&validator_manifests),
        Arc::new(ManifestCache::new()),
        clock,
        temp_data_path("promote-capacity"),
        None,
    );

    let publisher_master_secret = SecretKey::from_bytes([151u8; 32]);
    let publisher_signing_secret = SecretKey::from_bytes([152u8; 32]);
    let (publisher_manifest, publisher_master, publisher_signing) = manifest_blob(
        &publisher_master_secret,
        KeyType::Ed25519,
        &publisher_signing_secret,
        KeyType::Secp256k1,
        1,
    );
    assert!(list.load(None, &[], &[publisher_master.to_hex()], None));

    let mut promoted = None;
    let mut promoted_manifest = None;
    // rippled 3.5.0 (3d0dfea2bf): new unlisted keys wait in a probation tier
    // of 4 x max_untrusted_count. Fill it at the smallest configurable count.
    validator_manifests.set_max_untrusted_count(50);
    let distinct = |tag: u8, index: usize| {
        let mut bytes = [0x01u8; 32];
        bytes[0] = tag;
        bytes[1..3].copy_from_slice(&u16::try_from(index).expect("index fits").to_be_bytes());
        bytes
    };
    for fill in 1..=200 {
        let master_secret = SecretKey::from_bytes(distinct(0x10, fill));
        let signing_secret = SecretKey::from_bytes(distinct(0x20, fill));
        let (encoded, master, _) = manifest_blob(
            &master_secret,
            KeyType::Ed25519,
            &signing_secret,
            KeyType::Secp256k1,
            1,
        );
        let manifest = deserialize_manifest(&basics::base64::base64_decode(&encoded))
            .expect("capped manifest should deserialize");
        assert_eq!(
            validator_manifests
                .apply_manifest_with_policy(manifest, ManifestRateLimitCapPolicy::Capped,),
            ManifestDisposition::AcceptedProbation
        );
        if fill == 1 {
            promoted = Some(master);
            promoted_manifest = Some(encoded);
        }
    }

    let overflow_master_secret = SecretKey::from_bytes([201u8; 32]);
    let overflow_signing_secret = SecretKey::from_bytes([202u8; 32]);
    let (overflow_encoded, _, _) = manifest_blob(
        &overflow_master_secret,
        KeyType::Ed25519,
        &overflow_signing_secret,
        KeyType::Secp256k1,
        1,
    );
    let overflow = deserialize_manifest(&basics::base64::base64_decode(&overflow_encoded))
        .expect("overflow manifest should deserialize");
    assert_eq!(
        validator_manifests
            .apply_manifest_with_policy(overflow.clone(), ManifestRateLimitCapPolicy::Capped,),
        ManifestDisposition::UntrustedCapacity
    );

    let promoted = promoted.expect("first capped manifest");
    let blob = build_validator_list_blob(
        1,
        u64::from(clock.now_ripple()) + 3600,
        promoted,
        &promoted_manifest.expect("first capped manifest encoding"),
    );
    let signature = sign_list(&blob, &publisher_signing, &publisher_signing_secret);
    let blobs = vec![ValidatorBlobInfo {
        blob,
        signature,
        manifest: None,
    }];
    assert_eq!(
        list.apply_lists(
            &publisher_manifest,
            1,
            &blobs,
            "https://vl.example/list".to_owned(),
            None,
        )
        .best_disposition(),
        ListDisposition::Accepted
    );
    assert_eq!(
        validator_manifests
            .apply_manifest_with_policy(overflow, ManifestRateLimitCapPolicy::Capped),
        ManifestDisposition::AcceptedProbation,
        "a listed master key must no longer consume a probation slot"
    );
}

#[test]
fn trusted_publisher_acceptance_surfaces_listed_and_trusted_public_api_output() {
    let clock = FixedClock { now_ripple: 10_000 };
    let list = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        temp_data_path("acceptance"),
        None,
    );

    let publisher_master_secret = SecretKey::from_bytes([3u8; 32]);
    let publisher_signing_secret = SecretKey::from_bytes([4u8; 32]);
    let (publisher_manifest, publisher_master, publisher_signing) = manifest_blob(
        &publisher_master_secret,
        KeyType::Ed25519,
        &publisher_signing_secret,
        KeyType::Secp256k1,
        1,
    );

    assert!(list.load(None, &[], &[publisher_master.to_hex()], None));
    assert!(list.trusted_publisher(publisher_master));
    assert_eq!(list.local_public_key(), None);
    assert_eq!(list.get_list_threshold(), 1);

    let validator_master_secret = SecretKey::from_bytes([5u8; 32]);
    let validator_signing_secret = SecretKey::from_bytes([6u8; 32]);
    let (validator_manifest, validator_master, validator_signing) = manifest_blob(
        &validator_master_secret,
        KeyType::Ed25519,
        &validator_signing_secret,
        KeyType::Secp256k1,
        1,
    );

    let blob = build_validator_list_blob(
        2,
        u64::from(clock.now_ripple()) + 3600,
        validator_master,
        &validator_manifest,
    );
    let signature = sign_list(&blob, &publisher_signing, &publisher_signing_secret);
    let blobs = vec![ValidatorBlobInfo {
        blob,
        signature,
        manifest: None,
    }];
    let hash = validator_list_collection_hash(&publisher_manifest, 1, &blobs);

    let result = list.apply_lists(
        &publisher_manifest,
        1,
        &blobs,
        "file:///tmp/validator-list.json".to_owned(),
        Some(hash),
    );

    assert_eq!(result.best_disposition(), ListDisposition::Accepted);
    assert_eq!(result.worst_disposition(), ListDisposition::Accepted);
    assert_eq!(result.publisher_key, Some(publisher_master));
    assert_eq!(result.status, PublisherStatus::Available);
    assert_eq!(result.sequence, 2);

    assert!(list.listed(validator_master));
    assert!(list.listed(validator_signing));
    assert_eq!(
        list.get_listed_key(validator_master),
        Some(validator_master)
    );
    assert_eq!(
        list.get_listed_key(validator_signing),
        Some(validator_master)
    );
    assert!(!list.trusted(validator_master));
    assert!(!list.trusted(validator_signing));

    let changes = list.update_trusted(&HashSet::new(), clock.now_ripple());
    assert_eq!(
        changes,
        TrustChanges {
            added: [calc_account_id(validator_master.as_bytes())]
                .into_iter()
                .collect(),
            removed: HashSet::new().into_iter().collect(),
            rotated: Vec::new(),
        }
    );

    assert!(list.trusted(validator_master));
    assert!(list.trusted(validator_signing));
    assert_eq!(
        list.get_trusted_key(validator_master),
        Some(validator_master)
    );
    assert_eq!(
        list.get_trusted_key(validator_signing),
        Some(validator_master)
    );
    assert_eq!(
        list.get_trusted_master_keys(),
        [validator_master].into_iter().collect()
    );
    assert_eq!(list.quorum(), 1);
    assert_eq!(list.expires(), Some(clock.now_ripple() + 3600));

    let mut validation = STValidation::new_signed(
        1,
        &validator_signing,
        calc_node_id(&validator_master),
        &validator_signing_secret,
        |validation| {
            validation.set_field_h256(get_field_by_symbol("sfLedgerHash"), Uint256::from_u64(1));
            validation.set_field_u32(get_field_by_symbol("sfLedgerSequence"), 2);
            validation.set_flag(VF_FULL_VALIDATION);
        },
    )
    .expect("validation should sign");
    validation.set_trusted();
    assert_eq!(
        list.negative_unl_filter_validations(vec![validation.clone()])
            .len(),
        1
    );
    list.set_negative_unl([validator_master].into_iter().collect());
    assert!(
        list.negative_unl_filter_validations(vec![validation])
            .is_empty()
    );

    let mut listed = Vec::new();
    list.for_each_listed(|public_key, trusted| listed.push((public_key, trusted)));
    assert_eq!(listed, vec![(validator_master, true)]);

    let json = list.get_json();
    match json {
        JsonValue::Object(fields) => {
            // rippled ValidatorList::getJson has no top-level list_threshold or
            // quorum (the threshold is validator_list.validator_list_threshold).
            assert_eq!(fields.get("list_threshold"), None);
            assert_eq!(fields.get("quorum"), None);
            for key in ["publisher_lists", "signing_keys", "local_static_keys"] {
                assert!(fields.contains_key(key), "missing {key}");
            }
            let Some(JsonValue::Array(publishers)) = fields.get("publisher_lists") else {
                panic!("publisher_lists should be an array");
            };
            let Some(JsonValue::Object(publisher)) = publishers.first() else {
                panic!("the trusted publisher should be listed");
            };
            assert_eq!(publisher.get("available"), Some(&JsonValue::Bool(true)));
            let Some(JsonValue::Array(keys)) = publisher.get("list") else {
                panic!("publisher list should be an array");
            };
            assert!(!keys.is_empty());
            assert!(
                fields.contains_key("NegativeUNL"),
                "non-empty negative UNL is listed"
            );
            assert_eq!(
                fields.get("validation_quorum"),
                Some(&JsonValue::Unsigned(1))
            );
            let JsonValue::Object(summary) = fields
                .get("validator_list")
                .expect("validator_list summary should exist")
            else {
                panic!("validator_list should be object");
            };
            assert_eq!(summary.get("count"), Some(&JsonValue::Unsigned(1)));
            assert_eq!(
                summary.get("expiration"),
                Some(&JsonValue::String(to_string(NetClockTimePoint::new(
                    clock.now_ripple() + 3600
                ))))
            );
            assert_eq!(
                summary.get("status"),
                Some(&JsonValue::String("active".to_owned()))
            );
            assert_eq!(
                summary.get("validator_list_threshold"),
                Some(&JsonValue::Unsigned(1))
            );
            assert_eq!(
                fields.get("local_static_keys"),
                Some(&JsonValue::Array(Vec::new()))
            );
            assert_eq!(
                fields.get("trusted_validator_keys"),
                Some(&JsonValue::Array(vec![JsonValue::String(
                    validator_master.to_node_public_base58()
                )]))
            );
        }
        other => panic!("expected object json, got {other:?}"),
    }
}

#[test]
fn trusted_publisher_bad_signature_is_rejected_without_listing_validator() {
    let clock = FixedClock { now_ripple: 20_000 };
    let list = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        temp_data_path("bad-signature"),
        None,
    );

    let publisher_master_secret = SecretKey::from_bytes([13u8; 32]);
    let publisher_signing_secret = SecretKey::from_bytes([14u8; 32]);
    let (publisher_manifest, publisher_master, publisher_signing) = manifest_blob(
        &publisher_master_secret,
        KeyType::Ed25519,
        &publisher_signing_secret,
        KeyType::Secp256k1,
        1,
    );
    assert!(list.load(None, &[], &[publisher_master.to_hex()], None));
    assert!(list.trusted_publisher(publisher_master));

    let validator_master_secret = SecretKey::from_bytes([15u8; 32]);
    let validator_signing_secret = SecretKey::from_bytes([16u8; 32]);
    let (validator_manifest, validator_master, _) = manifest_blob(
        &validator_master_secret,
        KeyType::Ed25519,
        &validator_signing_secret,
        KeyType::Secp256k1,
        1,
    );

    let blob = build_validator_list_blob(
        3,
        u64::from(clock.now_ripple()) + 3600,
        validator_master,
        &validator_manifest,
    );
    let mut bad_signature = sign_list(&blob, &publisher_signing, &publisher_signing_secret);
    bad_signature.push('0');
    let blobs = vec![ValidatorBlobInfo {
        blob,
        signature: bad_signature,
        manifest: None,
    }];

    let result = list.apply_lists(
        &publisher_manifest,
        1,
        &blobs,
        "file:///tmp/validator-list.json".to_owned(),
        None,
    );

    assert_eq!(result.best_disposition(), ListDisposition::Invalid);
    assert_eq!(result.publisher_key, Some(publisher_master));
    assert_eq!(result.status, PublisherStatus::Unavailable);
    assert!(!list.listed(validator_master));
    assert!(!list.trusted(validator_master));
    assert_eq!(
        list.update_trusted(&HashSet::new(), clock.now_ripple()),
        TrustChanges::default()
    );
}

#[test]
fn unfetched_validator_list_reports_unknown_expiration() {
    let clock = FixedClock { now_ripple: 30_000 };
    let list = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        temp_data_path("unknown-expiration"),
        None,
    );

    let publisher_master_secret = SecretKey::from_bytes([25u8; 32]);
    let publisher_signing_secret = SecretKey::from_bytes([26u8; 32]);
    let (_publisher_manifest, publisher_master, _publisher_signing) = manifest_blob(
        &publisher_master_secret,
        KeyType::Ed25519,
        &publisher_signing_secret,
        KeyType::Secp256k1,
        1,
    );
    assert!(list.load(None, &[], &[publisher_master.to_hex()], None));

    assert_eq!(list.count(), 1);
    assert_eq!(list.expires(), None);

    let JsonValue::Object(fields) = list.get_json() else {
        panic!("validator list json should be object");
    };
    let JsonValue::Object(summary) = fields
        .get("validator_list")
        .expect("validator_list summary should exist")
    else {
        panic!("validator_list summary should be object");
    };
    assert_eq!(summary.get("count"), Some(&JsonValue::Unsigned(1)));
    assert_eq!(
        summary.get("status"),
        Some(&JsonValue::String("unknown".to_owned()))
    );
    assert_eq!(
        summary.get("expiration"),
        Some(&JsonValue::String("unknown".to_owned()))
    );
}

#[test]
fn untrusted_publisher_valid_manifest_is_rejected() {
    let clock = FixedClock { now_ripple: 30_000 };
    let list = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        temp_data_path("untrusted"),
        None,
    );

    let publisher_master_secret = SecretKey::from_bytes([23u8; 32]);
    let publisher_signing_secret = SecretKey::from_bytes([24u8; 32]);
    let (publisher_manifest, publisher_master, publisher_signing) = manifest_blob(
        &publisher_master_secret,
        KeyType::Ed25519,
        &publisher_signing_secret,
        KeyType::Secp256k1,
        1,
    );

    let validator_master_secret = SecretKey::from_bytes([25u8; 32]);
    let validator_signing_secret = SecretKey::from_bytes([26u8; 32]);
    let (validator_manifest, validator_master, _) = manifest_blob(
        &validator_master_secret,
        KeyType::Ed25519,
        &validator_signing_secret,
        KeyType::Secp256k1,
        1,
    );

    let blob = build_validator_list_blob(
        4,
        u64::from(clock.now_ripple()) + 3600,
        validator_master,
        &validator_manifest,
    );
    let signature = sign_list(&blob, &publisher_signing, &publisher_signing_secret);
    let blobs = vec![ValidatorBlobInfo {
        blob,
        signature,
        manifest: None,
    }];

    let result = list.apply_lists(
        &publisher_manifest,
        1,
        &blobs,
        "file:///tmp/validator-list.json".to_owned(),
        None,
    );

    assert_eq!(result.best_disposition(), ListDisposition::Untrusted);
    assert_eq!(result.status, PublisherStatus::Unavailable);
    assert_eq!(result.publisher_key, None);
    assert!(!list.trusted_publisher(publisher_master));
    assert!(!list.listed(validator_master));
    assert!(!list.trusted(validator_master));
    assert_eq!(
        list.update_trusted(&HashSet::new(), clock.now_ripple()),
        TrustChanges::default()
    );
}

#[test]
fn parse_blobs_public_api_matches_v1_and_v2_shapes() {
    let v1 = serde_json::json!({
        "blob": "Zm9v",
        "signature": "DEADBEEF",
        "version": 1,
    });
    let v1_blobs = ValidatorList::<FixedClock>::parse_blobs(1, &v1);
    assert_eq!(v1_blobs.len(), 1);
    assert_eq!(v1_blobs[0].blob, "Zm9v");
    assert_eq!(v1_blobs[0].signature, "DEADBEEF");
    assert_eq!(v1_blobs[0].manifest, None);

    let v2 = serde_json::json!({
        "version": 2,
        "blobs_v2": [
            {"blob": "Zm9v", "signature": "DEADBEEF", "manifest": "bWFuaWZlc3Q="},
            {"blob": "YmFy", "signature": "CAFEBABE"},
        ],
    });
    let v2_blobs = ValidatorList::<FixedClock>::parse_blobs(2, &v2);
    assert_eq!(v2_blobs.len(), 2);
    assert_eq!(v2_blobs[0].manifest.as_deref(), Some("bWFuaWZlc3Q="));

    let invalid = serde_json::json!({
        "blob": "Zm9v",
        "signature": "DEADBEEF",
        "blobs_v2": [],
    });
    assert!(ValidatorList::<FixedClock>::parse_blobs(1, &invalid).is_empty());
}

#[test]
fn parse_blobs_rejects_oversized_v2_collection() {
    let entries = (0..6)
        .map(|_| serde_json::json!({"blob": "Zm9v", "signature": "DEADBEEF"}))
        .collect::<Vec<_>>();
    let invalid = serde_json::json!({
        "version": 2,
        "blobs_v2": entries,
    });
    assert!(ValidatorList::<FixedClock>::parse_blobs(2, &invalid).is_empty());
    assert_eq!(ManifestDisposition::Accepted as u8, 0);
}

fn revocation_blob(master_secret: &SecretKey, master_type: KeyType) -> (String, PublicKey) {
    let master_public = derive_public_key(master_type, master_secret).expect("master key");
    let mut object = STObject::new(protocol::sf_generic());
    object.set_field_u32(get_field_by_symbol("sfSequence"), u32::MAX);
    object.set_field_vl(get_field_by_symbol("sfPublicKey"), master_public.as_bytes());
    set_manifest_signature(
        &mut object,
        &master_public,
        master_secret,
        get_field_by_symbol("sfMasterSignature"),
    );
    let mut serializer = Serializer::default();
    object.add(&mut serializer);
    (base64_encode(serializer.data()), master_public)
}

struct Publisher {
    master_secret: SecretKey,
    signing_secret: SecretKey,
    manifest: String,
    master: PublicKey,
    signing: PublicKey,
}

fn publisher(master_fill: u8, signing_fill: u8) -> Publisher {
    let master_secret = SecretKey::from_bytes([master_fill; 32]);
    let signing_secret = SecretKey::from_bytes([signing_fill; 32]);
    let (manifest, master, signing) = manifest_blob(
        &master_secret,
        KeyType::Ed25519,
        &signing_secret,
        KeyType::Secp256k1,
        1,
    );
    Publisher {
        master_secret,
        signing_secret,
        manifest,
        master,
        signing,
    }
}

fn signed_blob(
    publisher: &Publisher,
    sequence: u64,
    expiration: u64,
    signing: (&PublicKey, &SecretKey),
) -> ValidatorBlobInfo {
    let validator_secret = SecretKey::from_bytes([0x77; 32]);
    let validator_signing = SecretKey::from_bytes([0x78; 32]);
    let (validator_manifest, validator_master, _) = manifest_blob(
        &validator_secret,
        KeyType::Ed25519,
        &validator_signing,
        KeyType::Secp256k1,
        1,
    );
    let _ = publisher;
    let blob =
        build_validator_list_blob(sequence, expiration, validator_master, &validator_manifest);
    let signature = sign_list(&blob, signing.0, signing.1);
    ValidatorBlobInfo {
        blob,
        signature,
        manifest: None,
    }
}

fn list_with_publishers(
    name: &str,
    clock: FixedClock,
    publishers: &[&Publisher],
) -> ValidatorList<FixedClock> {
    let list = ValidatorList::new(
        ManifestCache::new(),
        ManifestCache::new(),
        clock,
        temp_data_path(name),
        None,
    );
    let keys = publishers
        .iter()
        .map(|publisher| publisher.master.to_hex())
        .collect::<Vec<_>>();
    assert!(list.load(None, &[], &keys, None));
    list
}

// rippled 3.5.0 a41c0679f2 (ValidatorList_test "do not use list from
// untrusted publisher"): a collection manifest whose master signature does
// not verify is Invalid, checked before any blob.
#[test]
fn collection_manifest_with_a_bad_signature_is_invalid() {
    let clock = FixedClock { now_ripple: 60_000 };
    let good = publisher(161, 162);
    let list = list_with_publishers("bad-global-sig", clock, &[&good]);

    // The publisher's signing key, but a master key the secret does not match.
    let other_master = derive_public_key(KeyType::Ed25519, &SecretKey::from_bytes([163u8; 32]))
        .expect("master key");
    let mut object = STObject::new(protocol::sf_generic());
    object.set_field_u32(get_field_by_symbol("sfSequence"), 1);
    object.set_field_vl(get_field_by_symbol("sfPublicKey"), other_master.as_bytes());
    object.set_field_vl(
        get_field_by_symbol("sfSigningPubKey"),
        good.signing.as_bytes(),
    );
    set_manifest_signature(
        &mut object,
        &good.signing,
        &good.signing_secret,
        get_field_by_symbol("sfSignature"),
    );
    set_manifest_signature(
        &mut object,
        &good.master,
        &good.master_secret,
        get_field_by_symbol("sfMasterSignature"),
    );
    let mut serializer = Serializer::default();
    object.add(&mut serializer);
    let forged = base64_encode(serializer.data());

    let blob = signed_blob(
        &good,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&good.signing, &good.signing_secret),
    );
    let result = list.apply_lists(&forged, 1, &[blob], String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Invalid);
    assert_eq!(result.worst_disposition(), ListDisposition::Invalid);
}

#[test]
fn oversized_or_unparsable_collection_manifest_is_invalid() {
    let clock = FixedClock { now_ripple: 60_000 };
    let good = publisher(164, 165);
    let list = list_with_publishers("oversized-global", clock, &[&good]);
    let blob = signed_blob(
        &good,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&good.signing, &good.signing_secret),
    );

    let oversized = "A".repeat(app::MAX_MANIFEST_BASE64_BYTES + 1);
    assert_eq!(
        list.apply_lists(
            &oversized,
            1,
            std::slice::from_ref(&blob),
            String::new(),
            None
        )
        .best_disposition(),
        ListDisposition::Invalid
    );
    assert_eq!(
        list.apply_lists(
            &base64_encode(b"not a manifest"),
            1,
            std::slice::from_ref(&blob),
            String::new(),
            None
        )
        .best_disposition(),
        ListDisposition::Invalid
    );
    // The well-formed manifest is accepted.
    assert_eq!(
        list.apply_lists(&good.manifest, 1, &[blob], String::new(), None)
            .best_disposition(),
        ListDisposition::Accepted
    );
}

#[test]
fn collection_manifest_from_an_unconfigured_publisher_is_untrusted() {
    let clock = FixedClock { now_ripple: 60_000 };
    let configured = publisher(166, 167);
    let stranger = publisher(168, 169);
    let list = list_with_publishers("unconfigured-global", clock, &[&configured]);
    let blob = signed_blob(
        &stranger,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&stranger.signing, &stranger.signing_secret),
    );
    let result = list.apply_lists(&stranger.manifest, 2, &[blob], String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Untrusted);
    assert_eq!(result.publisher_key, None);
}

// a41c0679f2: a blob manifest must name the collection manifest's master key,
// even when the blob's own publisher is configured.
#[test]
fn blob_manifest_with_a_different_master_key_is_invalid() {
    let clock = FixedClock { now_ripple: 60_000 };
    let first = publisher(170, 171);
    let second = publisher(172, 173);
    let list = list_with_publishers("mismatched-blob-master", clock, &[&first, &second]);

    let mut blob = signed_blob(
        &second,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&second.signing, &second.signing_secret),
    );
    blob.manifest = Some(second.manifest.clone());
    let result = list.apply_lists(&first.manifest, 2, &[blob.clone()], String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Invalid);
    assert!(list.get_available(&second.master.to_hex(), None).is_none());

    // The same blob under its own publisher's collection manifest applies.
    let result = list.apply_lists(&second.manifest, 2, &[blob], String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Accepted);
}

// rippled 3.5.0 2628ee6a76: once a publisher's master key is revoked, a list
// signed directly by that master key under a stale manifest stays untrusted.
#[test]
fn a_revoked_publisher_stays_untrusted() {
    let clock = FixedClock { now_ripple: 60_000 };
    let revoked = publisher(174, 175);
    let list = list_with_publishers("revoked-publisher", clock, &[&revoked]);
    let (revocation, _) = revocation_blob(&revoked.master_secret, KeyType::Ed25519);

    let blob = signed_blob(
        &revoked,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&revoked.signing, &revoked.signing_secret),
    );
    let result = list.apply_lists(&revocation, 1, &[blob], String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Untrusted);
    assert!(!list.trusted_publisher(revoked.master));
    // Still a configured publisher, so its revocation is persisted.
    assert!(list.is_configured_publisher(revoked.master));

    // A blob signed with the revoked master key itself, carried under the
    // older manifest.
    let blob = signed_blob(
        &revoked,
        2,
        u64::from(clock.now_ripple) + 3600,
        (&revoked.master, &revoked.master_secret),
    );
    let result = list.apply_lists(&revoked.manifest, 1, &[blob], String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Untrusted);
    assert!(list.get_available(&revoked.master.to_hex(), None).is_none());
}

// rippled 3.5.0 2628ee6a76: an accepted publisher revocation is saved for
// every configured publisher (isConfiguredPublisher, not trustedPublisher),
// so lists from that publisher stay rejected after a restart.
#[test]
fn a_publisher_revocation_survives_a_restart() {
    let clock = FixedClock { now_ripple: 60_000 };
    let revoked = publisher(176, 177);
    let dir = tempfile::TempDir::new().expect("wallet tempdir");
    let wallet = quaxar_core::DatabaseCon::new_at_path(
        dir.path(),
        quaxar_core::WALLET_DB_NAME,
        &[],
        quaxar_core::WALLET_DB_INIT,
    )
    .expect("wallet database");

    let publisher_manifests = Arc::new(ManifestCache::new());
    let list = ValidatorList::new_with_shared_caches(
        Arc::new(ManifestCache::new()),
        Arc::clone(&publisher_manifests),
        clock,
        temp_data_path("revocation-restart-1"),
        None,
    );
    assert!(list.load(None, &[], &[revoked.master.to_hex()], None));
    let (revocation, _) = revocation_blob(&revoked.master_secret, KeyType::Ed25519);
    let blob = signed_blob(
        &revoked,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&revoked.signing, &revoked.signing_secret),
    );
    assert_eq!(
        list.apply_lists(&revocation, 1, &[blob], String::new(), None)
            .best_disposition(),
        ListDisposition::Untrusted
    );
    publisher_manifests
        .save_to_wallet(&wallet, "PublisherManifests", |key| {
            list.is_configured_publisher(*key)
        })
        .expect("save publisher manifests");

    // Restart: restore the publisher manifests, then load the configuration.
    let restored = Arc::new(ManifestCache::new());
    restored
        .load_from_wallet(&wallet, "PublisherManifests")
        .expect("load publisher manifests");
    assert!(restored.revoked(&revoked.master));
    let list = ValidatorList::new_with_shared_caches(
        Arc::new(ManifestCache::new()),
        restored,
        clock,
        temp_data_path("revocation-restart-2"),
        None,
    );
    assert!(list.load(None, &[], &[revoked.master.to_hex()], None));
    assert!(!list.trusted_publisher(revoked.master));
    let blob = signed_blob(
        &revoked,
        2,
        u64::from(clock.now_ripple) + 3600,
        (&revoked.signing, &revoked.signing_secret),
    );
    assert_eq!(
        list.apply_lists(&revoked.manifest, 1, &[blob], String::new(), None)
            .best_disposition(),
        ListDisposition::Untrusted
    );
}

// rippled 3.5.0 fbbad31e7e: a pending list that update_trusted rotates in to
// current is reported so the caller broadcasts it after the ValidatorList
// lock is released.
#[test]
fn update_trusted_reports_rotated_pending_lists_for_broadcast() {
    let clock = FixedClock { now_ripple: 70_000 };
    let pending_publisher = publisher(178, 179);
    let list = list_with_publishers("rotation-broadcast", clock, &[&pending_publisher]);
    let validator_secret = SecretKey::from_bytes([0x79; 32]);
    let validator_signing = SecretKey::from_bytes([0x7A; 32]);
    let (validator_manifest, validator_master, _) = manifest_blob(
        &validator_secret,
        KeyType::Ed25519,
        &validator_signing,
        KeyType::Secp256k1,
        1,
    );
    let effective = u64::from(clock.now_ripple) + 600;
    let blob = base64_encode(
        serde_json::json!({
            "sequence": 3,
            "effective": effective,
            "expiration": effective + 3600,
            "validators": [{
                "validation_public_key": validator_master.to_hex(),
                "manifest": validator_manifest,
            }],
        })
        .to_string()
        .as_bytes(),
    );
    let signature = sign_list(
        &blob,
        &pending_publisher.signing,
        &pending_publisher.signing_secret,
    );
    let blobs = vec![ValidatorBlobInfo {
        blob,
        signature,
        manifest: None,
    }];
    let hash = validator_list_collection_hash(&pending_publisher.manifest, 2, &blobs);
    assert_eq!(
        list.apply_lists(
            &pending_publisher.manifest,
            2,
            &blobs,
            String::new(),
            Some(hash)
        )
        .best_disposition(),
        ListDisposition::Pending
    );

    // Before the effective time nothing rotates.
    assert!(
        list.update_trusted(&HashSet::new(), clock.now_ripple)
            .rotated
            .is_empty()
    );

    let changes = list.update_trusted(&HashSet::new(), effective as u32);
    assert_eq!(
        changes.rotated,
        vec![app::RotatedPublisherList {
            publisher_key: pending_publisher.master,
            sequence: 3,
            hash: Some(hash),
        }]
    );
    assert!(list.listed(validator_master));
}

// ---------------------------------------------------------------------------
// Validator-list wire format. rippled 3.5.0 puts the site's text on the wire:
// `manifest` and `blob` are base64 strings and `signature` is the hex string
// (ValidatorList.cpp buildValidatorListMessage; applyLists base64-decodes the
// manifest and blob and hex-decodes the signature it is handed by PeerImp).
// ---------------------------------------------------------------------------

/// A TMValidatorListCollection built the way rippled builds one: the text
/// fields copied in as bytes.
fn rippled_collection(
    manifest: &str,
    blobs: &[ValidatorBlobInfo],
) -> overlay::TmValidatorListCollection {
    overlay::TmValidatorListCollection {
        version: 2,
        manifest: manifest.as_bytes().to_vec(),
        blobs: blobs
            .iter()
            .map(|blob| overlay::message::wire::ValidatorBlobInfo {
                manifest: blob.manifest.as_ref().map(|m| m.as_bytes().to_vec()),
                blob: blob.blob.as_bytes().to_vec(),
                signature: blob.signature.as_bytes().to_vec(),
            })
            .collect(),
    }
}

fn ready(
    intake: app::validator::list_relay::PeerListIntake,
) -> (String, u32, Vec<ValidatorBlobInfo>) {
    match intake {
        app::validator::list_relay::PeerListIntake::Ready {
            manifest,
            version,
            blobs,
        } => (manifest, version, blobs),
        other => panic!("expected a ready list, got {other:?}"),
    }
}

#[test]
fn a_collection_built_as_rippled_builds_it_is_accepted() {
    let clock = FixedClock { now_ripple: 80_000 };
    let site = publisher(181, 182);
    let list = list_with_publishers("wire-rippled-collection", clock, &[&site]);
    let blob = signed_blob(
        &site,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&site.signing, &site.signing_secret),
    );
    let message = rippled_collection(&site.manifest, std::slice::from_ref(&blob));

    let (manifest, version, blobs) = ready(app::validator::list_relay::intake_collection(&message));
    assert_eq!(manifest, site.manifest);
    assert_eq!(blobs, vec![blob]);
    let result = list.apply_lists(&manifest, version, &blobs, String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Accepted);
    assert_eq!(result.worst_disposition(), ListDisposition::Accepted);
    assert_eq!(result.publisher_key, Some(site.master));
}

#[test]
fn a_v1_list_built_as_rippled_built_it_is_accepted() {
    let clock = FixedClock { now_ripple: 80_000 };
    let site = publisher(183, 184);
    let list = list_with_publishers("wire-rippled-v1", clock, &[&site]);
    let blob = signed_blob(
        &site,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&site.signing, &site.signing_secret),
    );
    let message = overlay::TmValidatorList {
        manifest: site.manifest.as_bytes().to_vec(),
        blob: blob.blob.as_bytes().to_vec(),
        signature: blob.signature.as_bytes().to_vec(),
        version: 1,
    };
    let (manifest, version, blobs) = ready(app::validator::list_relay::intake_v1(&message));
    assert_eq!(
        list.apply_lists(&manifest, version, &blobs, String::new(), None)
            .best_disposition(),
        ListDisposition::Accepted
    );
}

/// A parser that follows rippled's rules for the fields of a received
/// collection: the bytes are a std::string, the manifest is
/// `deserializeManifest(base64Decode(manifest))`, the signature is
/// `strUnHex(signature)` and the blob is `base64Decode(blob)` holding the
/// list JSON. Returns the strings it would pass to applyLists.
fn parse_as_rippled(
    message: &overlay::TmValidatorListCollection,
) -> (String, Vec<ValidatorBlobInfo>) {
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).expect("rippled text field");
    let manifest = text(&message.manifest);
    let parsed = deserialize_manifest(&basics::base64::base64_decode(&manifest))
        .expect("manifest is base64 of a serialized manifest");
    assert!(parsed.verify());
    let blobs = message
        .blobs
        .iter()
        .map(|blob| {
            let signature = text(&blob.signature);
            basics::string_utilities::str_unhex(&signature).expect("signature is hex");
            let body = text(&blob.blob);
            let json: serde_json::Value =
                serde_json::from_slice(&basics::base64::base64_decode(&body))
                    .expect("blob is base64 of the list JSON");
            assert!(json.get("sequence").is_some());
            ValidatorBlobInfo {
                blob: body,
                signature,
                manifest: blob.manifest.as_deref().map(text),
            }
        })
        .collect();
    (manifest, blobs)
}

// What quaxar sends must parse under rippled's rules and be accepted by a
// node that has not seen the list. The v1 and v2 messages both round-trip.
#[test]
fn what_quaxar_sends_round_trips_through_rippled_rules() {
    let clock = FixedClock { now_ripple: 80_000 };
    let site = publisher(185, 186);
    let sender = list_with_publishers("wire-sender", clock, &[&site]);
    let receiver = list_with_publishers("wire-receiver", clock, &[&site]);
    let receiver_v1 = list_with_publishers("wire-receiver-v1", clock, &[&site]);
    let current = signed_blob(
        &site,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&site.signing, &site.signing_secret),
    );
    assert_eq!(
        sender
            .apply_lists(&site.manifest, 2, &[current], String::new(), None)
            .best_disposition(),
        ListDisposition::Accepted
    );
    let collection = sender
        .collection_for_broadcast(site.master)
        .expect("available list");

    let messages = app::validator::list_relay::build_v2_messages(
        &collection,
        0,
        overlay::MAXIMUM_MESSAGE_SIZE,
    );
    assert_eq!(messages.len(), 1);
    // Through the encoded frame, as a peer receives it.
    let frame = messages[0].message.get_buffer(overlay::Compressed::Off);
    let decoded = overlay::decode_protocol_message(frame, false)
        .expect("decodes")
        .message
        .expect("whole frame");
    let overlay::ProtocolPayload::ValidatorListCollection(decoded) = decoded.payload else {
        panic!("expected a collection");
    };
    let (manifest, blobs) = parse_as_rippled(&decoded);
    assert_eq!(
        receiver
            .apply_lists(&manifest, decoded.version, &blobs, String::new(), None)
            .best_disposition(),
        ListDisposition::Accepted
    );

    let v1 = app::validator::list_relay::build_v1_message(&collection).expect("v1");
    let overlay::ProtocolPayload::ValidatorList(v1) = &v1.message.protocol().payload else {
        panic!("expected a v1 list");
    };
    let as_collection = overlay::TmValidatorListCollection {
        version: v1.version,
        manifest: v1.manifest.clone(),
        blobs: vec![overlay::message::wire::ValidatorBlobInfo {
            manifest: None,
            blob: v1.blob.clone(),
            signature: v1.signature.clone(),
        }],
    };
    let (manifest, blobs) = parse_as_rippled(&as_collection);
    assert_eq!(
        receiver_v1
            .apply_lists(&manifest, 1, &blobs, String::new(), None)
            .best_disposition(),
        ListDisposition::Accepted
    );
}

// The fields quaxar sent before this fix (base64-decoded manifest and blob,
// hex-decoded signature) are Invalid under rippled's rules, which is what
// made rippled charge kFeeInvalidSignature "invalid list disposition".
#[test]
fn decoded_fields_are_invalid_under_rippled_rules() {
    let clock = FixedClock { now_ripple: 80_000 };
    let site = publisher(187, 188);
    let list = list_with_publishers("wire-decoded", clock, &[&site]);
    let blob = signed_blob(
        &site,
        1,
        u64::from(clock.now_ripple) + 3600,
        (&site.signing, &site.signing_secret),
    );
    let message = overlay::TmValidatorListCollection {
        version: 2,
        manifest: basics::base64::base64_decode(&site.manifest),
        blobs: vec![overlay::message::wire::ValidatorBlobInfo {
            manifest: None,
            blob: basics::base64::base64_decode(&blob.blob),
            signature: basics::string_utilities::str_unhex(&blob.signature).expect("hex"),
        }],
    };
    let (manifest, version, blobs) = ready(app::validator::list_relay::intake_collection(&message));
    let result = list.apply_lists(&manifest, version, &blobs, String::new(), None);
    assert_eq!(result.best_disposition(), ListDisposition::Invalid);
    assert_eq!(
        app::validator::list_relay::disposition_charge(result.worst_disposition())
            .map(|(_, reason)| reason),
        Some("invalid list disposition")
    );
}
