//! RPC client-side request shapers aligned with the reference implementation.

use std::collections::BTreeMap;

use protocol::{JsonValue, parse_base58_account_id};

use crate::status::{RpcErrorCode, Status};

pub fn create_http_post(
    host: &str,
    path: &str,
    body: &str,
    headers: &BTreeMap<String, String>,
) -> String {
    let mut request = String::new();
    let request_path = if path.is_empty() { "/" } else { path };
    request.push_str(&format!("POST {request_path} HTTP/1.0\r\n"));
    request.push_str("User-Agent: quaxar-json-rpc/v1\r\n");
    request.push_str(&format!("Host: {host}\r\n"));
    request.push_str("Content-Type: application/json\r\n");
    request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    request.push_str("Accept: application/json\r\n");
    for (key, value) in headers {
        request.push_str(key);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    request
}

/// rippled RPCCall `kCommandArray`: command name, minimum and maximum
/// positional parameters (`None` = unlimited). Sorted by name.
pub const RPC_CLI_COMMANDS: &[(&str, usize, Option<usize>)] = &[
    ("account_channels", 1, Some(3)),
    ("account_currencies", 1, Some(3)),
    ("account_info", 1, Some(3)),
    ("account_lines", 1, Some(5)),
    ("account_nfts", 1, Some(5)),
    ("account_objects", 1, Some(5)),
    ("account_offers", 1, Some(4)),
    ("account_tx", 1, Some(8)),
    ("amm_info", 1, Some(2)),
    ("book_changes", 1, Some(1)),
    ("book_offers", 2, Some(7)),
    ("can_delete", 0, Some(1)),
    ("channel_authorize", 3, Some(4)),
    ("channel_verify", 4, Some(4)),
    ("connect", 1, Some(2)),
    ("consensus_info", 0, Some(0)),
    ("deposit_authorized", 2, Some(11)),
    ("feature", 0, Some(2)),
    ("fetch_info", 0, Some(1)),
    ("gateway_balances", 1, None),
    ("get_counts", 0, Some(1)),
    ("internal", 1, None),
    ("json", 2, Some(2)),
    ("json2", 1, Some(1)),
    ("ledger", 0, Some(2)),
    ("ledger_accept", 0, Some(0)),
    ("ledger_closed", 0, Some(0)),
    ("ledger_current", 0, Some(0)),
    ("ledger_entry", 1, Some(2)),
    ("ledger_header", 1, Some(1)),
    ("ledger_request", 1, Some(1)),
    ("log_level", 0, Some(2)),
    ("logrotate", 0, Some(0)),
    ("manifest", 1, Some(1)),
    ("owner_info", 1, Some(3)),
    ("path_find", 0, None),
    ("peer_reservations_add", 1, Some(2)),
    ("peer_reservations_del", 1, Some(1)),
    ("peer_reservations_list", 0, Some(0)),
    ("peers", 0, Some(0)),
    ("ping", 0, Some(0)),
    ("print", 0, Some(1)),
    ("random", 0, Some(0)),
    ("ripple_path_find", 1, Some(2)),
    ("server_definitions", 0, Some(1)),
    ("server_info", 0, Some(1)),
    ("server_state", 0, Some(1)),
    ("sign", 2, Some(4)),
    ("sign_for", 3, Some(4)),
    ("simulate", 1, Some(2)),
    ("stop", 0, Some(0)),
    ("submit", 1, Some(4)),
    ("submit_multisigned", 1, Some(1)),
    ("subscribe", 0, None),
    ("transaction_entry", 2, Some(2)),
    ("tx", 1, Some(4)),
    ("tx_history", 1, Some(1)),
    ("unl_list", 0, Some(0)),
    ("unsubscribe", 0, None),
    ("validation_create", 0, Some(1)),
    ("validator_info", 0, Some(0)),
    ("vault_info", 1, Some(2)),
    ("version", 0, Some(0)),
    ("wallet_propose", 0, Some(1)),
];

/// True when `name` is a command rippled's command-line client knows.
pub fn is_rpc_cli_command(name: &str) -> bool {
    RPC_CLI_COMMANDS
        .binary_search_by(|(command, _, _)| command.cmp(&name))
        .is_ok()
}

type Object = BTreeMap<String, JsonValue>;

fn string(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

/// rippled `jvParseLedger`: keyword, 64-char hash, or a ledger number
/// (`lexicalCast<uint32_t>`, which yields 0 for a bad number).
fn parse_ledger(request: &mut Object, value: &str) {
    match value {
        "current" | "closed" | "validated" => {
            request.insert("ledger_index".to_owned(), string(value));
        }
        _ if value.len() == 64 => {
            request.insert("ledger_hash".to_owned(), string(value));
        }
        _ => {
            request.insert(
                "ledger_index".to_owned(),
                JsonValue::Unsigned(u64::from(value.parse::<u32>().unwrap_or(0))),
            );
        }
    }
}

/// rippled `parseLedgerId`: a 64-char hash or a ledger number.
fn parse_ledger_id(request: &mut Object, value: &str) {
    if value.len() == 64 {
        request.insert("ledger_hash".to_owned(), string(value));
    } else {
        request.insert(
            "ledger_index".to_owned(),
            JsonValue::Unsigned(u64::from(value.parse::<u32>().unwrap_or(0))),
        );
    }
}

/// rippled `jvParseCurrencyIssuer`: `XRP`, `USD` or `USD/rIssuer`.
fn parse_currency_issuer(value: &str) -> Result<JsonValue, Status> {
    let (currency, issuer) = match value.split_once('/') {
        Some((currency, issuer)) => (currency, Some(issuer)),
        None => (value, None),
    };
    let currency_ok = currency.chars().count() == 3
        && currency
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "[]<>(){}|?!@#$%^&*".contains(c));
    if !currency_ok || issuer.is_some_and(str::is_empty) {
        return Err(Status::make_param_error(format!(
            "Invalid currency/issuer '{value}'"
        )));
    }
    let mut object = Object::new();
    object.insert("currency".to_owned(), string(currency));
    if let Some(issuer) = issuer {
        object.insert("issuer".to_owned(), string(issuer));
    }
    Ok(JsonValue::Object(object))
}

/// rippled `validPublicKey`: base58 of the given type, or hex of a valid key.
fn valid_public_key(value: &str, token_type: protocol::TokenType) -> bool {
    if protocol::decode_base58_token(value, token_type).is_some_and(|bytes| bytes.len() == 33) {
        return true;
    }
    let Ok(bytes) = hex::decode(value) else {
        return false;
    };
    bytes.len() == 33 && matches!(bytes[0], 0x02 | 0x03 | 0xED)
}

fn is_account(value: &str) -> bool {
    parse_base58_account_id(value).is_some()
}

/// A string argument converted to a number (rippled `asInt`/`asUInt`, which
/// throw on non-numeric input; the client reports that as `internal`).
fn number<T: std::str::FromStr>(value: &str) -> Result<T, Status> {
    value.parse::<T>().map_err(|_| {
        Status::with_message(
            RpcErrorCode::Internal,
            format!("bad lexical cast: '{value}' is not a number"),
        )
    })
}

fn parse_json_arg(value: &str) -> Option<JsonValue> {
    serde_json::from_str::<JsonValue>(value).ok()
}

fn params_array(params: &[String]) -> JsonValue {
    JsonValue::Array(params.iter().map(|p| string(p)).collect())
}

/// rippled `RPCParser::parseCommand` + `rpcCmdToJson`: turn command-line
/// arguments (`[method, p1, p2, ...]`) into the request parameters object
/// the client sends as `{"method": method, "params": [object]}`.
///
/// Unknown commands pass through unchanged (rippled `parseAsIs`). A wrong
/// parameter count is `badSyntax`, as in rippled.
pub fn rpc_cmd_to_json(args: &[String], api_version: u32) -> Result<JsonValue, Status> {
    let Some(method) = args.first() else {
        return Err(Status::new(RpcErrorCode::BadSyntax));
    };
    let params = &args[1..];
    if let Some((_, min, max)) = RPC_CLI_COMMANDS
        .iter()
        .find(|(command, _, _)| command == method)
        && (params.len() < *min || max.is_some_and(|max| params.len() > max))
    {
        return Err(Status::new(RpcErrorCode::BadSyntax));
    }

    let mut request = parse_command(method, params)?;
    if let JsonValue::Object(object) = &mut request {
        object
            .entry("api_version".to_owned())
            .or_insert(JsonValue::Unsigned(u64::from(api_version)));
    }
    Ok(request)
}

fn parse_command(method: &str, params: &[String]) -> Result<JsonValue, Status> {
    let mut request = Object::new();
    let p = |index: usize| params.get(index).map(String::as_str);
    match method {
        "account_info" | "account_currencies" | "account_nfts" | "account_objects"
        | "account_offers" | "owner_info" => {
            // rippled parseAccountRaw1: the ledger is used only when exactly
            // two parameters are given.
            if !is_account(&params[0]) {
                return Err(Status::new(RpcErrorCode::ActMalformed));
            }
            request.insert("account".to_owned(), string(&params[0]));
            if params.len() == 2 {
                parse_ledger(&mut request, &params[1]);
            }
        }
        "account_lines" | "account_channels" => {
            let field = if method == "account_lines" {
                "peer"
            } else {
                "destination_account"
            };
            if !is_account(&params[0]) {
                return Err(Status::new(RpcErrorCode::ActMalformed));
            }
            request.insert("account".to_owned(), string(&params[0]));
            if let Some(peer) = p(1)
                && !peer.is_empty()
            {
                if !is_account(peer) {
                    return Err(Status::new(RpcErrorCode::ActMalformed));
                }
                request.insert(field.to_owned(), string(peer));
            }
            if let Some(ledger) = p(2) {
                parse_ledger(&mut request, ledger);
            }
        }
        "account_tx" => parse_account_tx(&mut request, params)?,
        "book_offers" => {
            request.insert("taker_pays".to_owned(), parse_currency_issuer(&params[0])?);
            request.insert("taker_gets".to_owned(), parse_currency_issuer(&params[1])?);
            if let Some(issuer) = p(2) {
                request.insert("issuer".to_owned(), string(issuer));
            }
            if let Some(ledger) = p(3) {
                parse_ledger(&mut request, ledger);
            }
            if let Some(limit) = p(4) {
                let limit = limit
                    .parse::<i64>()
                    .map_err(|_| Status::invalid_field_error("limit"))?;
                if limit > 0 {
                    request.insert("limit".to_owned(), JsonValue::Signed(limit));
                }
            }
            if let Some(proof) = p(5) {
                let proof = proof
                    .parse::<i64>()
                    .map_err(|_| Status::invalid_field_error("proof"))?;
                if proof != 0 {
                    request.insert("proof".to_owned(), JsonValue::Bool(true));
                }
            }
            if params.len() == 7 {
                request.insert("marker".to_owned(), string(&params[6]));
            }
        }
        "book_changes" | "ledger_header" | "ledger_request" => {
            parse_ledger_id(&mut request, &params[0]);
        }
        "can_delete" => {
            if let Some(value) = p(0) {
                if value.chars().all(|c| c.is_ascii_digit()) {
                    request.insert(
                        "can_delete".to_owned(),
                        JsonValue::Unsigned(number::<u32>(value)?.into()),
                    );
                } else {
                    request.insert("can_delete".to_owned(), string(value));
                }
            }
        }
        "channel_authorize" => {
            let mut index = 0;
            if params.len() == 4 {
                request.insert("passphrase".to_owned(), string(&params[0]));
                if !matches!(params[1].as_str(), "secp256k1" | "ed25519") {
                    return Err(Status::new(RpcErrorCode::BadKeyType));
                }
                request.insert("key_type".to_owned(), string(&params[1]));
                index = 2;
            } else {
                request.insert("secret".to_owned(), string(&params[0]));
                index += 1;
            }
            let Ok(channel) = basics::base_uint::Uint256::from_hex(&params[index]) else {
                return Err(Status::new(RpcErrorCode::ChannelMalformed));
            };
            request.insert(
                "channel_id".to_owned(),
                string(&channel.to_string().to_ascii_uppercase()),
            );
            let amount = &params[index + 1];
            if amount.parse::<u64>().is_err() {
                return Err(Status::new(RpcErrorCode::ChannelAmtMalformed));
            }
            request.insert("amount".to_owned(), string(amount));
        }
        "channel_verify" => {
            if !valid_public_key(&params[0], protocol::TokenType::AccountPublic) {
                return Err(Status::new(RpcErrorCode::PublicMalformed));
            }
            request.insert("public_key".to_owned(), string(&params[0]));
            if basics::base_uint::Uint256::from_hex(&params[1]).is_err() {
                return Err(Status::new(RpcErrorCode::ChannelMalformed));
            }
            request.insert("channel_id".to_owned(), string(&params[1]));
            if params[2].parse::<u64>().is_err() {
                return Err(Status::new(RpcErrorCode::ChannelAmtMalformed));
            }
            request.insert("amount".to_owned(), string(&params[2]));
            request.insert("signature".to_owned(), string(&params[3]));
        }
        "connect" => {
            if params.len() == 2 {
                request.insert("ip".to_owned(), string(&params[0]));
                request.insert(
                    "port".to_owned(),
                    JsonValue::Unsigned(number::<u32>(&params[1])?.into()),
                );
            } else if params[0].matches(':').count() == 1 {
                let (ip, port) = params[0].split_once(':').expect("one colon");
                request.insert("ip".to_owned(), string(ip));
                request.insert(
                    "port".to_owned(),
                    JsonValue::Unsigned(number::<u32>(port)?.into()),
                );
            } else {
                request.insert("ip".to_owned(), string(&params[0]));
            }
        }
        "deposit_authorized" => {
            request.insert("source_account".to_owned(), string(&params[0]));
            request.insert("destination_account".to_owned(), string(&params[1]));
            if let Some(ledger) = p(2) {
                parse_ledger(&mut request, ledger);
            }
            if params.len() > 3 {
                request.insert("credentials".to_owned(), params_array(&params[3..]));
            }
        }
        "path_find" | "subscribe" | "unsubscribe" => {
            return Err(Status::new(RpcErrorCode::NoEvents));
        }
        "feature" => {
            if let Some(feature) = p(0) {
                request.insert("feature".to_owned(), string(feature));
            }
            if let Some(action) = p(1) {
                let vetoed = match action.to_ascii_lowercase().as_str() {
                    "reject" => true,
                    "accept" => false,
                    _ => return Err(Status::new(RpcErrorCode::InvalidParams)),
                };
                request.insert("vetoed".to_owned(), JsonValue::Bool(vetoed));
            }
        }
        "fetch_info" => {
            if let Some(flag) = p(0) {
                request.insert(flag.to_owned(), JsonValue::Bool(true));
            }
        }
        "gateway_balances" => {
            let mut index = 0;
            let first = &params[0];
            if first.is_empty() {
                return Err(Status::make_param_error("Invalid first parameter"));
            }
            if !first.starts_with('r') {
                if first.len() == 64 {
                    request.insert("ledger_hash".to_owned(), string(first));
                } else {
                    request.insert("ledger_index".to_owned(), string(first));
                }
                if params.len() == 1 {
                    return Err(Status::make_param_error("Invalid hotwallet"));
                }
                index = 1;
            }
            request.insert("account".to_owned(), string(&params[index]));
            if params.len() > index + 1 {
                request.insert("hotwallet".to_owned(), params_array(&params[index + 1..]));
            }
        }
        "get_counts" => {
            if let Some(min) = p(0) {
                request.insert(
                    "min_count".to_owned(),
                    JsonValue::Unsigned(number::<u32>(min)?.into()),
                );
            }
        }
        "internal" => {
            request.insert("internal_command".to_owned(), string(&params[0]));
            request.insert("params".to_owned(), params_array(&params[1..]));
        }
        "json" => {
            let Some(parsed) = parse_json_arg(&params[1]) else {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            };
            let mut object = match parsed {
                JsonValue::Object(object) => object,
                JsonValue::Null => Object::new(),
                _ => return Err(Status::new(RpcErrorCode::InvalidParams)),
            };
            object.insert("method".to_owned(), string(&params[0]));
            return Ok(JsonValue::Object(object));
        }
        "json2" => {
            // JSON-RPC 2.0 batches are not supported by this client.
            let Some(JsonValue::Object(mut object)) = parse_json_arg(&params[0]) else {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            };
            let valid = object.get("jsonrpc") == Some(&string("2.0"))
                && object.get("ripplerpc") == Some(&string("2.0"))
                && object.contains_key("id")
                && matches!(object.get("method"), Some(JsonValue::String(_)));
            if !valid {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            }
            match object.remove("params") {
                None | Some(JsonValue::Null) => {}
                Some(JsonValue::Object(inner)) => object.extend(inner),
                Some(_) => return Err(Status::new(RpcErrorCode::InvalidParams)),
            }
            return Ok(JsonValue::Object(object));
        }
        "ledger" => {
            if let Some(ledger) = p(0) {
                parse_ledger(&mut request, ledger);
            }
            match p(1) {
                Some("full") => {
                    request.insert("full".to_owned(), JsonValue::Bool(true));
                }
                Some("tx") => {
                    request.insert("transactions".to_owned(), JsonValue::Bool(true));
                    request.insert("expand".to_owned(), JsonValue::Bool(true));
                }
                _ => {}
            }
        }
        "ledger_entry" => {
            request.insert("index".to_owned(), string(&params[0]));
            if let Some(ledger) = p(1) {
                parse_ledger(&mut request, ledger);
            }
        }
        "log_level" => match params.len() {
            1 => {
                request.insert("severity".to_owned(), string(&params[0]));
            }
            2 => {
                request.insert("partition".to_owned(), string(&params[0]));
                request.insert("severity".to_owned(), string(&params[1]));
            }
            _ => {}
        },
        "manifest" => {
            if !valid_public_key(&params[0], protocol::TokenType::NodePublic) {
                return Err(Status::new(RpcErrorCode::PublicMalformed));
            }
            request.insert("public_key".to_owned(), string(&params[0]));
        }
        "peer_reservations_add" => {
            request.insert("public_key".to_owned(), string(&params[0]));
            if let Some(description) = p(1) {
                request.insert("description".to_owned(), string(description));
            }
        }
        "peer_reservations_del" => {
            request.insert("public_key".to_owned(), string(&params[0]));
        }
        "ripple_path_find" => {
            let Some(JsonValue::Object(mut object)) = parse_json_arg(&params[0]) else {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            };
            if let Some(ledger) = p(1) {
                parse_ledger(&mut object, ledger);
            }
            return Ok(JsonValue::Object(object));
        }
        "server_definitions" => {
            if let Some(hash) = p(0) {
                request.insert("hash".to_owned(), string(hash));
            }
        }
        "server_info" | "server_state" => {
            if p(0) == Some("counters") {
                request.insert("counters".to_owned(), JsonValue::Bool(true));
            }
        }
        "simulate" => {
            match parse_json_arg(&params[0]) {
                Some(tx_json @ JsonValue::Object(_)) => {
                    request.insert("tx_json".to_owned(), tx_json);
                }
                _ => {
                    request.insert("tx_blob".to_owned(), string(&params[0]));
                }
            }
            if let Some(flag) = p(1) {
                if flag != "binary" {
                    return Err(Status::new(RpcErrorCode::InvalidParams));
                }
                request.insert("binary".to_owned(), JsonValue::Bool(true));
            }
        }
        "sign" | "submit" => parse_sign_submit(&mut request, params)?,
        "sign_for" => {
            let offline = params.len() == 4 && params[3] == "offline";
            if params.len() == 4 && !offline {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            }
            let Some(tx_json) = parse_json_arg(&params[2]) else {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            };
            request.insert("account".to_owned(), string(&params[0]));
            request.insert("secret".to_owned(), string(&params[1]));
            request.insert("tx_json".to_owned(), tx_json);
            if offline {
                request.insert("offline".to_owned(), JsonValue::Bool(true));
            }
        }
        "submit_multisigned" => {
            let Some(tx_json) = parse_json_arg(&params[0]) else {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            };
            request.insert("tx_json".to_owned(), tx_json);
        }
        "transaction_entry" => {
            if params[0].len() != 64 {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            }
            request.insert("tx_hash".to_owned(), string(&params[0]));
            parse_ledger(&mut request, &params[1]);
            if request.get("ledger_index") == Some(&JsonValue::Unsigned(0)) {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            }
        }
        "tx" => {
            if (params.len() == 2 || params.len() == 4) && params[1] == "binary" {
                request.insert("binary".to_owned(), JsonValue::Bool(true));
            }
            if params.len() >= 3 {
                let offset = if params.len() == 3 { 0 } else { 1 };
                request.insert("min_ledger".to_owned(), string(&params[1 + offset]));
                request.insert("max_ledger".to_owned(), string(&params[2 + offset]));
            }
            if params[0].len() == 16 {
                request.insert("ctid".to_owned(), string(&params[0]));
            } else {
                request.insert("transaction".to_owned(), string(&params[0]));
            }
        }
        "tx_history" => {
            request.insert(
                "start".to_owned(),
                JsonValue::Unsigned(number::<u32>(&params[0])?.into()),
            );
        }
        "validation_create" => {
            if let Some(secret) = p(0) {
                request.insert("secret".to_owned(), string(secret));
            }
        }
        "vault_info" => {
            if basics::base_uint::Uint256::from_hex(&params[0]).is_err() {
                return Err(Status::new(RpcErrorCode::InvalidParams));
            }
            request.insert("vault_id".to_owned(), string(&params[0]));
            if let Some(ledger) = p(1) {
                parse_ledger(&mut request, ledger);
            }
        }
        "wallet_propose" => {
            if let Some(passphrase) = p(0) {
                request.insert("passphrase".to_owned(), string(passphrase));
            }
        }
        // rippled parseAsIs: amm_info, no-argument commands and unknown
        // commands pass their arguments as a `params` array.
        _ => {
            if !params.is_empty() {
                request.insert("params".to_owned(), params_array(params));
            }
        }
    }
    Ok(JsonValue::Object(request))
}

/// rippled `parseAccountTransactions`.
fn parse_account_tx(request: &mut Object, params: &[String]) -> Result<(), Status> {
    let account = &params[0];
    let Some(account_id) = parse_base58_account_id(account) else {
        return Err(Status::new(RpcErrorCode::ActMalformed));
    };
    let _ = account_id;
    request.insert("account".to_owned(), string(account));

    // Trailing flags, stripped from the end while at least two remain.
    let mut count = params.len();
    while count >= 2 {
        match params[count - 1].as_str() {
            flag @ ("binary" | "count" | "descending") => {
                request.insert(flag.to_owned(), JsonValue::Bool(true));
                count -= 1;
            }
            _ => break,
        }
    }

    match count {
        1 => {}
        2 => parse_ledger(request, &params[1]),
        _ => {
            let min = number::<i64>(&params[1])?;
            let max = number::<i64>(&params[2])?;
            if max != -1 && max < min {
                return Err(Status::new(RpcErrorCode::LedgerIndexesInvalid));
            }
            request.insert("ledger_index_min".to_owned(), JsonValue::Signed(min));
            request.insert("ledger_index_max".to_owned(), JsonValue::Signed(max));
            if count >= 4 {
                request.insert(
                    "limit".to_owned(),
                    JsonValue::Signed(number::<i64>(&params[3])?),
                );
            }
            if count >= 5 {
                request.insert(
                    "offset".to_owned(),
                    JsonValue::Signed(number::<i64>(&params[4])?),
                );
            }
        }
    }
    Ok(())
}

/// rippled `parseSignSubmit` (sign, submit).
fn parse_sign_submit(request: &mut Object, params: &[String]) -> Result<(), Status> {
    let offline = params.len() >= 3 && params[2] == "offline";
    let signature_target = if params.len() >= 3 && !offline {
        Some(&params[2])
    } else if offline && params.len() == 4 {
        Some(&params[3])
    } else {
        None
    };

    if params.len() == 1 {
        request.insert("tx_blob".to_owned(), string(&params[0]));
        return Ok(());
    }
    let Some(tx_json) = params.get(1).and_then(|value| parse_json_arg(value)) else {
        return Err(Status::new(RpcErrorCode::InvalidParams));
    };
    request.insert("secret".to_owned(), string(&params[0]));
    request.insert("tx_json".to_owned(), tx_json);
    if offline {
        request.insert("offline".to_owned(), JsonValue::Bool(true));
    }
    if let Some(target) = signature_target {
        request.insert("signature_target".to_owned(), string(target));
    }
    Ok(())
}

#[cfg(test)]
#[path = "rpc_call_tests.rs"]
mod tests;
