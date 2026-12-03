//! Linking the public URL key to a quaxar account (design addendum
//! "Accounts, dashboard and API tokens", section "Linking a node"): signed
//! HTTPS calls to the relay (`/v1/link/start`, `/v1/link/poll`,
//! `/v1/link/remove`) and the login state the `public_url` RPC reports.
//!
//! The relay HTTPS base is the configured relay `wss://` URL with the same
//! host and port and the `https` scheme. TLS is verified against the webpki
//! roots. Plain `http://` is only reachable from a loopback `ws://` relay,
//! which only test builds can configure.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ::protocol::JsonValue;
use base64::Engine;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use super::key::PublicUrlKey;
use super::protocol::RelayUrl;

/// Prefix of the signed `link/start` message:
/// `quaxar-link-v1:<public_key>:<timestamp>`.
pub const LINK_SIGNATURE_DOMAIN: &str = "quaxar-link-v1";
/// Prefix of the signed `link/remove` message:
/// `quaxar-unlink-v1:<public_key>:<timestamp>`.
pub const UNLINK_SIGNATURE_DOMAIN: &str = "quaxar-unlink-v1";

pub(crate) const START_PATH: &str = "/v1/link/start";
pub(crate) const POLL_PATH: &str = "/v1/link/poll";
pub(crate) const REMOVE_PATH: &str = "/v1/link/remove";

/// Whole request (connect, TLS, request, response) deadline.
pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest response body the node reads from the relay.
pub(crate) const MAX_RESPONSE: usize = 64 * 1024;
const MAX_INTERVAL: u64 = 60;
const MAX_EXPIRES_IN: u64 = 3600;
const USER_CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";

/// The message signed for `link/start` (`domain` = [`LINK_SIGNATURE_DOMAIN`])
/// and `link/remove` ([`UNLINK_SIGNATURE_DOMAIN`]).
pub fn signed_link_message(domain: &str, public_key: &str, timestamp: u64) -> Vec<u8> {
    format!("{domain}:{public_key}:{timestamp}").into_bytes()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoginState {
    #[default]
    None,
    Pending,
    Linked,
    Expired,
    Denied,
    Error,
}

impl LoginState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Linked => "linked",
            Self::Expired => "expired",
            Self::Denied => "denied",
            Self::Error => "error",
        }
    }
}

/// What `public_url login_status` reports. Never holds the link code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginStatus {
    pub state: LoginState,
    /// Masked account email once linked (`a***@gmail.com`).
    pub email: Option<String>,
    pub url: Option<String>,
    pub user_code: Option<String>,
    /// Unix seconds.
    pub expires_at: Option<u64>,
    pub last_error: Option<String>,
}

impl LoginStatus {
    pub fn to_json(&self) -> JsonValue {
        let text = |value: &Option<String>| {
            value
                .as_ref()
                .map_or(JsonValue::Null, |text| JsonValue::String(text.clone()))
        };
        JsonValue::Object(BTreeMap::from([
            (
                "login".to_owned(),
                JsonValue::String(self.state.as_str().to_owned()),
            ),
            ("email".to_owned(), text(&self.email)),
            ("url".to_owned(), text(&self.url)),
            ("user_code".to_owned(), text(&self.user_code)),
            (
                "expires_at".to_owned(),
                self.expires_at.map_or(JsonValue::Null, JsonValue::Unsigned),
            ),
            ("last_error".to_owned(), text(&self.last_error)),
        ]))
    }
}

/// A link started at the relay. `link_code` is the secret the node polls
/// with; it is kept inside the controller and never returned by the RPC.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LinkStart {
    pub link_code: String,
    pub user_code: String,
    pub url: String,
    pub expires_in: u64,
    pub interval: u64,
}

impl std::fmt::Debug for LinkStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkStart")
            .field("user_code", &self.user_code)
            .field("url", &self.url)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PollResult {
    Pending,
    Linked { email: Option<String> },
    Expired,
    Denied,
}

/// A failed relay call. `terminal` errors (a 4xx other than 429, or a
/// malformed answer) stop polling; others are retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkError {
    pub message: String,
    pub terminal: bool,
}

impl LinkError {
    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
        }
    }

    fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: true,
        }
    }
}

// ─── Wire formats ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct StartReply {
    link_code: String,
    user_code: String,
    url: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PollReply {
    Pending,
    Linked {
        #[serde(default)]
        email: Option<String>,
    },
    Expired,
    Denied,
}

#[derive(Deserialize)]
struct ErrorReply {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn clean(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn is_user_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    bytes.len() == 9
        && bytes[4] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || USER_CODE_ALPHABET.contains(byte))
}

fn is_link_code(code: &str) -> bool {
    code.len() <= 64
        && base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(code)
            .is_ok_and(|bytes| bytes.len() == 32)
}

fn is_safe_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() > "https://".len()
        && url.len() <= 512
        && url.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Mask an email for display: `alice@gmail.com` → `a***@gmail.com`. An
/// email the relay already masked is kept.
pub(crate) fn mask_email(email: &str) -> Option<String> {
    let email = clean(email, 254);
    let (local, domain) = email.split_once('@')?;
    if domain.is_empty() || domain.contains('@') {
        return None;
    }
    if local.contains('*') {
        return Some(email.clone());
    }
    let first = local.chars().next()?;
    Some(format!("{first}***@{domain}"))
}

pub(crate) fn parse_start(body: &[u8]) -> Result<LinkStart, LinkError> {
    let reply: StartReply = serde_json::from_slice(body).map_err(|error| {
        LinkError::terminal(format!("relay sent an invalid link/start answer: {error}"))
    })?;
    if !is_link_code(&reply.link_code) {
        return Err(LinkError::terminal("relay sent an invalid link code"));
    }
    if !is_user_code(&reply.user_code) {
        return Err(LinkError::terminal("relay sent an invalid user code"));
    }
    if !is_safe_https_url(&reply.url) {
        return Err(LinkError::terminal("relay sent an invalid sign-in URL"));
    }
    if reply.expires_in == 0 || reply.expires_in > MAX_EXPIRES_IN {
        return Err(LinkError::terminal("relay sent an invalid expires_in"));
    }
    Ok(LinkStart {
        link_code: reply.link_code,
        user_code: reply.user_code,
        url: reply.url,
        expires_in: reply.expires_in,
        interval: reply.interval.clamp(1, MAX_INTERVAL),
    })
}

pub(crate) fn parse_poll(body: &[u8]) -> Result<PollResult, LinkError> {
    let reply: PollReply = serde_json::from_slice(body).map_err(|error| {
        LinkError::terminal(format!("relay sent an invalid link/poll answer: {error}"))
    })?;
    Ok(match reply {
        PollReply::Pending => PollResult::Pending,
        PollReply::Linked { email } => PollResult::Linked {
            email: email.as_deref().and_then(mask_email),
        },
        PollReply::Expired => PollResult::Expired,
        PollReply::Denied => PollResult::Denied,
    })
}

/// The error for a non-2xx answer: the relay's `error`/`code` and
/// `message` when it sent them, else the HTTP status.
pub(crate) fn http_error(status: u16, body: &[u8]) -> LinkError {
    let parsed = serde_json::from_slice::<ErrorReply>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|reply| reply.error.as_deref().or(reply.code.as_deref()))
        .map(|code| {
            code.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .take(64)
                .collect::<String>()
        })
        .filter(|code| !code.is_empty());
    let message = parsed
        .as_ref()
        .and_then(|reply| reply.message.as_deref())
        .map(|message| clean(message, 256))
        .filter(|message| !message.is_empty());
    let text = match (code, message) {
        (Some(code), Some(message)) => format!("relay error {code}: {message} (HTTP {status})"),
        (Some(code), None) => format!("relay error {code} (HTTP {status})"),
        (None, Some(message)) => format!("relay answered HTTP {status}: {message}"),
        (None, None) => format!("relay answered HTTP {status}"),
    };
    let terminal = (400..500).contains(&status) && status != 429 && status != 408;
    LinkError {
        message: text,
        terminal,
    }
}

// ─── HTTP client ─────────────────────────────────────────────────────────────

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// The relay's HTTP base for display and tests: `https://<host>[:port]`.
pub fn relay_https_base(relay: &RelayUrl) -> String {
    let scheme = if relay.is_tls() { "https" } else { "http" };
    format!("{scheme}://{}", authority(relay))
}

fn authority(relay: &RelayUrl) -> String {
    let default_port = if relay.is_tls() { 443 } else { 80 };
    if relay.port() == default_port {
        relay.host().to_owned()
    } else {
        format!("{}:{}", relay.host(), relay.port())
    }
}

/// POST `body` (JSON) to `path` on the relay. Returns the status and at
/// most [`MAX_RESPONSE`] bytes of body.
pub(crate) async fn post_json(
    relay: &RelayUrl,
    path: &str,
    body: &serde_json::Value,
) -> Result<(u16, Vec<u8>), LinkError> {
    match tokio::time::timeout(HTTP_TIMEOUT, post_json_inner(relay, path, body)).await {
        Ok(result) => result,
        Err(_) => Err(LinkError::transient(format!(
            "the relay at {} did not answer within 10 s",
            relay_https_base(relay)
        ))),
    }
}

async fn post_json_inner(
    relay: &RelayUrl,
    path: &str,
    body: &serde_json::Value,
) -> Result<(u16, Vec<u8>), LinkError> {
    let base = relay_https_base(relay);
    let host = relay.host().trim_start_matches('[').trim_end_matches(']');
    let tcp = tokio::net::TcpStream::connect((host, relay.port()))
        .await
        .map_err(|error| LinkError::transient(format!("cannot connect to {base}: {error}")))?;
    let _ = tcp.set_nodelay(true);
    let stream: Box<dyn Io> = if relay.is_tls() {
        let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| LinkError::terminal(format!("invalid relay host {host:?}")))?;
        let connector = super::client::tls_connector().map_err(LinkError::terminal)?;
        let tls = connector.connect(server_name, tcp).await.map_err(|error| {
            LinkError::transient(format!("TLS handshake with {base} failed: {error}"))
        })?;
        Box::new(tls)
    } else if cfg!(test) {
        // Only a loopback `ws://` relay (test builds only) gets here.
        Box::new(tcp)
    } else {
        return Err(LinkError::terminal(
            "the relay must be reached over TLS".to_owned(),
        ));
    };

    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .map_err(|error| LinkError::transient(format!("HTTP to {base} failed: {error}")))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let _driver = AbortOnDrop(driver.abort_handle());

    let request = http::Request::post(path)
        .header(http::header::HOST, authority(relay))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::ACCEPT, "application/json")
        .header(
            http::header::USER_AGENT,
            concat!("quaxar/", env!("CARGO_PKG_VERSION")),
        )
        .body(body.to_string())
        .map_err(|error| LinkError::terminal(format!("cannot build the request: {error}")))?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| LinkError::transient(format!("HTTP to {base} failed: {error}")))?;
    let status = response.status().as_u16();
    let declared = response
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_RESPONSE as u64) {
        return Err(LinkError::terminal(format!(
            "relay answer is over {} KiB",
            MAX_RESPONSE / 1024
        )));
    }
    let mut incoming = response.into_body();
    let mut out = Vec::new();
    loop {
        let frame =
            std::future::poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut incoming), cx))
                .await;
        match frame {
            None => break,
            Some(Err(error)) => {
                return Err(LinkError::transient(format!(
                    "cannot read the answer from {base}: {error}"
                )));
            }
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    if out.len() + data.len() > MAX_RESPONSE {
                        return Err(LinkError::terminal(format!(
                            "relay answer is over {} KiB",
                            MAX_RESPONSE / 1024
                        )));
                    }
                    out.extend_from_slice(&data);
                }
            }
        }
    }
    Ok((status, out))
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn signed_body(key: &PublicUrlKey, domain: &str) -> serde_json::Value {
    let public_key = key.public_key_b64();
    let timestamp = now_unix();
    let signature = key.sign_b64(&signed_link_message(domain, &public_key, timestamp));
    serde_json::json!({
        "public_key": public_key,
        "timestamp": timestamp,
        "signature": signature,
    })
}

/// `POST /v1/link/start` with the signed body.
pub(crate) async fn start(relay: &RelayUrl, key: &PublicUrlKey) -> Result<LinkStart, LinkError> {
    let (status, body) =
        post_json(relay, START_PATH, &signed_body(key, LINK_SIGNATURE_DOMAIN)).await?;
    if !(200..300).contains(&status) {
        return Err(http_error(status, &body));
    }
    parse_start(&body)
}

/// `POST /v1/link/poll {"link_code": ...}`.
pub(crate) async fn poll(relay: &RelayUrl, link_code: &str) -> Result<PollResult, LinkError> {
    let (status, body) = post_json(
        relay,
        POLL_PATH,
        &serde_json::json!({ "link_code": link_code }),
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(http_error(status, &body));
    }
    parse_poll(&body)
}

/// `POST /v1/link/remove` with the signed body. The answer must be empty or
/// a JSON object.
pub(crate) async fn remove(relay: &RelayUrl, key: &PublicUrlKey) -> Result<(), LinkError> {
    let (status, body) = post_json(
        relay,
        REMOVE_PATH,
        &signed_body(key, UNLINK_SIGNATURE_DOMAIN),
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(http_error(status, &body));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        _ => Err(LinkError::terminal(
            "relay sent an invalid link/remove answer",
        )),
    }
}

// ─── Login state ─────────────────────────────────────────────────────────────

#[derive(Default)]
struct LoginInner {
    /// Bumped on every new login or logout, so a stale poll task cannot
    /// overwrite its successor's state.
    generation: u64,
    status: LoginStatus,
    /// Secret of the pending link. Never leaves this struct except to poll.
    link_code: Option<String>,
    poll_cancel: Option<CancellationToken>,
}

/// Login state shared between the controller and its poll task.
#[derive(Default)]
pub(crate) struct Login {
    inner: Mutex<LoginInner>,
}

impl Login {
    fn lock(&self) -> MutexGuard<'_, LoginInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The current state; a pending link past its expiry reads `expired`.
    pub(crate) fn status(&self) -> LoginStatus {
        let mut inner = self.lock();
        if inner.status.state == LoginState::Pending
            && inner
                .status
                .expires_at
                .is_some_and(|expires_at| now_unix() >= expires_at)
        {
            expire(&mut inner);
        }
        inner.status.clone()
    }

    /// The pending link still valid, as `(user_code, url, seconds left)`.
    pub(crate) fn live_pending(&self) -> Option<(String, String, u64)> {
        let inner = self.lock();
        let status = &inner.status;
        let left = status.expires_at?.checked_sub(now_unix())?;
        (status.state == LoginState::Pending && inner.link_code.is_some() && left > 0).then(|| {
            (
                status.user_code.clone().unwrap_or_default(),
                status.url.clone().unwrap_or_default(),
                left,
            )
        })
    }

    /// Stop polling and start a new generation. Returns it.
    pub(crate) fn reset(&self) -> u64 {
        let mut inner = self.lock();
        if let Some(cancel) = inner.poll_cancel.take() {
            cancel.cancel();
        }
        inner.link_code = None;
        inner.generation += 1;
        inner.generation
    }

    pub(crate) fn set_error(&self, generation: u64, error: String) {
        let mut inner = self.lock();
        if inner.generation == generation {
            inner.status = LoginStatus {
                state: LoginState::Error,
                last_error: Some(error),
                ..LoginStatus::default()
            };
            inner.link_code = None;
        }
    }

    pub(crate) fn set_none(&self, generation: u64) {
        let mut inner = self.lock();
        if inner.generation == generation {
            inner.status = LoginStatus::default();
            inner.link_code = None;
        }
    }

    /// Record a started link and hand back the poll cancel token.
    pub(crate) fn set_pending(
        &self,
        generation: u64,
        link: &LinkStart,
    ) -> Option<CancellationToken> {
        let mut inner = self.lock();
        if inner.generation != generation {
            return None;
        }
        inner.status = LoginStatus {
            state: LoginState::Pending,
            email: None,
            url: Some(link.url.clone()),
            user_code: Some(link.user_code.clone()),
            expires_at: Some(now_unix() + link.expires_in),
            last_error: None,
        };
        inner.link_code = Some(link.link_code.clone());
        let cancel = CancellationToken::new();
        inner.poll_cancel = Some(cancel.clone());
        Some(cancel)
    }

    fn finish(&self, generation: u64, state: LoginState, email: Option<String>) {
        let mut inner = self.lock();
        if inner.generation != generation {
            return;
        }
        inner.status.state = state;
        inner.status.email = email;
        inner.status.last_error = None;
        inner.link_code = None;
        inner.poll_cancel = None;
    }

    fn note_error(&self, generation: u64, error: String, terminal: bool) {
        let mut inner = self.lock();
        if inner.generation != generation {
            return;
        }
        inner.status.last_error = Some(error);
        if terminal {
            inner.status.state = LoginState::Error;
            inner.link_code = None;
            inner.poll_cancel = None;
        }
    }

    /// `logout` failed: keep a linked state, drop an abandoned pending one.
    pub(crate) fn logout_failed(&self, generation: u64, error: String) {
        let mut inner = self.lock();
        if inner.generation != generation {
            return;
        }
        if inner.status.state == LoginState::Pending {
            inner.status = LoginStatus::default();
        }
        inner.status.last_error = Some(error);
    }

    fn expired_now(&self, generation: u64) -> bool {
        let mut inner = self.lock();
        if inner.generation != generation {
            return true;
        }
        let expired = inner
            .status
            .expires_at
            .is_some_and(|expires_at| now_unix() >= expires_at);
        if expired && inner.status.state == LoginState::Pending {
            expire(&mut inner);
        }
        expired
    }
}

fn expire(inner: &mut LoginInner) {
    inner.status.state = LoginState::Expired;
    inner.link_code = None;
    if let Some(cancel) = inner.poll_cancel.take() {
        cancel.cancel();
    }
}

/// Poll the relay every `interval` s until the link is linked, expired or
/// denied, the code expires, a terminal error happens, or `cancel` fires.
pub(crate) async fn poll_until_done(
    login: Arc<Login>,
    generation: u64,
    relay: RelayUrl,
    link_code: String,
    interval: Duration,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
        if login.expired_now(generation) {
            return;
        }
        let result = tokio::select! {
            _ = cancel.cancelled() => return,
            result = poll(&relay, &link_code) => result,
        };
        match result {
            Ok(PollResult::Pending) => {}
            Ok(PollResult::Linked { email }) => {
                tracing::info!(target: "server", "Public URL key linked to a quaxar account");
                login.finish(generation, LoginState::Linked, email);
                return;
            }
            Ok(PollResult::Expired) => {
                login.finish(generation, LoginState::Expired, None);
                return;
            }
            Ok(PollResult::Denied) => {
                login.finish(generation, LoginState::Denied, None);
                return;
            }
            Err(error) => {
                tracing::debug!(target: "server", error = %error.message, "public URL link poll failed");
                login.note_error(generation, error.message, error.terminal);
                if error.terminal {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK_CODE: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn signed_messages_follow_the_spec() {
        assert_eq!(
            signed_link_message(LINK_SIGNATURE_DOMAIN, "KEY", 1_700_000_000),
            b"quaxar-link-v1:KEY:1700000000"
        );
        assert_eq!(
            signed_link_message(UNLINK_SIGNATURE_DOMAIN, "KEY", 5),
            b"quaxar-unlink-v1:KEY:5"
        );
    }

    #[test]
    fn https_base_follows_the_relay_host() {
        let relay = RelayUrl::parse("wss://tunnel.quaxar.xyz/v1/connect").expect("relay");
        assert_eq!(relay_https_base(&relay), "https://tunnel.quaxar.xyz");
        let relay = RelayUrl::parse("wss://relay.example.org:8443/v1/connect").expect("relay");
        assert_eq!(relay_https_base(&relay), "https://relay.example.org:8443");
    }

    #[test]
    fn start_reply_is_parsed_strictly() {
        let good = format!(
            r#"{{"link_code":"{LINK_CODE}","user_code":"BCDF-GHJK","url":"https://dashboard.quaxar.xyz/link?code=BCDF-GHJK","expires_in":600,"interval":5}}"#
        );
        let link = parse_start(good.as_bytes()).expect("valid");
        assert_eq!(link.user_code, "BCDF-GHJK");
        assert_eq!(link.interval, 5);
        assert!(
            !format!("{link:?}").contains(LINK_CODE),
            "Debug hides the code"
        );

        for bad in [
            "",
            "{}",
            "[]",
            r#"{"link_code":"x","user_code":"BCDF-GHJK","url":"https://d","expires_in":600,"interval":5}"#,
            &good.replace("BCDF-GHJK\",\"url", "ABCD-EFGH\",\"url"),
            &good.replace("https://dashboard", "http://dashboard"),
            &good.replace("600", "0"),
            &good.replace("600", "\"600\""),
            &format!("{good} trailing"),
        ] {
            assert!(parse_start(bad.as_bytes()).is_err(), "{bad}");
        }
        // Interval is clamped to 1..=60.
        let fast = good.replace("\"interval\":5", "\"interval\":0");
        assert_eq!(parse_start(fast.as_bytes()).expect("ok").interval, 1);
    }

    #[test]
    fn poll_reply_is_parsed_strictly() {
        assert_eq!(
            parse_poll(br#"{"status":"pending"}"#).expect("ok"),
            PollResult::Pending
        );
        assert_eq!(
            parse_poll(br#"{"status":"linked","email":"a***@gmail.com"}"#).expect("ok"),
            PollResult::Linked {
                email: Some("a***@gmail.com".to_owned())
            }
        );
        // An unmasked email is masked by the node.
        assert_eq!(
            parse_poll(br#"{"status":"linked","email":"alice@gmail.com"}"#).expect("ok"),
            PollResult::Linked {
                email: Some("a***@gmail.com".to_owned())
            }
        );
        assert_eq!(
            parse_poll(br#"{"status":"expired"}"#).expect("ok"),
            PollResult::Expired
        );
        assert_eq!(
            parse_poll(br#"{"status":"denied"}"#).expect("ok"),
            PollResult::Denied
        );
        for bad in [&b"{}"[..], b"{\"status\":\"maybe\"}", b"pending", b""] {
            assert!(parse_poll(bad).is_err());
        }
    }

    #[test]
    fn http_errors_carry_the_relay_message() {
        let error = http_error(
            429,
            br#"{"error":"rate_limited","message":"too many link starts"}"#,
        );
        assert_eq!(
            error.message,
            "relay error rate_limited: too many link starts (HTTP 429)"
        );
        assert!(!error.terminal);
        let error = http_error(400, b"<html>");
        assert_eq!(error.message, "relay answered HTTP 400");
        assert!(error.terminal);
        assert!(!http_error(503, b"").terminal);
        let error = http_error(401, b"{\"code\":\"x\\ny\",\"message\":\"a\\u001bb\"}");
        assert!(!error.message.chars().any(char::is_control), "{error:?}");
    }
}
