//! `[public_url]` configuration.
//!
//! ```text
//! [public_url]
//! enabled = true          # default false
//! name = brave-otter-42   # optional; a random name otherwise
//! relay = wss://...       # optional; wss:// only
//! key_file = /path        # optional; default [database_path]/public_url.key
//! ```

use std::path::PathBuf;

use basics::basic_config::BasicConfig;

use super::key::{KEY_FILE_NAME, KeyLocation};
use super::protocol::{DEFAULT_RELAY, RelayUrl, validate_name};

pub const SECTION: &str = "public_url";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrlConfig {
    /// Start the public URL at boot.
    pub enabled: bool,
    /// Name to claim; `None` asks the relay for a random one.
    pub name: Option<String>,
    pub relay: RelayUrl,
    pub key: KeyLocation,
}

impl Default for PublicUrlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            name: None,
            relay: RelayUrl::parse(DEFAULT_RELAY).expect("default relay is valid"),
            key: KeyLocation::Memory,
        }
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

impl PublicUrlConfig {
    /// Read and validate `[public_url]`. Errors name the bad setting; the
    /// node refuses to start on them.
    pub fn from_basic_config(config: &BasicConfig) -> Result<Self, String> {
        let database_path = config
            .legacy("database_path")
            .map_err(|error| error.to_string())?;
        let default_key = if database_path.trim().is_empty() {
            KeyLocation::Memory
        } else {
            KeyLocation::File(PathBuf::from(database_path.trim()).join(KEY_FILE_NAME))
        };
        let mut result = Self {
            key: default_key,
            ..Self::default()
        };
        if !config.exists(SECTION) {
            return Ok(result);
        }
        let section = config.section(SECTION);
        for line in section.lines() {
            let Some((key, value)) = line.split_once('=') else {
                return Err(format!(
                    "[{SECTION}]: expected `key = value`, found {line:?}"
                ));
            };
            let value = value.trim();
            match key.trim() {
                "enabled" => {
                    result.enabled = parse_bool(value).ok_or_else(|| {
                        format!("[{SECTION}] enabled must be true or false, found {value:?}")
                    })?;
                }
                "name" => {
                    if !value.is_empty() {
                        validate_name(value).map_err(|error| format!("[{SECTION}] {error}"))?;
                        result.name = Some(value.to_owned());
                    }
                }
                "relay" => {
                    result.relay =
                        RelayUrl::parse(value).map_err(|error| format!("[{SECTION}] {error}"))?;
                }
                "key_file" => {
                    if value.is_empty() {
                        return Err(format!("[{SECTION}] key_file must not be empty"));
                    }
                    result.key = KeyLocation::File(PathBuf::from(value));
                }
                other => {
                    return Err(format!(
                        "[{SECTION}] unknown setting {other:?} (expected enabled, name, relay or key_file)"
                    ));
                }
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> BasicConfig {
        let mut config = BasicConfig::default();
        let mut section = String::new();
        for line in text.lines() {
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.to_owned();
                config.section_mut(section.clone());
            } else {
                config.section_mut(section.clone()).append(line);
            }
        }
        config
    }

    #[test]
    fn missing_section_is_disabled() {
        let parsed = PublicUrlConfig::from_basic_config(&config("[database_path]\n/var/db\n"))
            .expect("valid");
        assert!(!parsed.enabled);
        assert_eq!(parsed.name, None);
        assert_eq!(parsed.relay.as_str(), DEFAULT_RELAY);
        assert_eq!(
            parsed.key,
            KeyLocation::File(PathBuf::from("/var/db/public_url.key"))
        );
        let parsed = PublicUrlConfig::from_basic_config(&config("[server]\n")).expect("valid");
        assert_eq!(parsed.key, KeyLocation::Memory);
    }

    #[test]
    fn section_is_parsed() {
        let parsed = PublicUrlConfig::from_basic_config(&config(
            "[public_url]\nenabled = true\nname = brave-otter-42\nrelay = wss://relay.example/v1/connect\nkey_file = /k/pu.key\n",
        ))
        .expect("valid");
        assert!(parsed.enabled);
        assert_eq!(parsed.name.as_deref(), Some("brave-otter-42"));
        assert_eq!(parsed.relay.as_str(), "wss://relay.example/v1/connect");
        assert_eq!(parsed.key, KeyLocation::File(PathBuf::from("/k/pu.key")));
    }

    #[test]
    fn bad_settings_are_startup_errors() {
        for (text, needle) in [
            ("[public_url]\nenabled = maybe\n", "enabled"),
            ("[public_url]\nname = Bad_Name\n", "invalid"),
            ("[public_url]\nname = admin\n", "reserved"),
            (
                "[public_url]\nrelay = ws://tunnel.quaxar.xyz/v1/connect\n",
                "wss://",
            ),
            (
                "[public_url]\nrelay = ws://127.0.0.1:9/v1/connect\n",
                "wss://",
            ),
            (
                "[public_url]\nrelay = https://tunnel.quaxar.xyz/\n",
                "wss://",
            ),
            ("[public_url]\nenable = true\n", "unknown setting"),
            ("[public_url]\nkey_file =\n", "key_file"),
            ("[public_url]\nturn it on\n", "key = value"),
        ] {
            let error = PublicUrlConfig::from_basic_config(&config(text)).unwrap_err();
            assert!(error.contains(needle), "{text}: {error}");
        }
    }
}
