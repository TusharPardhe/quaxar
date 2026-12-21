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
/// inner signature object, before the required-signer match.
#[test]
fn batch_signer_keys_are_checked_before_membership() {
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
    // rippled #8743 (d91e7475bc) removed the separate ordering checks; on
    // develop the key check now runs before the membership check rejects the
    // outer account.
    assert_eq!(
        run(vec![Signer("outer", weak.clone())], &cleanup()),
        Ter::TEM_BAD_SIGNATURE
    );
    assert_eq!(
        run(vec![Signer("outer", good.clone())], &cleanup()),
        Ter::TEM_BAD_SIGNER
    );
    // The key check is reported before the required-signer match.
    assert_eq!(
        run(vec![Signer("carol", weak)], &cleanup()),
        Ter::TEM_BAD_SIGNATURE
    );
}

const CB1: [u8; 39] = [
    0xA0, 0x25, 0x80, 0x20, 0xE3, 0xB0, 0xC4, 0x42, 0x98, 0xFC, 0x1C, 0x14, 0x9A, 0xFB, 0xF4, 0xC8,
    0x99, 0x6F, 0xB9, 0x24, 0x27, 0xAE, 0x41, 0xE4, 0x64, 0x9B, 0x93, 0x4C, 0xA4, 0x95, 0x99, 0x1B,
    0x78, 0x52, 0xB8, 0x55, 0x81, 0x01, 0x00,
];
const FB1: [u8; 4] = [0xA0, 0x02, 0x80, 0x00];
const FB2: [u8; 7] = [0xA0, 0x05, 0x80, 0x03, 0x61, 0x61, 0x61];

/// rippled 89ebe442cf Escrow_test: a fulfillment that does not deserialize
/// is temMALFORMED in EscrowFinish::preflightSigValidated under
/// fixCleanup3_5_0; before it, it reaches doApply (tecCRYPTOCONDITION_ERROR).
#[test]
fn escrow_finish_malformed_fulfillment_is_malformed_with_cleanup() {
    use tx::validate_escrow_finish_condition_after_signature as check;
    let finish = |condition: &[u8], fulfillment: &[u8]| {
        let condition = condition.to_vec();
        let fulfillment = fulfillment.to_vec();
        ordinary_tx(TxType::ESCROW_FINISH, move |tx| {
            tx.set_account_id(sf("sfOwner"), AccountID::from_array([0xB7; 20]));
            tx.set_field_u32(sf("sfOfferSequence"), 1);
            tx.set_field_vl(sf("sfCondition"), &condition);
            tx.set_field_vl(sf("sfFulfillment"), &fulfillment);
        })
    };
    // The oversized fulfillment from the rippled test: a consistent header
    // whose payload is one byte over kMaxSerializedFulfillment.
    let payload = 257usize;
    let mut oversized = vec![0xA0, 0x82, (payload >> 8) as u8, (payload & 0xFF) as u8];
    oversized.resize(oversized.len() + payload, 0x80);
    let malformed: [Vec<u8>; 6] = [
        CB1.to_vec(),
        FB1[..3].to_vec(),
        FB1[1..].to_vec(),
        Vec::new(),
        oversized,
        vec![0xA0; 2000],
    ];
    for fulfillment in &malformed {
        let tx = finish(&CB1, fulfillment);
        assert_eq!(
            check(&tx, &cleanup()),
            Ter::TEM_MALFORMED,
            "{fulfillment:02X?}"
        );
        assert_eq!(check(&tx, &Rules::default()), Ter::TES_SUCCESS);
    }
    // A well-formed fulfillment that does not match is left to doApply,
    // and the matching one passes.
    assert_eq!(check(&finish(&CB1, &FB2), &cleanup()), Ter::TES_SUCCESS);
    assert_eq!(check(&finish(&CB1, &FB1), &cleanup()), Ter::TES_SUCCESS);
    // A malformed condition is still temMALFORMED first.
    assert_eq!(
        check(&finish(&CB1[1..], &FB1), &cleanup()),
        Ter::TEM_MALFORMED
    );
}

/// rippled cea79d0174 LoanValidation_test
/// testOverpaymentChargesConsumeOverpayment: with tfLoanOverpayment,
/// OverpaymentInterestRate + OverpaymentFee >= 100% is temINVALID under
/// fixCleanup3_5_0.
#[test]
fn loan_set_rejects_overpayment_charges_of_100_percent_or_more() {
    let base = [
        protocol::feature_id("LendingProtocol"),
        protocol::feature_id("SingleAssetVault"),
        protocol::feature_id("MPTokensV1"),
    ];
    let with_fix = Rules::new(base.iter().copied().chain([fix_cleanup_3_5_0()]));
    let without_fix = Rules::new(base);
    let loan_set = |flags: u32, interest: u32, fee: u32| {
        ordinary_tx(TxType::LOAN_SET, move |tx| {
            tx.set_field_u32(sf("sfFlags"), flags);
            tx.set_field_h256(
                sf("sfLoanBrokerID"),
                basics::base_uint::Uint256::from_array([0x42; 32]),
            );
            tx.set_field_number(
                sf("sfPrincipalRequested"),
                protocol::STNumber::from(basics::number::NumberParts::from_i64(100_000_000)),
            );
            tx.set_field_u32(sf("sfOverpaymentInterestRate"), interest);
            tx.set_field_u32(sf("sfOverpaymentFee"), fee);
            let mut signature = STObject::new(sf("sfCounterpartySignature"));
            signature.set_field_vl(sf("sfSigningPubKey"), &good_ed25519());
            signature.set_field_vl(sf("sfTxnSignature"), &[1; 64]);
            tx.set_field_object(sf("sfCounterpartySignature"), signature);
        })
    };
    let overpayment = protocol::LOAN_OVERPAYMENT_FLAG;
    for (interest, fee) in [
        (50_000, 50_000),
        (0, 100_000),
        (100_000, 0),
        (100_000, 100_000),
    ] {
        let tx = loan_set(overpayment, interest, fee);
        assert_eq!(
            validate_sttx_transaction_preflight_with_rules(&tx, &with_fix),
            Ter::TEM_INVALID,
            "{interest} + {fee}"
        );
        assert_eq!(
            validate_sttx_transaction_preflight_with_rules(&tx, &without_fix),
            Ter::TES_SUCCESS
        );
    }
    // Just below 100%, and without tfLoanOverpayment the rates are unused.
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(
            &loan_set(overpayment, 50_000, 49_999),
            &with_fix
        ),
        Ter::TES_SUCCESS
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&loan_set(0, 100_000, 100_000), &with_fix),
        Ter::TES_SUCCESS
    );
}

/// rippled b397cccaf2 PermissionedDEX_test: a zero BookDirectory is
/// temINVALID under fixCleanup3_5_0.
#[test]
fn ledger_state_fix_zero_book_directory_is_invalid_with_cleanup() {
    let fix = |book: basics::base_uint::Uint256| {
        ordinary_tx(TxType::LEDGER_STATE_FIX, move |tx| {
            tx.set_field_u16(sf("sfLedgerFixType"), 2);
            tx.set_field_h256(sf("sfBookDirectory"), book);
        })
    };
    let base = [
        protocol::feature_id("fixNFTokenPageLinks"),
        protocol::fix_cleanup_3_2_0(),
    ];
    let with_fix = Rules::new(base.iter().copied().chain([fix_cleanup_3_5_0()]));
    let without_fix = Rules::new(base);
    let zero = basics::base_uint::Uint256::zero();
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&fix(zero), &with_fix),
        Ter::TEM_INVALID
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(&fix(zero), &without_fix),
        Ter::TES_SUCCESS
    );
    assert_eq!(
        validate_sttx_transaction_preflight_with_rules(
            &fix(basics::base_uint::Uint256::from_u64(1)),
            &with_fix
        ),
        Ter::TES_SUCCESS
    );
}
