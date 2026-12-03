//! Transaction commands: tx, submit, sign, simulate, wallet-propose.

use serde_json::{Map, Value, json};

use crate::ledger::usage;
use crate::ui::{self, Tone};
use crate::{
    CliError, EXIT_FAILURE, EXIT_OK, KeyType, Rpc, SignArgs, SubmitArgs, call, report, show,
};

fn parse_tx_json(text: &str) -> Result<Value, CliError> {
    match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(CliError::usage("--tx-json must be a JSON object")),
        Err(error) => Err(CliError::usage(format!(
            "--tx-json is not valid JSON: {error}"
        ))),
    }
}

/// Secrets are only sent to a node on this machine: over a network anyone
/// on the path (or the remote operator) could take the account.
pub fn check_secret_target(rpc: &Rpc) -> Result<(), CliError> {
    if rpc.is_local() {
        ui::warn(
            "the secret is in this command line; it may be kept in shell history and is visible to other local users",
        );
        Ok(())
    } else {
        Err(CliError::new(format!(
            "refusing to send a secret to {}: only a node on this machine (127.0.0.1, ::1, localhost) may sign",
            rpc.url
        ))
        .with_hint("sign locally and submit the blob: `quaxar submit <tx_blob>`"))
    }
}

pub fn tx(rpc: &Rpc, id: &str, binary: bool) -> u8 {
    let mut params = Map::new();
    if id.len() == 16 {
        params.insert("ctid".to_owned(), json!(id));
    } else {
        params.insert("transaction".to_owned(), json!(id));
    }
    if binary {
        params.insert("binary".to_owned(), json!(true));
    }
    show(
        call(rpc, "tx", Value::Object(params), "Fetching transaction..."),
        render_tx,
    )
}

fn render_tx(result: &Value) {
    let tx = result.get("tx_json").unwrap_or(result);
    let meta = result
        .get("meta")
        .or_else(|| result.get("metaData"))
        .unwrap_or(&Value::Null);
    ui::header(&ui::field(tx, "TransactionType"));
    ui::kv(
        "Hash",
        &result
            .get("hash")
            .or_else(|| tx.get("hash"))
            .map_or("—".to_owned(), ui::value_text),
    );
    let outcome = ui::field(meta, "TransactionResult");
    let tone = if outcome == "tesSUCCESS" {
        Tone::Success
    } else {
        Tone::Danger
    };
    if meta.is_object() {
        ui::kv_tone("Result", &outcome, tone);
    } else if let Some(meta) = meta.as_str() {
        ui::kv("Meta (hex)", meta);
    }
    ui::kv("Account", &ui::field(tx, "Account"));
    if let Some(destination) = tx.get("Destination") {
        ui::kv("Destination", &ui::value_text(destination));
    }
    if let Some(amount) = tx.get("DeliverMax").or_else(|| tx.get("Amount")) {
        ui::kv("Amount", &ui::format_amount(amount));
    }
    if let Some(delivered) = meta.get("delivered_amount") {
        ui::kv("Delivered", &ui::format_amount(delivered));
    }
    if let Some(fee) = tx.get("Fee") {
        ui::kv("Fee", &format!("{} drops", ui::value_text(fee)));
    }
    ui::kv("Sequence", &ui::field(tx, "Sequence"));
    ui::kv(
        "Ledger",
        &result
            .get("ledger_index")
            .or_else(|| tx.get("ledger_index"))
            .map_or("—".to_owned(), ui::value_text),
    );
    ui::kv("Validated", &ui::field(result, "validated"));
    if let Some(date) = result.get("close_time_iso") {
        ui::kv("Closed", &ui::value_text(date));
    }
    if let Some(ctid) = result.get("ctid") {
        ui::kv("CTID", &ui::value_text(ctid));
    }
    if let Some(blob) = result
        .get("tx_blob")
        .or_else(|| result.get("tx"))
        .and_then(Value::as_str)
    {
        ui::kv("Blob", blob);
    }
}

/// Exit 0 when the node applied or queued the transaction.
pub fn submit_exit_code(result: &Value) -> u8 {
    match result["engine_result"].as_str() {
        Some("tesSUCCESS" | "terQUEUED") => EXIT_OK,
        _ => EXIT_FAILURE,
    }
}

fn render_submit(result: &Value) {
    let engine = ui::field(result, "engine_result");
    let tone = match engine.as_str() {
        "tesSUCCESS" => Tone::Success,
        "terQUEUED" => Tone::Warning,
        _ => Tone::Danger,
    };
    ui::status_line(tone, &engine, &ui::field(result, "engine_result_message"));
    ui::gap();
    let tx = &result["tx_json"];
    ui::kv("Hash", &ui::field(tx, "hash"));
    ui::kv("Type", &ui::field(tx, "TransactionType"));
    ui::kv("Account", &ui::field(tx, "Account"));
    ui::kv("Sequence", &ui::field(tx, "Sequence"));
    for key in ["accepted", "applied", "broadcast", "queued", "kept"] {
        if let Some(value) = result.get(key) {
            ui::kv(&ui::label_for(key), &ui::value_text(value));
        }
    }
    if let Some(index) = result.get("validated_ledger_index") {
        ui::kv("Validated ledger", &ui::value_text(index));
    }
    ui::gap();
    ui::note("check the final result with `quaxar tx <hash>` after the next validated ledger");
}

pub fn submit(rpc: &Rpc, args: &SubmitArgs) -> u8 {
    let mut params = Map::new();
    if let Some(tx_json) = &args.tx_json {
        if let Err(error) = check_secret_target(rpc) {
            return report(&error);
        }
        match parse_tx_json(tx_json) {
            Ok(tx_json) => {
                params.insert("tx_json".to_owned(), tx_json);
            }
            Err(error) => return usage(error),
        }
        params.insert(
            "secret".to_owned(),
            json!(args.secret.clone().unwrap_or_default()),
        );
    } else if let Some(blob) = &args.tx_blob {
        params.insert("tx_blob".to_owned(), json!(blob));
    }
    if args.fail_hard {
        params.insert("fail_hard".to_owned(), json!(true));
    }
    match call(rpc, "submit", Value::Object(params), "Submitting...") {
        Ok(result) => {
            if ui::json_mode() {
                ui::print_json(&result);
            } else {
                render_submit(&result);
            }
            submit_exit_code(&result)
        }
        Err(error) => report(&error),
    }
}

pub fn sign(rpc: &Rpc, args: &SignArgs) -> u8 {
    if let Err(error) = check_secret_target(rpc) {
        return report(&error);
    }
    let tx_json = match parse_tx_json(&args.tx_json) {
        Ok(tx_json) => tx_json,
        Err(error) => return usage(error),
    };
    let mut params = json!({"tx_json": tx_json, "secret": args.secret});
    if args.offline {
        params["offline"] = json!(true);
    }
    show(call(rpc, "sign", params, "Signing..."), |result| {
        ui::success("signed");
        ui::gap();
        ui::kv("Hash", &ui::field(&result["tx_json"], "hash"));
        ui::kv("Blob", &ui::field(result, "tx_blob"));
        ui::gap();
        ui::note("submit it with `quaxar submit <blob>`");
    })
}

pub fn simulate(rpc: &Rpc, tx: &str, binary: bool) -> u8 {
    let mut params = match serde_json::from_str::<Value>(tx) {
        Ok(value @ Value::Object(_)) => json!({"tx_json": value}),
        _ => json!({"tx_blob": tx}),
    };
    if binary {
        params["binary"] = json!(true);
    }
    show(call(rpc, "simulate", params, "Simulating..."), |result| {
        let engine = ui::field(result, "engine_result");
        let tone = if engine == "tesSUCCESS" {
            Tone::Success
        } else {
            Tone::Danger
        };
        ui::status_line(tone, &engine, &ui::field(result, "engine_result_message"));
        ui::gap();
        ui::kv("Applied", &ui::field(result, "applied"));
        ui::kv("Ledger", &ui::field(result, "ledger_index"));
        if let Some(meta) = result.get("meta").filter(|meta| meta.is_object()) {
            let nodes = meta["AffectedNodes"].as_array().map_or(0, Vec::len);
            ui::kv("Affected objects", &nodes.to_string());
        }
        ui::gap();
        ui::note("nothing was submitted");
    })
}

pub fn wallet_propose(rpc: &Rpc, key_type: Option<KeyType>, passphrase: Option<&str>) -> u8 {
    if !rpc.is_local() {
        ui::warn(&format!(
            "the new secret is created by {} and sent back over the network",
            rpc.url
        ));
    }
    let mut params = Map::new();
    if let Some(key_type) = key_type {
        params.insert(
            "key_type".to_owned(),
            json!(match key_type {
                KeyType::Secp256k1 => "secp256k1",
                KeyType::Ed25519 => "ed25519",
            }),
        );
    }
    if let Some(passphrase) = passphrase {
        params.insert("passphrase".to_owned(), json!(passphrase));
    }
    show(
        call(
            rpc,
            "wallet_propose",
            Value::Object(params),
            "Generating...",
        ),
        |result| {
            ui::header("New key pair");
            ui::kv("Address", &ui::field(result, "account_id"));
            ui::kv("Key type", &ui::field(result, "key_type"));
            ui::kv("Public key", &ui::field(result, "public_key"));
            ui::kv("Public key (hex)", &ui::field(result, "public_key_hex"));
            ui::kv("Seed", &ui::field(result, "master_seed"));
            ui::kv("Seed (hex)", &ui::field(result, "master_seed_hex"));
            ui::kv("Seed (words)", &ui::field(result, "master_key"));
            ui::gap();
            ui::note(
                "keep the seed private; the account exists only after it receives the reserve in XRP",
            );
            if let Some(warning) = result["warning"].as_str() {
                ui::warn(warning);
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_only_go_to_local_nodes() {
        assert!(check_secret_target(&Rpc::new("http://127.0.0.1:5005")).is_ok());
        let error = check_secret_target(&Rpc::new("https://s1.ripple.com:51234"))
            .expect_err("remote refused");
        assert!(error.message.contains("refusing"));
    }

    #[test]
    fn submit_exit_codes() {
        assert_eq!(
            submit_exit_code(&json!({"engine_result": "tesSUCCESS"})),
            EXIT_OK
        );
        assert_eq!(
            submit_exit_code(&json!({"engine_result": "terQUEUED"})),
            EXIT_OK
        );
        assert_eq!(
            submit_exit_code(&json!({"engine_result": "tefPAST_SEQ"})),
            EXIT_FAILURE
        );
        assert_eq!(submit_exit_code(&json!({})), EXIT_FAILURE);
    }
}
