//! `quaxar cli`: an interactive shell over every subcommand.
//!
//! Type a command with its arguments (`account rXXX`, `amendments vote AMM
//! reject`). While the first word is being typed, matching commands are
//! listed; ↑/↓ select, Tab completes, Enter runs. ↑/↓ on an empty line or
//! after the first word walk the history (kept in ~/.quaxar_history).
//! `stop` and amendment votes ask for confirmation. When stdin is not a
//! terminal, each input line is run as a command.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Color, Print, ResetColor, SetForegroundColor},
    terminal::{self, ClearType},
};

use crate::ui::{self, Tone};
use crate::{CliError, Context, EXIT_FAILURE, EXIT_OK, EXIT_USAGE, report};

const MAX_VISIBLE: usize = 8;
const HISTORY_LIMIT: usize = 500;

fn color(tone: Tone) -> Color {
    let (r, g, b) = tone.rgb();
    Color::Rgb { r, g, b }
}

/// Split a command line into words. Supports '…' and "…" quoting and
/// backslash escapes, so JSON arguments can be passed.
pub fn split_line(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    in_word = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            (None, c) => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote".to_owned());
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut haystack = haystack.chars();
    needle.chars().all(|c| haystack.any(|h| h == c))
}

/// Indexes of commands matching `input`: prefix matches first, then
/// substring, then fuzzy (letters in order).
pub fn filter_commands(input: &str, names: &[(String, String)]) -> Vec<usize> {
    let input = input.trim().to_lowercase();
    if input.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<(u8, usize)> = names
        .iter()
        .enumerate()
        .filter_map(|(index, (name, _))| {
            if name.starts_with(&input) {
                Some((0, index))
            } else if name.contains(&input) {
                Some((1, index))
            } else if is_subsequence(&input, name) {
                Some((2, index))
            } else {
                None
            }
        })
        .collect();
    ranked.sort();
    ranked.into_iter().map(|(_, index)| index).collect()
}

/// A confirmation question for commands that change the node, if needed.
pub fn confirmation(args: &[String], url: &str) -> Option<String> {
    match args.first().map(String::as_str) {
        Some("stop") => Some(format!("Stop the node at {url}?")),
        Some("amendments") if args.get(1).map(String::as_str) == Some("vote") => Some(format!(
            "Vote {} on {} at {url}?",
            args.get(3).map_or("?", String::as_str),
            args.get(2).map_or("?", String::as_str)
        )),
        _ => None,
    }
}

fn history_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".quaxar_history"))
}

fn load_history() -> Vec<String> {
    history_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| text.lines().map(ToOwned::to_owned).collect())
        .unwrap_or_default()
}

fn save_history(history: &[String]) {
    if let Some(path) = history_path() {
        let start = history.len().saturating_sub(HISTORY_LIMIT);
        let _ = std::fs::write(path, history[start..].join("\n") + "\n");
    }
}

fn ask(question: &str) -> bool {
    print!("{}{} {} ", ui::INDENT, question, ui::muted("[y/N]"));
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

fn print_help(names: &[(String, String)]) {
    ui::header("Commands");
    let width = names.iter().map(|(name, _)| name.len()).max().unwrap_or(0) + 2;
    for (name, about) in names {
        println!("{}{}{}", ui::INDENT, ui::pad(name, width), ui::muted(about));
    }
    ui::gap();
    ui::note(
        "type a command with its arguments, e.g. `account rXXX`; `<command> --help` for details; `exit` to leave",
    );
}

/// Run one line; returns false to leave the shell.
fn run_one(ctx: &Context<'_>, names: &[(String, String)], line: &str, confirm: bool) -> bool {
    let args = match split_line(line) {
        Ok(args) => args,
        Err(error) => {
            ui::error(&error, None);
            return true;
        }
    };
    let Some(first) = args.first() else {
        return true;
    };
    match first.as_str() {
        "exit" | "quit" => return false,
        "help" | "?" => {
            print_help(names);
            return true;
        }
        "cli" | "run" => {
            ui::error(&format!("`{first}` cannot be used inside the shell"), None);
            return true;
        }
        _ => {}
    }
    if confirm
        && let Some(question) = confirmation(&args, &ctx.rpc.url)
        && !ask(&question)
    {
        ui::note("cancelled");
        return true;
    }
    match ctx.run_line {
        Some(run_line) => {
            let code = run_line(&args);
            if code != EXIT_OK {
                ui::note(&format!("exit code {code}"));
            }
        }
        None => {
            report(&CliError::new("the shell cannot run commands here"));
        }
    }
    true
}

pub fn run(ctx: &Context<'_>) -> u8 {
    let names = crate::command_names();
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        // Script mode: one command per line, no prompt, no confirmation.
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else {
                return EXIT_FAILURE;
            };
            if !run_one(ctx, &names, &line, false) {
                break;
            }
        }
        return EXIT_OK;
    }
    if ui::json_mode() {
        report(&CliError::usage(
            "the interactive shell does not support --json",
        ));
        return EXIT_USAGE;
    }

    crate::logo::print_logo_with(true);
    ui::note(&format!(
        "connected to {}. Type to filter, ↑↓ select, Tab complete, Enter run, `help`, Ctrl+D exit.",
        ctx.rpc.url
    ));
    println!();

    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stdout(), cursor::Show);
        original_hook(info);
    }));

    let mut history = load_history();
    let mut shell = Shell::new(&names);
    let mut stdout = io::stdout();
    if terminal::enable_raw_mode().is_err() {
        ui::error("cannot enter interactive mode; run commands directly", None);
        return EXIT_FAILURE;
    }
    shell.prompt_row = cursor::position().map(|(_, row)| row).unwrap_or(0);
    shell.render(&mut stdout);

    loop {
        let Ok(event) = event::read() else {
            break;
        };
        match event {
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind,
                ..
            }) => {
                if kind == KeyEventKind::Release {
                    continue;
                }
                match code {
                    KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                        if shell.input.is_empty() {
                            break;
                        }
                        shell.set_input(String::new());
                    }
                    KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => break,
                    KeyCode::Char(c) => {
                        let mut input = shell.input.clone();
                        input.push(c);
                        shell.set_input(input);
                    }
                    KeyCode::Backspace => {
                        let mut input = shell.input.clone();
                        input.pop();
                        shell.set_input(input);
                    }
                    KeyCode::Tab => shell.complete(),
                    KeyCode::Down => {
                        if shell.matches.is_empty() {
                            shell.history_next(&history);
                        } else {
                            shell.select(1);
                        }
                    }
                    KeyCode::Up => {
                        if shell.matches.is_empty() {
                            shell.history_prev(&history);
                        } else {
                            shell.select(-1);
                        }
                    }
                    KeyCode::Esc => shell.set_input(String::new()),
                    KeyCode::Enter => {
                        let line = shell.line_to_run();
                        if line.trim().is_empty() {
                            shell.render(&mut stdout);
                            continue;
                        }
                        let _ = execute!(
                            stdout,
                            cursor::MoveTo(0, shell.prompt_row),
                            terminal::Clear(ClearType::FromCursorDown),
                            SetForegroundColor(color(Tone::Accent)),
                            Print("  ❯ "),
                            ResetColor,
                            Print(&line),
                            Print("\r\n\r\n")
                        );
                        let _ = terminal::disable_raw_mode();
                        if history.last() != Some(&line) {
                            history.push(line.clone());
                            save_history(&history);
                        }
                        let keep_going = run_one(ctx, &names, &line, true);
                        println!();
                        let width = terminal::size().map(|(w, _)| w as usize).unwrap_or(80);
                        println!("{}{}", ui::INDENT, ui::muted(&"╌".repeat(width * 9 / 10)));
                        println!();
                        if !keep_going || terminal::enable_raw_mode().is_err() {
                            return EXIT_OK;
                        }
                        shell.set_input(String::new());
                        shell.history_index = None;
                        shell.prompt_row = cursor::position().map(|(_, row)| row).unwrap_or(0);
                    }
                    _ => {}
                }
                shell.render(&mut stdout);
            }
            Event::Resize(_, _) => shell.render(&mut stdout),
            _ => {}
        }
    }

    let _ = execute!(
        stdout,
        cursor::MoveTo(0, shell.prompt_row),
        terminal::Clear(ClearType::FromCursorDown)
    );
    let _ = terminal::disable_raw_mode();
    println!();
    EXIT_OK
}

struct Shell<'a> {
    names: &'a [(String, String)],
    input: String,
    matches: Vec<usize>,
    selected: usize,
    scroll: usize,
    prompt_row: u16,
    history_index: Option<usize>,
}

impl<'a> Shell<'a> {
    fn new(names: &'a [(String, String)]) -> Self {
        Self {
            names,
            input: String::new(),
            matches: Vec::new(),
            selected: 0,
            scroll: 0,
            prompt_row: 0,
            history_index: None,
        }
    }

    /// Suggestions are shown only while the first word is typed.
    fn set_input(&mut self, input: String) {
        self.matches = if input.contains(' ') {
            Vec::new()
        } else {
            filter_commands(&input, self.names)
        };
        self.input = input;
        self.selected = 0;
        self.scroll = 0;
    }

    fn select(&mut self, step: isize) {
        let last = self.matches.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(step).min(last);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_VISIBLE {
            self.scroll = self.selected + 1 - MAX_VISIBLE;
        }
    }

    fn complete(&mut self) {
        if let Some(&index) = self.matches.get(self.selected) {
            let name = format!("{} ", self.names[index].0);
            self.set_input(name);
        }
    }

    fn line_to_run(&self) -> String {
        match self.matches.get(self.selected) {
            Some(&index) if !self.input.contains(' ') => self.names[index].0.clone(),
            _ => self.input.trim().to_owned(),
        }
    }

    fn history_prev(&mut self, history: &[String]) {
        if history.is_empty() {
            return;
        }
        let index = match self.history_index {
            Some(index) => index.saturating_sub(1),
            None => history.len() - 1,
        };
        self.history_index = Some(index);
        self.input = history[index].clone();
        self.matches.clear();
    }

    fn history_next(&mut self, history: &[String]) {
        match self.history_index {
            Some(index) if index + 1 < history.len() => {
                self.history_index = Some(index + 1);
                self.input = history[index + 1].clone();
            }
            Some(_) => {
                self.history_index = None;
                self.input.clear();
            }
            None => {}
        }
        self.matches.clear();
    }

    fn render(&mut self, out: &mut impl Write) {
        let total = self.matches.len();
        let visible = total.saturating_sub(self.scroll).min(MAX_VISIBLE);
        let more_below = self.scroll + visible < total;
        let more_above = self.scroll > 0;
        let needed = visible as u16
            + u16::from(more_below)
            + u16::from(more_above)
            + if visible > 0 { 1 } else { 0 }
            + 1;
        let (_, height) = terminal::size().unwrap_or((80, 24));
        let below = height.saturating_sub(self.prompt_row + 1);
        if below < needed {
            let deficit = needed - below;
            for _ in 0..deficit {
                let _ = queue!(out, Print("\n"));
            }
            self.prompt_row = self.prompt_row.saturating_sub(deficit);
        }

        let _ = queue!(
            out,
            cursor::MoveTo(0, self.prompt_row),
            terminal::Clear(ClearType::FromCursorDown),
            SetForegroundColor(color(Tone::Accent)),
            Print("  ❯ "),
            ResetColor,
            Print(&self.input)
        );
        // Ghost completion for the selected command.
        if let Some(&index) = self.matches.get(self.selected) {
            let name = &self.names[index].0;
            if let Some(rest) = name.strip_prefix(&self.input.to_lowercase())
                && !rest.is_empty()
            {
                let _ = queue!(
                    out,
                    SetForegroundColor(color(Tone::Muted)),
                    Print(rest),
                    ResetColor
                );
            }
        }

        let width = terminal::size().map(|(w, _)| w as usize).unwrap_or(80);
        let mut row = self.prompt_row + 1;
        if visible > 0 {
            row += 1;
            if more_above {
                let _ = queue!(
                    out,
                    cursor::MoveTo(0, row),
                    SetForegroundColor(color(Tone::Muted)),
                    Print(format!("    ↑ {} more", self.scroll)),
                    ResetColor
                );
                row += 1;
            }
            for (offset, &index) in self
                .matches
                .iter()
                .skip(self.scroll)
                .take(visible)
                .enumerate()
            {
                let (name, about) = &self.names[index];
                let selected = self.scroll + offset == self.selected;
                let about = ui::truncate(about, width.saturating_sub(28));
                let _ = queue!(out, cursor::MoveTo(0, row));
                if selected {
                    let _ = queue!(
                        out,
                        SetForegroundColor(color(Tone::Accent)),
                        Print(format!("  ▸ {}", ui::pad(name, 22))),
                        ResetColor,
                        Print(about)
                    );
                } else {
                    let _ = queue!(
                        out,
                        Print(format!("    {}", ui::pad(name, 22))),
                        SetForegroundColor(color(Tone::Muted)),
                        Print(about),
                        ResetColor
                    );
                }
                row += 1;
            }
            if more_below {
                let _ = queue!(
                    out,
                    cursor::MoveTo(0, row),
                    SetForegroundColor(color(Tone::Muted)),
                    Print(format!("    ↓ {} more", total - self.scroll - visible)),
                    ResetColor
                );
            }
        }
        let column = 4 + self.input.chars().count() as u16;
        let _ = queue!(out, cursor::MoveTo(column, self.prompt_row));
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<(String, String)> {
        [
            "status",
            "server-info",
            "sync-status",
            "stop",
            "amendments",
            "account",
        ]
        .iter()
        .map(|name| ((*name).to_owned(), String::new()))
        .collect()
    }

    #[test]
    fn split_handles_quotes_and_json() {
        assert_eq!(split_line("account  rXXX").unwrap(), ["account", "rXXX"]);
        assert_eq!(
            split_line(r#"rpc ledger '{"ledger_index":"validated"}'"#).unwrap(),
            ["rpc", "ledger", r#"{"ledger_index":"validated"}"#]
        );
        assert_eq!(split_line(r#"a "b c" d\ e"#).unwrap(), ["a", "b c", "d e"]);
        assert_eq!(split_line("x ''").unwrap(), ["x", ""]);
        assert!(split_line("a 'b").is_err());
        assert!(split_line("   ").unwrap().is_empty());
    }

    #[test]
    fn filter_prefers_prefix_then_substring_then_fuzzy() {
        let names = names();
        let found: Vec<&str> = filter_commands("st", &names)
            .into_iter()
            .map(|index| names[index].0.as_str())
            .collect();
        assert_eq!(found[..2], ["status", "stop"]);
        assert!(found.contains(&"sync-status"));
        let fuzzy: Vec<&str> = filter_commands("srvinf", &names)
            .into_iter()
            .map(|index| names[index].0.as_str())
            .collect();
        assert_eq!(fuzzy, ["server-info"]);
        assert!(filter_commands("", &names).is_empty());
    }

    #[test]
    fn stop_and_votes_need_confirmation() {
        let args = |line: &str| split_line(line).unwrap();
        assert!(confirmation(&args("stop"), "u").is_some());
        assert!(
            confirmation(&args("amendments vote AMM reject"), "u")
                .unwrap()
                .contains("reject on AMM")
        );
        assert!(confirmation(&args("amendments"), "u").is_none());
        assert!(confirmation(&args("status"), "u").is_none());
    }

    #[test]
    fn shell_shows_full_clap_command_set() {
        let names = crate::command_names();
        for name in [
            "status",
            "account",
            "amendments",
            "book-offers",
            "export-snapshot",
            "completions",
        ] {
            assert!(names.iter().any(|(n, _)| n == name), "{name} missing");
        }
    }
}
