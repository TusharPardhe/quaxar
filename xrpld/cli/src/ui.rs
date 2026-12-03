//! Terminal output for every `quaxar` command: palette, layout helpers,
//! tables, errors, spinners and JSON mode.
//!
//! Layout rule: everything is indented by [`INDENT`] (2 spaces); nested
//! blocks add another 2 spaces. Labels are muted and padded to
//! [`LABEL_WIDTH`] characters.
//!
//! Colour is used only when stdout (or stderr, for messages written there)
//! is a terminal, `NO_COLOR` is unset or empty, and `--no-color` was not
//! given. In `--json` mode stdout carries one JSON document and nothing else;
//! spinners and decorations are disabled.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

pub const INDENT: &str = "  ";
pub const LABEL_WIDTH: usize = 18;

static JSON_MODE: AtomicBool = AtomicBool::new(false);

/// Colours from the quaxar.xyz design tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Ledger blue, oklch(52% .2 268).
    Accent,
    Success,
    Warning,
    Danger,
    Muted,
}

impl Tone {
    pub const fn rgb(self) -> (u8, u8, u8) {
        match self {
            Tone::Accent => (79, 70, 229),
            Tone::Success => (22, 163, 74),
            Tone::Warning => (217, 119, 6),
            Tone::Danger => (220, 38, 38),
            Tone::Muted => (113, 113, 122),
        }
    }

    /// Nearest xterm-256 colour, for terminals without 24-bit colour.
    pub const fn ansi256(self) -> u8 {
        match self {
            Tone::Accent => 62,
            Tone::Success => 34,
            Tone::Warning => 172,
            Tone::Danger => 160,
            Tone::Muted => 243,
        }
    }
}

/// Whether colour should be used for a stream: pure so it can be tested.
pub fn color_policy(no_color_flag: bool, no_color_env: Option<&str>, is_tty: bool) -> bool {
    let env_disables = no_color_env.is_some_and(|value| !value.is_empty());
    !no_color_flag && !env_disables && is_tty
}

/// Apply the global output settings. Call once, before printing.
pub fn init(no_color_flag: bool, json: bool) {
    let env = std::env::var("NO_COLOR").ok();
    console::set_colors_enabled(color_policy(
        no_color_flag,
        env.as_deref(),
        std::io::stdout().is_terminal(),
    ));
    console::set_colors_enabled_stderr(color_policy(
        no_color_flag,
        env.as_deref(),
        std::io::stderr().is_terminal(),
    ));
    JSON_MODE.store(json, Ordering::Relaxed);
}

pub fn json_mode() -> bool {
    JSON_MODE.load(Ordering::Relaxed)
}

pub fn set_json_mode(json: bool) {
    JSON_MODE.store(json, Ordering::Relaxed);
}

fn truecolor() -> bool {
    std::env::var("COLORTERM")
        .map(|value| matches!(value.as_str(), "truecolor" | "24bit"))
        .unwrap_or(false)
}

/// Wrap `text` in the escape codes for `tone` when `enabled`.
pub fn paint_with(enabled: bool, tone: Tone, bold: bool, text: &str) -> String {
    if !enabled {
        return text.to_owned();
    }
    let weight = if bold { "1;" } else { "" };
    if truecolor() {
        let (r, g, b) = tone.rgb();
        format!("\x1b[{weight}38;2;{r};{g};{b}m{text}\x1b[0m")
    } else {
        format!("\x1b[{weight}38;5;{}m{text}\x1b[0m", tone.ansi256())
    }
}

/// Colour text for stdout.
pub fn paint(tone: Tone, text: &str) -> String {
    paint_with(console::colors_enabled(), tone, false, text)
}

/// Bold colour text for stdout.
pub fn paint_bold(tone: Tone, text: &str) -> String {
    paint_with(console::colors_enabled(), tone, true, text)
}

/// Colour text for stderr.
pub fn paint_err(tone: Tone, text: &str) -> String {
    paint_with(console::colors_enabled_stderr(), tone, false, text)
}

pub fn bold(text: &str) -> String {
    console::style(text).bold().to_string()
}

pub fn muted(text: &str) -> String {
    paint(Tone::Muted, text)
}

pub fn dot(tone: Tone) -> String {
    paint(tone, "●")
}

/// Truncate to at most `max` characters, ending in "…" when shortened.
/// Works on characters, so it never splits a UTF-8 sequence.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Pad to `width` characters (by char count, not bytes).
pub fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        text.to_owned()
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

// ─── Layout ──────────────────────────────────────────────────────────────────

/// Section title: bold accent text, then a blank line.
pub fn header(title: &str) {
    println!("{INDENT}{}", paint_bold(Tone::Accent, title));
    println!();
}

/// Section title with a muted note after it, e.g. a count.
pub fn header_with(title: &str, note: &str) {
    println!(
        "{INDENT}{}  {}",
        paint_bold(Tone::Accent, title),
        muted(note)
    );
    println!();
}

/// Blank line between blocks.
pub fn gap() {
    println!();
}

/// A labelled value: `  label             value`.
pub fn kv(label: &str, value: &str) {
    kv_at(1, label, value);
}

/// A labelled value at a nesting depth (1 = top level).
pub fn kv_at(depth: usize, label: &str, value: &str) {
    let indent = INDENT.repeat(depth);
    let width = LABEL_WIDTH.saturating_sub((depth - 1) * 2);
    println!("{indent}{} {}", muted(&pad(label, width)), value);
}

/// A labelled value coloured by tone.
pub fn kv_tone(label: &str, value: &str, tone: Tone) {
    kv(label, &paint(tone, value));
}

/// One status line: `  ● Label  detail`.
pub fn status_line(tone: Tone, label: &str, detail: &str) {
    if detail.is_empty() {
        println!("{INDENT}{} {}", dot(tone), paint_bold(tone, label));
    } else {
        println!(
            "{INDENT}{} {}  {}",
            dot(tone),
            paint_bold(tone, label),
            muted(detail)
        );
    }
}

/// A green confirmation line.
pub fn success(message: &str) {
    println!("{INDENT}{} {message}", dot(Tone::Success));
}

/// A muted note line.
pub fn note(message: &str) {
    println!("{INDENT}{}", muted(message));
}

/// `error: message` on stderr, with an optional `hint:` line.
pub fn error(message: &str, hint: Option<&str>) {
    eprintln!("{} {message}", paint_err(Tone::Danger, "error:"));
    if let Some(hint) = hint {
        eprintln!("{}", paint_err(Tone::Muted, &format!("hint: {hint}")));
    }
}

/// `warning: message` on stderr.
pub fn warn(message: &str) {
    eprintln!("{} {message}", paint_err(Tone::Warning, "warning:"));
}

/// Print a JSON document on stdout (pretty).
pub fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}

// ─── Tables ──────────────────────────────────────────────────────────────────

/// A table with the house style: no borders, a thin rule under the header,
/// muted header cells. Print it with [`print_table`].
pub fn table<I, S>(headers: I) -> comfy_table::Table
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    use comfy_table::{Cell, ContentArrangement, Table};
    let mut table = Table::new();
    table.load_preset("     ─             ");
    let colors = console::colors_enabled();
    if colors {
        table.enforce_styling();
    } else {
        table.force_no_tty();
    }
    let (r, g, b) = Tone::Muted.rgb();
    table.set_header(headers.into_iter().map(|header| {
        let cell = Cell::new(header.into());
        if colors {
            cell.fg(comfy_table::Color::Rgb { r, g, b })
        } else {
            cell
        }
    }));
    if let Some((width, _)) = terminal_size::terminal_size()
        && std::io::stdout().is_terminal()
    {
        table.set_content_arrangement(ContentArrangement::Dynamic);
        table.set_width(width.0.saturating_sub(INDENT.len() as u16));
    } else {
        table.set_content_arrangement(ContentArrangement::Disabled);
    }
    for column in table.column_iter_mut() {
        column.set_padding((0, 2));
    }
    table
}

/// Right-align the given columns (numbers).
pub fn align_right(table: &mut comfy_table::Table, columns: &[usize]) {
    for &index in columns {
        if let Some(column) = table.column_mut(index) {
            column.set_cell_alignment(comfy_table::CellAlignment::Right);
        }
    }
}

/// Lines of a table, indented.
pub fn table_lines(table: &comfy_table::Table) -> Vec<String> {
    table
        .lines()
        .map(|line| format!("{INDENT}{}", line.trim_end()))
        .collect()
}

pub fn print_table(table: &comfy_table::Table) {
    for line in table_lines(table) {
        println!("{line}");
    }
}

/// "Showing N of M" note after a list cut by `--limit`.
pub fn limit_note(shown: usize, total: usize) {
    if shown < total {
        gap();
        note(&format!(
            "showing {shown} of {total}; use --limit to show more"
        ));
    }
}

/// Apply an optional `--limit` to a list length.
pub fn apply_limit(total: usize, limit: Option<usize>) -> usize {
    limit.map_or(total, |limit| limit.min(total))
}

// ─── Spinner ─────────────────────────────────────────────────────────────────

/// A spinner on stderr while waiting. Does nothing when stderr is not a
/// terminal or in JSON mode.
pub struct Spinner(Option<indicatif::ProgressBar>);

impl Spinner {
    pub fn new(message: &str) -> Self {
        if json_mode() || !std::io::stderr().is_terminal() {
            return Self(None);
        }
        let bar = indicatif::ProgressBar::new_spinner();
        let template = if console::colors_enabled_stderr() {
            "  {spinner:.blue} {msg}"
        } else {
            "  {spinner} {msg}"
        };
        if let Ok(style) = indicatif::ProgressStyle::default_spinner().template(template) {
            bar.set_style(style);
        }
        bar.set_message(message.to_owned());
        bar.enable_steady_tick(Duration::from_millis(80));
        Self(Some(bar))
    }

    pub fn finish(self) {}
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(bar) = self.0.take() {
            bar.finish_and_clear();
        }
    }
}

// ─── Formatting ──────────────────────────────────────────────────────────────

/// 104452398 → "104,452,398".
pub fn format_number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Drops (as a decimal string or number) → "12.345678 XRP".
pub fn format_drops(drops: &Value) -> String {
    let parsed = match drops {
        Value::String(text) => text.parse::<u64>().ok(),
        Value::Number(number) => number.as_u64(),
        _ => None,
    };
    match parsed {
        Some(drops) => format!(
            "{}.{:06} XRP",
            format_number(drops / 1_000_000),
            drops % 1_000_000
        ),
        None => value_text(drops),
    }
}

/// An XRPL amount: drops string or `{currency, issuer, value}`.
pub fn format_amount(amount: &Value) -> String {
    match amount {
        Value::Object(object) => {
            let value = object.get("value").map(value_text).unwrap_or_default();
            let currency = object.get("currency").map(value_text).unwrap_or_default();
            match object.get("issuer").and_then(Value::as_str) {
                Some(issuer) => format!("{value} {currency}/{issuer}"),
                None => format!("{value} {currency}"),
            }
        }
        Value::Null => "—".to_owned(),
        other => format_drops(other),
    }
}

/// Seconds → "3d 4h", "2h 5m", "4m 10s".
pub fn format_duration(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3600;
    let minutes = (seconds % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m {}s", seconds % 60)
    }
}

/// A JSON value as display text: strings without quotes, numbers with
/// separators left as-is, null as "—".
pub fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "—".to_owned(),
        Value::Bool(flag) => if *flag { "yes" } else { "no" }.to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) if items.is_empty() => "—".to_owned(),
        Value::Object(object) if object.is_empty() => "—".to_owned(),
        Value::Array(items)
            if items
                .iter()
                .all(|item| !item.is_object() && !item.is_array()) =>
        {
            items.iter().map(value_text).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

/// `field` as text, or "—" when missing.
pub fn field(value: &Value, key: &str) -> String {
    value.get(key).map_or_else(|| "—".to_owned(), value_text)
}

/// Snake/Camel case key → "Words with spaces" label.
pub fn label_for(key: &str) -> String {
    let mut out = String::new();
    let mut previous_lower = false;
    for c in key.chars() {
        if c == '_' {
            out.push(' ');
            previous_lower = false;
            continue;
        }
        if c.is_uppercase() && previous_lower {
            out.push(' ');
        }
        previous_lower = c.is_lowercase() || c.is_ascii_digit();
        out.push(c);
    }
    let mut chars = out.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => out,
    }
}

/// Render any JSON object as nested labelled rows. Used for responses that
/// have no dedicated layout (server-info, get-counts, fetch-info, ...).
pub fn tree(value: &Value) {
    tree_at(value, 1);
}

fn tree_at(value: &Value, depth: usize) {
    let indent = INDENT.repeat(depth);
    match value {
        Value::Object(object) => {
            for (key, item) in object {
                if key == "status" && item == "success" {
                    continue;
                }
                match item {
                    Value::Object(inner) if !inner.is_empty() => {
                        println!("{indent}{}", bold(&label_for(key)));
                        tree_at(item, depth + 1);
                    }
                    Value::Array(items)
                        if items
                            .iter()
                            .any(|entry| entry.is_object() || entry.is_array()) =>
                    {
                        println!(
                            "{indent}{}  {}",
                            bold(&label_for(key)),
                            muted(&format!("{} items", items.len()))
                        );
                        for (index, entry) in items.iter().enumerate() {
                            println!("{indent}{INDENT}{}", muted(&format!("#{}", index + 1)));
                            tree_at(entry, depth + 2);
                        }
                    }
                    _ => kv_at(depth, &label_for(key), &value_text(item)),
                }
            }
        }
        Value::Array(items) => {
            for (index, entry) in items.iter().enumerate() {
                println!("{indent}{}", muted(&format!("#{}", index + 1)));
                tree_at(entry, depth + 1);
            }
        }
        other => println!("{indent}{}", value_text(other)),
    }
}

#[cfg(test)]
#[path = "ui_tests.rs"]
pub(crate) mod tests;
