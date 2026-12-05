//! rippled 3.5.0 signing-key and payment-channel key checks:
//! ae2c8c62c4 (weak Ed25519 keys), c2b95e777c (empty SigningPubKey in an
//! inner multi-signature) and 1ab0d42203 (PublicKey without Signature).
//! Each check runs with and without fixCleanup3_5_0.

use protocol::{
    AccountID, KeyType, Rules, STAmount, STArray, STObject, STTx, SecretKey, Ter, TxType,
    XRPAmount, derive_public_key, fix_cleanup_3_5_0, get_field_by_symbol,
};
use tx::{
    BatchInnerTransaction, BatchSignatureFacts, BatchSignerEntry, preflight_check_signing_keys,
    validate_batch_preflight_sig_validated_with_signing_keys,
    validate_sttx_transaction_preflight_with_rules,
};

fn sf(name: &str) -> &'static protocol::SField {
    get_field_by_symbol(name)
}

/// The small-order point (0, 1): a 33-byte key with a valid Ed25519 prefix.
fn weak_ed25519() -> Vec<u8> {
    protocol::ED25519_SMALL_ORDER_POINTS[0].to_vec()
}

/// y = p: not fully reduced.
fn non_canonical_ed25519() -> Vec<u8> {
    let mut key = vec![0xFF; 33];
    key[0] = 0xED;
    key[1] = 0xED;
    key[32] = 0x7F;
    key
}

fn good_ed25519() -> Vec<u8> {
    derive_public_key(KeyType::Ed25519, &SecretKey::from_bytes([9; 32]))
        .expect("ed25519 key")
        .as_bytes()
        .to_vec()
}

fn cleanup() -> Rules {
    Rules::new([fix_cleanup_3_5_0()])
}

fn ordinary_tx(txn_type: TxType, init: impl FnOnce(&mut STObject)) -> STTx {
    STTx::new(txn_type, |tx| {
        tx.set_account_id(sf("sfAccount"), AccountID::from_array([0xA5; 20]));
        tx.set_field_amount(
            sf("sfFee"),
            STAmount::from_xrp_amount(XRPAmount::from_drops(10)),
        );
        tx.set_field_u32(sf("sfSequence"), 1);
        init(tx);
    })
}

fn signers(keys: &[Vec<u8>]) -> STArray {
    let mut array = STArray::new(sf("sfSigners"));
    for (index, key) in keys.iter().enumerate() {
        let mut signer = STObject::new(sf("sfSigner"));
        signer.set_account_id(
            sf("sfAccount"),
            AccountID::from_array([0x10 + index as u8; 20]),
        );
        signer.set_field_vl(sf("sfSigningPubKey"), key);
        signer.set_field_vl(sf("sfTxnSignature"), &[1; 64]);
        array.push_back(signer);
    }
    array
}

#[test]
fn weak_signing_pub_key_is_bad_signature_only_with_cleanup() {
    for key in [weak_ed25519(), non_canonical_ed25519()] {
        let tx = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
            tx.set_field_vl(sf("sfSigningPubKey"), &key);
        });
        assert_eq!(
            validate_sttx_transaction_preflight_with_rules(&tx, &cleanup()),
            Ter::TEM_BAD_SIGNATURE
        );
        assert_eq!(
            validate_sttx_transaction_preflight_with_rules(&tx, &Rules::default()),
            Ter::TES_SUCCESS
        );
    }
    let good = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
        tx.set_field_vl(sf("sfSigningPubKey"), &good_ed25519());
    });
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&good, &cleanup()),
        Ter::TES_SUCCESS
    );
}

#[test]
fn signers_keys_are_validated_unknown_type_ungated_weak_gated() {
    // An unknown key type in Signers[] is temBAD_SIGNATURE with or without
    // the amendment (rippled ae2c8c62c4 does not gate it).
    let unknown = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
        tx.set_field_vl(sf("sfSigningPubKey"), &[]);
        tx.set_field_array(sf("sfSigners"), signers(&[good_ed25519(), vec![0x04; 33]]));
    });
    for rules in [Rules::default(), cleanup()] {
        assert_eq!(
            validate_sttx_transaction_preflight_with_rules(&unknown, &rules),
            Ter::TEM_BAD_SIGNATURE
        );
    }

    let weak = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
        tx.set_field_vl(sf("sfSigningPubKey"), &[]);
        tx.set_field_array(sf("sfSigners"), signers(&[good_ed25519(), weak_ed25519()]));
    });
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&weak, &cleanup()),
        Ter::TEM_BAD_SIGNATURE
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&weak, &Rules::default()),
        Ter::TES_SUCCESS
    );
}

#[test]
fn inner_signature_object_rules_match_rippled() {
    let mut multisigned = STObject::new(sf("sfSponsorSignature"));
    multisigned.set_field_vl(sf("sfSigningPubKey"), &[]);
    multisigned.set_field_array(sf("sfSigners"), signers(&[good_ed25519()]));

    // c2b95e777c: an inner multi-signature with a present but empty
    // SigningPubKey is temBAD_SIGNATURE under fixCleanup3_5_0.
    assert_eq!(
        preflight_check_signing_keys(&multisigned, &cleanup(), true),
        Ter::TEM_BAD_SIGNATURE
    );
    assert_eq!(
        preflight_check_signing_keys(&multisigned, &Rules::default(), true),
        Ter::TES_SUCCESS
    );
    // Only for inner signature objects.
    assert_eq!(
        preflight_check_signing_keys(&multisigned, &cleanup(), false),
        Ter::TES_SUCCESS
    );
    // The field absent is fine.
    let mut absent = STObject::new(sf("sfSponsorSignature"));
    absent.set_field_array(sf("sfSigners"), signers(&[good_ed25519()]));
    assert_eq!(
        preflight_check_signing_keys(&absent, &cleanup(), true),
        Ter::TES_SUCCESS
    );
    // Single-signed inner objects with a weak key.
    let mut weak = STObject::new(sf("sfSponsorSignature"));
    weak.set_field_vl(sf("sfSigningPubKey"), &weak_ed25519());
    assert_eq!(
        preflight_check_signing_keys(&weak, &cleanup(), true),
        Ter::TEM_BAD_SIGNATURE
    );
    assert_eq!(
        preflight_check_signing_keys(&weak, &Rules::default(), true),
        Ter::TES_SUCCESS
    );
}

#[test]
fn sponsor_signature_keys_are_checked_in_preflight1() {
    let rules = Rules::new([protocol::feature_id("Sponsor"), fix_cleanup_3_5_0()]);
    let pre = Rules::new([protocol::feature_id("Sponsor")]);
    let sponsored = |signature: STObject| {
        ordinary_tx(TxType::ACCOUNT_SET, move |tx| {
            tx.set_account_id(sf("sfSponsor"), AccountID::from_array([0xB1; 20]));
            tx.set_field_u32(sf("sfSponsorFlags"), ledger::SPF_SPONSOR_FEE);
            tx.set_field_object(sf("sfSponsorSignature"), signature);
        })
    };

    let mut unknown = STObject::new(sf("sfSponsorSignature"));
    unknown.set_field_vl(sf("sfSigningPubKey"), &[0x04; 33]);
    unknown.set_field_vl(sf("sfTxnSignature"), &[1; 64]);
    for rules in [&pre, &rules] {
        assert_eq!(
            validate_sttx_transaction_preflight_with_rules(&sponsored(unknown.clone()), rules),
            Ter::TEM_BAD_SIGNATURE,
            "an unknown sponsor key type is rejected without the amendment too"
        );
    }

    let mut empty_multisig = STObject::new(sf("sfSponsorSignature"));
    empty_multisig.set_field_vl(sf("sfSigningPubKey"), &[]);
    empty_multisig.set_field_array(sf("sfSigners"), signers(&[good_ed25519()]));
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&sponsored(empty_multisig.clone()), &rules),
        Ter::TEM_BAD_SIGNATURE
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&sponsored(empty_multisig), &pre),
        Ter::TES_SUCCESS
    );
}

#[test]
fn account_set_weak_message_key_is_malformed_with_cleanup() {
    let tx = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
        tx.set_field_vl(sf("sfMessageKey"), &weak_ed25519());
    });
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx, &cleanup()),
        Ter::TEM_MALFORMED
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx, &Rules::default()),
        Ter::TES_SUCCESS
    );
    // An unknown key type stays telBAD_PUBLIC_KEY, and an empty key clears.
    let unknown = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
        tx.set_field_vl(sf("sfMessageKey"), &[0x04; 33]);
    });
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&unknown, &cleanup()),
        Ter::TEL_BAD_PUBLIC_KEY
    );
    let empty = ordinary_tx(TxType::ACCOUNT_SET, |tx| {
        tx.set_field_vl(sf("sfMessageKey"), &[]);
    });
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&empty, &cleanup()),
        Ter::TES_SUCCESS
    );
}

#[test]
fn paychan_create_weak_public_key_is_malformed_with_cleanup() {
    let tx = |key: Vec<u8>| {
        ordinary_tx(TxType::PAYCHAN_CREATE, move |tx| {
            tx.set_account_id(sf("sfDestination"), AccountID::from_array([0xB7; 20]));
            tx.set_field_amount(
                sf("sfAmount"),
                STAmount::from_xrp_amount(XRPAmount::from_drops(1_000)),
            );
            tx.set_field_u32(sf("sfSettleDelay"), 60);
            tx.set_field_vl(sf("sfPublicKey"), &key);
        })
    };
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx(weak_ed25519()), &cleanup()),
        Ter::TEM_MALFORMED
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx(weak_ed25519()), &Rules::default()),
        Ter::TES_SUCCESS
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx(good_ed25519()), &cleanup()),
        Ter::TES_SUCCESS
    );
}

fn paychan_claim(public_key: Option<Vec<u8>>, signature: Option<Vec<u8>>) -> STTx {
    ordinary_tx(TxType::PAYCHAN_CLAIM, move |tx| {
        tx.set_field_h256(
            sf("sfChannel"),
            basics::base_uint::Uint256::from_array([0xCE; 32]),
        );
        tx.set_field_amount(
            sf("sfBalance"),
            STAmount::from_xrp_amount(XRPAmount::from_drops(500)),
        );
        if let Some(key) = public_key {
            tx.set_field_vl(sf("sfPublicKey"), &key);
        }
        if let Some(signature) = signature {
            tx.set_field_vl(sf("sfSignature"), &signature);
        }
    })
}

/// rippled 1ab0d42203: a PayChanClaim with a PublicKey but no Signature is
/// temMALFORMED under fixCleanup3_5_0.
#[test]
fn paychan_claim_public_key_without_signature_is_malformed_with_cleanup() {
    let tx = paychan_claim(Some(good_ed25519()), None);
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx, &cleanup()),
        Ter::TEM_MALFORMED
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx, &Rules::default()),
        Ter::TES_SUCCESS
    );
    // Earlier checks keep precedence: tfClose | tfRenew is still temMALFORMED,
    // and a bad Balance is temBAD_AMOUNT.
    let bad_balance = ordinary_tx(TxType::PAYCHAN_CLAIM, |tx| {
        tx.set_field_h256(
            sf("sfChannel"),
            basics::base_uint::Uint256::from_array([0xCE; 32]),
        );
        tx.set_field_amount(
            sf("sfBalance"),
            STAmount::from_xrp_amount(XRPAmount::from_drops(0)),
        );
        tx.set_field_vl(sf("sfPublicKey"), &good_ed25519());
    });
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&bad_balance, &cleanup()),
        Ter::TEM_BAD_AMOUNT
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&paychan_claim(None, None), &cleanup()),
        Ter::TES_SUCCESS
    );
}

#[test]
fn paychan_claim_weak_public_key_is_malformed_before_signature_check() {
    let tx = paychan_claim(Some(weak_ed25519()), Some(vec![1; 64]));
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx, &cleanup()),
        Ter::TEM_MALFORMED
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&tx, &Rules::default()),
        Ter::TEM_BAD_SIGNATURE,
        "without the amendment the bogus signature is what fails"
    );
}

#[derive(Clone)]
struct Inner(&'static str);

impl BatchInnerTransaction for Inner {
    type TxId = &'static str;
    type Account = &'static str;
    fn transaction_id(&self) -> Self::TxId {
        "unused"
    }
    fn txn_type(&self) -> TxType {
        TxType::PAYMENT
    }
    fn flags(&self) -> u32 {
        0
    }
    fn signature_facts(&self) -> BatchSignatureFacts {
        BatchSignatureFacts::default()
    }
    fn counterparty_signature_facts(&self) -> Option<BatchSignatureFacts> {
        None
    }
    fn fee_is_native_zero(&self) -> bool {
        true
    }
    fn account(&self) -> Self::Account {
        self.0
    }
    fn counterparty(&self) -> Option<Self::Account> {
        None
    }
    fn sequence(&self) -> u32 {
        0
    }
    fn ticket_sequence(&self) -> Option<u32> {
        None
    }
}

#[derive(Clone)]
struct Signer(&'static str, STObject);

impl BatchSignerEntry for Signer {
    type Account = &'static str;
    fn account(&self) -> Self::Account {
        self.0
    }
}

/// rippled ae2c8c62c4 / c2b95e777c: each BatchSigner's keys are checked as an
/// inner signature object, after the ordering checks and before the
/// required-signer match.
#[test]
fn batch_signer_keys_are_checked_after_ordering() {
    let mut weak = STObject::new(sf("sfBatchSigner"));
    weak.set_field_vl(sf("sfSigningPubKey"), &weak_ed25519());
    let mut good = STObject::new(sf("sfBatchSigner"));
    good.set_field_vl(sf("sfSigningPubKey"), &good_ed25519());
    let run = |signers: Vec<Signer>, rules: &Rules| {
        validate_batch_preflight_sig_validated_with_signing_keys(
            "outer",
            vec![Inner("outer"), Inner("bob")],
            Some(signers),
            |signer: &Signer| preflight_check_signing_keys(&signer.1, rules, true),
            || true,
        )
    };
    assert_eq!(
        run(vec![Signer("bob", weak.clone())], &cleanup()),
        Ter::TEM_BAD_SIGNATURE
    );
    assert_eq!(
        run(vec![Signer("bob", weak.clone())], &Rules::default()),
        Ter::TES_SUCCESS
    );
    assert_eq!(
        run(vec![Signer("bob", good.clone())], &cleanup()),
        Ter::TES_SUCCESS
    );
    // An ordering failure is reported before the key check.
    assert_eq!(
        run(vec![Signer("outer", weak.clone())], &cleanup()),
        Ter::TEM_BAD_SIGNER
    );
    // The key check is reported before the required-signer match.
    assert_eq!(
        run(vec![Signer("carol", weak)], &cleanup()),
        Ter::TEM_BAD_SIGNATURE
    );
}
