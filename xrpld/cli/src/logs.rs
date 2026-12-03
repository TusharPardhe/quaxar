//! `quaxar logs`: print (and follow) the node log file from `[debug_logfile]`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::ui;
use crate::{CliError, EXIT_FAILURE, EXIT_OK, report};

/// `[debug_logfile]` resolved like the node does: relative paths are
/// relative to the config file's directory.
pub fn log_file_from_config(config_text: &str, config_path: &Path) -> Option<PathBuf> {
    let config = crate::config_check::parse_basic_config_text(config_text);
    let value = config
        .section("debug_logfile")
        .lines()
        .iter()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())?
        .to_owned();
    let path = PathBuf::from(&value);
    if path.is_absolute() {
        return Some(path);
    }
    Some(
        config_path
            .parent()
            .map_or_else(|| path.clone(), |dir| dir.join(&path)),
    )
}

/// The last `count` lines of `bytes` (without a trailing empty line).
pub fn last_lines(bytes: &[u8], count: usize) -> &[u8] {
    if count == 0 {
        return &bytes[bytes.len()..];
    }
    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen = 0;
    for (index, byte) in trimmed.iter().enumerate().rev() {
        if *byte == b'\n' {
            seen += 1;
            if seen == count {
                return &bytes[index + 1..];
            }
        }
    }
    bytes
}

/// Read the tail of a file: at most `count` lines from the end.
fn read_tail(file: &mut File, count: usize) -> std::io::Result<Vec<u8>> {
    let len = file.metadata()?.len();
    let mut chunk = 64 * 1024u64;
    loop {
        let start = len.saturating_sub(chunk);
        file.seek(SeekFrom::Start(start))?;
        let mut buffer = Vec::with_capacity((len - start) as usize);
        file.read_to_end(&mut buffer)?;
        let newlines = buffer.iter().filter(|byte| **byte == b'\n').count();
        if start == 0 || newlines > count {
            let mut tail = last_lines(&buffer, count).to_vec();
            if start > 0 && tail.len() == buffer.len() {
                // Started mid-line; drop the partial first line.
                if let Some(position) = tail.iter().position(|byte| *byte == b'\n') {
                    tail.drain(..=position);
                }
            }
            return Ok(tail);
        }
        chunk *= 4;
    }
}

#[cfg(unix)]
fn file_id(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ino()
}

#[cfg(not(unix))]
fn file_id(_metadata: &std::fs::Metadata) -> u64 {
    0
}

pub fn run(conf: Option<&Path>, follow: bool, lines: usize) -> u8 {
    let Some(conf) = conf else {
        return report(
            &CliError::new("no config file: cannot find [debug_logfile]")
                .with_hint("pass --conf <file>; without [debug_logfile] the node logs to stdout (try `journalctl -u quaxar -f`)"),
        );
    };
    let text = match std::fs::read_to_string(conf) {
        Ok(text) => text,
        Err(error) => {
            return report(&CliError::new(format!(
                "cannot read {}: {error}",
                conf.display()
            )));
        }
    };
    let Some(path) = log_file_from_config(&text, conf) else {
        return report(
            &CliError::new(format!(
                "{} has no [debug_logfile]: the node logs to stdout",
                conf.display()
            ))
            .with_hint("under systemd read it with `journalctl -u quaxar -f`"),
        );
    };
    if ui::json_mode() && follow {
        return report(&CliError::usage("--json cannot be used with --follow"));
    }
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            return report(&CliError::new(format!(
                "cannot open the log file {}: {error}",
                path.display()
            )));
        }
    };
    let tail = match read_tail(&mut file, lines) {
        Ok(tail) => tail,
        Err(error) => {
            return report(&CliError::new(format!(
                "cannot read {}: {error}",
                path.display()
            )));
        }
    };
    if ui::json_mode() {
        let text = String::from_utf8_lossy(&tail);
        ui::print_json(&serde_json::json!({
            "file": path.display().to_string(),
            "lines": text.lines().collect::<Vec<_>>(),
        }));
        return EXIT_OK;
    }
    let mut out = std::io::stdout();
    if out.write_all(&tail).is_err() {
        return EXIT_OK;
    }
    if !follow {
        return EXIT_OK;
    }
    let _ = out.flush();
    let mut position = file.stream_position().unwrap_or(0);
    let mut id = file.metadata().map(|m| file_id(&m)).unwrap_or(0);
    let mut buffer = Vec::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        // Rotation renames the file and creates a new one: reopen it.
        if let Ok(metadata) = std::fs::metadata(&path) {
            let rotated = file_id(&metadata) != id || metadata.len() < position;
            if rotated && let Ok(reopened) = File::open(&path) {
                file = reopened;
                position = 0;
                id = file_id(&metadata);
            }
        }
        buffer.clear();
        if file.seek(SeekFrom::Start(position)).is_err() {
            return EXIT_FAILURE;
        }
        match file.read_to_end(&mut buffer) {
            Ok(0) => {}
            Ok(read) => {
                position += read as u64;
                if out.write_all(&buffer).is_err() {
                    return EXIT_OK;
                }
                let _ = out.flush();
            }
            Err(_) => return EXIT_FAILURE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_logfile_is_relative_to_the_config_dir() {
        let config = "[debug_logfile]\nlog/debug.log\n";
        assert_eq!(
            log_file_from_config(config, Path::new("/etc/quaxar/quaxar.cfg")),
            Some(PathBuf::from("/etc/quaxar/log/debug.log"))
        );
        assert_eq!(
            log_file_from_config("[debug_logfile]\n/var/log/q.log\n", Path::new("/x/q.cfg")),
            Some(PathBuf::from("/var/log/q.log"))
        );
        assert_eq!(
            log_file_from_config("[server]\nport_rpc\n", Path::new("/x/q.cfg")),
            None
        );
    }

    #[test]
    fn last_lines_of_text() {
        assert_eq!(last_lines(b"a\nb\nc\n", 2), b"b\nc\n");
        assert_eq!(last_lines(b"a\nb\nc", 2), b"b\nc");
        assert_eq!(last_lines(b"a\nb\n", 5), b"a\nb\n");
        assert_eq!(last_lines(b"a\nb\n", 0), b"");
    }

    #[test]
    fn tail_reads_only_the_end() {
        let dir = std::env::temp_dir().join(format!("quaxar-logs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("debug.log");
        let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        let mut file = File::open(&path).unwrap();
        let tail = read_tail(&mut file, 3).unwrap();
        assert_eq!(tail, b"line 19997\nline 19998\nline 19999\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
