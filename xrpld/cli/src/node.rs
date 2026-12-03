//! Node state commands: status, health, sync-status, server-info, peers,
//! fee, validators and the other read-only server views.

use serde_json::{Value, json};

use crate::ui::{self, Tone};
use crate::{EXIT_DEGRADED, EXIT_OK, Rpc, call, report, show};

/// Tone and label for a `server_state` value.
pub fn state_tone(state: &str) -> Tone {
    match state {
        "full" | "proposing" | "validating" => Tone::Success,
        "syncing" | "tracking" | "connected" => Tone::Warning,
        _ => Tone::Danger,
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn u64_of(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn xrp_to_drops(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .map(|xrp| (xrp * 1_000_000.0).round() as u64)
}

/// The `status` view as lines, so `--watch` can redraw it.
pub fn status_lines(result: &Value) -> Vec<String> {
    let info = &result["info"];
    let state = info["server_state"].as_str().unwrap_or("unknown");
    let tone = state_tone(state);
    let peers = info["peers"].as_u64().unwrap_or(0);
    let row = |label: &str, value: String| {
        format!(
            "{}{} {value}",
            ui::INDENT,
            ui::muted(&ui::pad(label, ui::LABEL_WIDTH))
        )
    };

    let mut lines = vec![
        format!(
            "{}{} {}  {}",
            ui::INDENT,
            ui::dot(tone),
            ui::paint_bold(tone, &capitalize(state)),
            ui::muted(&format!(
                "{peers} peers · network {}",
                info["network_id"].as_u64().unwrap_or(0)
            ))
        ),
        String::new(),
    ];

    let mut state_text = state.to_owned();
    if let Some(us) = u64_of(&info["server_state_duration_us"]) {
        state_text.push_str(&format!(" (for {})", ui::format_duration(us / 1_000_000)));
    }
    lines.push(row("State", state_text));

    // Standalone nodes report only `closed_ledger`.
    let (validated, ledger_label) = if info["validated_ledger"].is_object() {
        (&info["validated_ledger"], "Validated ledger")
    } else if info["closed_ledger"].is_object() {
        (&info["closed_ledger"], "Closed ledger")
    } else {
        (&info["validated_ledger"], "Validated ledger")
    };
    match validated["seq"].as_u64() {
        Some(seq) => {
            let age = validated["age"]
                .as_u64()
                .map(|age| format!("  {}", ui::muted(&format!("{age}s ago"))))
                .unwrap_or_default();
            lines.push(row(
                ledger_label,
                format!("{}{age}", ui::format_number(seq)),
            ));
        }
        None => lines.push(row("Validated ledger", "none yet".to_owned())),
    }
    lines.push(row("Complete ledgers", ui::field(info, "complete_ledgers")));
    lines.push(row(
        "Uptime",
        info["uptime"]
            .as_u64()
            .map_or("—".to_owned(), ui::format_duration),
    ));
    lines.push(row("Version", ui::field(info, "build_version")));
    if let Some(key) = info["pubkey_node"].as_str() {
        lines.push(row("Node key", key.to_owned()));
    }
    if let Some(key) = info["pubkey_validator"]
        .as_str()
        .filter(|key| *key != "none")
    {
        lines.push(row("Validator key", key.to_owned()));
    }
    lines.push(String::new());

    if let Some(fee) = xrp_to_drops(&validated["base_fee_xrp"]) {
        lines.push(row("Base fee", format!("{} drops", ui::format_number(fee))));
    }
    if let (Some(base), Some(inc)) = (
        xrp_to_drops(&validated["reserve_base_xrp"]),
        xrp_to_drops(&validated["reserve_inc_xrp"]),
    ) {
        lines.push(row(
            "Reserve",
            format!(
                "{} + {} per object",
                ui::format_drops(&json!(base)),
                ui::format_drops(&json!(inc))
            ),
        ));
    }
    if let Some(load) = info["load_factor"].as_f64() {
        lines.push(row("Load factor", format!("{load}")));
    }
    if let Some(close) = info["last_close"].as_object() {
        let proposers = close.get("proposers").and_then(Value::as_u64).unwrap_or(0);
        let converge = close
            .get("converge_time_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        lines.push(row(
            "Last close",
            format!("{proposers} proposers, converged in {converge:.1}s"),
        ));
    }
    if let Some(quorum) = info["validation_quorum"].as_u64() {
        lines.push(row("Quorum", quorum.to_string()));
    }
    if let Some(size) = info["node_size"].as_str() {
        lines.push(row("Node size", size.to_owned()));
    }
    if info["amendment_blocked"].as_bool() == Some(true) {
        lines.push(String::new());
        lines.push(format!(
            "{}{} {}",
            ui::INDENT,
            ui::dot(Tone::Danger),
            ui::paint(
                Tone::Danger,
                "amendment blocked: upgrade quaxar to follow the network"
            )
        ));
    }
    lines
}

pub fn status(rpc: &Rpc, watch: bool, interval: u64) -> u8 {
    if !watch {
        return show(
            call(rpc, "server_info", json!({}), "Connecting..."),
            |result| {
                for line in status_lines(result) {
                    println!("{line}");
                }
            },
        );
    }
    use std::io::IsTerminal;
    let tty = std::io::stdout().is_terminal() && !ui::json_mode();
    let interval = std::time::Duration::from_secs(interval.max(1));
    loop {
        let result = rpc.call("server_info", json!({}));
        if ui::json_mode() {
            match &result {
                Ok(value) => println!("{value}"),
                Err(error) => println!("{}", error.json),
            }
        } else {
            let mut screen = Vec::new();
            match &result {
                Ok(value) => screen.extend(status_lines(value)),
                Err(error) => screen.push(format!(
                    "{}{} {}",
                    ui::INDENT,
                    ui::dot(Tone::Danger),
                    ui::paint(Tone::Danger, &error.message)
                )),
            }
            screen.push(String::new());
            screen.push(format!(
                "{}{}",
                ui::INDENT,
                ui::muted(&format!(
                    "{} · every {}s · Ctrl+C to exit",
                    chrono::Local::now().format("%H:%M:%S"),
                    interval.as_secs()
                ))
            ));
            if tty {
                // Clear the screen and move home, then redraw.
                print!("\x1b[2J\x1b[H");
                println!();
            }
            for line in screen {
                println!("{line}");
            }
            if !tty {
                println!();
            }
        }
        std::thread::sleep(interval);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Healthy,
    Warning,
    Critical,
}

/// rippled's `/health` rules (OverlayImpl::processHealth): validated ledger
/// age, amendment block, peer count, server state and load factor.
pub fn assess_health(info: &Value) -> (Health, Vec<String>) {
    let mut health = Health::Healthy;
    let mut reasons = Vec::new();
    let mut raise = |level: Health, reason: String| {
        health = health.max(level);
        reasons.push(reason);
    };

    let age = info["validated_ledger"]["age"].as_i64().unwrap_or(-1);
    if !(0..7).contains(&age) {
        let level = if (0..20).contains(&age) {
            Health::Warning
        } else {
            Health::Critical
        };
        raise(
            level,
            if age < 0 {
                "no validated ledger".to_owned()
            } else {
                format!("validated ledger is {age}s old")
            },
        );
    }
    if info["amendment_blocked"].as_bool() == Some(true) {
        raise(Health::Critical, "amendment blocked".to_owned());
    }
    let peers = info["peers"].as_i64().unwrap_or(0);
    if peers <= 7 {
        raise(
            if peers == 0 {
                Health::Critical
            } else {
                Health::Warning
            },
            format!("only {peers} peers"),
        );
    }
    let state = info["server_state"].as_str().unwrap_or("unknown");
    if !matches!(state, "full" | "validating" | "proposing") {
        raise(
            if matches!(state, "syncing" | "tracking" | "connected") {
                Health::Warning
            } else {
                Health::Critical
            },
            format!("server state is {state}"),
        );
    }
    let load_base = info["load_base"].as_f64().unwrap_or(256.0);
    let load_server = info["load_factor_server"].as_f64().unwrap_or(load_base);
    let load = if load_base > 0.0 {
        load_server / load_base
    } else {
        1.0
    };
    if load > 100.0 {
        raise(
            if load < 1000.0 {
                Health::Warning
            } else {
                Health::Critical
            },
            format!("load factor {load:.0}"),
        );
    }
    (health, reasons)
}

pub fn health(rpc: &Rpc) -> u8 {
    let result = match call(rpc, "server_info", json!({}), "Checking...") {
        Ok(result) => result,
        Err(error) => return report(&error),
    };
    let info = &result["info"];
    let (health, reasons) = assess_health(info);
    let state = info["server_state"].as_str().unwrap_or("unknown");
    let status = match health {
        Health::Healthy => "healthy",
        Health::Warning => "warning",
        Health::Critical => "critical",
    };
    if ui::json_mode() {
        ui::print_json(&json!({
            "status": status,
            "healthy": health == Health::Healthy,
            "server_state": state,
            "peers": info["peers"],
            "validated_ledger_age": info["validated_ledger"]["age"],
            "reasons": reasons,
        }));
    } else {
        let tone = match health {
            Health::Healthy => Tone::Success,
            Health::Warning => Tone::Warning,
            Health::Critical => Tone::Danger,
        };
        ui::status_line(tone, &capitalize(status), &format!("state: {state}"));
        for reason in &reasons {
            println!("{}{}", ui::INDENT.repeat(2), ui::muted(reason));
        }
    }
    if health == Health::Healthy {
        EXIT_OK
    } else {
        EXIT_DEGRADED
    }
}

pub fn sync_status(rpc: &Rpc) -> u8 {
    show(
        call(rpc, "server_info", json!({}), "Checking sync..."),
        |result| {
            let info = &result["info"];
            let state = info["server_state"].as_str().unwrap_or("unknown");
            let synced = matches!(state, "full" | "proposing" | "validating");
            ui::status_line(
                if synced { Tone::Success } else { Tone::Warning },
                if synced { "Synced" } else { "Syncing" },
                state,
            );
            ui::gap();
            ui::kv("Complete ledgers", &ui::field(info, "complete_ledgers"));
            if let Some(seq) = info["validated_ledger"]["seq"].as_u64() {
                ui::kv("Validated ledger", &ui::format_number(seq));
            }
            if let Some(age) = info["validated_ledger"]["age"].as_u64() {
                ui::kv("Ledger age", &format!("{age}s"));
            }
            ui::kv("Peers", &ui::field(info, "peers"));
            if let Some(us) = u64_of(&info["server_state_duration_us"]) {
                ui::kv("In this state", &ui::format_duration(us / 1_000_000));
            }
            if let Some(fetch) = info["fetch_pack"].as_u64() {
                ui::kv("Fetch pack", &ui::format_number(fetch));
            }
        },
    )
}

pub fn server_info(rpc: &Rpc, method: &str, raw: bool, counters: bool) -> u8 {
    let params = if counters {
        json!({"counters": true})
    } else {
        json!({})
    };
    let result = call(rpc, method, params, "Fetching...");
    if raw && !ui::json_mode() {
        return match result {
            Ok(value) => {
                ui::print_json(&value);
                EXIT_OK
            }
            Err(error) => report(&error),
        };
    }
    show(result, |result| {
        let info = result
            .get("info")
            .or_else(|| result.get("state"))
            .unwrap_or(result);
        for line in status_lines(&json!({ "info": info })) {
            println!("{line}");
        }
        if let Some(accounting) = info["state_accounting"].as_object() {
            ui::gap();
            ui::header("Time in each state");
            let mut table = ui::table(["State", "Time", "Transitions"]);
            for (state, entry) in accounting {
                let us = u64_of(&entry["duration_us"]).unwrap_or(0);
                table.add_row(vec![
                    state.clone(),
                    ui::format_duration(us / 1_000_000),
                    ui::field(entry, "transitions"),
                ]);
            }
            ui::align_right(&mut table, &[1, 2]);
            ui::print_table(&table);
        }
        let shown = [
            "server_state",
            "peers",
            "network_id",
            "server_state_duration_us",
            "validated_ledger",
            "complete_ledgers",
            "uptime",
            "build_version",
            "pubkey_node",
            "pubkey_validator",
            "load_factor",
            "last_close",
            "validation_quorum",
            "node_size",
            "amendment_blocked",
            "state_accounting",
        ];
        let rest: serde_json::Map<String, Value> = info
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .filter(|(key, _)| !shown.contains(&key.as_str()))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if !rest.is_empty() {
            ui::gap();
            ui::header("Other fields");
            ui::tree(&Value::Object(rest));
        }
    })
}

pub fn peers(rpc: &Rpc, limit: Option<usize>) -> u8 {
    show(
        call(rpc, "peers", json!({}), "Fetching peers..."),
        |result| {
            let empty = Vec::new();
            let peers = result["peers"].as_array().unwrap_or(&empty);
            let shown = ui::apply_limit(peers.len(), limit);
            ui::header_with("Peers", &format!("{} connected", peers.len()));
            if peers.is_empty() {
                ui::note("no peers connected");
                return;
            }
            let mut table = ui::table([
                "#", "Address", "Dir", "Latency", "Ledgers", "Version", "Uptime",
            ]);
            for (index, peer) in peers.iter().take(shown).enumerate() {
                let direction = match peer["inbound"].as_bool() {
                    Some(true) => "in",
                    _ => "out",
                };
                table.add_row(vec![
                    (index + 1).to_string(),
                    ui::field(peer, "address"),
                    direction.to_owned(),
                    peer["latency"]
                        .as_u64()
                        .map_or("—".to_owned(), |ms| format!("{ms} ms")),
                    ui::field(peer, "complete_ledgers"),
                    ui::truncate(&ui::field(peer, "version"), 28),
                    peer["uptime"]
                        .as_u64()
                        .map_or("—".to_owned(), ui::format_duration),
                ]);
            }
            ui::align_right(&mut table, &[0, 3, 6]);
            ui::print_table(&table);
            ui::limit_note(shown, peers.len());
        },
    )
}

pub fn fee(rpc: &Rpc) -> u8 {
    show(call(rpc, "fee", json!({}), "Fetching fee..."), |result| {
        let drops = &result["drops"];
        let d = |key: &str| format!("{} drops", ui::field(drops, key));
        ui::header("Transaction cost");
        ui::kv("Base fee", &d("base_fee"));
        ui::kv("Minimum to queue", &d("minimum_fee"));
        ui::kv("Open ledger fee", &d("open_ledger_fee"));
        ui::kv("Median fee", &d("median_fee"));
        ui::gap();
        ui::header("Queue and ledger");
        ui::kv(
            "Queue",
            &format!(
                "{} / {}",
                ui::field(result, "current_queue_size"),
                ui::field(result, "max_queue_size")
            ),
        );
        ui::kv(
            "Open ledger",
            &format!(
                "{} txs (expected {})",
                ui::field(result, "current_ledger_size"),
                ui::field(result, "expected_ledger_size")
            ),
        );
        ui::kv("Ledger", &ui::field(result, "ledger_current_index"));
    })
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => text.clone(),
                    other => other["validation_public_key"]
                        .as_str()
                        .or_else(|| other["pubkey_validator"].as_str())
                        .map_or_else(|| other.to_string(), ToOwned::to_owned),
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn validators(rpc: &Rpc, limit: Option<usize>) -> u8 {
    show(
        call(rpc, "validators", json!({}), "Fetching validators..."),
        |result| {
            let keys = {
                let keys = string_list(&result["trusted_validator_keys"]);
                if keys.is_empty() {
                    string_list(&result["trusted_validators"])
                } else {
                    keys
                }
            };
            ui::header_with("Trusted validators", &format!("{} keys", keys.len()));
            ui::kv("Quorum", &ui::field(result, "validation_quorum"));
            if let Some(list) = result["validator_list"].as_object() {
                ui::kv(
                    "List status",
                    &list.get("status").map_or("—".to_owned(), ui::value_text),
                );
                ui::kv(
                    "List expires",
                    &list
                        .get("expiration")
                        .map_or("—".to_owned(), ui::value_text),
                );
            }
            let static_keys = string_list(&result["local_static_keys"]);
            if !static_keys.is_empty() {
                ui::kv("Static keys", &static_keys.len().to_string());
            }
            ui::gap();
            if keys.is_empty() {
                ui::note("no trusted validators");
            } else {
                let shown = ui::apply_limit(keys.len(), limit);
                let signing = result["signing_keys"].as_object();
                let mut table = ui::table(["#", "Master key", "Signing key"]);
                for (index, key) in keys.iter().take(shown).enumerate() {
                    let signing_key = signing
                        .and_then(|map| map.get(key))
                        .map_or("—".to_owned(), ui::value_text);
                    table.add_row(vec![(index + 1).to_string(), key.clone(), signing_key]);
                }
                ui::align_right(&mut table, &[0]);
                ui::print_table(&table);
                ui::limit_note(shown, keys.len());
            }
            if let Some(publishers) = result["publisher_lists"].as_array()
                && !publishers.is_empty()
            {
                ui::gap();
                ui::header("Publisher lists");
                let mut table =
                    ui::table(["Publisher", "Available", "Seq", "Expires", "Keys", "URI"]);
                for publisher in publishers {
                    table.add_row(vec![
                        ui::field(publisher, "pubkey_publisher"),
                        ui::field(publisher, "available"),
                        ui::field(publisher, "seq"),
                        ui::field(publisher, "expiration"),
                        publisher["list"]
                            .as_array()
                            .map_or("—".to_owned(), |list| list.len().to_string()),
                        ui::field(publisher, "uri"),
                    ]);
                }
                ui::print_table(&table);
            }
        },
    )
}

pub fn validator_list_sites(rpc: &Rpc) -> u8 {
    show(
        call(rpc, "validator_list_sites", json!({}), "Fetching..."),
        |result| {
            let empty = Vec::new();
            let sites = result["validator_sites"].as_array().unwrap_or(&empty);
            ui::header_with("Validator list sites", &format!("{} sites", sites.len()));
            if sites.is_empty() {
                ui::note("no [validator_list_sites] configured");
                return;
            }
            let mut table = ui::table([
                "URI",
                "Last status",
                "Last refresh",
                "Next refresh",
                "Every",
            ]);
            for site in sites {
                table.add_row(vec![
                    ui::field(site, "uri"),
                    ui::field(site, "last_refresh_status"),
                    ui::field(site, "last_refresh_time"),
                    ui::field(site, "next_refresh_time"),
                    site["refresh_interval_min"]
                        .as_u64()
                        .map_or("—".to_owned(), |min| format!("{min} min")),
                ]);
            }
            ui::print_table(&table);
            for site in sites {
                if let Some(message) = site["last_refresh_message"].as_str() {
                    ui::note(&format!("{}: {message}", ui::field(site, "uri")));
                }
            }
        },
    )
}

pub fn unl_list(rpc: &Rpc) -> u8 {
    show(
        call(rpc, "unl_list", json!({}), "Fetching UNL..."),
        |result| {
            let empty = Vec::new();
            let unl = result["unl"].as_array().unwrap_or(&empty);
            ui::header_with("UNL", &format!("{} validators", unl.len()));
            let mut table = ui::table(["#", "Validator key", "Trusted"]);
            for (index, entry) in unl.iter().enumerate() {
                table.add_row(vec![
                    (index + 1).to_string(),
                    ui::field(entry, "pubkey_validator"),
                    ui::field(entry, "trusted"),
                ]);
            }
            ui::align_right(&mut table, &[0]);
            ui::print_table(&table);
        },
    )
}

pub fn get_counts(rpc: &Rpc, min_count: Option<u32>) -> u8 {
    let params = match min_count {
        Some(min) => json!({"min_count": min}),
        None => json!({}),
    };
    show(
        call(rpc, "get_counts", params, "Fetching counts..."),
        |result| {
            let Some(object) = result.as_object() else {
                ui::tree(result);
                return;
            };
            let mut counts: Vec<(&String, u64)> = object
                .iter()
                .filter_map(|(key, value)| value.as_u64().map(|count| (key, count)))
                .collect();
            counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            ui::header("Counts");
            let mut table = ui::table(["Name", "Count"]);
            for (key, count) in &counts {
                table.add_row(vec![(*key).clone(), ui::format_number(*count)]);
            }
            ui::align_right(&mut table, &[1]);
            ui::print_table(&table);
            let rest: serde_json::Map<String, Value> = object
                .iter()
                .filter(|(key, value)| value.as_u64().is_none() && *key != "status")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !rest.is_empty() {
                ui::gap();
                ui::tree(&Value::Object(rest));
            }
        },
    )
}

pub fn ping(rpc: &Rpc) -> u8 {
    show(call(rpc, "ping", json!({}), "Pinging..."), |result| {
        let role = result["role"].as_str().map(|role| format!("role: {role}"));
        ui::status_line(Tone::Success, "Pong", role.as_deref().unwrap_or(""));
    })
}

pub fn random(rpc: &Rpc) -> u8 {
    show(call(rpc, "random", json!({}), "Fetching..."), |result| {
        println!("{}{}", ui::INDENT, ui::field(result, "random"));
    })
}

/// Any read-only method shown as labelled rows under a title.
pub fn generic(rpc: &Rpc, method: &str, params: Value, title: &str) -> u8 {
    show(call(rpc, method, params, "Fetching..."), |result| {
        ui::header(title);
        if result.as_object().is_some_and(|object| {
            object
                .iter()
                .all(|(key, value)| key == "status" && value == "success")
        }) {
            ui::note("nothing to show");
        } else {
            ui::tree(result);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(state: &str, peers: u64, age: i64) -> Value {
        json!({
            "server_state": state,
            "peers": peers,
            "validated_ledger": {"age": age, "seq": 10},
            "load_base": 256,
            "load_factor_server": 256,
        })
    }

    #[test]
    fn health_follows_rippled_health_endpoint() {
        assert_eq!(assess_health(&info("full", 20, 2)).0, Health::Healthy);
        assert_eq!(assess_health(&info("proposing", 20, 2)).0, Health::Healthy);
        assert_eq!(assess_health(&info("tracking", 20, 2)).0, Health::Warning);
        assert_eq!(assess_health(&info("syncing", 20, 2)).0, Health::Warning);
        assert_eq!(
            assess_health(&info("disconnected", 20, 2)).0,
            Health::Critical
        );
        assert_eq!(assess_health(&info("full", 5, 2)).0, Health::Warning);
        assert_eq!(assess_health(&info("full", 0, 2)).0, Health::Critical);
        assert_eq!(assess_health(&info("full", 20, 10)).0, Health::Warning);
        assert_eq!(assess_health(&info("full", 20, 30)).0, Health::Critical);
        let mut blocked = info("full", 20, 2);
        blocked["amendment_blocked"] = json!(true);
        assert_eq!(assess_health(&blocked).0, Health::Critical);
        let (_, reasons) = assess_health(&info("syncing", 3, -1));
        assert_eq!(reasons.len(), 3);
    }

    #[test]
    fn status_lines_handle_missing_fields() {
        console::set_colors_enabled(false);
        let lines = status_lines(&json!({"info": {}}));
        assert!(lines[0].contains("Unknown"));
        assert!(lines.iter().any(|line| line.contains("none yet")));
        let lines = status_lines(&json!({"info": {
            "server_state": "full",
            "validated_ledger": {"seq": 1234567, "age": 3, "base_fee_xrp": 0.00001},
        }}));
        assert!(lines[0].contains("Full"));
        assert!(lines.iter().any(|line| line.contains("1,234,567")));
        assert!(lines.iter().any(|line| line.contains("10 drops")));
    }
}
