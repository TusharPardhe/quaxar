//! Current deterministic validation halves of
//! `xrpl/tx/transactors/system/the reference source`.
//!
//! This ports the deterministic validation rules around:
//!
//! - outer batch mode flag selection,
//! - raw inner-transaction count bounds,
//! - duplicate inner transaction rejection,
//! - disabled or nested inner transaction type rejection,
//! - required `tfInnerBatchTxn` handling,
//! - signature-field rejection for inner and optional counterparty signatures,
//! - zero native-fee enforcement,
//! - exact-one-of `Sequence` / `TicketSequence`,
//! - duplicate sequence/ticket rejection in the ordered batch modes,
//! - required signer-set construction for `preflightSigValidated(...)`,
//! - batch-signer uniqueness and outer-account rejection,
//! - required-signer coverage checks before `checkBatchSign(...)`,
//! - final invalid-signature mapping when the batch-signature
//!   check fails.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::panic::{AssertUnwindSafe, catch_unwind};

use basics::base_uint::Uint256;
use ledger::{is_fee_sponsored, is_reserve_sponsored};

use protocol::{
    AccountID, BATCH_FLAGS_MASK, BatchTransactionFlags, INNER_BATCH_TRANSACTION_FLAG, NotTec,
    Rules, STObject, STTx, Ter, TxFormats, TxType, get_field_by_symbol, is_tes_success,
};

pub const MAX_BATCH_TX_COUNT: usize = 8;
pub const MAX_BATCH_SIGNER_COUNT: usize = MAX_BATCH_TX_COUNT * 3;

pub const DISABLED_INNER_BATCH_TX_TYPES: [TxType; 15] = [
    TxType::VAULT_CREATE,
    TxType::VAULT_SET,
    TxType::VAULT_DELETE,
    TxType::VAULT_DEPOSIT,
    TxType::VAULT_WITHDRAW,
    TxType::VAULT_CLAWBACK,
    TxType::LOAN_BROKER_SET,
    TxType::LOAN_BROKER_DELETE,
    TxType::LOAN_BROKER_COVER_DEPOSIT,
    TxType::LOAN_BROKER_COVER_WITHDRAW,
    TxType::LOAN_BROKER_COVER_CLAWBACK,
    TxType::LOAN_SET,
    TxType::LOAN_DELETE,
    TxType::LOAN_MANAGE,
    TxType::LOAN_PAY,
];

/// Amendment gates consulted by the Batch structure checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchPreflightRules {
    /// LendingProtocolV1_2: SAV and Lending types may be Batch inners.
    pub lending_v1_2: bool,
    /// fixBatchV1_2: every inner must be wrapped in a RawTransaction object.
    pub fix_batch_v1_2: bool,
}

impl BatchPreflightRules {
    pub fn from_rules(rules: &Rules) -> Self {
        Self {
            lending_v1_2: rules.enabled(&protocol::feature_lending_protocol_v1_2()),
            fix_batch_v1_2: rules.enabled(&protocol::fix_batch_v1_2()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchSignatureFacts {
    pub has_txn_signature: bool,
    pub has_signers: bool,
    pub signing_pub_key_is_empty: bool,
}

pub trait BatchInnerTransaction {
    type TxId: Clone + Eq + Hash;
    type Account: Clone + Eq + Hash;

    fn transaction_id(&self) -> Self::TxId;
    fn txn_type(&self) -> TxType;
    fn flags(&self) -> u32;
    fn signature_facts(&self) -> BatchSignatureFacts;
    fn counterparty_signature_facts(&self) -> Option<BatchSignatureFacts>;
    fn fee_is_native_zero(&self) -> bool;
    fn account(&self) -> Self::Account;
    fn initiator(&self) -> Self::Account {
        self.account()
    }
    fn counterparty(&self) -> Option<Self::Account>;
    fn sponsor(&self) -> Option<Self::Account> {
        None
    }
    fn sponsor_signature_facts(&self) -> Option<BatchSignatureFacts> {
        None
    }
    fn fee_is_sponsored(&self) -> bool {
        false
    }
    fn sequence(&self) -> u32;
    fn ticket_sequence(&self) -> Option<u32>;
    /// Whether the inner was carried in a `RawTransaction` wrapper object.
    fn is_raw_transaction_wrapped(&self) -> bool {
        true
    }
}

pub trait BatchSignerEntry {
    type Account: Clone + Eq + Hash;

    fn account(&self) -> Self::Account;

    /// Whether the signer's `sfAccount` is the zero account.
    fn account_is_zero(&self) -> bool {
        false
    }
}

pub fn validate_batch_preflight_structure<InnerTx, InnerPreflight>(
    batch_flags: u32,
    inner_transactions: impl IntoIterator<Item = InnerTx>,
    mut preflight_inner_transaction: InnerPreflight,
    rules: BatchPreflightRules,
) -> NotTec
where
    InnerTx: BatchInnerTransaction,
    InnerPreflight: FnMut(&InnerTx) -> NotTec,
{
    let batch_mode = BatchTransactionFlags::from_bits(batch_flags);
    if batch_mode.bits().count_ones() != 1 {
        return Ter::TEM_INVALID_FLAG;
    }

    let inner_transactions: Vec<_> = inner_transactions.into_iter().collect();
    if inner_transactions.len() <= 1 {
        return Ter::TEM_ARRAY_EMPTY;
    }
    if inner_transactions.len() > MAX_BATCH_TX_COUNT {
        return Ter::TEM_ARRAY_TOO_LARGE;
    }

    let enforce_unique_seq_and_ticket = batch_mode.contains(BatchTransactionFlags::ALL_OR_NOTHING)
        || batch_mode.contains(BatchTransactionFlags::UNTIL_FAILURE);

    let mut unique_hashes = HashSet::new();
    let mut account_seq_ticket: HashMap<InnerTx::Account, HashSet<u32>> = HashMap::new();

    for inner_transaction in &inner_transactions {
        // rippled fixBatchV1_2: the txns array may contain only RawTransaction
        // objects. Checked first, before uniqueness.
        if rules.fix_batch_v1_2 && !inner_transaction.is_raw_transaction_wrapped() {
            return Ter::TEM_MALFORMED;
        }
        let tx_id = inner_transaction.transaction_id();
        if !unique_hashes.insert(tx_id) {
            return Ter::TEM_REDUNDANT;
        }

        let txn_type = inner_transaction.txn_type();
        if txn_type == TxType::BATCH {
            return Ter::TEM_INVALID;
        }
        // rippled #8244: before LendingProtocolV1_2, SAV and Lending types
        // cannot be Batch inners; after it, they pass through the normal
        // Batch checks.
        if !rules.lending_v1_2 && DISABLED_INNER_BATCH_TX_TYPES.contains(&txn_type) {
            return Ter::TEM_INVALID_INNER_BATCH;
        }

        if (inner_transaction.flags() & INNER_BATCH_TRANSACTION_FLAG) == 0 {
            return Ter::TEM_INVALID_FLAG;
        }

        if let Some(error) = validate_signature_facts(inner_transaction.signature_facts()) {
            return error;
        }
        if let Some(counterparty_signature) = inner_transaction.counterparty_signature_facts()
            && let Some(error) = validate_signature_facts(counterparty_signature)
        {
            return error;
        }

        if let Some(sponsor_signature) = inner_transaction.sponsor_signature_facts()
            && let Some(error) = validate_signature_facts(sponsor_signature)
        {
            return error;
        }

        if inner_transaction.sponsor().is_some() && inner_transaction.fee_is_sponsored() {
            return Ter::TEM_INVALID_FLAG;
        }

        if !inner_transaction.fee_is_native_zero() {
            return Ter::TEM_BAD_FEE;
        }

        if !is_tes_success(preflight_inner_transaction(inner_transaction)) {
            return Ter::TEM_INVALID_INNER_BATCH;
        }

        let sequence = inner_transaction.sequence();
        let ticket_sequence = inner_transaction.ticket_sequence();
        let has_sequence = sequence != 0;
        let has_ticket_sequence = ticket_sequence.is_some();

        if has_sequence == has_ticket_sequence {
            return Ter::TEM_SEQ_AND_TICKET;
        }

        if enforce_unique_seq_and_ticket {
            let account_entries = account_seq_ticket
                .entry(inner_transaction.account())
                .or_default();

            if has_sequence && !account_entries.insert(sequence) {
                return Ter::TEM_REDUNDANT;
            }
            if let Some(ticket_sequence) = ticket_sequence
                && !account_entries.insert(ticket_sequence)
            {
                return Ter::TEM_REDUNDANT;
            }
        }
    }

    Ter::TES_SUCCESS
}

pub fn validate_batch_preflight_sig_validated<InnerTx, Signer, CheckBatchSign>(
    outer_account: InnerTx::Account,
    inner_transactions: impl IntoIterator<Item = InnerTx>,
    batch_signers: Option<impl IntoIterator<Item = Signer>>,
    check_batch_sign: CheckBatchSign,
) -> NotTec
where
    InnerTx: BatchInnerTransaction,
    InnerTx::Account: Ord,
    Signer: BatchSignerEntry<Account = InnerTx::Account>,
    CheckBatchSign: FnOnce() -> bool,
{
    validate_batch_preflight_sig_validated_with_signing_keys(
        outer_account,
        inner_transactions,
        batch_signers,
        |_| Ter::TES_SUCCESS,
        check_batch_sign,
    )
}

/// `Batch::preflightSigValidated` with rippled ae2c8c62c4's per-signer
/// `preflightCheckSigningKeys(signer, rules, j, true)`, run after the
/// zero-account check and before the required-signer match.
pub fn validate_batch_preflight_sig_validated_with_signing_keys<
    InnerTx,
    Signer,
    CheckSigningKeys,
    CheckBatchSign,
>(
    outer_account: InnerTx::Account,
    inner_transactions: impl IntoIterator<Item = InnerTx>,
    batch_signers: Option<impl IntoIterator<Item = Signer>>,
    mut check_signing_keys: CheckSigningKeys,
    check_batch_sign: CheckBatchSign,
) -> NotTec
where
    InnerTx: BatchInnerTransaction,
    InnerTx::Account: Ord,
    Signer: BatchSignerEntry<Account = InnerTx::Account>,
    CheckSigningKeys: FnMut(&Signer) -> NotTec,
    CheckBatchSign: FnOnce() -> bool,
{
    let mut required_signers = Vec::new();

    for inner_transaction in inner_transactions {
        let initiator = inner_transaction.initiator();
        if initiator != outer_account {
            required_signers.push(initiator);
        }

        if let Some(counterparty) = inner_transaction.counterparty()
            && counterparty != outer_account
        {
            required_signers.push(counterparty);
        }

        if let (Some(sponsor), Some(_)) = (
            inner_transaction.sponsor(),
            inner_transaction.sponsor_signature_facts(),
        ) && sponsor != outer_account
        {
            required_signers.push(sponsor);
        }
    }
    required_signers.sort();
    required_signers.dedup();

    let mut matched_required_signers = 0usize;
    if let Some(batch_signers) = batch_signers {
        let batch_signers: Vec<_> = batch_signers.into_iter().collect();
        if batch_signers.len() > MAX_BATCH_SIGNER_COUNT {
            return Ter::TEM_ARRAY_TOO_LARGE;
        }

        // rippled #8743 (d91e7475bc): batch signers must match the required
        // signers exactly. Both are sorted, so each signer must be the next
        // required signer. The membership check also rejects unsorted and
        // duplicate signers, and the outer account, which is never a required
        // signer. On develop the per-signer key check (ae2c8c62c4) therefore
        // runs before any ordering failure is reported.
        for signer in batch_signers {
            let signer_account = signer.account();
            // An inner txn with a zero Delegate makes zero a required signer,
            // so the membership check alone does not reject a zero signer.
            if signer.account_is_zero() {
                return Ter::TEM_BAD_SIGNER;
            }

            let signing_keys = check_signing_keys(&signer);
            if signing_keys != Ter::TES_SUCCESS {
                return signing_keys;
            }

            if required_signers.get(matched_required_signers) != Some(&signer_account) {
                return Ter::TEM_BAD_SIGNER;
            }
            matched_required_signers += 1;
        }

        if !check_batch_sign() {
            return Ter::TEM_BAD_SIGNATURE;
        }
    }

    if matched_required_signers != required_signers.len() {
        return Ter::TEM_BAD_SIGNER;
    }

    Ter::TES_SUCCESS
}

pub fn validate_sttx_batch_preflight(tx: &STTx) -> NotTec {
    // No rules context: use the pre-amendment default (SAV/Lending inners
    // disabled), matching the historical behaviour of this entry point.
    validate_sttx_batch_preflight_with_inner_preflight(tx, |_| Ter::TES_SUCCESS, BatchPreflightRules::default())
}

pub fn validate_sttx_batch_preflight_with_rules(tx: &STTx, rules: &Rules) -> NotTec {
    validate_sttx_batch_preflight_with_rules_and_network_id(tx, rules, 0)
}

pub fn validate_sttx_batch_preflight_with_rules_and_network_id(
    tx: &STTx,
    rules: &Rules,
    node_network_id: u32,
) -> NotTec {
    let batch_rules = BatchPreflightRules::from_rules(rules);
    validate_sttx_batch_typed_preflight_with_inner_preflight(
        tx,
        |inner| {
            validate_sttx_inner_batch_preflight_with_rules_and_network_id(
                inner,
                rules,
                node_network_id,
            )
        },
        batch_rules,
    )
}

/// The exact `Batch::preflightSigValidated` tail. This must run only after
/// preflight2/checkValidity has accepted the outer signature.
pub fn validate_sttx_batch_preflight_sig_validated(tx: &STTx, rules: &Rules) -> NotTec {
    let inner_transactions = match canonical_batch_inner_transactions(tx) {
        Ok(inner_transactions) => inner_transactions,
        Err(error) => return error,
    };
    let batch_signers = get_field_by_symbol("sfBatchSigners");
    if tx.is_field_present(batch_signers) {
        validate_batch_preflight_sig_validated_with_signing_keys(
            tx.get_account_id(get_field_by_symbol("sfAccount")),
            inner_transactions.iter(),
            Some(tx.get_field_array(batch_signers).iter()),
            |signer: &&STObject| crate::preflight_check_signing_keys(signer, rules, true),
            || true,
        )
    } else {
        validate_batch_preflight_sig_validated(
            tx.get_account_id(get_field_by_symbol("sfAccount")),
            inner_transactions.iter(),
            None::<std::iter::Empty<&STObject>>,
            || true,
        )
    }
}

pub fn canonical_batch_inner_transactions(tx: &STTx) -> Result<Vec<STTx>, NotTec> {
    if tx.get_txn_type() != TxType::BATCH {
        return Err(Ter::TEM_INVALID);
    }

    let raw_transactions = tx.get_field_array(get_field_by_symbol("sfRawTransactions"));
    let transaction_type = get_field_by_symbol("sfTransactionType");
    catch_unwind(AssertUnwindSafe(|| {
        raw_transactions
            .iter()
            .map(|raw_transaction| {
                let tx_type = TxType::from_u16(raw_transaction.get_field_u16(transaction_type));
                let Some(format) = TxFormats::get_instance().find_by_type(tx_type) else {
                    return Err(Ter::TEM_INVALID);
                };
                let mut canonical = raw_transaction.clone();
                canonical.apply_template(format.so_template());
                Ok(STTx::from_stobject(canonical))
            })
            .collect()
    }))
    .unwrap_or(Err(Ter::TEM_INVALID))
}

fn validate_sttx_batch_preflight_with_inner_preflight(
    tx: &STTx,
    mut preflight_inner: impl FnMut(&STTx) -> NotTec,
    rules: BatchPreflightRules,
) -> NotTec {
    if tx.get_txn_type() != TxType::BATCH {
        return Ter::TEM_INVALID;
    }

    if tx.get_flags() & BATCH_FLAGS_MASK != 0 {
        return Ter::TEM_INVALID_FLAG;
    }

    let sponsor_flags = get_field_by_symbol("sfSponsorFlags");
    if tx.is_field_present(sponsor_flags) && is_reserve_sponsored(tx.get_field_u32(sponsor_flags)) {
        return Ter::TEM_INVALID_FLAG;
    }

    let inner_transactions = match canonical_batch_inner_transactions(tx) {
        Ok(inner_transactions) => inner_transactions,
        Err(error) => return error,
    };

    let structure =
        validate_batch_preflight_structure(
            tx.get_flags(),
            inner_transactions.iter(),
            |inner| preflight_inner(inner),
            rules,
        );
    if !is_tes_success(structure) {
        return structure;
    }

    let batch_signers = get_field_by_symbol("sfBatchSigners");
    if tx.is_field_present(batch_signers) {
        validate_batch_preflight_sig_validated(
            tx.get_account_id(get_field_by_symbol("sfAccount")),
            inner_transactions.iter(),
            Some(tx.get_field_array(batch_signers).iter()),
            || true,
        )
    } else {
        validate_batch_preflight_sig_validated(
            tx.get_account_id(get_field_by_symbol("sfAccount")),
            inner_transactions.iter(),
            None::<std::iter::Empty<&STObject>>,
            || true,
        )
    }
}

fn validate_sttx_batch_typed_preflight_with_inner_preflight(
    tx: &STTx,
    mut preflight_inner: impl FnMut(&STTx) -> NotTec,
    rules: BatchPreflightRules,
) -> NotTec {
    if tx.get_txn_type() != TxType::BATCH {
        return Ter::TEM_INVALID;
    }
    if tx.get_flags() & BATCH_FLAGS_MASK != 0 {
        return Ter::TEM_INVALID_FLAG;
    }
    let sponsor_flags = get_field_by_symbol("sfSponsorFlags");
    if tx.is_field_present(sponsor_flags) && is_reserve_sponsored(tx.get_field_u32(sponsor_flags)) {
        return Ter::TEM_INVALID_FLAG;
    }
    let inner_transactions = match canonical_batch_inner_transactions(tx) {
        Ok(inner_transactions) => inner_transactions,
        Err(error) => return error,
    };
    validate_batch_preflight_structure(
        tx.get_flags(),
        inner_transactions.iter(),
        |inner| preflight_inner(inner),
        rules,
    )
}

/// Delegates Batch inner validation to the same shared dispatcher used for
/// standalone transaction admission. This prevents Batch from bypassing a
/// transaction type's semantic preflight.
pub fn validate_sttx_inner_batch_preflight_with_rules(inner: &STTx, rules: &Rules) -> NotTec {
    validate_sttx_inner_batch_preflight_with_rules_and_network_id(inner, rules, 0)
}

pub fn validate_sttx_inner_batch_preflight_with_rules_and_network_id(
    inner: &STTx,
    rules: &Rules,
    node_network_id: u32,
) -> NotTec {
    crate::validate_sttx_transaction_preflight_with_rules_and_context(
        inner,
        rules,
        node_network_id,
        true,
    )
}

fn st_object_signature_facts(object: &STObject) -> BatchSignatureFacts {
    BatchSignatureFacts {
        has_txn_signature: object.is_field_present(get_field_by_symbol("sfTxnSignature")),
        has_signers: object.is_field_present(get_field_by_symbol("sfSigners")),
        signing_pub_key_is_empty: object
            .get_field_vl(get_field_by_symbol("sfSigningPubKey"))
            .is_empty(),
    }
}

impl BatchInnerTransaction for &STTx {
    type TxId = Uint256;
    type Account = AccountID;

    fn is_raw_transaction_wrapped(&self) -> bool {
        protocol::StBase::fname(*self) == get_field_by_symbol("sfRawTransaction")
    }

    fn transaction_id(&self) -> Self::TxId {
        self.get_transaction_id()
    }

    fn txn_type(&self) -> TxType {
        self.get_txn_type()
    }

    fn flags(&self) -> u32 {
        self.get_flags()
    }

    fn signature_facts(&self) -> BatchSignatureFacts {
        st_object_signature_facts(self)
    }

    fn counterparty_signature_facts(&self) -> Option<BatchSignatureFacts> {
        let field = get_field_by_symbol("sfCounterpartySignature");
        self.is_field_present(field)
            .then(|| st_object_signature_facts(&self.get_field_object(field)))
    }

    fn fee_is_native_zero(&self) -> bool {
        let fee = self.get_field_amount(get_field_by_symbol("sfFee"));
        fee.native() && fee.xrp().drops() == 0
    }

    fn account(&self) -> Self::Account {
        self.get_account_id(get_field_by_symbol("sfAccount"))
    }

    fn initiator(&self) -> Self::Account {
        self.get_initiator()
    }

    fn counterparty(&self) -> Option<Self::Account> {
        let field = get_field_by_symbol("sfCounterparty");
        self.is_field_present(field)
            .then(|| self.get_account_id(field))
    }

    fn sponsor(&self) -> Option<Self::Account> {
        let field = get_field_by_symbol("sfSponsor");
        self.is_field_present(field)
            .then(|| self.get_account_id(field))
    }

    fn sponsor_signature_facts(&self) -> Option<BatchSignatureFacts> {
        let field = get_field_by_symbol("sfSponsorSignature");
        self.is_field_present(field)
            .then(|| st_object_signature_facts(&self.get_field_object(field)))
    }

    fn fee_is_sponsored(&self) -> bool {
        is_fee_sponsored(self.get_field_u32(get_field_by_symbol("sfSponsorFlags")))
    }

    fn sequence(&self) -> u32 {
        self.get_field_u32(get_field_by_symbol("sfSequence"))
    }

    fn ticket_sequence(&self) -> Option<u32> {
        let field = get_field_by_symbol("sfTicketSequence");
        self.is_field_present(field)
            .then(|| self.get_field_u32(field))
    }
}

impl BatchSignerEntry for &STObject {
    type Account = AccountID;

    fn account(&self) -> Self::Account {
        self.get_account_id(get_field_by_symbol("sfAccount"))
    }

    fn account_is_zero(&self) -> bool {
        self.account() == AccountID::default()
    }
}

fn validate_signature_facts(signature_facts: BatchSignatureFacts) -> Option<NotTec> {
    if signature_facts.has_txn_signature {
        return Some(Ter::TEM_BAD_SIGNATURE);
    }
    if signature_facts.has_signers {
        return Some(Ter::TEM_BAD_SIGNER);
    }
    if !signature_facts.signing_pub_key_is_empty {
        return Some(Ter::TEM_BAD_REGKEY);
    }

    None
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::BatchPreflightRules;

    use protocol::{
        AccountID, BatchTransactionFlags, INNER_BATCH_TRANSACTION_FLAG, Rules, STAmount, STTx, Ter,
        TxType, feature_batch_v1_1, get_field_by_symbol,
    };

    use super::{
        BatchInnerTransaction, BatchSignatureFacts, BatchSignerEntry,
        DISABLED_INNER_BATCH_TX_TYPES, MAX_BATCH_SIGNER_COUNT, MAX_BATCH_TX_COUNT,
        validate_batch_preflight_sig_validated, validate_batch_preflight_structure,
        validate_sttx_inner_batch_preflight_with_rules_and_network_id,
    };

    #[derive(Clone)]
    struct StubInnerTx {
        tx_id: &'static str,
        txn_type: protocol::TxType,
        flags: u32,
        signature_facts: BatchSignatureFacts,
        counterparty_signature_facts: Option<BatchSignatureFacts>,
        fee_is_native_zero: bool,
        account: &'static str,
        counterparty: Option<&'static str>,
        sequence: u32,
        ticket_sequence: Option<u32>,
    }

    impl StubInnerTx {
        fn new(tx_id: &'static str, account: &'static str) -> Self {
            Self {
                tx_id,
                txn_type: protocol::TxType::PAYMENT,
                flags: INNER_BATCH_TRANSACTION_FLAG,
                signature_facts: BatchSignatureFacts {
                    signing_pub_key_is_empty: true,
                    ..BatchSignatureFacts::default()
                },
                counterparty_signature_facts: None,
                fee_is_native_zero: true,
                account,
                counterparty: None,
                sequence: 1,
                ticket_sequence: None,
            }
        }
    }

    impl BatchInnerTransaction for StubInnerTx {
        type TxId = &'static str;
        type Account = &'static str;

        fn transaction_id(&self) -> Self::TxId {
            self.tx_id
        }

        fn txn_type(&self) -> protocol::TxType {
            self.txn_type
        }

        fn flags(&self) -> u32 {
            self.flags
        }

        fn signature_facts(&self) -> BatchSignatureFacts {
            self.signature_facts
        }

        fn counterparty_signature_facts(&self) -> Option<BatchSignatureFacts> {
            self.counterparty_signature_facts
        }

        fn fee_is_native_zero(&self) -> bool {
            self.fee_is_native_zero
        }

        fn account(&self) -> Self::Account {
            self.account
        }

        fn counterparty(&self) -> Option<Self::Account> {
            self.counterparty
        }

        fn sequence(&self) -> u32 {
            self.sequence
        }

        fn ticket_sequence(&self) -> Option<u32> {
            self.ticket_sequence
        }
    }

    #[derive(Clone)]
    struct StubBatchSigner {
        account: &'static str,
    }

    impl BatchSignerEntry for StubBatchSigner {
        type Account = &'static str;

        fn account(&self) -> Self::Account {
            self.account
        }
    }

    #[test]
    fn batch_preflight_constants_match_cpp_batch_h() {
        assert_eq!(MAX_BATCH_TX_COUNT, 8);
        assert_eq!(MAX_BATCH_SIGNER_COUNT, 24);
        assert_eq!(DISABLED_INNER_BATCH_TX_TYPES.len(), 15);
        assert!(DISABLED_INNER_BATCH_TX_TYPES.contains(&protocol::TxType::VAULT_CREATE));
        assert!(DISABLED_INNER_BATCH_TX_TYPES.contains(&protocol::TxType::LOAN_PAY));
    }

    #[test]
    fn batch_preflight_rejects_counterparty_signature_fields() {
        let mut first = StubInnerTx::new("tx-1", "alice");
        first.counterparty_signature_facts = Some(BatchSignatureFacts {
            has_signers: true,
            signing_pub_key_is_empty: true,
            ..BatchSignatureFacts::default()
        });

        let result = validate_batch_preflight_structure(
            BatchTransactionFlags::ALL_OR_NOTHING.bits(),
            [first, StubInnerTx::new("tx-2", "bob")],
            |_| protocol::Ter::TES_SUCCESS,
            BatchPreflightRules::default(),
        );

        assert_eq!(result, protocol::Ter::TEM_BAD_SIGNER);
    }

    #[test]
    fn batch_preflight_rejects_missing_sequence_and_ticket() {
        let mut first = StubInnerTx::new("tx-1", "alice");
        first.sequence = 0;

        let result = validate_batch_preflight_structure(
            BatchTransactionFlags::ALL_OR_NOTHING.bits(),
            [first, StubInnerTx::new("tx-2", "bob")],
            |_| protocol::Ter::TES_SUCCESS,
            BatchPreflightRules::default(),
        );

        assert_eq!(result, protocol::Ter::TEM_SEQ_AND_TICKET);
    }

    #[test]
    fn batch_preflight_allows_duplicate_sequence_in_independent_mode() {
        let first = StubInnerTx::new("tx-1", "alice");
        let mut second = StubInnerTx::new("tx-2", "alice");
        second.sequence = 1;

        let result = validate_batch_preflight_structure(
            BatchTransactionFlags::INDEPENDENT.bits(),
            [first, second],
            |_| protocol::Ter::TES_SUCCESS,
            BatchPreflightRules::default(),
        );

        assert_eq!(result, protocol::Ter::TES_SUCCESS);
    }

    #[test]
    fn batch_preflight_sig_validated_rejects_outer_account_as_batch_signer() {
        let result = validate_batch_preflight_sig_validated(
            "outer",
            [
                StubInnerTx::new("tx-1", "alice"),
                StubInnerTx::new("tx-2", "outer"),
            ],
            Some([StubBatchSigner { account: "outer" }]),
            || true,
        );

        assert_eq!(result, protocol::Ter::TEM_BAD_SIGNER);
    }

    #[test]
    fn batch_preflight_sig_validated_rejects_unneeded_signer() {
        let result = validate_batch_preflight_sig_validated(
            "outer",
            [
                StubInnerTx::new("tx-1", "alice"),
                StubInnerTx::new("tx-2", "outer"),
            ],
            Some([StubBatchSigner { account: "bob" }]),
            || true,
        );

        assert_eq!(result, protocol::Ter::TEM_BAD_SIGNER);
    }

    #[test]
    fn batch_preflight_sig_validated_maps_failed_batch_sign_check() {
        let result = validate_batch_preflight_sig_validated(
            "outer",
            [
                StubInnerTx::new("tx-1", "alice"),
                StubInnerTx::new("tx-2", "outer"),
            ],
            Some([StubBatchSigner { account: "alice" }]),
            || false,
        );

        assert_eq!(result, protocol::Ter::TEM_BAD_SIGNATURE);
    }

    #[test]
    fn batch_preflight_sig_validated_requires_missing_signer_even_without_batch_signers() {
        let called = Cell::new(false);
        let result = validate_batch_preflight_sig_validated(
            "outer",
            [
                StubInnerTx::new("tx-1", "alice"),
                StubInnerTx::new("tx-2", "outer"),
            ],
            None::<Vec<StubBatchSigner>>,
            || {
                called.set(true);
                true
            },
        );

        assert_eq!(result, protocol::Ter::TEM_BAD_SIGNER);
        assert!(!called.get());
    }

    #[test]
    fn batch_preflight_sig_validated_accepts_required_signers_and_counterparty() {
        let mut first = StubInnerTx::new("tx-1", "alice");
        first.counterparty = Some("carol");

        let result = validate_batch_preflight_sig_validated(
            "outer",
            [first, StubInnerTx::new("tx-2", "outer")],
            Some([
                StubBatchSigner { account: "alice" },
                StubBatchSigner { account: "carol" },
            ]),
            || true,
        );

        assert_eq!(result, protocol::Ter::TES_SUCCESS);
    }

    #[test]
    fn inner_batch_preflight_inherits_the_runtime_network_id() {
        let source = AccountID::from_array([0x11; 20]);
        let destination = AccountID::from_array([0x22; 20]);
        let mut inner = STTx::new(TxType::PAYMENT, |tx| {
            tx.set_account_id(get_field_by_symbol("sfAccount"), source);
            tx.set_account_id(get_field_by_symbol("sfDestination"), destination);
            tx.set_field_u32(get_field_by_symbol("sfSequence"), 1);
            tx.set_field_u32(get_field_by_symbol("sfFlags"), INNER_BATCH_TRANSACTION_FLAG);
            tx.set_field_u32(get_field_by_symbol("sfNetworkID"), 1025);
            tx.set_field_amount(get_field_by_symbol("sfFee"), STAmount::new_native(0, false));
            tx.set_field_amount(
                get_field_by_symbol("sfAmount"),
                STAmount::new_native(1, false),
            );
            tx.set_field_vl(get_field_by_symbol("sfSigningPubKey"), &[]);
        });
        let rules = Rules::new([feature_batch_v1_1()]);

        assert_eq!(
            validate_sttx_inner_batch_preflight_with_rules_and_network_id(&inner, &rules, 1025),
            Ter::TES_SUCCESS,
        );
        assert_eq!(
            validate_sttx_inner_batch_preflight_with_rules_and_network_id(&inner, &rules, 1026),
            Ter::TEL_WRONG_NETWORK,
        );

        inner.make_field_absent(get_field_by_symbol("sfNetworkID"));
        assert_eq!(
            validate_sttx_inner_batch_preflight_with_rules_and_network_id(&inner, &rules, 1025),
            Ter::TEL_REQUIRES_NETWORK_ID,
        );
    }
}
