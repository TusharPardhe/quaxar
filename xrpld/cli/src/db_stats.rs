use crate::ui;
use crate::{Rpc, call, show};
use std::path::Path;

pub fn run(rpc: &Rpc, conf: Option<&Path>) -> u8 {
    let db_path = find_node_db_path(conf);
    let result = call(
        rpc,
        "get_counts",
        serde_json::json!({}),
        "Fetching counts...",
    )
    .map(|mut result| {
        if let Some(path) = &db_path {
            result["node_db_path"] = serde_json::json!(path);
            result["node_db_size_bytes"] = serde_json::json!(dir_size(Path::new(path)));
        }
        result
    });
    show(result, |result| render(result, db_path.as_deref()))
}

fn render(result: &serde_json::Value, db_path: Option<&str>) {
    ui::header("Database statistics");

    if let Some(db_path) = db_path {
        ui::kv("Node DB path", db_path);
        ui::kv(
            "Store size",
            &format_bytes(json_u64(&result["node_db_size_bytes"]).unwrap_or(0)),
        );
        ui::gap();
    }

    if let Some(kind) = result["node_store"].as_str() {
        ui::kv("Node store", kind);
    }
    kv_json_number_or_string("Earliest Seq", &result["node_db_earliest_seq"]);
    kv_json_number_or_string("Read Queue", &result["read_queue"]);
    kv_json_number_or_string("Read Threads", &result["read_threads_running"]);
    kv_json_number_or_string("Node Writes", &result["node_writes"]);
    kv_json_number_or_string("Node Reads", &result["node_reads_total"]);
    kv_json_number_or_string("Node Hits", &result["node_reads_hit"]);
    kv_json_bytes("Written", &result["node_written_bytes"]);
    kv_json_bytes("Read", &result["node_read_bytes"]);
    kv_hit_rate(
        "Read Hit Rate",
        &result["node_reads_total"],
        &result["node_reads_hit"],
    );
    ui::gap();

    ui::kv(
        "Hist/min",
        &result["historical_perminute"]
            .as_u64()
            .or_else(|| {
                result["historical_perminute"]
                    .as_i64()
                    .and_then(|v| v.try_into().ok())
            })
            .map(ui::format_number)
            .unwrap_or_else(|| "—".to_string()),
    );
    kv_json_number_or_string("AL Size", &result["AL_size"]);
    kv_json_number_or_string("Tree Cache", &result["treenode_cache_size"]);
    kv_json_number_or_string("Full Below", &result["fullbelow_size"]);
    ui::kv("Uptime", result["uptime"].as_str().unwrap_or("—"));
}

fn find_node_db_path(conf: Option<&Path>) -> Option<String> {
    let cfg_path = conf.or_else(|| {
        [Path::new("quaxar.cfg"), Path::new("/etc/quaxar/quaxar.cfg")]
            .into_iter()
            .find(|path| path.exists())
    })?;
    let content = std::fs::read_to_string(cfg_path).ok()?;
    let mut in_node_db = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[node_db]" {
            in_node_db = true;
            continue;
        }
        if trimmed.starts_with('[') {
            in_node_db = false;
            continue;
        }
        if in_node_db
            && let Some(val) = trimmed.strip_prefix("path")
            && let Some(val) = val.trim().strip_prefix('=')
        {
            return Some(val.trim().to_string());
        }
    }
    None
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|value| value.try_into().ok()))
        .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))
}

fn kv_json_number_or_string(label: &str, value: &serde_json::Value) {
    let rendered = json_u64(value)
        .map(ui::format_number)
        .or_else(|| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "—".to_owned());
    ui::kv(label, &rendered);
}

fn kv_json_bytes(label: &str, value: &serde_json::Value) {
    let rendered = json_u64(value)
        .map(format_bytes)
        .unwrap_or_else(|| "—".to_owned());
    ui::kv(label, &rendered);
}

fn kv_hit_rate(label: &str, total: &serde_json::Value, hits: &serde_json::Value) {
    let Some(total) = json_u64(total) else {
        ui::kv(label, "—");
        return;
    };
    let hits = json_u64(hits).unwrap_or(0);
    if total == 0 {
        ui::kv(label, "—");
        return;
    }
    ui::kv(
        label,
        &format!("{:.1}%", hits as f64 * 100.0 / total as f64),
    );
}

/// Total on-disk size of the fjall store directory. fjall is an LSM engine
/// that spreads data across many segment files and keyspace subdirectories, so
/// the store size is the recursive sum of the configured path.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let child = entry.path();
            if child.is_dir() {
                total += dir_size(&child);
            } else {
                total += file_size(&child);
            }
        }
    }
    total
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::{format_bytes, json_u64};

    #[test]
    fn json_u64_accepts_numeric_and_string_count_fields() {
        assert_eq!(json_u64(&serde_json::json!(12)), Some(12));
        assert_eq!(json_u64(&serde_json::json!("34")), Some(34));
        assert_eq!(json_u64(&serde_json::json!(-1)), None);
        assert_eq!(json_u64(&serde_json::json!("bad")), None);
    }

    #[test]
    fn format_bytes_uses_human_readable_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1_048_576), "1.0 MB");
    }
}
