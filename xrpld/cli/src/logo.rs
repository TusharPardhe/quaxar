//! The QUAXAR banner shown by the interactive shell.

use std::io::{IsTerminal, Write, stdout};
use std::thread;
use std::time::Duration;

use crate::ui::{self, Tone};

const Q: [&str; 6] = [
    " ██████╗ ",
    "██╔═══██╗",
    "██║   ██║",
    "██║▄▄ ██║",
    "╚██████╔╝",
    " ╚══▀▀═╝ ",
];
const U: [&str; 6] = [
    "██╗   ██╗",
    "██║   ██║",
    "██║   ██║",
    "██║   ██║",
    "╚██████╔╝",
    " ╚═════╝ ",
];
const A: [&str; 6] = [
    " █████╗ ",
    "██╔══██╗",
    "███████║",
    "██╔══██║",
    "██║  ██║",
    "╚═╝  ╚═╝",
];
const X: [&str; 6] = [
    "██╗  ██╗",
    "╚██╗██╔╝",
    " ╚███╔╝ ",
    " ██╔██╗ ",
    "██╔╝ ██╗",
    "╚═╝  ╚═╝",
];
const R: [&str; 6] = [
    "██████╗ ",
    "██╔══██╗",
    "██████╔╝",
    "██╔══██╗",
    "██║  ██║",
    "╚═╝  ╚═╝",
];

/// The six banner lines spelling QUAXAR.
pub fn logo_lines() -> Vec<String> {
    let letters = [Q, U, A, X, A, R];
    (0..6)
        .map(|row| letters.iter().map(|letter| letter[row]).collect::<String>())
        .collect()
}

fn terminal_width() -> usize {
    terminal_size::terminal_size()
        .map(|(width, _)| width.0 as usize)
        .unwrap_or(80)
}

/// Print the banner without animation.
pub fn print_logo() {
    print_logo_with(false);
}

/// Print the banner; animate line by line only when `animate` is set and
/// stdout is a terminal.
pub fn print_logo_with(animate: bool) {
    let animate = animate && stdout().is_terminal();
    let lines = logo_lines();
    let logo_width = lines[0].chars().count();
    let pad = " ".repeat(terminal_width().saturating_sub(logo_width) / 2);
    let mut out = stdout();
    println!();
    for line in &lines {
        println!("{pad}{}", ui::paint_bold(Tone::Accent, line));
        if animate {
            out.flush().ok();
            thread::sleep(Duration::from_millis(40));
        }
    }
    let subtitle = format!("v{} · XRP Ledger node", env!("CARGO_PKG_VERSION"));
    let sub_pad = " ".repeat(terminal_width().saturating_sub(subtitle.chars().count()) / 2);
    println!();
    println!("{sub_pad}{}", ui::muted(&subtitle));
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_spells_quaxar_with_even_lines() {
        let lines = logo_lines();
        assert_eq!(lines.len(), 6);
        let width = lines[0].chars().count();
        assert!(lines.iter().all(|line| line.chars().count() == width));
        // Six letters: Q U A X A R.
        assert_eq!(width, 9 + 9 + 8 + 8 + 8 + 8);
        print_logo();
    }
}
