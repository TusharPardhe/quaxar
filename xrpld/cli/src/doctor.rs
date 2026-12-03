//! `quaxar doctor`: pre-flight checks. Exit 1 when any check fails.

use std::path::Path;
use std::time::Duration;

use serde_json::json;

use crate::ui::{self, Tone};
use crate::{EXIT_FAILURE, EXIT_OK, Rpc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Check {
    pub name: &'static str,
    pub outcome: Outcome,
    pub detail: String,
}

fn check(name: &'static str, outcome: Outcome, detail: impl Into<String>) -> Check {
    Check {
        name,
        outcome,
        detail: detail.into(),
    }
}

/// `host:port` of an http(s) URL.
pub fn url_authority(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if authority.is_empty() {
        return None;
    }
    let has_port = if authority.starts_with('[') {
        authority.contains("]:")
    } else {
        authority.contains(':')
    };
    if has_port {
        Some(authority.to_owned())
    } else if url.starts_with("https") {
        Some(format!("{authority}:443"))
    } else {
        Some(format!("{authority}:80"))
    }
}

fn database_path(conf: &Path) -> Option<String> {
    let text = std::fs::read_to_string(conf).ok()?;
    let config = crate::config_check::parse_basic_config_text(&text);
    config
        .section("database_path")
        .lines()
        .iter()
        .map(|line| line.trim().to_owned())
        .find(|line| !line.is_empty())
}

pub fn checks(rpc: &Rpc, conf: Option<&Path>) -> Vec<Check> {
    let mut results = Vec::new();

    match conf {
        Some(path) => {
            let report = crate::config_check::check_file(path);
            results.push(if report.passed() {
                check(
                    "config",
                    if report.warnings.is_empty() {
                        Outcome::Pass
                    } else {
                        Outcome::Warn
                    },
                    format!("{} ({} warnings)", path.display(), report.warnings.len()),
                )
            } else {
                check(
                    "config",
                    Outcome::Fail,
                    format!("{}: {}", path.display(), report.errors.join("; ")),
                )
            });
            if let Some(dir) = database_path(path) {
                let probe = Path::new(&dir).join(".quaxar-doctor-probe");
                let writable =
                    std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&probe, b"ok").is_ok();
                let _ = std::fs::remove_file(&probe);
                results.push(if writable {
                    check("database path", Outcome::Pass, format!("{dir} is writable"))
                } else {
                    check(
                        "database path",
                        Outcome::Fail,
                        format!("cannot write to {dir}"),
                    )
                });
            }
        }
        None => results.push(check(
            "config",
            Outcome::Warn,
            "no config file found; pass --conf <file>",
        )),
    }

    let authority = url_authority(&rpc.url);
    let port_open = authority.as_deref().is_some_and(|authority| {
        use std::net::ToSocketAddrs;
        authority
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.next())
            .is_some_and(|addr| {
                std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
            })
    });
    results.push(if port_open {
        check(
            "RPC port",
            Outcome::Pass,
            format!("{} accepts connections", rpc.url),
        )
    } else {
        check(
            "RPC port",
            Outcome::Fail,
            format!("nothing listening at {}", rpc.url),
        )
    });

    if port_open {
        results.push(match rpc.call("server_info", json!({})) {
            Ok(result) => {
                let state = result["info"]["server_state"].as_str().unwrap_or("unknown");
                let tone = crate::node::state_tone(state);
                check(
                    "node",
                    if tone == Tone::Success {
                        Outcome::Pass
                    } else {
                        Outcome::Warn
                    },
                    format!("answers; state {state}"),
                )
            }
            Err(error) => check("node", Outcome::Fail, error.message),
        });
    }

    let dns = {
        use std::net::ToSocketAddrs;
        "s1.ripple.com:51235".to_socket_addrs().is_ok()
    };
    results.push(if dns {
        check("DNS", Outcome::Pass, "s1.ripple.com resolves")
    } else {
        check(
            "DNS",
            Outcome::Warn,
            "cannot resolve s1.ripple.com (fine for a private network)",
        )
    });
    results
}

pub fn run(rpc: &Rpc, conf: Option<&Path>) -> u8 {
    let results = {
        let _spinner = ui::Spinner::new("Running checks...");
        checks(rpc, conf)
    };
    let failed = results.iter().any(|c| c.outcome == Outcome::Fail);
    if ui::json_mode() {
        ui::print_json(&json!({
            "passed": !failed,
            "checks": results.iter().map(|c| json!({
                "name": c.name,
                "result": match c.outcome { Outcome::Pass => "pass", Outcome::Warn => "warn", Outcome::Fail => "fail" },
                "detail": c.detail,
            })).collect::<Vec<_>>(),
        }));
    } else {
        ui::header("Pre-flight checks");
        for c in &results {
            let tone = match c.outcome {
                Outcome::Pass => Tone::Success,
                Outcome::Warn => Tone::Warning,
                Outcome::Fail => Tone::Danger,
            };
            println!(
                "{}{} {} {}",
                ui::INDENT,
                ui::dot(tone),
                ui::pad(c.name, 14),
                ui::muted(&c.detail)
            );
        }
        ui::gap();
        if failed {
            ui::status_line(Tone::Danger, "Some checks failed", "");
        } else {
            ui::status_line(Tone::Success, "All checks passed", "");
        }
    }
    if failed { EXIT_FAILURE } else { EXIT_OK }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorities() {
        assert_eq!(
            url_authority("http://127.0.0.1:5005").as_deref(),
            Some("127.0.0.1:5005")
        );
        assert_eq!(
            url_authority("https://s2.ripple.com/").as_deref(),
            Some("s2.ripple.com:443")
        );
        assert_eq!(
            url_authority("http://[::1]:5005/").as_deref(),
            Some("[::1]:5005")
        );
    }

    #[test]
    fn doctor_fails_when_node_unreachable_or_config_missing() {
        let results = checks(
            &Rpc::new("http://127.0.0.1:9"),
            Some(Path::new("/nonexistent/quaxar.cfg")),
        );
        assert!(
            results
                .iter()
                .any(|c| c.name == "config" && c.outcome == Outcome::Fail)
        );
        assert!(
            results
                .iter()
                .any(|c| c.name == "RPC port" && c.outcome == Outcome::Fail)
        );
    }
}
