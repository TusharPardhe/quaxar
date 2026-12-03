//! `quaxar account`: info, lines, offers, objects, nfts, channels,
//! currencies and tx.

use serde_json::{Map, Value, json};

use crate::ledger::{add_ledger, usage};
use crate::ui;
use crate::{AccountAction, CliError, LedgerArg, PageArgs, Rpc, call, show};

/// account_info flag bits (lsfXxx) with readable names.
const ACCOUNT_FLAGS: &[(u64, &str)] = &[
    (0x0001_0000, "PasswordSpent"),
    (0x0002_0000, "RequireDestTag"),
    (0x0004_0000, "RequireAuth"),
    (0x0008_0000, "DisallowXRP"),
    (0x0010_0000, "DisableMaster"),
    (0x0020_0000, "NoFreeze"),
    (0x0040_0000, "GlobalFreeze"),
    (0x0080_0000, "DefaultRipple"),
    (0x0100_0000, "DepositAuth"),
    (0x0200_0000, "AMM"),
    (0x0400_0000, "DisallowIncomingNFTokenOffer"),
    (0x0800_0000, "DisallowIncomingCheck"),
    (0x1000_0000, "DisallowIncomingPayChan"),
    (0x2000_0000, "DisallowIncomingTrustline"),
    (0x4000_0000, "AllowTrustLineLocking"),
    (0x8000_0000, "AllowTrustLineClawback"),
];

pub fn flag_names(flags: u64) -> Vec<&'static str> {
    ACCOUNT_FLAGS
        .iter()
        .filter(|(bit, _)| flags & bit != 0)
        .map(|(_, name)| *name)
        .collect()
}

fn decode_hex_text(hex_text: &str) -> Option<String> {
    let bytes = hex::decode(hex_text).ok()?;
    String::from_utf8(bytes).ok()
}

/// A marker from the command line: JSON object (account_tx) or a string.
pub fn parse_marker(marker: &str) -> Value {
    match serde_json::from_str::<Value>(marker) {
        Ok(value @ Value::Object(_)) => value,
        _ => Value::String(marker.to_owned()),
    }
}

fn base_params(address: &str, ledger: &LedgerArg) -> Result<Map<String, Value>, CliError> {
    let mut params = Map::new();
    params.insert("account".to_owned(), json!(address));
    add_ledger(&mut params, ledger)?;
    Ok(params)
}

fn page_params(address: &str, page: &PageArgs) -> Result<Map<String, Value>, CliError> {
    let mut params = base_params(address, &page.ledger)?;
    if let Some(limit) = page.limit {
        params.insert("limit".to_owned(), json!(limit));
    }
    if let Some(marker) = &page.marker {
        params.insert("marker".to_owned(), parse_marker(marker));
    }
    Ok(params)
}

/// The request for one `account` action: (method, params).
pub fn request(action: &AccountAction) -> Result<(&'static str, Value), CliError> {
    Ok(match action {
        AccountAction::Info { address, ledger } => {
            ("account_info", Value::Object(base_params(address, ledger)?))
        }
        AccountAction::Lines {
            address,
            peer,
            page,
        } => {
            let mut params = page_params(address, page)?;
            if let Some(peer) = peer {
                params.insert("peer".to_owned(), json!(peer));
            }
            ("account_lines", Value::Object(params))
        }
        AccountAction::Offers { address, page } => {
            ("account_offers", Value::Object(page_params(address, page)?))
        }
        AccountAction::Objects {
            address,
            object_type,
            page,
        } => {
            let mut params = page_params(address, page)?;
            if let Some(kind) = object_type {
                params.insert("type".to_owned(), json!(kind));
            }
            ("account_objects", Value::Object(params))
        }
        AccountAction::Nfts { address, page } => {
            ("account_nfts", Value::Object(page_params(address, page)?))
        }
        AccountAction::Channels {
            address,
            destination,
            page,
        } => {
            let mut params = page_params(address, page)?;
            if let Some(destination) = destination {
                params.insert("destination_account".to_owned(), json!(destination));
            }
            ("account_channels", Value::Object(params))
        }
        AccountAction::Currencies { address, ledger } => (
            "account_currencies",
            Value::Object(base_params(address, ledger)?),
        ),
        AccountAction::Tx {
            address,
            ledger_min,
            ledger_max,
            forward,
            page,
        } => {
            let mut params = page_params(address, page)?;
            if page.ledger.ledger.is_none() {
                params.insert(
                    "ledger_index_min".to_owned(),
                    json!(ledger_min.unwrap_or(-1)),
                );
                params.insert(
                    "ledger_index_max".to_owned(),
                    json!(ledger_max.unwrap_or(-1)),
                );
            }
            if *forward {
                params.insert("forward".to_owned(), json!(true));
            }
            ("account_tx", Value::Object(params))
        }
    })
}

pub fn run(rpc: &Rpc, action: AccountAction) -> u8 {
    let (method, params) = match request(&action) {
        Ok(request) => request,
        Err(error) => return usage(error),
    };
    let result = call(rpc, method, params, "Fetching account...");
    show(result, |result| match &action {
        AccountAction::Info { .. } => render_info(result),
        AccountAction::Lines { .. } => render_lines(result),
        AccountAction::Offers { .. } => render_offers(result),
        AccountAction::Objects { .. } => render_objects(result),
        AccountAction::Nfts { .. } => render_nfts(result),
        AccountAction::Channels { .. } => render_channels(result),
        AccountAction::Currencies { .. } => render_currencies(result),
        AccountAction::Tx { .. } => render_tx(result),
    })
}

fn ledger_note(result: &Value) {
    let ledger = result
        .get("ledger_index")
        .or_else(|| result.get("ledger_current_index"))
        .map(ui::value_text);
    if let Some(ledger) = ledger {
        let validated = if result["validated"].as_bool() == Some(true) {
            "validated"
        } else {
            "not validated"
        };
        ui::note(&format!("ledger {ledger} ({validated})"));
    }
}

fn marker_note(result: &Value) {
    if let Some(marker) = result.get("marker") {
        let marker = match marker {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        ui::gap();
        ui::note(&format!("more results: add --marker '{marker}'"));
    }
}

fn list<'a>(result: &'a Value, key: &str) -> &'a [Value] {
    result[key].as_array().map_or(&[], Vec::as_slice)
}

fn render_info(result: &Value) {
    let data = &result["account_data"];
    ui::header("Account");
    ui::kv("Address", &ui::field(data, "Account"));
    ui::kv("Balance", &ui::format_drops(&data["Balance"]));
    ui::kv("Sequence", &ui::field(data, "Sequence"));
    ui::kv("Owner count", &ui::field(data, "OwnerCount"));
    let flags = data["Flags"].as_u64().unwrap_or(0);
    let names = flag_names(flags);
    ui::kv(
        "Flags",
        &if names.is_empty() {
            format!("{flags:#x}")
        } else {
            format!("{flags:#x} ({})", names.join(", "))
        },
    );
    if let Some(key) = data["RegularKey"].as_str() {
        ui::kv("Regular key", key);
    }
    if let Some(domain) = data["Domain"].as_str() {
        ui::kv(
            "Domain",
            &decode_hex_text(domain).unwrap_or_else(|| domain.to_owned()),
        );
    }
    if let Some(tick) = data["TickSize"].as_u64() {
        ui::kv("Tick size", &tick.to_string());
    }
    if let Some(rate) = data["TransferRate"].as_u64() {
        ui::kv("Transfer rate", &format!("{:.4}", rate as f64 / 1e9));
    }
    ui::kv("Last transaction", &ui::field(data, "PreviousTxnID"));
    if let Some(queue) = result["queue_data"].as_object() {
        ui::kv(
            "Queued txs",
            &queue
                .get("txn_count")
                .map_or("0".to_owned(), ui::value_text),
        );
    }
    ui::gap();
    ledger_note(result);
}

fn render_lines(result: &Value) {
    let lines = list(result, "lines");
    ui::header_with("Trust lines", &format!("{} lines", lines.len()));
    if lines.is_empty() {
        ui::note("no trust lines");
    } else {
        let mut table = ui::table([
            "Peer",
            "Currency",
            "Balance",
            "Limit",
            "Peer limit",
            "Flags",
        ]);
        for line in lines {
            let mut flags = Vec::new();
            for (key, name) in [
                ("no_ripple", "no-ripple"),
                ("no_ripple_peer", "peer-no-ripple"),
                ("freeze", "frozen"),
                ("freeze_peer", "peer-frozen"),
                ("authorized", "authorized"),
            ] {
                if line[key].as_bool() == Some(true) {
                    flags.push(name);
                }
            }
            table.add_row(vec![
                ui::field(line, "account"),
                ui::field(line, "currency"),
                ui::field(line, "balance"),
                ui::field(line, "limit"),
                ui::field(line, "limit_peer"),
                flags.join(" "),
            ]);
        }
        ui::align_right(&mut table, &[2, 3, 4]);
        ui::print_table(&table);
    }
    marker_note(result);
}

fn render_offers(result: &Value) {
    let offers = list(result, "offers");
    ui::header_with("Offers", &format!("{} offers", offers.len()));
    if offers.is_empty() {
        ui::note("no offers");
    } else {
        let mut table = ui::table(["Seq", "Taker gets", "Taker pays", "Quality"]);
        for offer in offers {
            table.add_row(vec![
                ui::field(offer, "seq"),
                ui::format_amount(&offer["taker_gets"]),
                ui::format_amount(&offer["taker_pays"]),
                ui::field(offer, "quality"),
            ]);
        }
        ui::align_right(&mut table, &[0]);
        ui::print_table(&table);
    }
    marker_note(result);
}

fn render_objects(result: &Value) {
    let objects = list(result, "account_objects");
    ui::header_with("Objects", &format!("{} objects", objects.len()));
    if objects.is_empty() {
        ui::note("no objects");
    } else {
        let mut table = ui::table(["Type", "Index", "Detail"]);
        for object in objects {
            let detail = match object["LedgerEntryType"].as_str() {
                Some("RippleState") => format!(
                    "{} {}",
                    ui::field(&object["Balance"], "value"),
                    ui::field(&object["Balance"], "currency")
                ),
                Some("Offer") => format!(
                    "gets {} pays {}",
                    ui::format_amount(&object["TakerGets"]),
                    ui::format_amount(&object["TakerPays"])
                ),
                Some("Escrow") | Some("PayChannel") | Some("Check") => {
                    format!("to {}", ui::field(object, "Destination"))
                }
                _ => String::new(),
            };
            table.add_row(vec![
                ui::field(object, "LedgerEntryType"),
                ui::field(object, "index"),
                detail,
            ]);
        }
        ui::print_table(&table);
    }
    marker_note(result);
}

fn render_nfts(result: &Value) {
    let nfts = list(result, "account_nfts");
    ui::header_with("NFTs", &format!("{} tokens", nfts.len()));
    if nfts.is_empty() {
        ui::note("no NFTs");
    } else {
        let mut table = ui::table(["Token ID", "Issuer", "Taxon", "Serial", "URI"]);
        for nft in nfts {
            let uri = nft["URI"]
                .as_str()
                .map(|uri| decode_hex_text(uri).unwrap_or_else(|| uri.to_owned()))
                .unwrap_or_else(|| "—".to_owned());
            table.add_row(vec![
                ui::field(nft, "NFTokenID"),
                ui::field(nft, "Issuer"),
                ui::field(nft, "NFTokenTaxon"),
                ui::field(nft, "nft_serial"),
                uri,
            ]);
        }
        ui::print_table(&table);
    }
    marker_note(result);
}

fn render_channels(result: &Value) {
    let channels = list(result, "channels");
    ui::header_with("Payment channels", &format!("{} channels", channels.len()));
    if channels.is_empty() {
        ui::note("no channels");
    } else {
        let mut table = ui::table([
            "Channel",
            "Destination",
            "Amount",
            "Balance",
            "Settle delay",
        ]);
        for channel in channels {
            table.add_row(vec![
                ui::field(channel, "channel_id"),
                ui::field(channel, "destination_account"),
                ui::format_drops(&channel["amount"]),
                ui::format_drops(&channel["balance"]),
                channel["settle_delay"]
                    .as_u64()
                    .map_or("—".to_owned(), ui::format_duration),
            ]);
        }
        ui::align_right(&mut table, &[2, 3]);
        ui::print_table(&table);
    }
    marker_note(result);
}

fn render_currencies(result: &Value) {
    ui::header("Currencies");
    let names = |key: &str| {
        let items = list(result, key);
        if items.is_empty() {
            "none".to_owned()
        } else {
            items
                .iter()
                .map(ui::value_text)
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    ui::kv("Can receive", &names("receive_currencies"));
    ui::kv("Can send", &names("send_currencies"));
    ui::gap();
    ledger_note(result);
}

fn render_tx(result: &Value) {
    let txs = list(result, "transactions");
    ui::header_with(
        "Transactions",
        &format!(
            "{} shown · ledgers {} to {}",
            txs.len(),
            ui::field(result, "ledger_index_min"),
            ui::field(result, "ledger_index_max")
        ),
    );
    if txs.is_empty() {
        ui::note("no transactions in this range");
    } else {
        let mut table = ui::table(["Ledger", "Type", "Result", "Counterparty", "Amount", "Hash"]);
        for entry in txs {
            let tx = entry
                .get("tx_json")
                .or_else(|| entry.get("tx"))
                .unwrap_or(entry);
            let meta = entry.get("meta").unwrap_or(&Value::Null);
            let hash = entry
                .get("hash")
                .or_else(|| tx.get("hash"))
                .map_or("—".to_owned(), ui::value_text);
            let amount = tx
                .get("DeliverMax")
                .or_else(|| tx.get("Amount"))
                .map_or(String::new(), ui::format_amount);
            table.add_row(vec![
                entry
                    .get("ledger_index")
                    .or_else(|| tx.get("ledger_index"))
                    .map_or("—".to_owned(), ui::value_text),
                ui::field(tx, "TransactionType"),
                ui::field(meta, "TransactionResult"),
                tx.get("Destination")
                    .map_or_else(String::new, ui::value_text),
                amount,
                hash,
            ]);
        }
        ui::align_right(&mut table, &[0]);
        ui::print_table(&table);
    }
    marker_note(result);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_are_named() {
        assert_eq!(
            flag_names(0x0080_0000 | 0x0100_0000),
            vec!["DefaultRipple", "DepositAuth"]
        );
        assert!(flag_names(0).is_empty());
    }

    #[test]
    fn markers_keep_objects() {
        assert_eq!(
            parse_marker(r#"{"ledger":5,"seq":1}"#),
            json!({"ledger": 5, "seq": 1})
        );
        assert_eq!(parse_marker("abc,def"), json!("abc,def"));
    }

    #[test]
    fn requests_map_to_rippled_params() {
        let page = PageArgs {
            limit: Some(5),
            marker: Some("m".to_owned()),
            ledger: LedgerArg {
                ledger: Some("validated".to_owned()),
            },
        };
        let (method, params) = request(&AccountAction::Lines {
            address: "rA".to_owned(),
            peer: Some("rB".to_owned()),
            page,
        })
        .unwrap();
        assert_eq!(method, "account_lines");
        assert_eq!(
            params,
            json!({"account": "rA", "peer": "rB", "limit": 5, "marker": "m", "ledger_index": "validated"})
        );

        let (method, params) = request(&AccountAction::Tx {
            address: "rA".to_owned(),
            ledger_min: None,
            ledger_max: Some(100),
            forward: true,
            page: PageArgs::default(),
        })
        .unwrap();
        assert_eq!(method, "account_tx");
        assert_eq!(
            params,
            json!({"account": "rA", "ledger_index_min": -1, "ledger_index_max": 100, "forward": true})
        );

        let (method, params) = request(&AccountAction::Objects {
            address: "rA".to_owned(),
            object_type: Some("offer".to_owned()),
            page: PageArgs::default(),
        })
        .unwrap();
        assert_eq!(method, "account_objects");
        assert_eq!(params["type"], "offer");
    }
}
