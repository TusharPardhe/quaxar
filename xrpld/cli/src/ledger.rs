//! Ledger commands: ledger, ledger-closed, ledger-current, ledger-header,
//! ledger-entry, ledger-accept, ledger-request.

use serde_json::{Map, Value, json};

use crate::ui;
use crate::{CliError, EXIT_USAGE, LedgerArg, LedgerEntryArgs, Rpc, call, report, show};

/// A ledger selector as RPC fields: `validated|current|closed`, a 64-hex
/// hash or a sequence number.
pub fn ledger_selector(selector: &str) -> Result<(&'static str, Value), CliError> {
    match selector {
        "validated" | "current" | "closed" => Ok(("ledger_index", json!(selector))),
        _ if selector.len() == 64 && selector.chars().all(|c| c.is_ascii_hexdigit()) => {
            Ok(("ledger_hash", json!(selector)))
        }
        _ => selector
            .parse::<u32>()
            .map(|seq| ("ledger_index", json!(seq)))
            .map_err(|_| {
                CliError::usage(format!(
                    "`{selector}` is not a ledger: use a sequence, a 64-hex hash, validated, current or closed"
                ))
            }),
    }
}

/// Add `--ledger` to request params.
pub fn add_ledger(params: &mut Map<String, Value>, ledger: &LedgerArg) -> Result<(), CliError> {
    if let Some(selector) = &ledger.ledger {
        let (key, value) = ledger_selector(selector)?;
        params.insert(key.to_owned(), value);
    }
    Ok(())
}

/// Report a usage error and return exit code 2.
pub fn usage(error: CliError) -> u8 {
    report(&error);
    EXIT_USAGE
}

fn ledger_summary(ledger: &Value, validated: Option<bool>) {
    ui::kv("Sequence", &ui::field(ledger, "ledger_index"));
    ui::kv("Hash", &ui::field(ledger, "ledger_hash"));
    ui::kv("Parent hash", &ui::field(ledger, "parent_hash"));
    ui::kv("Close time", &ui::field(ledger, "close_time_human"));
    if let Some(validated) = validated {
        ui::kv("Validated", if validated { "yes" } else { "no" });
    }
    ui::kv("Closed", &ui::field(ledger, "closed"));
    if let Some(coins) = ledger.get("total_coins") {
        ui::kv("Total XRP", &ui::format_drops(coins));
    }
    ui::kv("Transaction hash", &ui::field(ledger, "transaction_hash"));
    ui::kv("State hash", &ui::field(ledger, "account_hash"));
}

pub fn ledger(rpc: &Rpc, selector: Option<&str>, transactions: bool) -> u8 {
    let mut params = Map::new();
    let (key, value) = match ledger_selector(selector.unwrap_or("validated")) {
        Ok(selector) => selector,
        Err(error) => return usage(error),
    };
    params.insert(key.to_owned(), value);
    if transactions {
        params.insert("transactions".to_owned(), json!(true));
        params.insert("expand".to_owned(), json!(true));
    }
    show(
        call(rpc, "ledger", Value::Object(params), "Fetching ledger..."),
        |result| {
            let ledger = &result["ledger"];
            ui::header("Ledger");
            ledger_summary(ledger, result["validated"].as_bool());
            if transactions {
                let empty = Vec::new();
                let txs = ledger["transactions"].as_array().unwrap_or(&empty);
                ui::gap();
                ui::header_with("Transactions", &format!("{}", txs.len()));
                if txs.is_empty() {
                    ui::note("no transactions");
                    return;
                }
                let mut table = ui::table(["#", "Type", "Account", "Result", "Hash"]);
                for (index, tx) in txs.iter().enumerate() {
                    let tx_json = tx.get("tx_json").unwrap_or(tx);
                    let meta = tx
                        .get("meta")
                        .or_else(|| tx.get("metaData"))
                        .unwrap_or(&Value::Null);
                    table.add_row(vec![
                        (index + 1).to_string(),
                        ui::field(tx_json, "TransactionType"),
                        ui::field(tx_json, "Account"),
                        ui::field(meta, "TransactionResult"),
                        tx.get("hash")
                            .or_else(|| tx_json.get("hash"))
                            .map_or_else(|| ui::value_text(tx), ui::value_text),
                    ]);
                }
                ui::align_right(&mut table, &[0]);
                ui::print_table(&table);
            }
        },
    )
}

pub fn ledger_closed(rpc: &Rpc) -> u8 {
    show(
        call(rpc, "ledger_closed", json!({}), "Fetching..."),
        |result| {
            ui::header("Last closed ledger");
            ui::kv("Sequence", &ui::field(result, "ledger_index"));
            ui::kv("Hash", &ui::field(result, "ledger_hash"));
        },
    )
}

pub fn ledger_current(rpc: &Rpc) -> u8 {
    show(
        call(rpc, "ledger_current", json!({}), "Fetching..."),
        |result| {
            ui::kv("Current ledger", &ui::field(result, "ledger_current_index"));
        },
    )
}

pub fn ledger_header(rpc: &Rpc, selector: Option<&str>) -> u8 {
    let (key, value) = match ledger_selector(selector.unwrap_or("validated")) {
        Ok(selector) => selector,
        Err(error) => return usage(error),
    };
    show(
        call(rpc, "ledger_header", json!({ key: value }), "Fetching..."),
        |result| {
            ui::header("Ledger header");
            ledger_summary(&result["ledger"], result["validated"].as_bool());
            if let Some(data) = result["ledger_data"].as_str() {
                ui::kv("Header (hex)", data);
            }
        },
    )
}

/// Build `ledger_entry` params from the selector flags.
pub fn ledger_entry_params(args: &LedgerEntryArgs) -> Result<Value, CliError> {
    let mut params = Map::new();
    let mut selectors = 0;
    if let Some(index) = &args.index {
        selectors += 1;
        params.insert("index".to_owned(), json!(index));
    }
    if let Some(account) = &args.account_root {
        selectors += 1;
        params.insert("account_root".to_owned(), json!(account));
    }
    if let Some(offer) = &args.offer {
        selectors += 1;
        let seq = offer[1].parse::<u32>().map_err(|_| {
            CliError::usage(format!("offer sequence `{}` is not a number", offer[1]))
        })?;
        params.insert("offer".to_owned(), json!({"account": offer[0], "seq": seq}));
    }
    if let Some(state) = &args.ripple_state {
        selectors += 1;
        params.insert(
            "ripple_state".to_owned(),
            json!({"accounts": [state[0], state[1]], "currency": state[2]}),
        );
    }
    if let Some(owner) = &args.directory {
        selectors += 1;
        params.insert("directory".to_owned(), json!({"owner": owner}));
    }
    if selectors != 1 {
        return Err(CliError::usage(
            "give exactly one of --index, --account-root, --offer, --ripple-state, --directory",
        ));
    }
    if args.binary {
        params.insert("binary".to_owned(), json!(true));
    }
    add_ledger(&mut params, &args.ledger)?;
    Ok(Value::Object(params))
}

pub fn ledger_entry(rpc: &Rpc, args: &LedgerEntryArgs) -> u8 {
    let params = match ledger_entry_params(args) {
        Ok(params) => params,
        Err(error) => return usage(error),
    };
    show(call(rpc, "ledger_entry", params, "Fetching..."), |result| {
        let node = &result["node"];
        ui::header(&format!(
            "{}",
            node.get("LedgerEntryType")
                .map_or_else(|| "Ledger entry".to_owned(), ui::value_text)
        ));
        ui::kv("Index", &ui::field(result, "index"));
        ui::kv(
            "Ledger",
            &result
                .get("ledger_index")
                .or_else(|| result.get("ledger_current_index"))
                .map_or("—".to_owned(), ui::value_text),
        );
        ui::kv("Validated", &ui::field(result, "validated"));
        if let Some(binary) = result["node_binary"].as_str() {
            ui::kv("Binary", binary);
        }
        if node.is_object() {
            ui::gap();
            ui::tree(node);
        }
    })
}

pub fn ledger_accept(rpc: &Rpc) -> u8 {
    show(
        call(rpc, "ledger_accept", json!({}), "Closing ledger..."),
        |result| {
            let current = result["ledger_current_index"].as_u64();
            match current {
                Some(current) => ui::success(&format!(
                    "closed ledger {}; the open ledger is now {}",
                    ui::format_number(current.saturating_sub(1)),
                    ui::format_number(current)
                )),
                None => ui::success("ledger closed"),
            }
        },
    )
}

pub fn ledger_request(rpc: &Rpc, selector: &str) -> u8 {
    let params = if selector.len() == 64 {
        json!({"ledger_hash": selector})
    } else {
        match selector.parse::<u32>() {
            Ok(seq) => json!({"ledger_index": seq}),
            Err(_) => {
                return usage(CliError::usage(format!(
                    "`{selector}` is not a ledger sequence or 64-hex hash"
                )));
            }
        }
    };
    show(
        call(rpc, "ledger_request", params, "Requesting..."),
        |result| {
            if let Some(ledger) = result.get("ledger") {
                ui::header("Ledger available");
                ledger_summary(ledger, None);
            } else {
                ui::header("Ledger request");
                ui::tree(result);
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors() {
        assert_eq!(
            ledger_selector("validated").unwrap(),
            ("ledger_index", json!("validated"))
        );
        assert_eq!(
            ledger_selector("123").unwrap(),
            ("ledger_index", json!(123))
        );
        let hash = "A".repeat(64);
        assert_eq!(
            ledger_selector(&hash).unwrap(),
            ("ledger_hash", json!(hash))
        );
        assert!(ledger_selector("latest").is_err());
    }

    fn entry_args() -> LedgerEntryArgs {
        LedgerEntryArgs {
            index: None,
            account_root: None,
            offer: None,
            ripple_state: None,
            directory: None,
            binary: false,
            ledger: LedgerArg::default(),
        }
    }

    #[test]
    fn ledger_entry_needs_exactly_one_selector() {
        assert!(ledger_entry_params(&entry_args()).is_err());
        let mut args = entry_args();
        args.account_root = Some("rA".to_owned());
        args.ledger.ledger = Some("validated".to_owned());
        assert_eq!(
            ledger_entry_params(&args).unwrap(),
            json!({"account_root": "rA", "ledger_index": "validated"})
        );
        args.index = Some("AB".to_owned());
        assert!(ledger_entry_params(&args).is_err());

        let mut offer = entry_args();
        offer.offer = Some(vec!["rA".to_owned(), "7".to_owned()]);
        assert_eq!(
            ledger_entry_params(&offer).unwrap(),
            json!({"offer": {"account": "rA", "seq": 7}})
        );
        let mut state = entry_args();
        state.ripple_state = Some(vec!["rA".into(), "rB".into(), "USD".into()]);
        assert_eq!(
            ledger_entry_params(&state).unwrap(),
            json!({"ripple_state": {"accounts": ["rA", "rB"], "currency": "USD"}})
        );
    }
}
