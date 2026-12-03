//! Wire format of the public URL relay protocol (design
//! `docs/design/2026-12-03-public-urls.md`): JSON text frames on one
//! WebSocket, plus the name and relay URL rules both ends enforce.

use serde::{Deserialize, Serialize};

/// The relay the node dials when `[public_url] relay` is not set.
pub const DEFAULT_RELAY: &str = "wss://tunnel.quaxar.xyz/v1/connect";

/// `hello.version`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Prefix of the signed hello message:
/// `quaxar-public-url-v1:<nonce>:<name or empty>`.
pub const SIGNATURE_DOMAIN: &str = "quaxar-public-url-v1";

/// Names the relay refuses (design "Names").
const RESERVED_NAMES: &[&str] = &[
    "www",
    "tunnel",
    "api",
    "app",
    "admin",
    "dashboard",
    "docs",
    "status",
    "mail",
    "smtp",
    "imap",
    "ftp",
    "ns",
    "ns1",
    "ns2",
    "cdn",
    "static",
    "assets",
    "blog",
    "support",
    "help",
    "login",
    "auth",
    "account",
    "accounts",
    "wallet",
    "billing",
    "security",
    "abuse",
    "root",
    "test",
    "localhost",
    "validator",
    "validators",
    "node",
    "nodes",
    "rpc",
    "ws",
    "wss",
];

/// Substrings no name may contain.
const RESERVED_SUBSTRINGS: &[&str] = &["quaxar", "ripple", "xrpl", "xrp-ledger", "official"];

/// Check a requested name: `^[a-z0-9]([a-z0-9-]{1,30}[a-z0-9])$`, no `--`,
/// not reserved.
pub fn validate_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    let well_formed = (3..=32).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && bytes.first() != Some(&b'-')
        && bytes.last() != Some(&b'-')
        && !name.contains("--");
    if !well_formed {
        return Err(format!(
            "public URL name {name:?} is invalid: use 3 to 32 characters a-z, 0-9 and '-', \
             starting and ending with a letter or digit, without \"--\""
        ));
    }
    if RESERVED_NAMES.contains(&name)
        || RESERVED_SUBSTRINGS
            .iter()
            .any(|reserved| name.contains(reserved))
    {
        return Err(format!("public URL name {name:?} is reserved"));
    }
    Ok(())
}

/// A relay endpoint the node may dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayUrl {
    url: String,
    host: String,
    port: u16,
    tls: bool,
}

impl RelayUrl {
    /// Parse `relay`. Only `wss://` is accepted.
    pub fn parse(relay: &str) -> Result<Self, String> {
        Self::parse_inner(relay, false)
    }

    /// Like [`Self::parse`], but also accepts `ws://` to a loopback host,
    /// for the in-process fake relay of the tests. Not available outside
    /// test builds.
    #[cfg(test)]
    pub(crate) fn parse_loopback_for_tests(relay: &str) -> Result<Self, String> {
        Self::parse_inner(relay, true)
    }

    fn parse_inner(relay: &str, allow_loopback_ws: bool) -> Result<Self, String> {
        let uri: http::Uri = relay
            .parse()
            .map_err(|_| format!("public URL relay {relay:?} is not a valid URL"))?;
        let tls = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") => false,
            _ => return Err(format!("public URL relay {relay:?} must start with wss://")),
        };
        let host = uri
            .host()
            .filter(|host| !host.is_empty())
            .ok_or_else(|| format!("public URL relay {relay:?} has no host"))?
            .to_owned();
        if relay.contains('@') {
            return Err(format!(
                "public URL relay {relay:?} must not contain credentials"
            ));
        }
        if !tls {
            let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
            if !(allow_loopback_ws && loopback) {
                return Err(format!(
                    "public URL relay {relay:?} must use wss:// (TLS); ws:// is refused"
                ));
            }
        }
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        Ok(Self {
            url: relay.to_owned(),
            host,
            port,
            tls,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.url
    }

    /// Host as written in the URL (IPv6 keeps its brackets).
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn is_tls(&self) -> bool {
        self.tls
    }
}

/// The message the node signs in `hello`.
pub fn signed_message(nonce: &str, name: Option<&str>) -> Vec<u8> {
    format!("{SIGNATURE_DOMAIN}:{nonce}:{}", name.unwrap_or("")).into_bytes()
}

/// Frames the relay sends.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayFrame {
    Challenge {
        nonce: String,
    },
    Ready {
        name: String,
        url: String,
    },
    Error {
        code: String,
        #[serde(default)]
        message: String,
    },
    Ping,
    /// Answer to the node's own `ping`.
    Pong,
    Request {
        id: u32,
        method: String,
        path: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        client_ip: Option<String>,
        #[serde(default)]
        body: Option<String>,
    },
    WsOpen {
        id: u32,
        path: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        client_ip: Option<String>,
    },
    WsMessage {
        id: u32,
        text: String,
    },
    WsClose {
        id: u32,
        #[serde(default)]
        code: Option<u16>,
    },
}

/// Frames the node sends.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeFrame {
    Hello {
        version: u32,
        public_key: String,
        name: Option<String>,
        signature: String,
    },
    Ping,
    Pong,
    Release,
    Response {
        id: u32,
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    WsAccept {
        id: u32,
    },
    WsReject {
        id: u32,
        status: u16,
    },
    WsMessage {
        id: u32,
        text: String,
    },
    WsClose {
        id: u32,
        code: u16,
    },
}

impl NodeFrame {
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).expect("node frames always serialize")
    }
}

/// Relay error codes after which retrying cannot succeed; the client stops
/// and reports the error instead of reconnecting. `login_required` and
/// `name_limit` (custom names need a linked account, at most 3 on the free
/// plan) are terminal too.
pub fn is_terminal_error(code: &str) -> bool {
    matches!(
        code,
        "name_taken"
            | "name_invalid"
            | "name_reserved"
            | "bad_signature"
            | "version"
            | "login_required"
            | "name_limit"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_spec_format() {
        for good in ["abc", "brave-otter-42", "a1b", "0-0", &"a".repeat(32)] {
            assert!(validate_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "ab",
            "-abc",
            "abc-",
            "a--b",
            "ABC",
            "ab_c",
            "ab.c",
            "ab c",
            &"a".repeat(33),
            "héllo",
        ] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reserved_names_and_substrings_are_refused() {
        for reserved in [
            "www",
            "admin",
            "wss",
            "my-quaxar",
            "rippled1",
            "xrpl-node",
            "official-x",
        ] {
            assert!(validate_name(reserved).unwrap_err().contains("reserved"));
        }
    }

    #[test]
    fn relay_url_requires_wss() {
        let relay = RelayUrl::parse(DEFAULT_RELAY).expect("default relay");
        assert!(relay.is_tls());
        assert_eq!(relay.host(), "tunnel.quaxar.xyz");
        assert_eq!(relay.port(), 443);

        for bad in [
            "ws://tunnel.quaxar.xyz/v1/connect",
            "http://tunnel.quaxar.xyz/v1/connect",
            "https://tunnel.quaxar.xyz/v1/connect",
            "tunnel.quaxar.xyz",
            "wss://user:pw@tunnel.quaxar.xyz/v1/connect",
            "ws://127.0.0.1:9/v1/connect",
            "ws://localhost:9/v1/connect",
            "",
        ] {
            assert!(RelayUrl::parse(bad).is_err(), "{bad}");
        }
        // Loopback ws:// is only accepted when the caller allows it (tests).
        assert!(RelayUrl::parse_loopback_for_tests("ws://127.0.0.1:9/v1/connect").is_ok());
        assert!(RelayUrl::parse_loopback_for_tests("ws://localhost:9/v1/connect").is_ok());
        assert!(RelayUrl::parse_loopback_for_tests("ws://10.0.0.1:9/v1/connect").is_err());
        assert!(RelayUrl::parse_loopback_for_tests("ws://example.com/v1/connect").is_err());
    }

    #[test]
    fn frames_parse_and_render() {
        let frame: RelayFrame = serde_json::from_str(
            r#"{"type":"request","id":7,"method":"POST","path":"/","headers":[["content-type","application/json"]],"client_ip":"203.0.113.9","body":"e30="}"#,
        )
        .expect("request frame");
        assert!(matches!(frame, RelayFrame::Request { id: 7, .. }));
        assert!(serde_json::from_str::<RelayFrame>(r#"{"type":"request","id":-1}"#).is_err());
        assert!(serde_json::from_str::<RelayFrame>(r#"{"type":"nope"}"#).is_err());
        assert_eq!(
            NodeFrame::Response {
                id: 7,
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                body: "e30=".into(),
            }
            .to_text(),
            r#"{"type":"response","id":7,"status":200,"headers":[["content-type","application/json"]],"body":"e30="}"#
        );
        assert_eq!(NodeFrame::Pong.to_text(), r#"{"type":"pong"}"#);
        assert_eq!(NodeFrame::Ping.to_text(), r#"{"type":"ping"}"#);
        assert!(matches!(
            serde_json::from_str::<RelayFrame>(r#"{"type":"pong"}"#),
            Ok(RelayFrame::Pong)
        ));
        assert_eq!(
            NodeFrame::Hello {
                version: 1,
                public_key: "k".into(),
                name: None,
                signature: "s".into(),
            }
            .to_text(),
            r#"{"type":"hello","version":1,"public_key":"k","name":null,"signature":"s"}"#
        );
    }
}
