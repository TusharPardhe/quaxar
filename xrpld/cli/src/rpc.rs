//! JSON-RPC client used by the subcommands.

use std::time::Duration;

use serde_json::{Value, json};

/// Where and how to send RPC requests.
#[derive(Debug, Clone, Default)]
pub struct Rpc {
    pub url: String,
    /// `admin_user` / `admin_password` of the configured admin port; added to
    /// every request like rippled's command-line client.
    pub admin_user: Option<String>,
    pub admin_password: Option<String>,
    /// HTTP Basic credentials (`user` / `password` of the port).
    pub basic_auth: Option<(String, String)>,
}

/// A failed command: what to tell the user, and the JSON for `--json`.
#[derive(Debug, Clone)]
pub struct CliError {
    pub message: String,
    pub hint: Option<String>,
    /// Printed on stdout in `--json` mode.
    pub json: Value,
}

impl CliError {
    pub fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            json: json!({"status": "error", "error": "cli_error", "error_message": message}),
            message,
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn usage(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            json: json!({"status": "error", "error": "usage", "error_message": message}),
            message,
            hint: None,
        }
    }
}

impl From<String> for CliError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl Rpc {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Self::default()
        }
    }

    /// True when the URL points at this machine (127.0.0.0/8, ::1,
    /// localhost). Secrets are only sent to such URLs.
    pub fn is_local(&self) -> bool {
        is_local_url(&self.url)
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, CliError> {
        self.call_params(method, vec![params])
    }

    /// Send `{"method": method, "params": params}` and return `result`.
    pub fn call_params(&self, method: &str, mut params: Vec<Value>) -> Result<Value, CliError> {
        for param in &mut params {
            if let Value::Object(object) = param {
                if let Some(user) = &self.admin_user {
                    object
                        .entry("admin_user")
                        .or_insert_with(|| Value::String(user.clone()));
                }
                if let Some(password) = &self.admin_password {
                    object
                        .entry("admin_password")
                        .or_insert_with(|| Value::String(password.clone()));
                }
            }
        }
        let body = json!({"method": method, "params": params});
        let text = self.post(&body)?;
        parse_reply(&self.url, &text)
    }

    /// POST a JSON body and return the response text.
    pub fn post(&self, body: &Value) -> Result<String, CliError> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            // Admin ports often use a self-signed certificate; only accept
            // that for this machine.
            .danger_accept_invalid_certs(self.is_local())
            .build()
            .map_err(|error| CliError::new(format!("cannot create HTTP client: {error}")))?;
        let mut request = client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .body(body.to_string());
        if let Some((user, password)) = &self.basic_auth {
            request = request.basic_auth(user, Some(password));
        }
        let response = request
            .send()
            .map_err(|error| connection_error(&self.url, &error))?;
        let status = response.status();
        let text = response.text().map_err(|error| {
            CliError::new(format!("cannot read reply from {}: {error}", self.url))
        })?;
        if !status.is_success() && serde_json::from_str::<Value>(&text).is_err() {
            return Err(http_error(&self.url, status.as_u16(), &text));
        }
        Ok(text)
    }
}

pub fn is_local_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next().unwrap_or(stripped)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn connection_error(url: &str, error: &reqwest::Error) -> CliError {
    let reason = if error.is_timeout() {
        "timed out".to_owned()
    } else if error.is_connect() {
        "connection refused or host unreachable".to_owned()
    } else {
        error.to_string()
    };
    let message = format!("cannot reach the node at {url}: {reason}");
    CliError {
        json: json!({
            "status": "error",
            "error": "connection_failed",
            "error_message": message,
            "url": url,
        }),
        message,
        hint: Some(
            "is the node running? try `quaxar doctor`, or pass --rpc-url / --conf".to_owned(),
        ),
    }
}

fn http_error(url: &str, status: u16, body: &str) -> CliError {
    let body = body.trim();
    let message = format!(
        "{url} answered HTTP {status}{}",
        if body.is_empty() {
            String::new()
        } else {
            format!(": {}", crate::ui::truncate(body, 200))
        }
    );
    let hint = match status {
        401 | 403 => Some("check the port's user/password and admin= settings".to_owned()),
        _ => None,
    };
    CliError {
        json: json!({"status": "error", "error": "http_error", "http_status": status, "error_message": message, "url": url}),
        message,
        hint,
    }
}

/// Parse a JSON-RPC reply and return `result`, or the error it carries.
pub fn parse_reply(url: &str, text: &str) -> Result<Value, CliError> {
    let reply: Value = serde_json::from_str(text)
        .map_err(|error| CliError::new(format!("{url} sent a reply that is not JSON: {error}")))?;
    let result = reply.get("result").cloned().unwrap_or(reply);
    if result.get("status").and_then(Value::as_str) == Some("error")
        || result.get("error").is_some()
    {
        return Err(rpc_error(result));
    }
    Ok(result)
}

/// An error result from the node.
pub fn rpc_error(result: Value) -> CliError {
    let token = result
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let message = result
        .get("error_message")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            result
                .get("error_exception")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| token.to_owned());
    let message = if message == token {
        message
    } else {
        format!("{message} ({token})")
    };
    let hint = match token {
        "noPermission" | "forbidden" => Some(
            "this needs admin access: run it on the node's host, or check admin= on the RPC port",
        ),
        "notStandalone" => Some("this only works on a node started with --standalone"),
        "noNetwork" | "notSynced" | "noCurrent" | "noClosed" => {
            Some("the node is not synced yet; see `quaxar sync-status`")
        }
        "actNotFound" => Some("the account does not exist in this ledger (is it funded?)"),
        "unknownCmd" => Some("this node does not support that RPC method"),
        "badFeature" => Some("list amendment names with `quaxar amendments`"),
        _ => None,
    };
    CliError {
        message,
        hint: hint.map(ToOwned::to_owned),
        json: result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_urls() {
        assert!(is_local_url("http://127.0.0.1:5005"));
        assert!(is_local_url("https://localhost:51234/"));
        assert!(is_local_url("http://[::1]:5005"));
        assert!(is_local_url("http://user:pw@127.0.0.2:5005"));
        assert!(!is_local_url("https://s2.ripple.com:51234"));
        assert!(!is_local_url("http://10.0.0.5:5005"));
        assert!(!is_local_url("http://localhost.example.com:5005"));
    }

    #[test]
    fn reply_errors_carry_message_hint_and_json() {
        let error = parse_reply(
            "u",
            r#"{"result":{"status":"error","error":"noPermission","error_message":"You don't have permission for this command."}}"#,
        )
        .expect_err("error");
        assert!(error.message.contains("permission"));
        assert!(error.hint.is_some());
        assert_eq!(error.json["error"], "noPermission");

        let ok = parse_reply("u", r#"{"result":{"status":"success","x":1}}"#).expect("ok");
        assert_eq!(ok["x"], 1);
        assert!(parse_reply("u", "not json").is_err());
    }

    #[test]
    fn unreachable_url_is_named_in_the_error() {
        // Port 9 (discard) on loopback is closed on CI and dev machines.
        let error = Rpc::new("http://127.0.0.1:9")
            .call("ping", json!({}))
            .expect_err("unreachable");
        assert!(
            error.message.contains("http://127.0.0.1:9"),
            "{}",
            error.message
        );
        assert_eq!(error.json["error"], "connection_failed");
        assert!(
            error
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("quaxar doctor")
        );
    }
}
