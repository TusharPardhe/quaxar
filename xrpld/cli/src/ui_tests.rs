use super::*;
use serde_json::json;

/// Serializes tests that change the global JSON mode.
pub(crate) static JSON_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn truncate_counts_characters_not_bytes() {
    assert_eq!(truncate("abc", 5), "abc");
    assert_eq!(truncate("abcdef", 4), "abc…");
    // Multi-byte characters must not be split (byte slicing would panic).
    assert_eq!(truncate("ééééé", 3), "éé…");
    assert_eq!(truncate("rippled-2.3.0-ü", 15), "rippled-2.3.0-ü");
    assert_eq!(truncate("x", 0), "");
    assert_eq!(truncate("[::ffff:1.2.3.4]:51235", 21).chars().count(), 21);
}

#[test]
fn pad_counts_characters() {
    assert_eq!(pad("é", 3), "é  ");
    assert_eq!(pad("long", 2), "long");
}

#[test]
fn no_color_policy() {
    assert!(color_policy(false, None, true));
    assert!(
        !color_policy(true, None, true),
        "--no-color disables colour"
    );
    assert!(
        !color_policy(false, Some("1"), true),
        "NO_COLOR disables colour"
    );
    assert!(
        color_policy(false, Some(""), true),
        "empty NO_COLOR is ignored"
    );
    assert!(
        !color_policy(false, None, false),
        "no colour when not a terminal"
    );
}

#[test]
fn paint_without_colour_is_plain_text() {
    assert_eq!(paint_with(false, Tone::Danger, true, "error:"), "error:");
    let painted = paint_with(true, Tone::Accent, false, "x");
    assert!(painted.starts_with("\x1b["));
    assert!(painted.ends_with("x\x1b[0m"));
}

#[test]
fn json_mode_flag_round_trips() {
    let _guard = JSON_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_json_mode(true);
    assert!(json_mode());
    // Spinners are disabled in JSON mode.
    let spinner = Spinner::new("x");
    assert!(spinner.0.is_none());
    set_json_mode(false);
    assert!(!json_mode());
}

#[test]
fn number_and_amount_formatting() {
    assert_eq!(format_number(0), "0");
    assert_eq!(format_number(999), "999");
    assert_eq!(format_number(1000), "1,000");
    assert_eq!(format_number(104_452_398), "104,452,398");
    assert_eq!(format_drops(&json!("1234567")), "1.234567 XRP");
    assert_eq!(format_drops(&json!(10)), "0.000010 XRP");
    assert_eq!(
        format_amount(&json!({"currency": "USD", "issuer": "rX", "value": "1.5"})),
        "1.5 USD/rX"
    );
    assert_eq!(format_duration(65), "1m 5s");
    assert_eq!(format_duration(7_500), "2h 5m");
    assert_eq!(format_duration(90_000), "1d 1h");
}

#[test]
fn labels_from_keys() {
    assert_eq!(label_for("server_state"), "Server state");
    assert_eq!(label_for("LedgerEntryType"), "Ledger Entry Type");
    assert_eq!(label_for("io_latency_ms"), "Io latency ms");
}

#[test]
fn value_text_is_readable() {
    assert_eq!(value_text(&json!("a")), "a");
    assert_eq!(value_text(&json!(null)), "—");
    assert_eq!(value_text(&json!(true)), "yes");
    assert_eq!(value_text(&json!([1, 2])), "1, 2");
}

#[test]
fn tables_have_no_borders_and_are_indented() {
    console::set_colors_enabled(false);
    let mut t = table(["Name", "Count"]);
    t.add_row(vec!["alpha", "1"]);
    t.add_row(vec!["βeta", "22"]);
    let lines = table_lines(&t);
    assert!(lines.iter().all(|line| line.starts_with(INDENT)));
    assert!(lines[0].contains("Name"));
    assert!(lines.iter().any(|line| line.contains('─')));
    assert!(!lines.iter().any(|line| line.contains('│')));
    assert!(lines.iter().any(|line| line.contains("βeta")));
}

#[test]
fn limits() {
    assert_eq!(apply_limit(10, None), 10);
    assert_eq!(apply_limit(10, Some(3)), 3);
    assert_eq!(apply_limit(2, Some(3)), 2);
}
