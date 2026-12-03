//! DEX and issuer commands: book-offers, amm-info, gateway-balances,
//! deposit-authorized, noripple-check.

use serde_json::{Map, Value, json};

use crate::ledger::{add_ledger, usage};
use crate::ui::{self, Tone};
use crate::{CliError, LedgerArg, RippleRole, Rpc, call, show};

/// `XRP`, `USD/rIssuer` or `<40 hex>/rIssuer` → `{currency, issuer}`.
pub fn parse_asset(text: &str) -> Result<Value, CliError> {
    let (currency, issuer) = match text.split_once('/') {
        Some((currency, issuer)) => (currency, Some(issuer)),
        None => (text, None),
    };
    let standard = currency.chars().count() == 3 && currency.chars().all(|c| c.is_ascii_graphic());
    let hex = currency.len() == 40 && currency.chars().all(|c| c.is_ascii_hexdigit());
    if !(standard || hex) {
        return Err(CliError::usage(format!(
            "`{text}` is not an asset: use XRP or CUR/issuer, e.g. USD/rIssuer"
        )));
    }
    if currency.eq_ignore_ascii_case("XRP") {
        if issuer.is_some() {
            return Err(CliError::usage("XRP has no issuer"));
        }
        return Ok(json!({"currency": "XRP"}));
    }
    match issuer.filter(|issuer| !issuer.is_empty()) {
        Some(issuer) => Ok(json!({"currency": currency, "issuer": issuer})),
        None => Err(CliError::usage(format!(
            "`{text}` needs an issuer: {currency}/rIssuer"
        ))),
    }
}

fn with_ledger(mut params: Map<String, Value>, ledger: &LedgerArg) -> Result<Value, CliError> {
    add_ledger(&mut params, ledger)?;
    Ok(Value::Object(params))
}

pub fn book_offers_params(
    taker_gets: &str,
    taker_pays: &str,
    taker: Option<&str>,
    limit: Option<u32>,
    ledger: &LedgerArg,
) -> Result<Value, CliError> {
    let mut params = Map::new();
    params.insert("taker_gets".to_owned(), parse_asset(taker_gets)?);
    params.insert("taker_pays".to_owned(), parse_asset(taker_pays)?);
    if let Some(taker) = taker {
        params.insert("taker".to_owned(), json!(taker));
    }
    if let Some(limit) = limit {
        params.insert("limit".to_owned(), json!(limit));
    }
    with_ledger(params, ledger)
}

pub fn book_offers(
    rpc: &Rpc,
    taker_gets: &str,
    taker_pays: &str,
    taker: Option<&str>,
    limit: Option<u32>,
    ledger: &LedgerArg,
) -> u8 {
    let params = match book_offers_params(taker_gets, taker_pays, taker, limit, ledger) {
        Ok(params) => params,
        Err(error) => return usage(error),
    };
    show(
        call(rpc, "book_offers", params, "Fetching order book..."),
        |result| {
            let empty = Vec::new();
            let offers = result["offers"].as_array().unwrap_or(&empty);
            ui::header_with(
                &format!("Order book: taker gets {taker_gets}, pays {taker_pays}"),
                &format!("{} offers", offers.len()),
            );
            if offers.is_empty() {
                ui::note("no offers");
                return;
            }
            let mut table = ui::table(["Owner", "Taker gets", "Taker pays", "Quality", "Funded"]);
            for offer in offers {
                let funded = offer
                    .get("taker_gets_funded")
                    .map_or_else(|| "yes".to_owned(), ui::format_amount);
                table.add_row(vec![
                    ui::field(offer, "Account"),
                    ui::format_amount(&offer["TakerGets"]),
                    ui::format_amount(&offer["TakerPays"]),
                    ui::field(offer, "quality"),
                    funded,
                ]);
            }
            ui::print_table(&table);
        },
    )
}

pub fn amm_info_params(
    asset: Option<&str>,
    asset2: Option<&str>,
    amm_account: Option<&str>,
    ledger: &LedgerArg,
) -> Result<Value, CliError> {
    let mut params = Map::new();
    match (asset, asset2, amm_account) {
        (_, _, Some(account)) => {
            params.insert("amm_account".to_owned(), json!(account));
        }
        (Some(asset), Some(asset2), None) => {
            params.insert("asset".to_owned(), parse_asset(asset)?);
            params.insert("asset2".to_owned(), parse_asset(asset2)?);
        }
        _ => {
            return Err(CliError::usage(
                "give two assets (`amm-info XRP USD/rIssuer`) or --amm-account",
            ));
        }
    }
    with_ledger(params, ledger)
}

pub fn amm_info(
    rpc: &Rpc,
    asset: Option<&str>,
    asset2: Option<&str>,
    amm_account: Option<&str>,
    ledger: &LedgerArg,
) -> u8 {
    let params = match amm_info_params(asset, asset2, amm_account, ledger) {
        Ok(params) => params,
        Err(error) => return usage(error),
    };
    show(call(rpc, "amm_info", params, "Fetching AMM..."), |result| {
        let amm = &result["amm"];
        ui::header("AMM pool");
        ui::kv("Account", &ui::field(amm, "account"));
        ui::kv("Amount", &ui::format_amount(&amm["amount"]));
        ui::kv("Amount 2", &ui::format_amount(&amm["amount2"]));
        ui::kv("LP tokens", &ui::format_amount(&amm["lp_token"]));
        if let Some(fee) = amm["trading_fee"].as_u64() {
            ui::kv("Trading fee", &format!("{:.3}%", fee as f64 / 1000.0));
        }
        if let Some(slot) = amm["auction_slot"].as_object() {
            ui::kv(
                "Auction slot",
                &slot.get("account").map_or("—".to_owned(), ui::value_text),
            );
        }
        if let Some(votes) = amm["vote_slots"].as_array() {
            ui::kv("Fee votes", &votes.len().to_string());
        }
        ui::kv(
            "Frozen",
            &format!(
                "{} / {}",
                ui::field(amm, "asset_frozen"),
                ui::field(amm, "asset2_frozen")
            ),
        );
    })
}

pub fn gateway_balances(rpc: &Rpc, account: &str, hotwallets: &[String], ledger: &LedgerArg) -> u8 {
    let mut params = Map::new();
    params.insert("account".to_owned(), json!(account));
    if !hotwallets.is_empty() {
        params.insert("hotwallet".to_owned(), json!(hotwallets));
    }
    let params = match with_ledger(params, ledger) {
        Ok(params) => params,
        Err(error) => return usage(error),
    };
    show(
        call(rpc, "gateway_balances", params, "Fetching balances..."),
        |result| {
            ui::header(&format!("Issuer {account}"));
            let obligations = result["obligations"].as_object();
            if let Some(obligations) = obligations.filter(|map| !map.is_empty()) {
                let mut table = ui::table(["Currency", "Issued"]);
                for (currency, amount) in obligations {
                    table.add_row(vec![currency.clone(), ui::value_text(amount)]);
                }
                ui::align_right(&mut table, &[1]);
                ui::print_table(&table);
            } else {
                ui::note("no obligations");
            }
            for (key, title) in [
                ("balances", "Hot wallet balances"),
                ("assets", "Assets held"),
                ("frozen_balances", "Frozen balances"),
                ("locked", "Locked"),
            ] {
                if let Some(map) = result[key].as_object().filter(|map| !map.is_empty()) {
                    ui::gap();
                    ui::header(title);
                    let mut table = ui::table(["Account", "Currency", "Value"]);
                    for (holder, amounts) in map {
                        for amount in amounts.as_array().map_or(&[][..], Vec::as_slice) {
                            table.add_row(vec![
                                holder.clone(),
                                ui::field(amount, "currency"),
                                ui::field(amount, "value"),
                            ]);
                        }
                    }
                    ui::align_right(&mut table, &[2]);
                    ui::print_table(&table);
                }
            }
        },
    )
}

pub fn deposit_authorized(
    rpc: &Rpc,
    source: &str,
    destination: &str,
    credentials: &[String],
    ledger: &LedgerArg,
) -> u8 {
    let mut params = Map::new();
    params.insert("source_account".to_owned(), json!(source));
    params.insert("destination_account".to_owned(), json!(destination));
    if !credentials.is_empty() {
        params.insert("credentials".to_owned(), json!(credentials));
    }
    let params = match with_ledger(params, ledger) {
        Ok(params) => params,
        Err(error) => return usage(error),
    };
    show(
        call(rpc, "deposit_authorized", params, "Checking..."),
        |result| {
            if result["deposit_authorized"].as_bool() == Some(true) {
                ui::status_line(
                    Tone::Success,
                    "Authorized",
                    &format!("{source} may send to {destination}"),
                );
            } else {
                ui::status_line(
                    Tone::Danger,
                    "Not authorized",
                    &format!("{source} may not send to {destination}"),
                );
            }
        },
    )
}

pub fn noripple_check(
    rpc: &Rpc,
    account: &str,
    role: RippleRole,
    transactions: bool,
    limit: Option<u32>,
    ledger: &LedgerArg,
) -> u8 {
    let mut params = Map::new();
    params.insert("account".to_owned(), json!(account));
    params.insert(
        "role".to_owned(),
        json!(match role {
            RippleRole::Gateway => "gateway",
            RippleRole::User => "user",
        }),
    );
    if transactions {
        params.insert("transactions".to_owned(), json!(true));
    }
    if let Some(limit) = limit {
        params.insert("limit".to_owned(), json!(limit));
    }
    let params = match with_ledger(params, ledger) {
        Ok(params) => params,
        Err(error) => return usage(error),
    };
    show(
        call(rpc, "noripple_check", params, "Checking..."),
        |result| {
            let empty = Vec::new();
            let problems = result["problems"].as_array().unwrap_or(&empty);
            if problems.is_empty() {
                ui::status_line(
                    Tone::Success,
                    "No problems",
                    "rippling settings match the role",
                );
            } else {
                ui::status_line(
                    Tone::Warning,
                    "Problems found",
                    &format!("{}", problems.len()),
                );
                ui::gap();
                for problem in problems {
                    println!(
                        "{}{} {}",
                        ui::INDENT,
                        ui::dot(Tone::Warning),
                        ui::value_text(problem)
                    );
                }
            }
            if let Some(txs) = result["transactions"]
                .as_array()
                .filter(|txs| !txs.is_empty())
            {
                ui::gap();
                ui::header("Suggested transactions");
                for tx in txs {
                    println!("{}{}", ui::INDENT, tx);
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets() {
        assert_eq!(parse_asset("XRP").unwrap(), json!({"currency": "XRP"}));
        assert_eq!(
            parse_asset("USD/rIssuer").unwrap(),
            json!({"currency": "USD", "issuer": "rIssuer"})
        );
        let hex = "0158415500000000C1F76FF6ECB0BAC600000000";
        assert_eq!(
            parse_asset(&format!("{hex}/rI")).unwrap(),
            json!({"currency": hex, "issuer": "rI"})
        );
        assert!(parse_asset("USD").is_err());
        assert!(parse_asset("XRP/rI").is_err());
        assert!(parse_asset("DOLLAR/rI").is_err());
    }

    #[test]
    fn book_and_amm_params() {
        let params =
            book_offers_params("XRP", "USD/rI", Some("rT"), Some(10), &LedgerArg::default())
                .unwrap();
        assert_eq!(
            params,
            json!({"taker_gets": {"currency": "XRP"}, "taker_pays": {"currency": "USD", "issuer": "rI"}, "taker": "rT", "limit": 10})
        );
        assert!(amm_info_params(Some("XRP"), None, None, &LedgerArg::default()).is_err());
        assert_eq!(
            amm_info_params(None, None, Some("rAMM"), &LedgerArg::default()).unwrap(),
            json!({"amm_account": "rAMM"})
        );
    }
}
