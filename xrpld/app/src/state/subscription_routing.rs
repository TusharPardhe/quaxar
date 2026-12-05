//! Transactions published to subscriptions that select by account, order
//! book or MPT issuance.
//!
//! rippled `NetworkOPsImp::pubValidatedTransaction` sends each validated
//! transaction to three per-key publishers after the `transactions` streams:
//! `pubBookTransaction` (only for `tesSUCCESS`, keyed by
//! [`affected_books`]), `pubAccountTransaction` (keyed by
//! `AcceptedLedgerTx::getAffected`, the metadata's affected accounts) and
//! `pubMPTTransaction`. `pubProposedTransaction` sends each open-ledger
//! transaction to `pubProposedAccountTransaction`, keyed by
//! `STTx::getMentionedAccounts`.
//!
//! rippled looks the keys up in server-side maps. quaxar keeps each
//! connection's keys on its session, so the application publishes one
//! [`RoutedTransaction`] carrying every key and the message, and each
//! connection picks what it subscribed to.

use std::collections::BTreeSet;

use protocol::{
    AccountID, Book, Domain, JsonValue, LedgerEntryType, MPTID, STObject, StBase, TxMeta,
    get_field_by_symbol,
};

/// One transaction for the account, book and MPT subscriptions.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedTransaction {
    /// `true` for a transaction in a published (validated) ledger, `false`
    /// for one applied to the open ledger.
    pub validated: bool,
    /// The ledger the transaction is in: the published ledger, or the open
    /// ledger's sequence for a proposed transaction.
    pub ledger_seq: u32,
    /// Validated: `TxMeta::getAffectedAccounts`. Proposed:
    /// `STTx::getMentionedAccounts`.
    pub accounts: BTreeSet<AccountID>,
    /// [`affected_books`] when the transaction succeeded, else empty. Always
    /// empty for a proposed transaction.
    pub books: BTreeSet<Book>,
    /// `TxMeta::getAffectedMPTs`. Always empty for a proposed transaction.
    pub mpt_ids: BTreeSet<MPTID>,
    /// The last transaction of its ledger by `TransactionIndex` (rippled
    /// `pubLedger` passes `last` for `account_history_boundary`).
    pub last_in_ledger: bool,
    /// The message: the same `transaction` object the `transactions` (or
    /// `transactions_proposed`) stream receives.
    pub event: JsonValue,
}

/// Receives [`RoutedTransaction`]s. Installed by the server once it has a
/// subscription manager.
pub trait RoutedTransactionSink: Send + Sync {
    /// Whether any connection holds an account, book or MPT subscription, so
    /// the publisher can skip computing the keys.
    fn wanted(&self) -> bool;
    fn publish(&self, transaction: RoutedTransaction);
}

/// rippled `affectedBooks` (src/xrpld/app/ledger/OrderBookDBImpl.cpp): the
/// order books whose offers a transaction's metadata touches.
///
/// For each Offer node it reads `PreviousFields` of a modified node,
/// `NewFields` of a created node or `FinalFields` of a deleted node. If that
/// object has both `TakerPays` and `TakerGets`, the book
/// `{in: TakerGets asset, out: TakerPays asset, domain: DomainID}` is
/// affected. A modified offer whose `PreviousFields` lack either amount adds
/// nothing, as in rippled.
pub fn affected_books(meta: &TxMeta) -> BTreeSet<Book> {
    let entry_type = get_field_by_symbol("sfLedgerEntryType");
    let taker_pays = get_field_by_symbol("sfTakerPays");
    let taker_gets = get_field_by_symbol("sfTakerGets");
    let domain_id = get_field_by_symbol("sfDomainID");
    let modified = get_field_by_symbol("sfModifiedNode");
    let created = get_field_by_symbol("sfCreatedNode");
    let deleted = get_field_by_symbol("sfDeletedNode");

    let mut books = BTreeSet::new();
    for node in meta.get_nodes().iter() {
        if node.get_field_u16(entry_type) != LedgerEntryType::Offer.code() {
            continue;
        }
        let fields = if node.fname() == modified {
            get_field_by_symbol("sfPreviousFields")
        } else if node.fname() == created {
            get_field_by_symbol("sfNewFields")
        } else if node.fname() == deleted {
            get_field_by_symbol("sfFinalFields")
        } else {
            continue;
        };
        let Some(data) = node
            .peek_at_pfield(fields)
            .and_then(|field| field.as_any().downcast_ref::<STObject>())
        else {
            continue;
        };
        if !data.is_field_present(taker_pays) || !data.is_field_present(taker_gets) {
            continue;
        }
        let domain: Option<Domain> = data
            .is_field_present(domain_id)
            .then(|| data.get_field_h256(domain_id));
        books.insert(Book::new(
            data.get_field_amount(taker_gets).asset(),
            data.get_field_amount(taker_pays).asset(),
            domain,
        ));
    }
    books
}

#[cfg(test)]
mod tests {
    use super::affected_books;
    use protocol::{
        AccountID, Asset, Book, Currency, Issue, LedgerEntryType, STAmount, STArray, STObject,
        TxMeta, get_field_by_symbol,
    };

    fn usd() -> Issue {
        Issue::new(
            Currency::from_hex("0000000000000000000000005553440000000000").expect("currency"),
            AccountID::from_array([0x11; 20]),
        )
    }

    fn offer_node(kind: &str, fields: &str, gets: STAmount, pays: Option<STAmount>) -> STObject {
        let mut inner = STObject::new(get_field_by_symbol(fields));
        inner.set_field_amount(get_field_by_symbol("sfTakerGets"), gets);
        if let Some(pays) = pays {
            inner.set_field_amount(get_field_by_symbol("sfTakerPays"), pays);
        }
        let mut node = STObject::new(get_field_by_symbol(kind));
        node.set_field_u16(
            get_field_by_symbol("sfLedgerEntryType"),
            LedgerEntryType::Offer.code(),
        );
        node.set_field_object(get_field_by_symbol(fields), inner);
        node
    }

    fn meta(nodes: Vec<STObject>) -> TxMeta {
        let mut affected = STArray::new(get_field_by_symbol("sfAffectedNodes"));
        for node in nodes {
            affected.push_back(node);
        }
        let mut object = STObject::new(get_field_by_symbol("sfTransactionMetaData"));
        object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
        object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), 0);
        object.set_field_array(get_field_by_symbol("sfAffectedNodes"), affected);
        TxMeta::from_stobject(Default::default(), 3, object)
    }

    #[test]
    fn offer_nodes_name_the_book_from_taker_gets_to_taker_pays() {
        let xrp = STAmount::new_native(100, false);
        let usd_amount =
            STAmount::new_with_asset(get_field_by_symbol("sfTakerPays"), usd(), 5, 0, false);
        let books = affected_books(&meta(vec![offer_node(
            "sfCreatedNode",
            "sfNewFields",
            xrp.clone(),
            Some(usd_amount.clone()),
        )]));
        // rippled: Book{TakerGets.asset(), TakerPays.asset(), DomainID}.
        assert_eq!(
            books.into_iter().collect::<Vec<_>>(),
            vec![Book::new(xrp.asset(), Asset::from(usd()), None)]
        );

        let deleted = affected_books(&meta(vec![offer_node(
            "sfDeletedNode",
            "sfFinalFields",
            usd_amount.clone(),
            Some(xrp.clone()),
        )]));
        assert_eq!(
            deleted.into_iter().collect::<Vec<_>>(),
            vec![Book::new(Asset::from(usd()), xrp.asset(), None)]
        );
    }

    #[test]
    fn modified_offer_without_both_previous_amounts_names_no_book() {
        let books = affected_books(&meta(vec![offer_node(
            "sfModifiedNode",
            "sfPreviousFields",
            STAmount::new_native(100, false),
            None,
        )]));
        assert!(books.is_empty());
    }
}
