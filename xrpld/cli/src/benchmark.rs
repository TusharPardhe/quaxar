//! `quaxar benchmark`: local hashing, signing and JSON throughput on this
//! machine. Does not contact the node.

use std::time::{Duration, Instant};

use serde_json::json;

use crate::ui;
use crate::{EXIT_FAILURE, EXIT_OK};

struct Measurement {
    name: &'static str,
    ops_per_sec: f64,
}

fn measure(
    name: &'static str,
    iterations: u64,
    mut op: impl FnMut() -> bool,
) -> Option<Measurement> {
    let start = Instant::now();
    for _ in 0..iterations {
        if !op() {
            return None;
        }
    }
    let elapsed = start.elapsed().max(Duration::from_nanos(1));
    Some(Measurement {
        name,
        ops_per_sec: iterations as f64 / elapsed.as_secs_f64(),
    })
}

pub fn run() -> u8 {
    let seed = protocol::seed::random_seed();
    let keys = [protocol::KeyType::Secp256k1, protocol::KeyType::Ed25519].map(|key_type| {
        let secret = protocol::generate_root_secret_key(key_type, &seed).ok()?;
        let public = protocol::derive_public_key(key_type, &secret).ok()?;
        Some((public, secret))
    });
    let message = [0x42u8; 256];
    let sample = json!({"Account":"rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh","Amount":"1000000","Destination":"rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe","TransactionType":"Payment"});

    let mut measured: Vec<Option<Measurement>> = Vec::new();
    {
        let _spinner = ui::Spinner::new("Running benchmarks...");
        let mut push = |measurement: Option<Measurement>| measured.push(measurement);
        push(measure("SHA-512 half (256 B)", 200_000, || {
            std::hint::black_box(protocol::digest::sha512_half(message));
            true
        }));
        for (name_sign, name_verify, key) in [
            ("secp256k1 sign", "secp256k1 verify", &keys[0]),
            ("ed25519 sign", "ed25519 verify", &keys[1]),
        ] {
            let Some((public, secret)) = key else {
                push(None);
                continue;
            };
            let Ok(signature) = protocol::sign::sign(public, secret, &message) else {
                push(None);
                continue;
            };
            push(measure(name_sign, 2_000, || {
                protocol::sign::sign(public, secret, &message).is_ok()
            }));
            push(measure(name_verify, 2_000, || {
                protocol::sign::verify(public, &message, &signature)
            }));
        }
        push(measure("JSON serialize", 200_000, || {
            std::hint::black_box(serde_json::to_string(&sample).is_ok())
        }));
    }
    let failed = measured.iter().any(Option::is_none);
    let results: Vec<Measurement> = measured.into_iter().flatten().collect();

    if ui::json_mode() {
        ui::print_json(&json!({
            "ok": !failed,
            "results": results.iter().map(|m| json!({"name": m.name, "ops_per_sec": m.ops_per_sec.round()})).collect::<Vec<_>>(),
        }));
    } else {
        ui::header("Benchmarks");
        let mut table = ui::table(["Operation", "Per second"]);
        for measurement in &results {
            table.add_row(vec![
                measurement.name.to_owned(),
                ui::format_number(measurement.ops_per_sec as u64),
            ]);
        }
        ui::align_right(&mut table, &[1]);
        ui::print_table(&table);
        if failed {
            ui::gap();
            ui::error("a benchmark step failed", None);
        }
    }
    if failed { EXIT_FAILURE } else { EXIT_OK }
}
