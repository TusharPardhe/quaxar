use std::collections::BTreeMap;

use basics::chrono::to_string_iso;
use basics::str_hex::str_hex;
use basics::tagged_cache::CacheClock;
use ledger::Ledger;
use protocol::{
    JsonOptions, JsonValue, LedgerEntryType, STTx, StBase, TxMeta, TxType, get_field_by_symbol,
    make_mpt_id,
};
use shamap::family::{FullBelowCache, MissingNodeReporter, SHAMapFamily, SHAMapNodeFetcher};
use shamap::traversal::TraversalError;
use std::hash::BuildHasher;

use crate::ledger_to_json::ledger_to_json_owner_funds::insert_owner_funds;
use crate::{AppLedgerFill, LedgerTxEntry, copy_from, insert_deliver_max};

const DELIVERED_AMOUNT_SWITCH_LEDGER: u32 = 4_594_095;
const DELIVERED_AMOUNT_SWITCH_CLOSE_TIME: u32 = 446_000_000;

pub(crate) fn fill_json_transactions(json: &mut JsonValue, fill: &AppLedgerFill<'_>) {
    let JsonValue::Object(root) = json else {
        panic!("ledger json root must be an object");
    };

    let expanded = fill.is_expanded();
    let binary = fill.is_binary();
    let txs = fill
        .transactions
        .iter()
        .map(|entry| fill_json_tx_entry(fill, binary, expanded, entry.txn, entry.meta))
        .collect();
    root.insert("transactions".to_owned(), JsonValue::Array(txs));
}

pub(crate) fn fill_json_transactions_with_family<CLOCK, S, C, F, MR, NS>(
    json: &mut JsonValue,
    fill: &AppLedgerFill<'_>,
    family: &SHAMapFamily<CLOCK, S, C, F, MR, NS>,
) -> Result<(), TraversalError>
where
    CLOCK: CacheClock,
    S: BuildHasher + Clone,
    C: FullBelowCache,
    F: SHAMapNodeFetcher,
    MR: MissingNodeReporter,
{
    let JsonValue::Object(root) = json else {
        panic!("ledger json root must be an object");
    };

    let expanded = fill.is_expanded();
    let binary = fill.is_binary();
    let mut txs = Vec::new();
    fill.ledger
        .tx_map()
        .visit_leaves_with_family(family, &mut |item| {
            if let Ok((txn, meta)) =
                ledger::decode_transaction_md_item(fill.ledger.header().seq, item)
            {
                txs.push(fill_json_tx_entry(
                    fill,
                    binary,
                    expanded,
                    txn.as_ref(),
                    Some(&meta),
                ));
            }
        })?;
    root.insert("transactions".to_owned(), JsonValue::Array(txs));
    Ok(())
}

pub(crate) fn fill_json_tx_entry(
    fill: &AppLedgerFill<'_>,
    binary: bool,
    expanded: bool,
    txn: &STTx,
    meta: Option<&TxMeta>,
) -> JsonValue {
    if !expanded {
        return JsonValue::String(txn.get_transaction_id().to_string());
    }

    let mut tx_json = JsonValue::Object(BTreeMap::new());
    if binary {
        fill_json_tx_binary(&mut tx_json, fill, txn, meta);
    } else if fill.api_version() > 1 {
        fill_json_tx_v2(&mut tx_json, fill, txn, meta);
    } else {
        fill_json_tx_v1(&mut tx_json, fill, txn, meta);
    }

    insert_ctid(&mut tx_json, fill, txn, meta);
    insert_owner_funds(&mut tx_json, fill, txn);
    tx_json
}

/// rippled develop LedgerToJson `fillJsonTx` (#6401): every expanded
/// transaction (JSON v1, v2 and binary) carries `ctid` when its metadata has
/// `TransactionIndex`. A transaction's own `NetworkID` overrides the server's.
fn insert_ctid(
    tx_json: &mut JsonValue,
    fill: &AppLedgerFill<'_>,
    txn: &STTx,
    meta: Option<&TxMeta>,
) {
    let Some(meta) = meta else {
        return;
    };
    let index_field = get_field_by_symbol("sfTransactionIndex");
    if !meta.get_as_object().is_field_present(index_field) {
        return;
    }
    let network_id_field = get_field_by_symbol("sfNetworkID");
    let Some(network_id) = (if txn.is_field_present(network_id_field) {
        Some(txn.get_field_u32(network_id_field))
    } else {
        fill.context.and_then(|context| context.network_id())
    }) else {
        return;
    };
    let txn_index = meta.get_as_object().get_field_u32(index_field);
    if let (Some(ctid), JsonValue::Object(object)) = (
        crate::tx_queue::transaction::encode_ctid(fill.ledger.header().seq, txn_index, network_id),
        tx_json,
    ) {
        object.insert("ctid".to_owned(), JsonValue::String(ctid));
    }
}

fn fill_json_tx_binary(
    tx_json: &mut JsonValue,
    fill: &AppLedgerFill<'_>,
    txn: &STTx,
    meta: Option<&TxMeta>,
) {
    let JsonValue::Object(object) = tx_json else {
        unreachable!("transaction JSON shell should be an object");
    };

    object.insert(
        "tx_blob".to_owned(),
        JsonValue::String(str_hex(txn.get_serializer().data())),
    );
    if fill.api_version() > 1 {
        object.insert(
            "hash".to_owned(),
            JsonValue::String(txn.get_transaction_id().to_string()),
        );
    }

    if let Some(meta) = meta {
        let meta_key = if fill.api_version() > 1 {
            "meta_blob"
        } else {
            "meta"
        };
        object.insert(
            meta_key.to_owned(),
            JsonValue::String(str_hex(meta.get_as_object().get_serializer().data())),
        );
    }
}

fn fill_json_tx_v2(
    tx_json: &mut JsonValue,
    fill: &AppLedgerFill<'_>,
    txn: &STTx,
    meta: Option<&TxMeta>,
) {
    let JsonValue::Object(object) = tx_json else {
        unreachable!("transaction JSON shell should be an object");
    };

    let nested = object
        .entry("tx_json".to_owned())
        .or_insert(JsonValue::Object(BTreeMap::new()));
    copy_from(
        nested,
        &protocol::json_writer::shallow_json(txn, JsonOptions::DISABLE_API_PRIOR_V2),
    );
    insert_deliver_max(nested, txn.get_txn_type(), fill.api_version());

    object.insert(
        "hash".to_owned(),
        JsonValue::String(txn.get_transaction_id().to_string()),
    );

    if let Some(meta) = meta {
        let mut meta_json = meta.get_json(JsonOptions::NONE);
        insert_all_synthetic_in_json(
            &mut meta_json,
            fill.ledger.header().seq,
            Some(fill.ledger.header().close_time),
            txn,
            meta,
        );
        object.insert("meta".to_owned(), meta_json);
    }

    if fill.ledger.is_immutable() {
        object.insert(
            "ledger_hash".to_owned(),
            JsonValue::String(fill.ledger.header().hash.to_string()),
        );
    }

    let validated = fill
        .context
        .is_some_and(|context| context.is_validated(fill.ledger));
    object.insert("validated".to_owned(), JsonValue::Bool(validated));
    if validated {
        object.insert(
            "ledger_index".to_owned(),
            JsonValue::Unsigned(u64::from(fill.ledger.header().seq)),
        );
        if let Some(close_time) = fill.close_time {
            object.insert(
                "close_time_iso".to_owned(),
                JsonValue::String(to_string_iso(close_time)),
            );
        }
    }
}

fn fill_json_tx_v1(
    tx_json: &mut JsonValue,
    fill: &AppLedgerFill<'_>,
    txn: &STTx,
    meta: Option<&TxMeta>,
) {
    copy_from(
        tx_json,
        &protocol::json_writer::shallow_json(txn, JsonOptions::NONE),
    );
    insert_deliver_max(tx_json, txn.get_txn_type(), fill.api_version());

    let JsonValue::Object(object) = tx_json else {
        unreachable!("transaction JSON shell should be an object");
    };

    if let Some(meta) = meta {
        let mut meta_json = meta.get_json(JsonOptions::NONE);
        insert_all_synthetic_in_json(
            &mut meta_json,
            fill.ledger.header().seq,
            Some(fill.ledger.header().close_time),
            txn,
            meta,
        );
        object.insert("metaData".to_owned(), meta_json);
    }
}

pub fn insert_all_synthetic_in_json(
    meta_json: &mut JsonValue,
    ledger_seq: u32,
    close_time: Option<u32>,
    txn: &STTx,
    meta: &TxMeta,
) {
    if matches!(txn.get_txn_type(), TxType::PAYMENT | TxType::CHECK_CASH)
        && meta.get_result_ter().to_int() == 0
    {
        let delivered = meta
            .get_delivered_amount()
            .cloned()
            .or_else(|| {
                (txn.is_field_present(get_field_by_symbol("sfAmount"))
                    && (ledger_seq >= DELIVERED_AMOUNT_SWITCH_LEDGER
                        || close_time
                            .is_some_and(|time| time > DELIVERED_AMOUNT_SWITCH_CLOSE_TIME)))
                .then(|| txn.get_field_amount(get_field_by_symbol("sfAmount")))
            })
            .map(|amount| amount.json(JsonOptions::INCLUDE_DATE))
            .unwrap_or_else(|| JsonValue::String("unavailable".to_owned()));
        if let JsonValue::Object(object) = meta_json {
            object.insert("delivered_amount".to_owned(), delivered);
        }
    }
    protocol::insert_nftoken_id(meta_json, Some(txn), meta);
    protocol::insert_nftoken_offer_id(meta_json, Some(txn), meta);
    insert_mp_token_issuance_id(meta_json, txn, meta);
}

pub(crate) fn transaction_subscription_event(
    ledger: &Ledger,
    txn: &STTx,
    meta: &TxMeta,
) -> JsonValue {
    let result = meta.get_result_ter();
    let transaction = protocol::json_writer::transaction_json_extended(
        txn,
        JsonOptions::NONE,
        vec![(
            "date",
            JsonValue::Unsigned(u64::from(ledger.header().close_time)),
        )],
    );
    let mut meta_json = meta.get_json(JsonOptions::NONE);
    insert_synthetic_or_keep_plain(&mut meta_json, txn, |synthetic| {
        insert_all_synthetic_in_json(
            synthetic,
            ledger.header().seq,
            Some(ledger.header().close_time),
            txn,
            meta,
        );
    });
    JsonValue::Object(BTreeMap::from([
        (
            "type".to_owned(),
            JsonValue::String("transaction".to_owned()),
        ),
        (
            "hash".to_owned(),
            JsonValue::String(txn.get_transaction_id().to_string()),
        ),
        ("transaction".to_owned(), transaction),
        ("meta".to_owned(), meta_json),
        (
            "ledger_index".to_owned(),
            JsonValue::Unsigned(u64::from(ledger.header().seq)),
        ),
        (
            "ledger_hash".to_owned(),
            JsonValue::String(ledger.header().hash.to_string()),
        ),
        (
            "close_time_iso".to_owned(),
            JsonValue::String(to_string_iso(basics::chrono::NetClockTimePoint::new(
                ledger.header().close_time,
            ))),
        ),
        ("validated".to_owned(), JsonValue::Bool(true)),
        ("status".to_owned(), JsonValue::String("closed".to_owned())),
        (
            "engine_result".to_owned(),
            JsonValue::String(protocol::trans_token(result).to_owned()),
        ),
        (
            "engine_result_code".to_owned(),
            JsonValue::Signed(i64::from(result.to_int())),
        ),
        (
            "engine_result_message".to_owned(),
            JsonValue::String(protocol::trans_human(result).to_owned()),
        ),
    ]))
}

/// rippled `NetworkOPsImp::transJson` (3.5.0, 8a00eee8f3): the synthetic
/// metadata fields are added to a copy, and the copy replaces the metadata only
/// if that succeeded. If adding them fails (a panic here, an exception in
/// rippled) the error is logged and the message keeps the plain metadata, with
/// no half-added fields; the ledger's other subscribers and the publish loop
/// are not affected.
fn insert_synthetic_or_keep_plain(
    meta_json: &mut JsonValue,
    txn: &STTx,
    insert: impl FnOnce(&mut JsonValue),
) {
    let mut synthetic = meta_json.clone();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| insert(&mut synthetic))) {
        Ok(()) => *meta_json = synthetic,
        Err(_) => tracing::error!(
            target: "network_ops",
            tx = %txn.get_transaction_id(),
            "transJson: synthetic fields failed"
        ),
    }
}

fn insert_mp_token_issuance_id(meta_json: &mut JsonValue, txn: &STTx, meta: &TxMeta) {
    if txn.get_txn_type() != TxType::MPTOKEN_ISSUANCE_CREATE || meta.get_result_ter().to_int() != 0
    {
        return;
    }

    let Some(issuance_id) = get_created_mp_token_issuance_id(meta) else {
        return;
    };

    let JsonValue::Object(object) = meta_json else {
        return;
    };
    object.insert(
        "mpt_issuance_id".to_owned(),
        JsonValue::String(issuance_id.to_string()),
    );
}

fn get_created_mp_token_issuance_id(meta: &TxMeta) -> Option<protocol::MPTID> {
    for node in meta.get_nodes().iter() {
        if node.fname() != get_field_by_symbol("sfCreatedNode")
            || node.get_field_u16(get_field_by_symbol("sfLedgerEntryType"))
                != LedgerEntryType::MPTokenIssuance.code()
        {
            continue;
        }

        let issuance = node.get_field_object(get_field_by_symbol("sfNewFields"));
        return Some(make_mpt_id(
            issuance.get_field_u32(get_field_by_symbol("sfSequence")),
            issuance.get_account_id(get_field_by_symbol("sfIssuer")),
        ));
    }

    None
}

pub(crate) fn fill_json_queue_tx(fill: &AppLedgerFill<'_>, txn: &STTx) -> JsonValue {
    fill_json_tx_entry(fill, fill.is_binary(), fill.is_expanded(), txn, None)
}

#[cfg(test)]
mod tests {
    use super::transaction_subscription_event;
    use ledger::Ledger;
    use protocol::{JsonValue, STArray, STObject, STTx, TxMeta, TxType, get_field_by_symbol};

    #[test]
    fn validated_subscription_event_matches_rippled_trans_json_shape() {
        let ledger = Ledger::from_ledger_seq_and_close_time(42, 600_000_000, false);
        let tx = STTx::new(TxType::PAYMENT, |_| {});
        let mut meta_object = STObject::new(get_field_by_symbol("sfTransactionMetaData"));
        meta_object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
        meta_object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), 0);
        meta_object.set_field_array(
            get_field_by_symbol("sfAffectedNodes"),
            STArray::new(get_field_by_symbol("sfAffectedNodes")),
        );
        let meta = TxMeta::from_stobject(tx.get_transaction_id(), 42, meta_object);

        let JsonValue::Object(event) = transaction_subscription_event(&ledger, &tx, &meta) else {
            panic!("subscription event should be an object");
        };
        assert_eq!(event.get("validated"), Some(&JsonValue::Bool(true)));
        assert_eq!(
            event.get("status"),
            Some(&JsonValue::String("closed".to_owned()))
        );
        assert_eq!(
            event.get("engine_result"),
            Some(&JsonValue::String("tesSUCCESS".to_owned()))
        );
        assert!(event.contains_key("engine_result_code"));
        assert!(event.contains_key("engine_result_message"));
        assert!(event.contains_key("hash"));
        assert!(event.contains_key("close_time_iso"));
        let JsonValue::Object(transaction) = event.get("transaction").expect("transaction") else {
            panic!("transaction should be an object");
        };
        assert_eq!(
            transaction.get("date"),
            Some(&JsonValue::Unsigned(u64::from(ledger.header().close_time))),
        );
    }

    #[test]
    fn raw_rendered_subscription_event_is_byte_identical() {
        let ledger = Ledger::from_ledger_seq_and_close_time(42, 600_000_000, false);
        let tx = STTx::new(TxType::PAYMENT, |object| {
            object.set_field_amount(
                get_field_by_symbol("sfAmount"),
                protocol::STAmount::new_native(5_000_000, false),
            );
            object.set_field_u32(get_field_by_symbol("sfSequence"), 7);
        });
        let mut meta_object = STObject::new(get_field_by_symbol("sfTransactionMetaData"));
        meta_object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
        meta_object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), 3);
        let mut nodes = STArray::new(get_field_by_symbol("sfAffectedNodes"));
        let mut modified = STObject::new(get_field_by_symbol("sfModifiedNode"));
        modified.set_field_u16(get_field_by_symbol("sfLedgerEntryType"), 0x0061);
        modified.set_field_h256(
            get_field_by_symbol("sfLedgerIndex"),
            basics::base_uint::Uint256::from_array([9; 32]),
        );
        nodes.push_back(modified);
        meta_object.set_field_array(get_field_by_symbol("sfAffectedNodes"), nodes);
        let meta = TxMeta::from_stobject(tx.get_transaction_id(), 42, meta_object);

        let tree = sonic_rs::to_vec(&transaction_subscription_event(&ledger, &tx, &meta)).unwrap();
        let raw = protocol::json_writer::with_raw_rendering(|| {
            let event = transaction_subscription_event(&ledger, &tx, &meta);
            let JsonValue::Object(object) = &event else {
                panic!("event object")
            };
            assert!(matches!(object.get("transaction"), Some(JsonValue::Raw(_))));
            sonic_rs::to_vec(&event).unwrap()
        });
        assert_eq!(
            String::from_utf8(raw).unwrap(),
            String::from_utf8(tree).unwrap()
        );
    }

    /// rippled 8a00eee8f3: a failure while adding the synthetic fields keeps
    /// the plain metadata (no partial fields) instead of failing the publish.
    #[test]
    fn failed_synthetic_fields_keep_the_plain_metadata() {
        let tx = STTx::new(TxType::PAYMENT, |_| {});
        let plain = JsonValue::Object(std::collections::BTreeMap::from([(
            "TransactionResult".to_owned(),
            JsonValue::String("tesSUCCESS".to_owned()),
        )]));
        let mut meta_json = plain.clone();
        super::insert_synthetic_or_keep_plain(&mut meta_json, &tx, |synthetic| {
            if let JsonValue::Object(object) = synthetic {
                object.insert(
                    "delivered_amount".to_owned(),
                    JsonValue::String("1".to_owned()),
                );
            }
            panic!("synthetic field failure");
        });
        assert_eq!(meta_json, plain);

        let mut meta_json = plain.clone();
        super::insert_synthetic_or_keep_plain(&mut meta_json, &tx, |synthetic| {
            if let JsonValue::Object(object) = synthetic {
                object.insert(
                    "delivered_amount".to_owned(),
                    JsonValue::String("1".to_owned()),
                );
            }
        });
        let JsonValue::Object(object) = &meta_json else {
            panic!("object");
        };
        assert!(object.contains_key("delivered_amount"));
    }
}

#[allow(dead_code)]
fn _keep_items_used(_entry: LedgerTxEntry<'_>) {}
