//! The connection to the relay: dial, challenge / hello / ready, then carry
//! traffic until the connection drops, and reconnect with backoff.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use super::key::PublicUrlKey;
use super::protocol::{
    NodeFrame, PROTOCOL_VERSION, RelayFrame, RelayUrl, is_terminal_error, signed_message,
    validate_name,
};
use super::serve::{Limits, MakeService, Outbound, StreamServer};
use super::{Shared, State};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Design: the node answers the challenge within 10 s; the same bound is
/// used for each handshake step.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Release-only connections give up after this many failed attempts.
const RELEASE_ATTEMPTS: u32 = 3;

pub(crate) enum Command {
    Release,
}

pub(crate) struct ClientParams {
    pub relay: RelayUrl,
    pub name: Option<String>,
    pub key: Arc<PublicUrlKey>,
    pub make_service: Option<MakeService>,
    pub limits: Limits,
    pub shared: Arc<Shared>,
    pub generation: u64,
    /// Connect only to release the name, then stop.
    pub release_only: bool,
}

enum Outcome {
    Cancelled,
    Released,
    Fatal(String),
    Retry { error: String, was_online: bool },
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

type RelaySocket = WebSocketStream<Box<dyn Io>>;

/// Delay before reconnect attempt `attempt` (0-based): 1, 2, 4 … 60 s, each
/// scaled by a random factor in [0.8, 1.2).
pub(crate) fn backoff(attempt: u32) -> Duration {
    let base = Duration::from_secs(1u64 << attempt.min(6)).min(MAX_BACKOFF);
    let mut random = [0_u8; 2];
    let _ = getrandom::fill(&mut random);
    let jitter = 0.8 + 0.4 * f64::from(u16::from_le_bytes(random)) / 65536.0;
    base.mul_f64(jitter)
}

/// Run the client until it is cancelled, released, or hits a terminal
/// relay error.
pub(crate) async fn run(
    params: ClientParams,
    cancel: CancellationToken,
    mut commands: mpsc::Receiver<Command>,
) {
    let name = params.name.clone();
    let mut attempt = 0_u32;
    loop {
        params.shared.update(params.generation, |status| {
            status.state = State::Connecting;
        });
        // Cancellation is handled inside: during the handshake by dropping
        // it, while serving by closing the session cleanly.
        let outcome = connect_and_serve(&params, &name, &cancel, &mut commands).await;
        match outcome {
            Outcome::Cancelled => {
                params
                    .shared
                    .update(params.generation, |status| status.set_off());
                return;
            }
            Outcome::Released => {
                tracing::info!(target: "server", "Public URL name released");
                params.shared.update(params.generation, |status| {
                    status.set_off();
                    status.name = None;
                    status.url = None;
                });
                return;
            }
            Outcome::Fatal(error) => {
                tracing::warn!(target: "server", %error, "Public URL stopped");
                params.shared.update(params.generation, |status| {
                    status.set_off();
                    status.state = State::Error;
                    status.last_error = Some(error);
                });
                return;
            }
            Outcome::Retry { error, was_online } => {
                tracing::warn!(target: "server", %error, "Public URL connection lost; reconnecting");
                params.shared.update(params.generation, |status| {
                    status.state = State::Connecting;
                    status.connected_since = None;
                    status.last_error = Some(error.clone());
                });
                if was_online {
                    attempt = 0;
                }
                if params.release_only && attempt + 1 >= RELEASE_ATTEMPTS {
                    params.shared.update(params.generation, |status| {
                        status.set_off();
                        status.state = State::Error;
                        status.last_error = Some(format!("release failed: {error}"));
                    });
                    return;
                }
            }
        }
        let delay = backoff(attempt);
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = cancel.cancelled() => {
                params.shared.update(params.generation, |status| status.set_off());
                return;
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

fn retry(error: impl Into<String>) -> Outcome {
    Outcome::Retry {
        error: error.into(),
        was_online: false,
    }
}

/// The connect URL: the relay URL plus the routing hints
/// `?key=<public key>&name=<name>` (name omitted for "the name this key
/// owns, or a random one"). Both are base64url / `[a-z0-9-]`, so they need
/// no escaping. The signed hello stays authoritative.
fn connect_url(relay: &RelayUrl, public_key: &str, name: Option<&str>) -> String {
    let separator = if relay.as_str().contains('?') {
        '&'
    } else {
        '?'
    };
    let mut url = format!("{}{separator}key={public_key}", relay.as_str());
    if let Some(name) = name {
        url.push_str("&name=");
        url.push_str(name);
    }
    url
}

async fn dial(relay: &RelayUrl, url: &str, limits: &Limits) -> Result<RelaySocket, String> {
    let host = relay.host().trim_start_matches('[').trim_end_matches(']');
    let tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((host, relay.port())),
    )
    .await
    .map_err(|_| format!("timed out connecting to {}", relay.as_str()))?
    .map_err(|error| format!("cannot connect to {}: {error}", relay.as_str()))?;
    let _ = tcp.set_nodelay(true);
    let stream: Box<dyn Io> = if relay.is_tls() {
        let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| format!("invalid relay host {host:?}"))?;
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, tls_connector()?.connect(server_name, tcp))
            .await
            .map_err(|_| "TLS handshake with the relay timed out".to_owned())?
            .map_err(|error| format!("TLS handshake with the relay failed: {error}"))?;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(limits.max_frame * 4))
        .max_frame_size(Some(limits.max_frame * 4));
    let (socket, _) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::client_async_with_config(url, stream, Some(config)),
    )
    .await
    .map_err(|_| "WebSocket handshake with the relay timed out".to_owned())?
    .map_err(|error| format!("WebSocket handshake with the relay failed: {error}"))?;
    Ok(socket)
}

/// TLS to the relay, verified against the webpki roots. Verification is
/// never disabled.
pub(crate) fn tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| format!("TLS setup failed: {error}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

/// The next text frame, skipping control frames. `None` when the
/// connection ends.
async fn next_text(socket: &mut RelaySocket) -> Option<Result<String, String>> {
    loop {
        match socket.next().await? {
            Ok(Message::Text(text)) => return Some(Ok(text.as_str().to_owned())),
            Ok(Message::Close(_)) => return None,
            Ok(_) => continue,
            Err(error) => return Some(Err(error.to_string())),
        }
    }
}

async fn send_frame(socket: &mut RelaySocket, frame: &NodeFrame) -> Result<(), String> {
    socket
        .send(Message::text(frame.to_text()))
        .await
        .map_err(|error| format!("relay connection failed: {error}"))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Host the router sees for forwarded requests: the host of the public URL.
fn public_host(url: &str, name: &str) -> String {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .filter(|host| !host.is_empty())
        .unwrap_or(name)
        .to_owned()
}

async fn connect_and_serve(
    params: &ClientParams,
    name: &Option<String>,
    cancel: &CancellationToken,
    commands: &mut mpsc::Receiver<Command>,
) -> Outcome {
    let (socket, ready_name, url) = tokio::select! {
        _ = cancel.cancelled() => return Outcome::Cancelled,
        handshake = handshake(params, name) => match handshake {
            Ok(ready) => ready,
            Err(outcome) => return outcome,
        },
    };
    let mut socket = socket;
    if params.release_only {
        return release(&mut socket).await;
    }

    tracing::info!(target: "server", %url, "Public URL online");
    params.shared.update(params.generation, |status| {
        status.state = State::Online;
        status.name = Some(ready_name.clone());
        status.url = Some(url.clone());
        status.last_error = None;
        status.connected_since = Some(now_unix());
    });

    let Some(make_service) = params.make_service.clone() else {
        return Outcome::Fatal("server router is not available".to_owned());
    };
    serve(
        params,
        socket,
        make_service,
        &public_host(&url, &ready_name),
        cancel,
        commands,
    )
    .await
}

/// Dial and authenticate. Returns the socket with the relay-assigned name
/// and URL.
async fn handshake(
    params: &ClientParams,
    name: &Option<String>,
) -> Result<(RelaySocket, String, String), Outcome> {
    let public_key = params.key.public_key_b64();
    let url = connect_url(&params.relay, &public_key, name.as_deref());
    let mut socket = match dial(&params.relay, &url, &params.limits).await {
        Ok(socket) => socket,
        Err(error) => return Err(retry(error)),
    };

    // 1. challenge
    let challenge = match tokio::time::timeout(HANDSHAKE_TIMEOUT, next_text(&mut socket)).await {
        Err(_) => return Err(retry("relay sent no challenge")),
        Ok(None) => return Err(retry("relay closed before the challenge")),
        Ok(Some(Err(error))) => return Err(retry(error)),
        Ok(Some(Ok(text))) => text,
    };
    let nonce = match serde_json::from_str::<RelayFrame>(&challenge) {
        Ok(RelayFrame::Challenge { nonce }) => nonce,
        Ok(RelayFrame::Error { code, message }) => {
            return Err(relay_error(&code, &message, name.is_some()));
        }
        _ => return Err(retry("relay sent an invalid challenge")),
    };
    let nonce_ok = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(nonce.trim_end_matches('='))
        .is_ok_and(|bytes| bytes.len() == 32);
    if !nonce_ok {
        return Err(retry("relay sent an invalid challenge nonce"));
    }

    // 2. hello
    let hello = NodeFrame::Hello {
        version: PROTOCOL_VERSION,
        public_key,
        name: name.clone(),
        signature: params
            .key
            .sign_b64(&signed_message(&nonce, name.as_deref())),
    };
    if let Err(error) = send_frame(&mut socket, &hello).await {
        return Err(retry(error));
    }

    // 3. ready / error
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let (ready_name, url) = loop {
        let text = match tokio::time::timeout_at(deadline, next_text(&mut socket)).await {
            Err(_) => return Err(retry("relay did not answer hello")),
            Ok(None) => return Err(retry("relay closed after hello")),
            Ok(Some(Err(error))) => return Err(retry(error)),
            Ok(Some(Ok(text))) => text,
        };
        match serde_json::from_str::<RelayFrame>(&text) {
            Ok(RelayFrame::Ready { name, url }) => break (name, url),
            Ok(RelayFrame::Error { code, message }) => {
                return Err(relay_error(&code, &message, name.is_some()));
            }
            Ok(RelayFrame::Ping) => {
                if let Err(error) = send_frame(&mut socket, &NodeFrame::Pong).await {
                    return Err(retry(error));
                }
            }
            _ => return Err(retry("relay sent an unexpected frame before ready")),
        }
    };
    if validate_name(&ready_name).is_err()
        || !url.starts_with("https://")
        || url.len() > 256
        || !url.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(retry("relay sent an invalid ready frame"));
    }
    if name.as_deref().is_some_and(|wanted| wanted != ready_name) {
        tracing::warn!(target: "server", wanted = ?name, got = %ready_name, "Relay assigned a different public URL name");
    }
    // A node that asked for no name keeps asking for none: the relay then
    // answers with the name this key owns.
    Ok((socket, ready_name, url))
}

/// `asked_name`: the hello requested a specific name. Without one, the
/// relay's `name_taken` is a race on its random pick and is retried.
fn relay_error(code: &str, message: &str, asked_name: bool) -> Outcome {
    let code: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(64)
        .collect();
    let message: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    let error = if message.is_empty() {
        format!("relay error {code}")
    } else {
        format!("relay error {code}: {message}")
    };
    if is_terminal_error(&code) && (asked_name || code != "name_taken") {
        Outcome::Fatal(error)
    } else {
        retry(error)
    }
}

async fn release(socket: &mut RelaySocket) -> Outcome {
    if let Err(error) = send_frame(socket, &NodeFrame::Release).await {
        return retry(error);
    }
    // The relay frees the name and closes; wait briefly for that.
    let _ = tokio::time::timeout(RELEASE_TIMEOUT, async {
        while let Some(Ok(_)) = next_text(socket).await {}
    })
    .await;
    let _ = socket.close(None).await;
    Outcome::Released
}

async fn serve(
    params: &ClientParams,
    socket: RelaySocket,
    make_service: MakeService,
    host: &str,
    cancel: &CancellationToken,
    commands: &mut mpsc::Receiver<Command>,
) -> Outcome {
    let (mut sink, mut stream) = socket.split();
    let (outbound, mut outbound_rx) =
        Outbound::channel(params.limits.outbound_queue, params.limits.outbound_budget);
    let mut writer = tokio::spawn(async move {
        while let Some(frame) = outbound_rx.recv().await {
            let closing = matches!(frame.message, Message::Close(_));
            let sent = sink.send(frame.message).await;
            // The frame's bytes leave the outbound budget once written.
            drop(frame.charge);
            if sent.is_err() || closing {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let streams = StreamServer::new(
        make_service,
        params.limits.clone(),
        host,
        outbound.clone(),
        Arc::clone(&params.shared.counters),
    );
    // Whatever ends the session (including this future being dropped), the
    // streams and the writer go with it.
    let _guard = SessionGuard {
        streams: Arc::clone(&streams),
        writer: writer.abort_handle(),
    };

    // The node pings every `ping_interval`; any frame from the relay (its
    // pings, pong answers, traffic) proves it alive.
    let idle_timeout = params.limits.idle_timeout;
    let ping_interval = params.limits.ping_interval;
    let mut ping =
        tokio::time::interval_at(tokio::time::Instant::now() + ping_interval, ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_seen = tokio::time::Instant::now();
    let outcome = loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => {
                outbound.try_send_control(Message::Close(None));
                break Outcome::Cancelled;
            }
            _ = ping.tick() => {
                // Never wait on a full queue here: the queue being full
                // already means traffic is flowing.
                if !outbound.try_send_control(Message::text(NodeFrame::Ping.to_text())) {
                    tracing::debug!(target: "server", "public URL outbound queue full; ping skipped");
                }
                continue;
            }
            command = commands.recv() => {
                if let Some(Command::Release) = command {
                    streams.shutdown();
                    let release = Message::text(NodeFrame::Release.to_text());
                    let _ = tokio::time::timeout(RELEASE_TIMEOUT, outbound.send_control(release)).await;
                    let _ = tokio::time::timeout(RELEASE_TIMEOUT, async {
                        while let Some(Ok(message)) = stream.next().await {
                            if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    })
                    .await;
                    outbound.try_send_control(Message::Close(None));
                    break Outcome::Released;
                }
                continue;
            }
            next = tokio::time::timeout_at(last_seen + idle_timeout, stream.next()) => next,
        };
        let message = match next {
            Err(_) => {
                break Outcome::Retry {
                    error: format!("relay silent for {} s", idle_timeout.as_secs()),
                    was_online: true,
                };
            }
            Ok(None) | Ok(Some(Ok(Message::Close(_)))) => {
                break Outcome::Retry {
                    error: "relay closed the connection".to_owned(),
                    was_online: true,
                };
            }
            Ok(Some(Err(error))) => {
                break Outcome::Retry {
                    error: format!("relay connection failed: {error}"),
                    was_online: true,
                };
            }
            Ok(Some(Ok(message))) => {
                last_seen = tokio::time::Instant::now();
                message
            }
        };
        let Message::Text(text) = message else {
            continue;
        };
        if text.len() > params.limits.max_frame {
            tracing::debug!(target: "server", len = text.len(), "public URL relay frame too large; ignored");
            continue;
        }
        let frame = match serde_json::from_str::<RelayFrame>(text.as_str()) {
            Ok(frame) => frame,
            Err(error) => {
                tracing::debug!(target: "server", %error, "public URL relay frame malformed; ignored");
                continue;
            }
        };
        match frame {
            RelayFrame::Ping => {
                // A full queue means the relay will hear from us anyway.
                outbound.try_send_control(Message::text(NodeFrame::Pong.to_text()));
            }
            RelayFrame::Pong => {}
            RelayFrame::Request {
                id,
                method,
                path,
                headers,
                client_ip,
                body,
            } => {
                streams
                    .on_request(id, method, path, headers, client_ip, body)
                    .await;
            }
            RelayFrame::WsOpen {
                id,
                path,
                headers,
                client_ip,
            } => streams.on_ws_open(id, path, headers, client_ip).await,
            RelayFrame::WsMessage { id, text } => streams.on_ws_message(id, text).await,
            RelayFrame::WsClose { id, code } => streams.on_ws_close(id, code),
            RelayFrame::Error { code, message } => {
                let outcome = relay_error(&code, &message, params.name.is_some());
                if let Outcome::Fatal(error) = outcome {
                    break Outcome::Fatal(error);
                }
                tracing::warn!(target: "server", %code, "Public URL relay reported an error");
            }
            RelayFrame::Challenge { .. } | RelayFrame::Ready { .. } => {
                tracing::debug!(target: "server", "public URL relay repeated a handshake frame; ignored");
            }
        }
    };
    streams.shutdown();
    // Let queued frames (release, close) go out; the guard then stops the
    // writer if it is still running.
    // Never wait on a stalled writer: the guard below stops it.
    outbound.try_send_control(Message::Close(None));
    let _ = tokio::time::timeout(Duration::from_secs(2), &mut writer).await;
    outcome
}

struct SessionGuard {
    streams: Arc<StreamServer>,
    writer: tokio::task::AbortHandle,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.streams.shutdown();
        self.writer.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_sixty_seconds_with_jitter() {
        for (attempt, base) in [
            (0, 1.0),
            (1, 2.0),
            (2, 4.0),
            (5, 32.0),
            (6, 60.0),
            (30, 60.0),
        ] {
            let delay = backoff(attempt).as_secs_f64();
            assert!(
                delay >= base * 0.8 && delay < base * 1.2,
                "{attempt}: {delay}"
            );
        }
    }

    #[test]
    fn name_taken_is_terminal_only_for_a_requested_name() {
        assert!(matches!(
            relay_error("name_taken", "", true),
            Outcome::Fatal(_)
        ));
        assert!(matches!(
            relay_error("name_taken", "", false),
            Outcome::Retry { .. }
        ));
        for code in [
            "name_invalid",
            "name_reserved",
            "bad_signature",
            "version",
            "login_required",
            "name_limit",
        ] {
            assert!(
                matches!(relay_error(code, "", false), Outcome::Fatal(_)),
                "{code}"
            );
        }
        assert!(matches!(
            relay_error("rate_limited", "", true),
            Outcome::Retry { .. }
        ));
        // Relay text is sanitised before it reaches logs and status.
        let Outcome::Retry { error, .. } = relay_error("x\n\u{1b}[31m", "a\nb", true) else {
            panic!("unknown codes retry");
        };
        assert!(!error.chars().any(char::is_control), "{error:?}");
    }

    #[test]
    fn connect_url_carries_key_and_name() {
        let relay = RelayUrl::parse("wss://tunnel.quaxar.xyz/v1/connect").expect("relay");
        assert_eq!(
            connect_url(&relay, "KEY", None),
            "wss://tunnel.quaxar.xyz/v1/connect?key=KEY"
        );
        assert_eq!(
            connect_url(&relay, "KEY", Some("brave-otter-42")),
            "wss://tunnel.quaxar.xyz/v1/connect?key=KEY&name=brave-otter-42"
        );
    }
}
