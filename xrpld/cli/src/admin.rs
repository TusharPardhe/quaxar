//! Admin commands: log-level, log-rotate, can-delete, connect,
//! peer-reservations, manifest, stop.

use serde_json::{Map, Value, json};

use crate::ui;
use crate::{PeerReservationsAction, Rpc, call, show};

pub fn log_level(rpc: &Rpc, level: Option<&str>, partition: Option<&str>) -> u8 {
    let mut params = Map::new();
    if let Some(level) = level {
        params.insert("severity".to_owned(), json!(level));
        if let Some(partition) = partition {
            params.insert("partition".to_owned(), json!(partition));
        }
    }
    let setting = level.is_some();
    show(
        call(rpc, "log_level", Value::Object(params), "Updating..."),
        |result| {
            if setting {
                ui::success(&format!(
                    "log level for {} set to {}",
                    partition.unwrap_or("all partitions"),
                    level.unwrap_or_default()
                ));
                return;
            }
            ui::header("Log levels");
            match result["levels"].as_object() {
                Some(levels) if levels.is_empty() => ui::note("the node reported no levels"),
                Some(levels) => {
                    let mut table = ui::table(["Partition", "Level"]);
                    for (name, value) in levels {
                        table.add_row(vec![name.clone(), ui::value_text(value)]);
                    }
                    ui::print_table(&table);
                }
                None => ui::tree(result),
            }
        },
    )
}

pub fn log_rotate(rpc: &Rpc) -> u8 {
    show(call(rpc, "logrotate", json!({}), "Rotating..."), |result| {
        ui::success(result["message"].as_str().unwrap_or("log file reopened"));
    })
}

pub fn can_delete_params(value: Option<&str>) -> Value {
    match value {
        None => json!({}),
        Some(value) if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) => {
            json!({"can_delete": value.parse::<u64>().unwrap_or(0)})
        }
        Some(value) => json!({"can_delete": value}),
    }
}

pub fn can_delete(rpc: &Rpc, value: Option<&str>) -> u8 {
    show(
        call(rpc, "can_delete", can_delete_params(value), "Updating..."),
        |result| {
            let current =
                result
                    .get("can_delete")
                    .map_or("—".to_owned(), |value| match value.as_u64() {
                        Some(seq) => ui::format_number(seq),
                        None => ui::value_text(value),
                    });
            ui::kv("Can delete up to", &current);
        },
    )
}

pub fn connect_params(address: &str, port: Option<u16>) -> Value {
    match (port, address.matches(':').count()) {
        (Some(port), _) => json!({"ip": address, "port": port}),
        (None, 1) => {
            let (ip, port) = address.split_once(':').expect("one colon");
            match port.parse::<u16>() {
                Ok(port) => json!({"ip": ip, "port": port}),
                Err(_) => json!({"ip": address}),
            }
        }
        _ => json!({"ip": address}),
    }
}

pub fn connect(rpc: &Rpc, address: &str, port: Option<u16>) -> u8 {
    show(
        call(
            rpc,
            "connect",
            connect_params(address, port),
            "Connecting...",
        ),
        |result| {
            ui::success(result["message"].as_str().unwrap_or("connect request sent"));
        },
    )
}

pub fn peer_reservations(rpc: &Rpc, action: PeerReservationsAction) -> u8 {
    match action {
        PeerReservationsAction::Add {
            public_key,
            description,
        } => {
            let mut params = json!({"public_key": public_key});
            if let Some(description) = &description {
                params["description"] = json!(description);
            }
            show(
                call(rpc, "peer_reservations_add", params, "Adding..."),
                |result| {
                    ui::success(&format!("reserved a slot for {public_key}"));
                    if let Some(previous) = result.get("previous") {
                        ui::note(&format!("replaced: {}", ui::field(previous, "description")));
                    }
                },
            )
        }
        PeerReservationsAction::Del { public_key } => show(
            call(
                rpc,
                "peer_reservations_del",
                json!({"public_key": public_key}),
                "Removing...",
            ),
            |result| {
                if result.get("previous").is_some() {
                    ui::success(&format!("removed the reservation for {public_key}"));
                } else {
                    ui::note(&format!("{public_key} had no reservation"));
                }
            },
        ),
        PeerReservationsAction::List => show(
            call(rpc, "peer_reservations_list", json!({}), "Fetching..."),
            |result| {
                let empty = Vec::new();
                let reservations = result["reservations"].as_array().unwrap_or(&empty);
                ui::header_with("Peer reservations", &format!("{}", reservations.len()));
                if reservations.is_empty() {
                    ui::note("no reservations");
                    return;
                }
                let mut table = ui::table(["Node key", "Description"]);
                for entry in reservations {
                    table.add_row(vec![
                        ui::field(entry, "node"),
                        entry
                            .get("description")
                            .map_or_else(String::new, ui::value_text),
                    ]);
                }
                ui::print_table(&table);
            },
        ),
    }
}

pub fn manifest(rpc: &Rpc, public_key: &str) -> u8 {
    show(
        call(
            rpc,
            "manifest",
            json!({"public_key": public_key}),
            "Fetching...",
        ),
        |result| {
            ui::header("Manifest");
            ui::kv("Requested", &ui::field(result, "requested"));
            match result.get("details") {
                Some(details) => {
                    ui::kv("Master key", &ui::field(details, "master_key"));
                    ui::kv("Signing key", &ui::field(details, "ephemeral_key"));
                    ui::kv("Sequence", &ui::field(details, "seq"));
                    ui::kv("Domain", &ui::field(details, "domain"));
                    ui::kv("Manifest", &ui::field(result, "manifest"));
                }
                None => ui::note("this node has no manifest for that key"),
            }
        },
    )
}

pub fn stop(rpc: &Rpc) -> u8 {
    show(call(rpc, "stop", json!({}), "Stopping..."), |result| {
        ui::success(result["message"].as_str().unwrap_or("stop requested"));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params() {
        assert_eq!(can_delete_params(None), json!({}));
        assert_eq!(can_delete_params(Some("123")), json!({"can_delete": 123}));
        assert_eq!(
            can_delete_params(Some("never")),
            json!({"can_delete": "never"})
        );
        assert_eq!(
            connect_params("1.2.3.4:51235", None),
            json!({"ip": "1.2.3.4", "port": 51235})
        );
        assert_eq!(
            connect_params("1.2.3.4", Some(2459)),
            json!({"ip": "1.2.3.4", "port": 2459})
        );
        assert_eq!(connect_params("::1", None), json!({"ip": "::1"}));
    }
}
