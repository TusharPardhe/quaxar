use std::path::Path;
use std::{collections::HashSet, net::IpAddr};

use basics::basic_config::{BasicConfig, IniFileSections};
use ipnet::IpNet;

use crate::ui::{self, Tone};

/// Collected config check results, in the order they were found.
#[derive(Debug, Default)]
pub struct ConfigCheck {
    pub path: String,
    pub ok: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

impl ConfigCheck {
    pub fn passed(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "file": self.path,
            "valid": self.passed(),
            "ok": self.ok,
            "warnings": self.warnings,
            "errors": self.errors,
        })
    }
}

/// Default config locations, in the order the CLI looks for them.
pub const DEFAULT_CONFIG_PATHS: &[&str] = &["quaxar.cfg", "/etc/quaxar/quaxar.cfg"];

/// Check a config file without starting the node.
pub fn check_file(path: &Path) -> ConfigCheck {
    let mut check = ConfigCheck {
        path: path.display().to_string(),
        ..ConfigCheck::default()
    };
    if !path.exists() {
        check
            .errors
            .push(format!("config file not found: {}", path.display()));
        return check;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) => {
            check.errors.push(format!("cannot read the file: {error}"));
            return check;
        }
    };
    check
        .ok
        .push(format!("file readable ({} bytes)", content.len()));

    for section in ["[server]", "[node_db]"] {
        if content.contains(section) {
            check.ok.push(format!("{section} present"));
        } else {
            check.errors.push(format!("{section} is missing"));
        }
    }
    if content.contains("[validators_file]")
        || (content.contains("[validator_list_sites]") && content.contains("[validator_list_keys]"))
        || content.contains("[validators]")
    {
        check.ok.push("validator list configured".to_owned());
    } else {
        check.warnings.push("no validator list configured ([validators_file] or [validator_list_sites] + [validator_list_keys])".to_owned());
    }

    let report = validate_config_content(&content);
    check.ok.extend(report.ok);
    check.warnings.extend(report.warnings);
    check.errors.extend(report.errors);

    let config = parse_basic_config_text(&content);
    let node_db = config.section("node_db");
    if let Some(db_path) = optional_string(node_db, "path").filter(|p| !p.is_empty()) {
        if Path::new(&db_path).exists() {
            check.ok.push(format!("node_db path exists: {db_path}"));
        } else {
            check.warnings.push(format!(
                "node_db path does not exist yet (it will be created): {db_path}"
            ));
        }
    }
    check
}

/// `quaxar config`: exit 0 when there are no errors, 1 otherwise.
pub fn run(conf_path: Option<&Path>) -> u8 {
    let Some(path) = conf_path else {
        return crate::report(
            &crate::CliError::new("no config file found").with_hint(
                "pass --conf <file>; looked for ./quaxar.cfg and /etc/quaxar/quaxar.cfg",
            ),
        );
    };
    let check = check_file(path);
    if ui::json_mode() {
        ui::print_json(&check.to_json());
    } else {
        ui::header_with("Config check", &check.path);
        for line in &check.ok {
            println!("{}{} {line}", ui::INDENT, ui::dot(Tone::Success));
        }
        for line in &check.warnings {
            println!("{}{} {line}", ui::INDENT, ui::dot(Tone::Warning));
        }
        for line in &check.errors {
            println!("{}{} {line}", ui::INDENT, ui::dot(Tone::Danger));
        }
        ui::gap();
        if !check.passed() {
            ui::status_line(Tone::Danger, "Errors found", "the node may not start");
        } else if !check.warnings.is_empty() {
            ui::status_line(Tone::Warning, "Warnings", "the node should start");
        } else {
            ui::status_line(Tone::Success, "Config looks good", "");
        }
    }
    if check.passed() {
        crate::EXIT_OK
    } else {
        crate::EXIT_FAILURE
    }
}

#[derive(Debug, Default)]
struct ConfigValidationReport {
    ok: Vec<String>,
    warnings: Vec<String>,
    errors: Vec<String>,
}

fn validate_config_content(content: &str) -> ConfigValidationReport {
    let config = parse_basic_config_text(content);
    let mut report = ConfigValidationReport::default();

    validate_server_ports(&config, &mut report);
    validate_node_size(&config, &mut report);
    validate_node_db_and_history(&config, &mut report);
    validate_network_id(&config, &mut report);
    validate_overlay(&config, &mut report);
    validate_crawl(&config, &mut report);
    validate_vl(&config, &mut report);
    validate_reduce_relay(&config, &mut report);
    validate_ssl_verify(&config, &mut report);
    validate_rippled_single_values(&config, &mut report);
    validate_removed_keys(&config, &mut report);

    report
}

fn validate_server_ports(config: &BasicConfig, report: &mut ConfigValidationReport) {
    if !config.exists("server") {
        return;
    }

    let mut seen_ports = HashSet::new();
    let mut peer_protocols = 0usize;
    for name in config.section("server").values() {
        if !config.exists(name) {
            report.errors.push(format!("Missing section: [{name}]"));
            continue;
        }

        let section = config.section(name);
        match required_string(section, "port") {
            Ok(raw) => match parse_u16_range(&raw, 1, u16::MAX) {
                Ok(port) => {
                    if !seen_ports.insert(port) {
                        report
                            .errors
                            .push(format!("Duplicate listening port: {port}"));
                    }
                }
                Err(error) => report.errors.push(format!("[{name}] port {error}")),
            },
            Err(error) => report.errors.push(format!("[{name}] {error}")),
        }

        match required_string(section, "ip") {
            Ok(raw) => {
                if raw.parse::<IpAddr>().is_err() {
                    report.errors.push(format!("[{name}] ip is invalid: {raw}"));
                }
            }
            Err(error) => report.errors.push(format!("[{name}] {error}")),
        }

        match required_string(section, "protocol") {
            Ok(raw) => {
                let mut protocols = HashSet::new();
                for protocol in raw
                    .split(',')
                    .map(|value| value.trim().to_ascii_lowercase())
                {
                    if protocol.is_empty() {
                        continue;
                    }
                    if !matches!(protocol.as_str(), "http" | "ws" | "peer") {
                        report
                            .errors
                            .push(format!("[{name}] unsupported protocol: {protocol}"));
                    }
                    if protocol == "peer" {
                        peer_protocols += 1;
                    }
                    protocols.insert(protocol);
                }
                if protocols.is_empty() {
                    report
                        .errors
                        .push(format!("[{name}] protocol cannot be empty"));
                }
            }
            Err(error) => report.errors.push(format!("[{name}] {error}")),
        }

        for field in ["admin", "secure_gateway"] {
            if let Some(raw) = optional_string(section, field)
                && let Err(error) = validate_network_list(&raw)
            {
                report.errors.push(format!("[{name}] {field} {error}"));
            }
        }

        if let Some(raw) = optional_string(section, "send_queue_limit")
            && let Err(error) = parse_usize_range(&raw, 1, 100_000)
        {
            report
                .errors
                .push(format!("[{name}] send_queue_limit {error}"));
        }
    }

    if peer_protocols > 1 {
        report
            .errors
            .push("More than one peer protocol configured in [server]".to_owned());
    }
}

fn validate_node_size(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let value = config
        .legacy("node_size")
        .unwrap_or_else(|_| "medium".to_owned());
    // rippled accepts the names (any case) or a number, capped at 4 (huge).
    if matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "tiny" | "small" | "medium" | "large" | "huge"
    ) || value.trim().parse::<usize>().is_ok()
    {
        report.ok.push(format!("[node_size] {}", value.trim()));
    } else {
        report.errors.push(format!(
            "[node_size] invalid value '{}'; allowed: tiny, small, medium, large, huge, or 0-4",
            value.trim()
        ));
    }
}

fn validate_node_db_and_history(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let node_db = config.section("node_db");
    let db_type = optional_string(node_db, "type").unwrap_or_else(|| "fjall".to_owned());
    let db_type_lower = db_type.to_ascii_lowercase();
    if db_type_lower == "rocksdb" || db_type_lower == "nudb" {
        report.errors.push(format!(
            "[node_db] type = {db_type} is no longer supported; use type = fjall. \
             Migrate by exporting a snapshot and loading it into the fjall store."
        ));
    } else if !matches!(db_type_lower.as_str(), "fjall" | "memory" | "none") {
        // The node store registers fjall, memory and none (nodestore
        // ManagerImp); other names fail at startup.
        report
            .errors
            .push(format!("[node_db] type is invalid: {db_type}"));
    }

    match required_string(node_db, "path") {
        Ok(path) if path.trim().is_empty() => {
            report
                .errors
                .push("[node_db] path cannot be empty".to_owned());
        }
        Ok(_) => {}
        Err(error) => report.errors.push(format!("[node_db] {error}")),
    }

    let online_delete = optional_string(node_db, "online_delete").map(|raw| {
        parse_u32_value(&raw).map_err(|error| format!("[node_db] online_delete {error}"))
    });
    let online_delete = match online_delete {
        Some(Ok(value)) => {
            if value != 0 && value < 256 {
                report
                    .errors
                    .push("[node_db] online_delete must be 0 or at least 256".to_owned());
            }
            Some(value)
        }
        Some(Err(error)) => {
            report.errors.push(error);
            None
        }
        None => None,
    };

    if let Some(raw) = optional_string(node_db, "advisory_delete")
        && parse_bool_value(&raw).is_err()
    {
        report
            .errors
            .push(format!("[node_db] advisory_delete is invalid: {raw}"));
    }

    // Mirrors the fjall backend's accepted range (16..=65536 MB).
    if let Some(raw) = optional_string(node_db, "compaction_base_mb")
        && !raw
            .trim()
            .parse::<u64>()
            .is_ok_and(|mb| (16..=65536).contains(&mb))
    {
        report.errors.push(format!(
            "[node_db] compaction_base_mb must be between 16 and 65536: {raw}"
        ));
    }

    // rippled Config.h: ledger_history defaults to 256.
    let ledger_history_raw = config
        .legacy("ledger_history")
        .ok()
        .filter(|raw| !raw.trim().is_empty())
        .unwrap_or_else(|| "256".to_owned());
    match parse_ledger_history(&ledger_history_raw) {
        Ok(LedgerHistory::Full) => {
            if online_delete.is_some_and(|value| value != 0) {
                report
                    .errors
                    .push("[ledger_history] full requires [node_db] online_delete = 0".to_owned());
            }
        }
        Ok(LedgerHistory::Count(history)) => {
            if let Some(delete) = online_delete
                && delete != 0
                && history > delete
            {
                report.errors.push(format!(
                    "[ledger_history] {history} cannot be greater than online_delete {delete}"
                ));
            }
        }
        Err(error) => report.errors.push(error),
    }

    let database_path = config.legacy("database_path").unwrap_or_default();
    if database_path.trim().is_empty() {
        report
            .warnings
            .push("[database_path] is empty; relational DBs may not persist".to_owned());
    }
}

fn validate_network_id(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let value = config.legacy("network_id").unwrap_or_default();
    let trimmed = value.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return;
    }
    if matches!(trimmed.as_str(), "main" | "testnet" | "devnet") || trimmed.parse::<u32>().is_ok() {
        report.ok.push(format!("[network_id] {trimmed}"));
    } else {
        report.errors.push(format!(
            "[network_id] invalid value '{value}'; use main, testnet, devnet, or a number"
        ));
    }
}

fn validate_overlay(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let section = config.section("overlay");
    if let Some(raw) = optional_string(section, "ip_limit")
        && let Err(error) = parse_usize_range(&raw, 0, 100_000)
    {
        report.errors.push(format!("[overlay] ip_limit {error}"));
    }
    for key in ["max_untrusted_count", "max_trusted_count"] {
        if let Some(raw) = optional_string(section, key)
            && let Err(error) = parse_usize_range(&raw, 50, 1_000)
        {
            report.errors.push(format!("[overlay] {key} {error}"));
        }
    }
    for (key, minimum, maximum) in [
        ("max_diverged_time", 60, 900),
        ("max_unknown_time", 300, 1_800),
    ] {
        if let Some(raw) = optional_string(section, key)
            && let Err(error) = parse_usize_range(&raw, minimum, maximum)
        {
            report.errors.push(format!("[overlay] {key} {error}"));
        }
    }
    if let Some(raw) = optional_string(section, "verify_endpoints")
        && parse_bool_value(&raw).is_err()
    {
        report
            .errors
            .push(format!("[overlay] verify_endpoints is invalid: {raw}"));
    }
    if let Some(raw) = optional_string(section, "public_ip")
        && !raw.trim().is_empty()
        && raw.parse::<IpAddr>().is_err()
    {
        report
            .errors
            .push(format!("[overlay] public_ip is invalid: {raw}"));
    }
}

fn validate_crawl(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let section = config.section("crawl");
    let values = section.values();
    if values.len() > 1 {
        report
            .errors
            .push("[crawl] section has too many bare values".to_owned());
    }
    if let Some(value) = values.first()
        && parse_bool_value(value).is_err()
    {
        report
            .errors
            .push(format!("[crawl] enabled value is invalid: {value}"));
    }
    for field in ["overlay", "server", "counts", "unl"] {
        if let Some(raw) = optional_string(section, field)
            && parse_bool_value(&raw).is_err()
        {
            report
                .errors
                .push(format!("[crawl] {field} is invalid: {raw}"));
        }
    }
}

fn validate_vl(config: &BasicConfig, report: &mut ConfigValidationReport) {
    if let Some(raw) = optional_string(config.section("vl"), "enabled")
        && parse_bool_value(&raw).is_err()
    {
        report
            .errors
            .push(format!("[vl] enabled is invalid: {raw}"));
    }
}

fn validate_reduce_relay(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let section = config.section("reduce_relay");
    if section.exists("vp_base_squelch_enable") && section.exists("vp_enable") {
        report.errors.push(
            "[reduce_relay] cannot specify both vp_base_squelch_enable and vp_enable".to_owned(),
        );
    }
    for field in ["vp_base_squelch_enable", "vp_enable", "tx_enable"] {
        if let Some(raw) = optional_string(section, field)
            && parse_bool_value(&raw).is_err()
        {
            report
                .errors
                .push(format!("[reduce_relay] {field} is invalid: {raw}"));
        }
    }
    if let Some(raw) = optional_string(section, "vp_base_squelch_max_selected_peers")
        && let Err(error) = parse_usize_range(&raw, 3, 10_000)
    {
        report.errors.push(format!(
            "[reduce_relay] vp_base_squelch_max_selected_peers {error}"
        ));
    }
    if let Some(raw) = optional_string(section, "tx_min_peers")
        && let Err(error) = parse_usize_range(&raw, 10, 100_000)
    {
        report
            .errors
            .push(format!("[reduce_relay] tx_min_peers {error}"));
    }
    if let Some(raw) = optional_string(section, "tx_relay_percentage")
        && let Err(error) = parse_usize_range(&raw, 10, 100)
    {
        report
            .errors
            .push(format!("[reduce_relay] tx_relay_percentage {error}"));
    }
}

fn validate_ssl_verify(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let value = config.legacy("ssl_verify").unwrap_or_default();
    if !value.trim().is_empty() && !is_rippled_bool(&value) {
        report
            .errors
            .push(format!("[ssl_verify] invalid value: {value}"));
    }
}

/// rippled `lexicalCastThrow<bool>`: 0/1/true/false only.
fn is_rippled_bool(raw: &str) -> bool {
    matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "1" | "true" | "false")
}

/// Single-value sections rippled parses strictly at startup.
fn validate_rippled_single_values(config: &BasicConfig, report: &mut ConfigValidationReport) {
    for section in ["compression", "ledger_replay", "beta_rpc_api"] {
        if let Ok(raw) = config.legacy(section)
            && !raw.trim().is_empty()
            && !is_rippled_bool(&raw)
        {
            report
                .errors
                .push(format!("[{section}] invalid value '{}'; use 0 or 1", raw.trim()));
        }
    }
    if let Ok(raw) = config.legacy("fetch_depth")
        && !raw.trim().is_empty()
        && !matches!(raw.trim().to_ascii_lowercase().as_str(), "none" | "full")
        && raw.trim().parse::<u32>().is_err()
    {
        report.errors.push(format!(
            "[fetch_depth] invalid value '{}'; use a number, none, or full",
            raw.trim()
        ));
    }
}

/// Keys quaxar used to read that are no longer settings.
fn validate_removed_keys(config: &BasicConfig, report: &mut ConfigValidationReport) {
    let node_db = config.section("node_db");
    for key in ["prune_mode", "prune_batch", "verify_interval"] {
        if node_db.exists(key) {
            report
                .warnings
                .push(format!("[node_db] {key} is no longer a setting and is ignored"));
        }
    }
    for section in ["rpc_ip", "rpc_port"] {
        if config.exists(section) {
            report.warnings.push(format!(
                "[{section}] is ignored; the CLI uses the admin port, or --rpc_ip/--rpc_port"
            ));
        }
    }
}

fn required_string(section: &basics::basic_config::Section, key: &str) -> Result<String, String> {
    optional_string(section, key).ok_or_else(|| format!("missing required field: {key}"))
}

fn optional_string(section: &basics::basic_config::Section, key: &str) -> Option<String> {
    section.get::<String>(key).ok().flatten()
}

fn validate_network_list(raw: &str) -> Result<(), String> {
    for value in raw
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if value.parse::<IpAddr>().is_ok() || value.parse::<IpNet>().is_ok() {
            continue;
        }
        return Err(format!("contains invalid network: {value}"));
    }
    Ok(())
}

fn parse_u16_range(raw: &str, min: u16, max: u16) -> Result<u16, String> {
    let value = raw
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("must be an integer from {min} to {max}; got {raw}"))?;
    if value < min || value > max {
        return Err(format!("must be an integer from {min} to {max}; got {raw}"));
    }
    Ok(value)
}

fn parse_usize_range(raw: &str, min: usize, max: usize) -> Result<usize, String> {
    let value = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("must be an integer from {min} to {max}; got {raw}"))?;
    if value < min || value > max {
        return Err(format!("must be an integer from {min} to {max}; got {raw}"));
    }
    Ok(value)
}

fn parse_u32_value(raw: &str) -> Result<u32, String> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| format!("must be an integer; got {raw}"))
}

fn parse_bool_value(raw: &str) -> Result<bool, ()> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "y" => Ok(true),
        "0" | "false" | "no" | "n" => Ok(false),
        _ => Err(()),
    }
}

enum LedgerHistory {
    Full,
    Count(u32),
}

fn parse_ledger_history(raw: &str) -> Result<LedgerHistory, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Ok(LedgerHistory::Full),
        "none" => Ok(LedgerHistory::Count(0)),
        value => value.parse::<u32>().map(LedgerHistory::Count).map_err(|_| {
            format!("[ledger_history] invalid value '{raw}'; use a number, none, or full")
        }),
    }
}

pub(crate) fn parse_basic_config_text(text: &str) -> BasicConfig {
    let mut sections = IniFileSections::new();
    let mut current_section = String::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].trim().to_owned();
            let _ = sections.entry(current_section.clone()).or_default();
            continue;
        }

        sections
            .entry(current_section.clone())
            .or_default()
            .push(raw_line.to_owned());
    }

    let mut config = BasicConfig::new();
    config.build(&sections);
    config
}

#[cfg(test)]
mod tests {
    use super::validate_config_content;

    #[test]
    fn memory_and_none_node_stores_are_valid_types() {
        // The node accepts `type = Memory` (used for standalone testing); the
        // check reported it as invalid.
        for db_type in ["Memory", "memory", "none", "fjall"] {
            let report = validate_config_content(&format!(
                "[server]\nport_rpc\n[port_rpc]\nport = 5005\nip = 127.0.0.1\nprotocol = http\n[node_db]\ntype = {db_type}\npath = /tmp/q\n"
            ));
            let errors = report.errors.join("\n");
            assert!(!errors.contains("type is invalid"), "{db_type}: {errors}");
        }
        let report = validate_config_content("[node_db]\ntype = bogus\npath = /tmp/q\n");
        assert!(report.errors.iter().any(|e| e.contains("type is invalid")));
    }

    #[test]
    fn rippled_strict_values_and_removed_keys_are_reported() {
        let report = super::validate_config_content(
            "[node_size]\n3\n[compression]\nyes\n[fetch_depth]\ndeep\n\
             [reduce_relay]\nvp_enable = 1\nvp_base_squelch_enable = 1\n\
             [node_db]\ntype = fjall\npath = /tmp/q\nprune_mode = dry_run\n[rpc_port]\n5005\n",
        );
        let errors = report.errors.join("\n");
        assert!(!errors.contains("[node_size]"), "{errors}");
        assert!(errors.contains("[compression] invalid"), "{errors}");
        assert!(errors.contains("[fetch_depth] invalid"), "{errors}");
        assert!(errors.contains("cannot specify both"), "{errors}");
        let warnings = report.warnings.join("\n");
        assert!(warnings.contains("prune_mode is no longer a setting"), "{warnings}");
        assert!(warnings.contains("[rpc_port] is ignored"), "{warnings}");
    }

    #[test]
    fn config_validation_rejects_installer_edge_cases() {
        let report = validate_config_content(
            r#"
[server]
port_rpc
port_peer

[port_rpc]
port = 5005
ip = 127.0.0.1
protocol = http
admin = nope
send_queue_limit = 0

[port_peer]
port = 5005
ip = bad-ip
protocol = peer

[node_size]
massive

[node_db]
type = BadDb
path =
online_delete = 128
advisory_delete = maybe
compaction_base_mb = 8

[ledger_history]
256

[network_id]
sidechain

[overlay]
ip_limit = abc
verify_endpoints = maybe
public_ip = not-ip

[crawl]
1
0
overlay = maybe

[vl]
enabled = maybe

[reduce_relay]
vp_base_squelch_enable = maybe
vp_base_squelch_max_selected_peers = 2
tx_enable = maybe
tx_min_peers = 9
tx_relay_percentage = 101

[ssl_verify]
maybe
"#,
        );

        let errors = report.errors.join("\n");
        for expected in [
            "Duplicate listening port",
            "admin contains invalid network",
            "send_queue_limit",
            "ip is invalid",
            "[node_size] invalid",
            "[node_db] type is invalid",
            "[node_db] missing required field: path",
            "online_delete must be 0 or at least 256",
            "advisory_delete is invalid",
            "compaction_base_mb must be between 16 and 65536",
            "[ledger_history] 256 cannot be greater than online_delete 128",
            "[network_id] invalid",
            "[overlay] ip_limit",
            "[overlay] verify_endpoints",
            "[overlay] public_ip",
            "[crawl] section has too many bare values",
            "[crawl] overlay is invalid",
            "[vl] enabled is invalid",
            "vp_base_squelch_enable",
            "vp_base_squelch_max_selected_peers",
            "tx_enable",
            "tx_min_peers",
            "tx_relay_percentage",
            "[ssl_verify] invalid",
        ] {
            assert!(
                errors.contains(expected),
                "missing expected error '{expected}' in:\n{errors}"
            );
        }
    }

    #[test]
    fn config_validation_enforces_manifest_count_bounds() {
        let valid = validate_config_content(
            "[node_size]\nmedium\n[node_db]\ntype = fjall\npath = /tmp/quaxar/db/fjall\n[ledger_history]\n256\n[overlay]\nmax_untrusted_count = 50\nmax_trusted_count = 1000\n",
        );
        assert!(
            valid.errors.is_empty(),
            "unexpected errors for inclusive bounds: {:?}",
            valid.errors
        );

        let invalid = validate_config_content(
            "[node_size]\nmedium\n[node_db]\ntype = fjall\npath = /tmp/quaxar/db/fjall\n[ledger_history]\n256\n[overlay]\nmax_untrusted_count = 49\nmax_trusted_count = 1001\n",
        );
        let errors = invalid.errors.join("\n");
        assert!(errors.contains("[overlay] max_untrusted_count"));
        assert!(errors.contains("[overlay] max_trusted_count"));
    }

    #[test]
    fn config_validation_enforces_rippled_tracking_deadline_bounds() {
        let valid = validate_config_content(
            "[node_size]\nmedium\n[node_db]\ntype = fjall\npath = /tmp/quaxar/db/fjall\n[ledger_history]\n256\n[overlay]\nmax_diverged_time = 60\nmax_unknown_time = 300\n",
        );
        assert!(
            valid.errors.is_empty(),
            "unexpected errors: {:?}",
            valid.errors
        );

        let invalid = validate_config_content(
            "[node_size]\nmedium\n[node_db]\ntype = fjall\npath = /tmp/quaxar/db/fjall\n[ledger_history]\n256\n[overlay]\nmax_diverged_time = 59\nmax_unknown_time = 1801\n",
        );
        let errors = invalid.errors.join("\n");
        assert!(errors.contains("[overlay] max_diverged_time"));
        assert!(errors.contains("[overlay] max_unknown_time"));
    }

    #[test]
    fn config_validation_accepts_generated_defaults() {
        let report = validate_config_content(
            r#"
[server]
port_rpc_admin_local
port_peer
port_ws_admin_local

[port_rpc_admin_local]
port = 5005
ip = 127.0.0.1
admin = 127.0.0.1
protocol = http

[port_peer]
port = 51235
ip = 0.0.0.0
protocol = peer

[port_ws_admin_local]
port = 6006
ip = 127.0.0.1
admin = 127.0.0.1
protocol = ws
send_queue_limit = 500

[node_size]
medium

[node_db]
type = fjall
path = /tmp/quaxar/db/fjall
online_delete = 512
advisory_delete = 0

[database_path]
/tmp/quaxar/db

[ledger_history]
256

[network_id]
testnet

[overlay]
ip_limit = 0
verify_endpoints = 1

[crawl]
1
overlay = 1
server = 1
counts = 0
unl = 1

[vl]
enabled = 1

[reduce_relay]
vp_base_squelch_enable = 0
vp_base_squelch_max_selected_peers = 5
tx_enable = 0
tx_min_peers = 20
tx_relay_percentage = 25

[ssl_verify]
1
"#,
        );

        assert!(
            report.errors.is_empty(),
            "unexpected errors: {:?}",
            report.errors
        );
    }
}
