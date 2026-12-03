//! Public URLs (`https://<name>.quaxar.xyz`) through the quaxar relay.
//!
//! The node dials the relay over `wss://`, proves ownership of its name with
//! an Ed25519 key, and serves the client traffic the relay forwards through
//! an in-process RPC router built with the [`public_url_policy`] port
//! policy. That policy has no admin networks, no admin credentials, no
//! secure gateways and is never standalone, so every forwarded request is
//! decided Guest (or Forbid for admin-only methods) by
//! [`crate::auth::request_role`], whatever the operator's own ports allow.
//!
//! Design: `docs/design/2026-12-03-public-urls.md`.

mod client;
pub mod config;
pub mod key;
pub mod link;
pub mod protocol;
mod serve;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ::protocol::JsonValue;
use rpc::resource::ResourceManager;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::auth::ServerAuthConfig;
use crate::router::{RpcServer, RpcServerPortPolicy};
use crate::status::ServerStatusSource;
use crate::subscriptions::SubscriptionManager;
use crate::transport::RpcDispatcher;

pub use config::PublicUrlConfig;
pub use key::{KeyLocation, PublicUrlKey};
pub use link::{LoginState, LoginStatus};
pub use protocol::{RelayUrl, validate_name};

use client::{ClientParams, Command};
use serve::{Counters, Limits, MakeService};

/// Name of the port policy forwarded traffic is served with.
pub const POLICY_NAME: &str = "public_url";

const STOP_WAIT: Duration = Duration::from_secs(5);
const RELEASE_WAIT: Duration = Duration::from_secs(20);
/// `login` / `logout` wait for the relay's answer (10 s HTTP timeout).
const LOGIN_WAIT: Duration = Duration::from_secs(12);

/// The port policy for forwarded traffic. It can never yield the admin
/// role: `is_admin` needs a remote address inside `admin_nets_*` (empty
/// here) or `standalone_mode` (false here), and no gateway networks means
/// no Proxy/Identified role either. No user/password means no HTTP basic
/// auth is consulted.
pub fn public_url_policy() -> RpcServerPortPolicy {
    RpcServerPortPolicy {
        name: POLICY_NAME.to_owned(),
        // Never bound: forwarded streams are served in memory.
        socket_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        allow_http: true,
        allow_ws: true,
        auth: ServerAuthConfig {
            user: None,
            password: None,
            admin_user: None,
            admin_password: None,
            admin_nets_v4: Vec::new(),
            admin_nets_v6: Vec::new(),
            secure_gateway_nets_v4: Vec::new(),
            secure_gateway_nets_v6: Vec::new(),
            standalone_mode: false,
        },
        tls_config: None,
        ws_queue_limit: 100,
        limit: 0,
    }
}

/// The router forwarded traffic reaches: the server's own JSON-RPC and
/// WebSocket router (same dispatcher, subscriptions, status page and
/// resource manager as the listeners), under [`public_url_policy`].
pub fn public_url_router<D>(
    dispatcher: D,
    subscriptions: Arc<SubscriptionManager>,
    status_source: Option<Arc<dyn ServerStatusSource>>,
    resource_manager: Option<Arc<ResourceManager>>,
) -> axum::Router
where
    D: RpcDispatcher + 'static,
{
    let policy = public_url_policy();
    assert_eq!(
        policy.auth,
        ServerAuthConfig::default(),
        "public URL policy must carry no credentials or networks"
    );
    let mut server = RpcServer::with_port_policy_and_subscriptions(
        dispatcher,
        policy,
        subscriptions,
        status_source,
    );
    if let Some(manager) = resource_manager {
        server = server.with_resource_manager(manager);
    }
    server.router()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Off,
    Connecting,
    Online,
    Error,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Error => "error",
        }
    }
}

/// What `public_url status` reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicUrlStatus {
    pub enabled: bool,
    pub state: State,
    pub name: Option<String>,
    pub url: Option<String>,
    pub public_key: Option<String>,
    pub last_error: Option<String>,
    /// Unix seconds of the current connection's `ready`.
    pub connected_since: Option<u64>,
    pub streams_active: usize,
    pub requests_served: u64,
    /// Account link state of the key (see `login_status`).
    pub login: LoginState,
}

impl PublicUrlStatus {
    fn set_off(&mut self) {
        self.enabled = false;
        self.state = State::Off;
        self.url = None;
        self.connected_since = None;
    }

    pub fn to_json(&self) -> JsonValue {
        let text = |value: &Option<String>| {
            value
                .as_ref()
                .map_or(JsonValue::Null, |text| JsonValue::String(text.clone()))
        };
        JsonValue::Object(BTreeMap::from([
            ("enabled".to_owned(), JsonValue::Bool(self.enabled)),
            (
                "state".to_owned(),
                JsonValue::String(self.state.as_str().to_owned()),
            ),
            ("name".to_owned(), text(&self.name)),
            ("url".to_owned(), text(&self.url)),
            ("public_key".to_owned(), text(&self.public_key)),
            ("last_error".to_owned(), text(&self.last_error)),
            (
                "connected_since".to_owned(),
                self.connected_since
                    .map_or(JsonValue::Null, JsonValue::Unsigned),
            ),
            (
                "streams_active".to_owned(),
                JsonValue::Unsigned(self.streams_active as u64),
            ),
            (
                "requests_served".to_owned(),
                JsonValue::Unsigned(self.requests_served),
            ),
            (
                "login".to_owned(),
                JsonValue::String(self.login.as_str().to_owned()),
            ),
        ]))
    }
}

/// State shared with the client task. Updates carry the task generation so
/// a stopped task cannot overwrite the status of its successor.
pub(crate) struct Shared {
    status: Mutex<(u64, PublicUrlStatus)>,
    pub(crate) counters: Arc<Counters>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, (u64, PublicUrlStatus)> {
        self.status
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(crate) fn update(&self, generation: u64, change: impl FnOnce(&mut PublicUrlStatus)) {
        let mut guard = self.lock();
        if guard.0 == generation {
            change(&mut guard.1);
        }
    }
}

struct Task {
    cancel: CancellationToken,
    commands: mpsc::Sender<Command>,
    done: std::sync::mpsc::Receiver<()>,
}

impl Task {
    /// Wait for the task to end (its sender is dropped).
    fn wait(&self, timeout: Duration) -> bool {
        matches!(
            self.done.recv_timeout(timeout),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) | Ok(())
        )
    }
}

/// The public URL controller owned by the server runtime.
pub struct PublicUrl {
    config: Mutex<PublicUrlConfig>,
    service: Mutex<Option<MakeService>>,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    key: Mutex<Option<Arc<PublicUrlKey>>>,
    task: Mutex<Option<Task>>,
    shared: Arc<Shared>,
    generation: AtomicU64,
    limits: Mutex<Limits>,
    login: Arc<link::Login>,
}

impl std::fmt::Debug for PublicUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicUrl")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl PublicUrl {
    pub fn new(config: PublicUrlConfig) -> Arc<Self> {
        Arc::new(Self {
            config: Mutex::new(config),
            service: Mutex::new(None),
            runtime: Mutex::new(None),
            key: Mutex::new(None),
            task: Mutex::new(None),
            shared: Arc::new(Shared {
                status: Mutex::new((0, PublicUrlStatus::default())),
                counters: Arc::new(Counters::default()),
            }),
            generation: AtomicU64::new(0),
            limits: Mutex::new(Limits::default()),
            login: Arc::new(link::Login::default()),
        })
    }

    /// A handle for the `public_url` RPC that does not keep the controller
    /// alive.
    pub fn handle(self: &Arc<Self>) -> PublicUrlHandle {
        PublicUrlHandle(Arc::downgrade(self))
    }

    pub fn configure(&self, config: PublicUrlConfig) {
        *lock(&self.config) = config;
        *lock(&self.key) = None;
    }

    pub fn config(&self) -> PublicUrlConfig {
        lock(&self.config).clone()
    }

    #[cfg(test)]
    pub(crate) fn set_limits(&self, limits: Limits) {
        *lock(&self.limits) = limits;
    }

    /// Give the controller the router forwarded traffic is served by.
    pub fn install_router(&self, router: axum::Router) {
        *lock(&self.service) = Some(router.into_make_service_with_connect_info::<SocketAddr>());
    }

    /// Load (or create) the key now so a bad key file stops the node at
    /// startup with a clear error.
    pub fn prepare(&self) -> Result<(), String> {
        self.key().map(|_| ())
    }

    fn key(&self) -> Result<Arc<PublicUrlKey>, String> {
        let mut guard = lock(&self.key);
        if let Some(key) = guard.as_ref() {
            return Ok(Arc::clone(key));
        }
        let location = lock(&self.config).key.clone();
        if location == KeyLocation::Memory {
            tracing::info!(target: "server", "Public URL key kept in memory (no [database_path]); the name will not persist across restarts");
        }
        let key = Arc::new(PublicUrlKey::load_or_create(&location)?);
        self.shared.lock().1.public_key = Some(key.public_key_b64());
        *guard = Some(Arc::clone(&key));
        Ok(key)
    }

    fn runtime_handle(&self) -> Result<tokio::runtime::Handle, String> {
        let mut guard = lock(&self.runtime);
        if guard.is_none() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(64)
                .thread_name("quaxar-public-url")
                .enable_all()
                .build()
                .map_err(|error| format!("cannot start the public URL runtime: {error}"))?;
            *guard = Some(runtime);
        }
        Ok(guard
            .as_ref()
            .expect("runtime was just created")
            .handle()
            .clone())
    }

    pub fn status(&self) -> PublicUrlStatus {
        let mut status = self.shared.lock().1.clone();
        status.streams_active = self.shared.counters.streams_active.load(Ordering::Relaxed);
        status.requests_served = self.shared.counters.requests_served.load(Ordering::Relaxed);
        status.login = self.login.status().state;
        status
    }

    /// The account link state (`public_url login_status`).
    pub fn login_status(&self) -> LoginStatus {
        self.login.status()
    }

    /// Start linking this key to a quaxar account: signed
    /// `POST /v1/link/start`, then poll `/v1/link/poll` in the background
    /// until linked, expired or denied. Returns `(user_code, url,
    /// expires_in)`. A link still pending is returned again instead of
    /// starting a new one. The link code stays inside the controller.
    pub fn login(&self) -> Result<(String, String, u64), String> {
        if let Some(pending) = self.login.live_pending() {
            return Ok(pending);
        }
        let key = self.key()?;
        let handle = self.runtime_handle()?;
        let relay = lock(&self.config).relay.clone();
        let generation = self.login.reset();
        let login = Arc::clone(&self.login);
        let (reply, answer) = std::sync::mpsc::channel();
        handle.spawn(async move {
            let result = match link::start(&relay, &key).await {
                Ok(started) => {
                    if let Some(cancel) = login.set_pending(generation, &started) {
                        tokio::spawn(link::poll_until_done(
                            Arc::clone(&login),
                            generation,
                            relay,
                            started.link_code.clone(),
                            Duration::from_secs(started.interval),
                            cancel,
                        ));
                    }
                    Ok((started.user_code, started.url, started.expires_in))
                }
                Err(error) => {
                    tracing::warn!(target: "server", error = %error.message, "Public URL login failed");
                    login.set_error(generation, error.message.clone());
                    Err(error.message)
                }
            };
            let _ = reply.send(result);
        });
        answer
            .recv_timeout(LOGIN_WAIT)
            .unwrap_or_else(|_| Err("the relay did not answer in time".to_owned()))
    }

    /// Unlink this key from its account: signed `POST /v1/link/remove`.
    /// A pending login is abandoned.
    pub fn logout(&self) -> Result<(), String> {
        let key = self.key()?;
        let handle = self.runtime_handle()?;
        let relay = lock(&self.config).relay.clone();
        let generation = self.login.reset();
        let login = Arc::clone(&self.login);
        let (reply, answer) = std::sync::mpsc::channel();
        handle.spawn(async move {
            let result = match link::remove(&relay, &key).await {
                Ok(()) => {
                    login.set_none(generation);
                    Ok(())
                }
                Err(error) => {
                    login.logout_failed(generation, error.message.clone());
                    Err(error.message)
                }
            };
            let _ = reply.send(result);
        });
        answer
            .recv_timeout(LOGIN_WAIT)
            .unwrap_or_else(|_| Err("the relay did not answer in time".to_owned()))
    }

    /// Start at boot when `[public_url] enabled = true`.
    pub fn boot(&self) {
        if !lock(&self.config).enabled {
            return;
        }
        if let Err(error) = self.start(None) {
            tracing::warn!(target: "server", %error, "Public URL did not start");
        }
    }

    fn stop_task(&self) {
        let task = lock(&self.task).take();
        if let Some(task) = task {
            task.cancel.cancel();
            if !task.wait(STOP_WAIT) {
                tracing::warn!(target: "server", "Public URL client did not stop in time");
            }
        }
    }

    fn spawn(&self, name: Option<String>, release_only: bool) -> Result<(), String> {
        let service = lock(&self.service).clone();
        if service.is_none() && !release_only {
            return Err("the server is not running".to_owned());
        }
        let key = self.key()?;
        let handle = self.runtime_handle()?;
        self.stop_task();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut status = self.shared.lock();
            status.0 = generation;
            status.1.enabled = !release_only;
            status.1.state = State::Connecting;
            status.1.name = name.clone();
            status.1.url = None;
            status.1.last_error = None;
            status.1.connected_since = None;
        }
        let params = ClientParams {
            relay: lock(&self.config).relay.clone(),
            name,
            key,
            make_service: service,
            limits: lock(&self.limits).clone(),
            shared: Arc::clone(&self.shared),
            generation,
            release_only,
        };
        let cancel = CancellationToken::new();
        let (commands, commands_rx) = mpsc::channel(4);
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        let task_cancel = cancel.clone();
        handle.spawn(async move {
            let _done = done_tx;
            client::run(params, task_cancel, commands_rx).await;
        });
        *lock(&self.task) = Some(Task {
            cancel,
            commands,
            done,
        });
        Ok(())
    }

    /// Connect (or reconnect) and serve. `name` claims that name; `None`
    /// uses `[public_url] name`, else the name this key owns at the relay,
    /// else a random one.
    pub fn start(&self, name: Option<String>) -> Result<(), String> {
        if let Some(name) = &name {
            validate_name(name)?;
        }
        // No name: the relay answers with the name this key already owns,
        // or a new random one.
        let name = name.or_else(|| lock(&self.config).name.clone());
        self.spawn(name, false)
    }

    /// Disconnect. The name stays owned by this node's key.
    pub fn stop(&self) {
        self.stop_task();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut status = self.shared.lock();
        status.0 = generation;
        status.1.set_off();
    }

    /// Free the name at the relay and stop. Returns whether the relay took
    /// the release.
    pub fn release(&self) -> Result<bool, String> {
        let running = self.status().state == State::Online
            && lock(&self.task)
                .as_ref()
                .is_some_and(|task| task.commands.try_send(Command::Release).is_ok());
        if !running {
            let name = self
                .shared
                .lock()
                .1
                .name
                .clone()
                .or_else(|| lock(&self.config).name.clone());
            self.spawn(name, true)?;
        }
        let finished = lock(&self.task)
            .as_ref()
            .is_none_or(|task| task.wait(RELEASE_WAIT));
        let status = self.status();
        let released = finished && status.name.is_none() && status.last_error.is_none();
        if finished {
            lock(&self.task).take();
        } else {
            self.stop();
        }
        Ok(released)
    }

    /// Stop the client and drop the router (server shutdown).
    pub fn shutdown(&self) {
        self.stop();
        self.login.reset();
        *lock(&self.service) = None;
    }
}

impl Drop for PublicUrl {
    fn drop(&mut self) {
        if let Some(task) = lock(&self.task).take() {
            task.cancel.cancel();
        }
        if let Some(runtime) = lock(&self.runtime).take() {
            runtime.shutdown_background();
        }
    }
}

/// What the `public_url` RPC holds: a weak reference, so the dispatcher
/// (which the router, which the controller holds) does not keep the
/// controller alive.
#[derive(Clone, Debug)]
pub struct PublicUrlHandle(Weak<PublicUrl>);

fn invalid_params(message: impl Into<String>) -> rpc::RpcStatus {
    rpc::RpcStatus::with_message(rpc::RpcErrorCode::InvalidParams, message)
}

impl PublicUrlHandle {
    /// `public_url` RPC: `{"action": "status"|"start"|"stop"|"release"|
    /// "login"|"login_status"|"logout", "name": optional}`. The caller has already been checked to be admin
    /// (the method is registered `Role::Admin`).
    pub fn rpc(&self, params: &JsonValue) -> Result<JsonValue, rpc::RpcStatus> {
        let Some(public_url) = self.0.upgrade() else {
            return Err(rpc::RpcStatus::with_message(
                rpc::RpcErrorCode::NotReady,
                "the public URL service is not running",
            ));
        };
        let JsonValue::Object(object) = params else {
            return Err(invalid_params("params must be an object"));
        };
        let action = match object.get("action") {
            None => "status",
            Some(JsonValue::String(action)) => action.as_str(),
            Some(_) => return Err(invalid_params("action must be a string")),
        };
        let name = match object.get("name") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(name)) if name.is_empty() => None,
            Some(JsonValue::String(name)) => Some(name.clone()),
            Some(_) => return Err(invalid_params("name must be a string")),
        };
        if name.is_some() && action != "start" {
            return Err(invalid_params("name is only used with action start"));
        }
        let mut released = None;
        let relay_error =
            |error: String| rpc::RpcStatus::with_message(rpc::RpcErrorCode::Internal, error);
        match action {
            "status" => {}
            "login" => {
                let (user_code, url, expires_in) = public_url.login().map_err(relay_error)?;
                return Ok(JsonValue::Object(BTreeMap::from([
                    ("user_code".to_owned(), JsonValue::String(user_code)),
                    ("url".to_owned(), JsonValue::String(url)),
                    ("expires_in".to_owned(), JsonValue::Unsigned(expires_in)),
                ])));
            }
            "login_status" => return Ok(public_url.login_status().to_json()),
            "logout" => {
                public_url.logout().map_err(relay_error)?;
                let mut result = public_url.login_status().to_json();
                if let JsonValue::Object(result) = &mut result {
                    result.insert("logged_out".to_owned(), JsonValue::Bool(true));
                }
                return Ok(result);
            }
            "start" => public_url.start(name).map_err(|error| {
                if error.contains("public URL name") {
                    invalid_params(error)
                } else {
                    rpc::RpcStatus::with_message(rpc::RpcErrorCode::Internal, error)
                }
            })?,
            "stop" => public_url.stop(),
            "release" => {
                released = Some(public_url.release().map_err(|error| {
                    rpc::RpcStatus::with_message(rpc::RpcErrorCode::Internal, error)
                })?);
            }
            _ => {
                return Err(invalid_params(
                    "action must be one of status, start, stop, release, login, login_status, logout",
                ));
            }
        }
        let mut result = public_url.status().to_json();
        if let JsonValue::Object(result) = &mut result {
            // The CLI derives the dashboard host it may open from this.
            result.insert(
                "relay".to_owned(),
                JsonValue::String(public_url.config().relay.as_str().to_owned()),
            );
            if let Some(released) = released {
                result.insert("released".to_owned(), JsonValue::Bool(released));
            }
        }
        Ok(result)
    }
}
