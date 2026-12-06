use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::service::TowerToHyperService;
use tower::Service;

use app::{ApplicationRoot, ManagedComponent};
use rpc::{ApplicationServerInfo, OwnedApplicationServerInfo};
use tokio::sync::Notify;

use crate::{
    BuiltinDispatcher, OwnedServerStatusSource, RpcDispatcher, RpcServer, RpcServerPortBuild,
    RpcServerPortDeferredProtocol, RpcServerPortPolicy, ServerStatusSource, SubscriptionManager,
};

#[derive(Default)]
struct ServerRuntimeState {
    started: AtomicBool,
    shutdown: AtomicBool,
    active_servers: Mutex<usize>,
    bound_addresses: Mutex<Vec<SocketAddr>>,
    listener_threads: Mutex<Vec<JoinHandle<()>>>,
    shutdown_notify: Notify,
    stopped: Condvar,
}

impl ServerRuntimeState {
    fn clear_started(&self) {
        self.started.store(false, Ordering::Release);
    }

    fn mark_started(&self) -> Result<(), String> {
        self.started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| "server runtime already started".to_owned())
    }

    fn register_servers(&self, count: usize) {
        let mut active = self
            .active_servers
            .lock()
            .expect("server runtime active count mutex poisoned");
        *active = count;
    }

    fn set_bound_addresses(&self, addresses: Vec<SocketAddr>) {
        let mut guard = self
            .bound_addresses
            .lock()
            .expect("server runtime addresses mutex poisoned");
        *guard = addresses;
    }

    fn clear_bound_addresses(&self) {
        self.bound_addresses
            .lock()
            .expect("server runtime addresses mutex poisoned")
            .clear();
    }

    fn push_listener_thread(&self, handle: JoinHandle<()>) {
        self.listener_threads
            .lock()
            .expect("server runtime listener threads mutex poisoned")
            .push(handle);
    }

    fn take_listener_threads(&self) -> Vec<JoinHandle<()>> {
        self.listener_threads
            .lock()
            .expect("server runtime listener threads mutex poisoned")
            .drain(..)
            .collect()
    }

    fn notify_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    fn clear_shutdown(&self) {
        self.shutdown.store(false, Ordering::Release);
    }

    async fn wait_for_shutdown(self: Arc<Self>) {
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            self.shutdown_notify.notified().await;
        }
    }

    fn server_finished(&self) {
        let mut active = self
            .active_servers
            .lock()
            .expect("server runtime active count mutex poisoned");
        if *active > 0 {
            *active -= 1;
        }
        if *active == 0 {
            self.stopped.notify_all();
        }
    }

    fn wait_for_stop(&self) {
        let mut active = self
            .active_servers
            .lock()
            .expect("server runtime active count mutex poisoned");
        while *active > 0 {
            active = self
                .stopped
                .wait(active)
                .expect("server runtime stop condvar poisoned");
        }
    }

    fn bound_addresses(&self) -> Vec<SocketAddr> {
        self.bound_addresses
            .lock()
            .expect("server runtime addresses mutex poisoned")
            .clone()
    }

    fn active_listener_count(&self) -> usize {
        *self
            .active_servers
            .lock()
            .expect("server runtime active count mutex poisoned")
    }
}

impl std::fmt::Debug for ServerRuntimeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active_servers = *self
            .active_servers
            .lock()
            .expect("server runtime active count mutex poisoned");
        let bound_addresses = self.bound_addresses();
        let listener_threads = self
            .listener_threads
            .lock()
            .expect("server runtime listener threads mutex poisoned")
            .len();
        f.debug_struct("ServerRuntimeState")
            .field("started", &self.started.load(Ordering::Acquire))
            .field("shutdown", &self.shutdown.load(Ordering::Acquire))
            .field("active_servers", &active_servers)
            .field("bound_addresses", &bound_addresses)
            .field("listener_threads", &listener_threads)
            .finish()
    }
}

#[derive(Clone)]
pub struct ServerRuntime<D> {
    dispatcher: D,
    policies: Vec<RpcServerPortPolicy>,
    status_source: Option<Arc<dyn ServerStatusSource>>,
    state: Arc<ServerRuntimeState>,
    deferred_protocols: Vec<RpcServerPortDeferredProtocol>,
    /// Shared subscription manager across ALL ports. Ensures that a
    /// publish from the HTTP handler reaches WS subscribers.
    shared_subscriptions: Arc<crate::SubscriptionManager>,
    /// Present only for a mixed peer+HTTP/WS port. The server accepts the TCP
    /// connection once and hands TLS peer streams to this overlay.
    peer_handoff: Option<Arc<overlay::OverlayImpl>>,
    peer_handoff_listener: Option<SocketAddr>,
    /// The application's resource manager (rippled
    /// `app_.getResourceManager()`), shared by every listener. `None` keeps
    /// the server's process-wide default.
    resource_manager: Option<Arc<rpc::resource::ResourceManager>>,
    /// `[public_url]`: forwarded relay traffic, served by an in-process
    /// router with the never-admin `public_url` port policy.
    public_url: Arc<crate::tunnel::PublicUrl>,
}

pub struct ServerRuntimeBuildReport<D> {
    pub runtime: ServerRuntime<D>,
    pub deferred_protocols: Vec<RpcServerPortDeferredProtocol>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerTransportReport {
    pub bound_addresses: Vec<SocketAddr>,
    pub active_listener_count: usize,
    pub deferred_protocols: Vec<RpcServerPortDeferredProtocol>,
}

impl ServerTransportReport {
    pub fn deferred_peer_handoff_count(&self) -> usize {
        self.deferred_protocols
            .iter()
            .filter(|protocol| protocol.is_peer_handoff())
            .count()
    }

    pub fn deferred_secure_listener_count(&self) -> usize {
        self.deferred_protocols
            .iter()
            .filter(|protocol| protocol.is_secure_listener())
            .count()
    }

    pub fn deferred_transport_summary(&self) -> String {
        let peer_handoff = self.deferred_peer_handoff_count();
        let secure_listener = self.deferred_secure_listener_count();

        if peer_handoff == 0 && secure_listener == 0 {
            return "no deferred peer handoff or secure listener transports".to_owned();
        }

        format!(
            "{peer_handoff} peer handoff transport(s) deferred, {secure_listener} secure listener transport(s) deferred"
        )
    }
}

impl<D> std::fmt::Debug for ServerRuntime<D>
where
    D: RpcDispatcher + Clone + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerRuntime")
            .field("policy_count", &self.policies.len())
            .field("started", &self.state.started.load(Ordering::Acquire))
            .field("shutdown", &self.state.shutdown.load(Ordering::Acquire))
            .field("bound_addresses", &self.bound_listener_addrs())
            .field("deferred_protocols", &self.deferred_protocols)
            .finish()
    }
}

impl<D> ServerRuntime<D>
where
    D: RpcDispatcher + Clone + Send + Sync + 'static,
{
    pub fn new(
        _handle: tokio::runtime::Handle,
        dispatcher: D,
        policies: Vec<RpcServerPortPolicy>,
    ) -> Self {
        Self::with_status_source(_handle, dispatcher, policies, None)
    }

    pub fn with_status_source(
        _handle: tokio::runtime::Handle,
        dispatcher: D,
        policies: Vec<RpcServerPortPolicy>,
        status_source: Option<Arc<dyn ServerStatusSource>>,
    ) -> Self {
        Self {
            dispatcher,
            policies,
            status_source,
            state: Arc::new(ServerRuntimeState::default()),
            deferred_protocols: Vec::new(),
            shared_subscriptions: Arc::new(crate::SubscriptionManager::default()),
            peer_handoff: None,
            peer_handoff_listener: None,
            resource_manager: None,
            public_url: crate::tunnel::PublicUrl::new(crate::tunnel::PublicUrlConfig::default()),
        }
    }

    /// Apply `[public_url]` (validated by `PublicUrlConfig::from_basic_config`).
    pub fn configure_public_url(&self, config: crate::tunnel::PublicUrlConfig) {
        self.public_url.configure(config);
    }

    pub fn public_url(&self) -> &Arc<crate::tunnel::PublicUrl> {
        &self.public_url
    }

    pub fn bound_listener_addrs(&self) -> Vec<SocketAddr> {
        self.state.bound_addresses()
    }

    pub fn transport_report(&self) -> ServerTransportReport {
        ServerTransportReport {
            bound_addresses: self.bound_listener_addrs(),
            active_listener_count: self.state.active_listener_count(),
            deferred_protocols: self.deferred_protocols.clone(),
        }
    }

    fn bind_listener(
        policy: &RpcServerPortPolicy,
    ) -> std::io::Result<(StdTcpListener, SocketAddr)> {
        let listener = StdTcpListener::bind(policy.socket_addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        Ok((listener, local_addr))
    }

    fn spawn_listener(
        &self,
        policy: RpcServerPortPolicy,
        listener: StdTcpListener,
        peer_handoff: Option<Arc<overlay::OverlayImpl>>,
    ) -> Result<(), String> {
        let listener_name = policy.name.clone();
        let mut server = RpcServer::with_port_policy_and_subscriptions(
            self.dispatcher.clone(),
            policy.clone(),
            Arc::clone(&self.shared_subscriptions),
            self.status_source.clone(),
        );
        if let Some(manager) = &self.resource_manager {
            server = server.with_resource_manager(Arc::clone(manager));
        }
        let state = Arc::clone(&self.state);
        let shutdown = Arc::clone(&self.state);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread_name = format!("quaxar-server-{}", listener_name);
        let thread = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                struct ListenerGuard(Arc<ServerRuntimeState>);

                impl Drop for ListenerGuard {
                    fn drop(&mut self) {
                        self.0.server_finished();
                    }
                }

                let _guard = ListenerGuard(Arc::clone(&state));
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .max_blocking_threads(128)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!(
                            "server runtime failed to build listener runtime: {error}"
                        )));
                        return;
                    }
                };

                // The TLS handshake deadline axum-server's rustls acceptor used.
                const TLS_HANDSHAKE_TIMEOUT: std::time::Duration =
                    std::time::Duration::from_secs(10);
                let tls_acceptor = policy.tls_config.clone().map(tokio_rustls::TlsAcceptor::from);
                let port_limit = overlay::PortConnectionLimit::new(policy.limit);

                let _ = ready_tx.send(Ok(()));
                runtime.block_on(async move {
                    let bound_listener = match tokio::net::TcpListener::from_std(listener) {
                        Ok(listener) => listener,
                        Err(error) => {
                            tracing::warn!(target: "server", "server runtime listener adoption failed: {error}");
                            return;
                        }
                    };
                    let router = server
                        .router()
                        .into_make_service_with_connect_info::<SocketAddr>();
                    // rippled ServerHandler owns a mixed port once. For the
                    // Rust plain HTTP/WS listener, TLS records are XRPL peer
                    // upgrades; hand their stream to OverlayImpl so its
                    // existing handshake invokes OverlayHandoff::on_handoff.
                    let peer_handoff = peer_handoff.filter(|_| tls_acceptor.is_none());
                    loop {
                        let accepted = tokio::select! {
                            _ = Arc::clone(&shutdown).wait_for_shutdown() => break,
                            result = bound_listener.accept() => match result {
                                Ok(accepted) => accepted,
                                Err(error) => {
                                    tracing::warn!(target: "server", "listener accept failed: {error}");
                                    continue;
                                }
                            },
                        };
                        let (stream, remote_address) = accepted;
                        // rippled ServerHandler::onAccept: the port counts
                        // each HTTP session and drops the connection once the
                        // count reaches a non-zero `limit`.
                        let Some(port_slot) = port_limit.accept() else {
                            tracing::trace!(target: "server", port = %listener_name, %remote_address, "port is full; dropping");
                            continue;
                        };
                        // Small JSON replies must not wait on Nagle +
                        // delayed-ACK; the writer already coalesces frames.
                        let _ = stream.set_nodelay(true);
                        let mut make_service = router.clone();
                        let overlay = peer_handoff.clone();
                        let tls_acceptor = tls_acceptor.clone();
                        tokio::spawn(async move {
                            if let Some(overlay) = overlay {
                                let mut first_byte = [0_u8; 1];
                                let is_peer_tls = stream
                                    .peek(&mut first_byte)
                                    .await
                                    .map(|read| read > 0 && first_byte[0] == 0x16)
                                    .unwrap_or(false);
                                if is_peer_tls {
                                    match overlay
                                        .spawn_handoff(stream, remote_address, Some(port_slot))
                                        .await
                                    {
                                        Ok(Ok(())) => {}
                                        Ok(Err(error)) => tracing::debug!(target: "server", %remote_address, %error, "overlay peer handoff ended"),
                                        Err(error) => tracing::warn!(target: "server", %remote_address, %error, "overlay peer handoff task failed"),
                                    }
                                    return;
                                }
                            }

                            let service = match make_service.call(remote_address).await {
                                Ok(service) => service,
                                Err(error) => match error {},
                            };
                            let service = TowerToHyperService::new(service);
                            let builder =
                                hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                            // The HTTP session ends when the connection closes
                            // or upgrades to WebSocket; rippled stops counting
                            // it on the port at that point.
                            let result = match tls_acceptor {
                                Some(tls_acceptor) => {
                                    let stream = match tokio::time::timeout(
                                        TLS_HANDSHAKE_TIMEOUT,
                                        tls_acceptor.accept(stream),
                                    )
                                    .await
                                    {
                                        Ok(Ok(stream)) => stream,
                                        Ok(Err(error)) => {
                                            tracing::debug!(target: "server", %remote_address, "TLS handshake failed: {error}");
                                            return;
                                        }
                                        Err(_) => {
                                            tracing::debug!(target: "server", %remote_address, "TLS handshake timed out");
                                            return;
                                        }
                                    };
                                    builder
                                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                                        .await
                                }
                                None => {
                                    builder
                                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                                        .await
                                }
                            };
                            drop(port_slot);
                            if let Err(error) = result {
                                tracing::debug!(target: "server", %remote_address, "HTTP/WS connection ended: {error}");
                            }
                        });
                    }
                });
            })
            .map_err(|error| error.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.state.push_listener_thread(thread);
                Ok(())
            }
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(error) => {
                let _ = thread.join();
                Err(format!(
                    "server runtime listener thread failed to start: {error}"
                ))
            }
        }
    }

    fn join_listener_threads(&self) {
        for thread in self.state.take_listener_threads() {
            if let Err(error) = thread.join() {
                tracing::warn!(target: "server", "server runtime listener thread panicked: {:?}", error);
            }
        }
    }

    fn rollback_start(&self, started_servers: usize) {
        self.state.register_servers(started_servers);
        self.state.notify_shutdown();
        self.state.wait_for_stop();
        self.join_listener_threads();
        self.state.clear_bound_addresses();
        self.state.clear_shutdown();
        self.state.clear_started();
    }
}

impl ServerRuntime<BuiltinDispatcher<ApplicationServerInfo<OwnedApplicationServerInfo>>> {
    pub fn from_application_root_with_report(
        app: &ApplicationRoot,
    ) -> Result<
        ServerRuntimeBuildReport<
            BuiltinDispatcher<ApplicationServerInfo<OwnedApplicationServerInfo>>,
        >,
        String,
    > {
        // rippled 3.5.0 `checkDisabledPublicRpcs`, before
        // `setupServerHandler`: an unknown method stops startup.
        rpc::check_disabled_public_rpcs(app.disabled_public_rpcs().iter().map(String::as_str))?;
        let setup = app
            .server_ports_setup()
            .ok_or_else(|| "application root does not have a server ports setup".to_owned())?;

        let mut policies = Vec::with_capacity(setup.ports.len());
        let mut deferred_protocols = Vec::new();
        for port in &setup.ports {
            let build = RpcServerPortBuild::from_server_port(port)?;
            if let Some(policy) = build.policy {
                policies.push(policy);
            }
            deferred_protocols.extend(build.deferred_protocols);
        }

        if policies.is_empty() {
            let deferred = if deferred_protocols.is_empty() {
                String::new()
            } else {
                let details = deferred_protocols
                    .iter()
                    .map(|protocol| format!("{} on {}", protocol.protocol, protocol.port_name))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("; deferred {details}")
            };
            return Err(format!(
                "server ports setup does not expose any supported Rust HTTP/WS listeners{deferred}"
            ));
        }

        let shared_subs = Arc::new(SubscriptionManager::default());
        let subscription_publisher = Arc::clone(&shared_subs);
        app.set_subscription_publisher(move |stream_name, payload| {
            if let Some(stream) = crate::StreamKind::from_name(stream_name) {
                subscription_publisher.publish_json(stream, payload);
            }
        });
        // Account, book, account history and MPT subscriptions.
        app.set_routed_transaction_sink(Arc::new((*shared_subs).clone()));
        let source =
            ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(app));
        if let Some(overlay_runtime) = app.overlay_runtime() {
            // rippled OverlayImpl::getServerInfo calls
            // NetworkOPs::getServerInfo(false, false, false) for /crawl.
            let crawl_source = source.clone();
            overlay_runtime
                .overlay()
                .set_crawl_server_info_provider(move || {
                    rpc::ServerInfoSource::get_server_info(&crawl_source, false, false, false)
                });
        }
        let path_source: Arc<dyn rpc::PathFinderSource + Send + Sync> = Arc::new(source.clone());
        let public_url = crate::tunnel::PublicUrl::new(crate::tunnel::PublicUrlConfig::default());
        // One PathRequestManager: the one the app's update_paths job services
        // (rippled Application::getPathRequestManager).
        app.set_path_update_source(rpc::ledger_path_finder_source);
        let path_find_app = app.clone();
        let mut dispatcher = BuiltinDispatcher::new(source, (*shared_subs).clone())
            .with_path_find(app.path_request_manager(), path_source)
            .with_new_path_request(Arc::new(move || path_find_app.new_path_request()));
        dispatcher.public_url = Some(public_url.handle());
        let mut runtime = Self::with_status_source(
            app.basic_app().handle(),
            dispatcher,
            policies,
            Some(Arc::new(OwnedServerStatusSource::from_application_root(
                app,
            ))),
        );
        runtime.shared_subscriptions = shared_subs;
        runtime.public_url = public_url;
        runtime.deferred_protocols = deferred_protocols.clone();
        // rippled `ServerHandler` charges RPC clients to
        // `app_.getResourceManager()`, the manager `blacklist` reports.
        runtime.resource_manager =
            Some(Arc::clone(app::ServiceRegistry::get_resource_manager(app)));
        if let Some(overlay_runtime) = app.overlay_runtime()
            && overlay_runtime.server_owns_listener()
        {
            runtime.peer_handoff_listener = overlay_runtime
                .listener_setup()
                .and_then(|listener| format!("{}:{}", listener.ip, listener.port).parse().ok());
            runtime.peer_handoff = Some(overlay_runtime.overlay());
        }
        Ok(ServerRuntimeBuildReport {
            runtime,
            deferred_protocols,
        })
    }

    pub fn from_application_root(app: &ApplicationRoot) -> Result<Self, String> {
        Ok(Self::from_application_root_with_report(app)?.runtime)
    }

    pub fn path_find_tuning(&self) -> Option<rpc::PathFindTuning> {
        self.dispatcher
            .path_source
            .as_ref()
            .map(|source| source.path_find_tuning())
    }
}

impl<S> ServerRuntime<crate::BuiltinDispatcher<S>>
where
    S: Clone + Send + Sync + 'static,
{
    pub fn subscriptions(&self) -> crate::SubscriptionManager {
        (*self.shared_subscriptions).clone()
    }
}

impl<D> ManagedComponent for ServerRuntime<D>
where
    D: RpcDispatcher + Clone + Send + Sync + 'static,
{
    fn start(&self) -> Result<(), String> {
        if self.policies.is_empty() {
            return Err("server runtime needs at least one port policy".to_owned());
        }
        // A bad public URL key file stops startup before any port opens.
        if self.public_url.config().enabled {
            self.public_url.prepare()?;
        }
        self.state.mark_started()?;

        let mut bound = Vec::with_capacity(self.policies.len());
        for policy in &self.policies {
            match Self::bind_listener(policy) {
                Ok((listener, local_addr)) => {
                    bound.push((policy.clone(), listener, local_addr));
                }
                Err(error) => {
                    self.state.clear_started();
                    return Err(error.to_string());
                }
            }
        }

        self.state
            .set_bound_addresses(bound.iter().map(|(_, _, addr)| *addr).collect());

        let mut started_servers = 0_usize;
        for (policy, listener, _) in bound {
            let port = policy.socket_addr.port();
            let protocol = if policy.tls_config.is_some() {
                "https"
            } else {
                "http"
            };
            if let Err(error) = self.spawn_listener(
                policy.clone(),
                listener,
                self.peer_handoff_listener
                    .is_some_and(|address| address == policy.socket_addr)
                    .then(|| self.peer_handoff.clone())
                    .flatten(),
            ) {
                self.rollback_start(started_servers);
                return Err(error);
            }
            tracing::info!(target: "server", port, protocol, "Server listening");
            started_servers += 1;
            self.state.register_servers(started_servers);
        }

        tracing::info!(target: "server", "Server started successfully");

        // The relay's traffic reaches the same dispatcher, subscriptions,
        // status page and resource manager as the listeners, but under the
        // `public_url` policy (no admin networks, credentials or gateways).
        self.public_url
            .install_router(crate::tunnel::public_url_router(
                self.dispatcher.clone(),
                Arc::clone(&self.shared_subscriptions),
                self.status_source.clone(),
                self.resource_manager.clone(),
            ));
        self.public_url.boot();
        Ok(())
    }

    fn stop(&self) {
        tracing::info!(target: "server", "Server shutting down");
        self.public_url.shutdown();
        self.state.notify_shutdown();
        self.state.wait_for_stop();
        self.join_listener_threads();
        self.state.clear_bound_addresses();
        self.state.clear_shutdown();
    }

    fn fd_required(&self) -> usize {
        self.policies.len()
    }
}

#[cfg(test)]
mod tests {
    use super::ServerRuntime;
    use crate::{RpcDispatcher, RpcReply, RpcRequest, RpcServerPortPolicy, ServerAuthConfig};
    use app::{
        ApplicationRoot, ManagedComponent, ServerPortClientSetup, ServerPortOverlaySetup,
        ServerPortSetup, ServerPortsSetup,
    };
    use ledger::{Ledger, TxsRawView};
    use protocol::{
        JsonValue, STAmount, STTx, Serializer, Ter, TxMeta, TxType, get_field_by_symbol,
    };
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};
    use tokio::runtime::Handle;

    #[derive(Clone, Default)]
    struct RecordingDispatcher {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingDispatcher {
        fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .expect("dispatcher calls mutex poisoned")
                .clone()
        }
    }

    impl RpcDispatcher for RecordingDispatcher {
        fn dispatch(&self, request: RpcRequest<'_>) -> RpcReply {
            self.calls
                .lock()
                .expect("dispatcher calls mutex poisoned")
                .push(request.method.to_owned());

            RpcReply::result(protocol::JsonValue::Object(BTreeMap::from([(
                "ok".to_owned(),
                protocol::JsonValue::Bool(true),
            )])))
        }
    }

    fn policy(name: &str, port: u16, allow_http: bool, allow_ws: bool) -> RpcServerPortPolicy {
        RpcServerPortPolicy {
            name: name.to_owned(),
            socket_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            allow_http,
            allow_ws,
            auth: ServerAuthConfig::default(),
            tls_config: None,
            ws_queue_limit: 100,
            limit: 0,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn server_runtime_binds_multiple_plain_listeners_and_serves_requests() {
        let dispatcher = RecordingDispatcher::default();
        let runtime = ServerRuntime::new(
            Handle::current(),
            dispatcher.clone(),
            vec![policy("http", 0, true, false), policy("ws", 0, false, true)],
        );

        runtime.start().expect("runtime should start");
        let addrs = runtime.bound_listener_addrs();
        assert_eq!(addrs.len(), 2);
        assert_ne!(addrs[0], addrs[1]);

        let http_response = tokio::task::spawn_blocking({
            let addr = addrs[0];
            move || {
                let mut stream = std::net::TcpStream::connect(addr)
                    .expect("client should connect to http listener");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("read timeout should set");
                stream
                    .write_all(
                        concat!(
                            "POST / HTTP/1.1\r\n",
                            "Host: localhost\r\n",
                            "Content-Type: application/json\r\n",
                            "Content-Length: 40\r\n",
                            "\r\n",
                            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}"
                        )
                        .as_bytes(),
                    )
                    .expect("client should write request");
                let mut response = Vec::new();
                let mut chunk = [0_u8; 256];
                loop {
                    let read = stream
                        .read(&mut chunk)
                        .expect("client should read response");
                    if read == 0 {
                        break;
                    }
                    response.extend_from_slice(&chunk[..read]);
                    if response.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8(response).expect("response should be utf-8")
            }
        })
        .await
        .expect("blocking client should finish");
        assert!(http_response.contains("200 OK"));

        let ws_response = tokio::task::spawn_blocking({
            let addr = addrs[1];
            move || {
                let mut stream = std::net::TcpStream::connect(addr)
                    .expect("client should connect to ws listener");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("read timeout should set");
                stream
                    .write_all(
                        concat!(
                            "GET / HTTP/1.1\r\n",
                            "Host: localhost\r\n",
                            "Connection: upgrade\r\n",
                            "Upgrade: websocket\r\n",
                            "Sec-WebSocket-Version: 13\r\n",
                            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
                            "\r\n",
                        )
                        .as_bytes(),
                    )
                    .expect("client should write request");
                let mut response = Vec::new();
                let mut chunk = [0_u8; 256];
                loop {
                    let read = stream
                        .read(&mut chunk)
                        .expect("client should read response");
                    if read == 0 {
                        break;
                    }
                    response.extend_from_slice(&chunk[..read]);
                    if response.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8(response).expect("response should be utf-8")
            }
        })
        .await
        .expect("blocking client should finish");
        assert!(ws_response.starts_with("HTTP/1.1 101 Switching Protocols"));

        runtime.stop();
        assert_eq!(dispatcher.calls(), vec!["ping".to_owned()]);
    }

    /// Write `request` and read until the end of the response headers.
    /// A closed or reset connection gives whatever was read (usually "").
    fn exchange(stream: &mut std::net::TcpStream, request: &str) -> String {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout should set");
        let _ = stream.write_all(request.as_bytes());
        let mut response = Vec::new();
        let mut chunk = [0_u8; 256];
        while let Ok(read) = stream.read(&mut chunk) {
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
            if response.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&response).into_owned()
    }

    #[test]
    fn server_runtime_serves_websocket_on_a_port_shared_with_peers() {
        let tokio_runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let shared = policy("shared", 0, true, true);
        let mut runtime = ServerRuntime::new(
            tokio_runtime.handle().clone(),
            RecordingDispatcher::default(),
            vec![shared.clone()],
        );
        let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        let overlay = overlay::OverlayImpl::new(
            overlay::Setup {
                client_config: Some(Arc::new(client_config)),
                ..overlay::Setup::default()
            },
            Arc::new(AcceptingHandoff),
        )
        .expect("overlay");
        runtime.peer_handoff = Some(Arc::new(overlay));
        runtime.peer_handoff_listener = Some(shared.socket_addr);
        runtime.start().expect("runtime should start");
        let addr = runtime.bound_listener_addrs()[0];

        let frame = {
            let mut stream = std::net::TcpStream::connect(addr).expect("client should connect");
            let upgrade = exchange(
                &mut stream,
                concat!(
                    "GET / HTTP/1.1\r\n",
                    "Host: localhost\r\n",
                    "Connection: upgrade\r\n",
                    "Upgrade: websocket\r\n",
                    "Sec-WebSocket-Version: 13\r\n",
                    "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
                    "\r\n",
                ),
            );
            assert!(upgrade.starts_with("HTTP/1.1 101"), "{upgrade}");
            // A masked text frame (zero mask) carrying a ping command.
            let payload = br#"{"command":"ping","id":1}"#;
            let mut frame = vec![0x81, 0x80 | payload.len() as u8, 0, 0, 0, 0];
            frame.extend_from_slice(payload);
            stream.write_all(&frame).expect("client should write frame");
            let mut reply = vec![0_u8; 512];
            let read = stream.read(&mut reply).unwrap_or(0);
            String::from_utf8_lossy(&reply[..read]).into_owned()
        };
        assert!(frame.contains("\"ok\""), "WebSocket reply: {frame:?}");

        runtime.stop();
    }

    struct AcceptingHandoff;

    impl overlay::overlay_impl::OverlayHandoff for AcceptingHandoff {
        fn on_handoff(
            &self,
            _request: &http::Request<()>,
            _remote_address: SocketAddr,
        ) -> overlay::Handoff {
            overlay::Handoff::Accepted
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn server_runtime_enforces_the_port_connection_limit() {
        // rippled ServerHandler::onAccept counts each HTTP session on the
        // port and drops a new connection once `count >= limit`; a
        // WebSocket upgrade ends the HTTP session and stops counting.
        const PING: &str = concat!(
            "POST / HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Content-Type: application/json\r\n",
            "Content-Length: 40\r\n",
            "\r\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}"
        );
        const UPGRADE: &str = concat!(
            "GET / HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Connection: upgrade\r\n",
            "Upgrade: websocket\r\n",
            "Sec-WebSocket-Version: 13\r\n",
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
            "\r\n",
        );
        let mut limited = policy("rpc", 0, true, true);
        limited.limit = 2;
        let runtime = ServerRuntime::new(
            Handle::current(),
            RecordingDispatcher::default(),
            vec![limited],
        );
        runtime.start().expect("runtime should start");
        let addr = runtime.bound_listener_addrs()[0];

        tokio::task::spawn_blocking(move || {
            let connect = || std::net::TcpStream::connect(addr).expect("client should connect");
            let mut websocket = connect();
            assert!(
                exchange(&mut websocket, UPGRADE).starts_with("HTTP/1.1 101"),
                "the WebSocket upgrade is served"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));

            let mut held = connect();
            assert!(
                exchange(&mut held, PING).contains("200 OK"),
                "an open WebSocket no longer counts against the port"
            );
            let mut refused = connect();
            assert_eq!(
                exchange(&mut refused, PING),
                "",
                "a second HTTP session reaches the limit and is dropped"
            );

            drop(held);
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut next = connect();
            assert!(
                exchange(&mut next, PING).contains("200 OK"),
                "a closed session frees its slot"
            );
            drop(websocket);
        })
        .await
        .expect("blocking client should finish");

        runtime.stop();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn server_runtime_stop_releases_listener_ports_cleanly() {
        let runtime = ServerRuntime::new(
            Handle::current(),
            RecordingDispatcher::default(),
            vec![policy("http", 0, true, false)],
        );

        runtime.start().expect("runtime should start");
        let addr = runtime.bound_listener_addrs()[0];

        runtime.stop();

        let rebound = std::net::TcpListener::bind(addr);
        assert!(
            rebound.is_ok(),
            "listener port should be released after stop"
        );
    }

    #[test]
    fn server_runtime_builds_from_application_root_setup_boundary() {
        let mut app = ApplicationRoot::new(1).expect("root shell should build");
        let setup = Arc::new(ServerPortsSetup {
            ports: vec![ServerPortSetup {
                name: "port_rpc".to_owned(),
                ip: "127.0.0.1".to_owned(),
                port: 0,
                limit: 0,
                protocols: vec!["http".to_owned(), "ws".to_owned()],
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
                ssl_key: String::new(),
                ssl_cert: String::new(),
                ssl_chain: String::new(),
                ssl_ciphers: String::new(),
                admin_nets_v4: Vec::new(),
                admin_nets_v6: Vec::new(),
                secure_gateway_nets_v4: Vec::new(),
                secure_gateway_nets_v6: Vec::new(),
                standalone_mode: false,
                send_queue_limit: 100,
            }],
            client: Some(ServerPortClientSetup {
                secure: false,
                ip: "127.0.0.1".to_owned(),
                port: 0,
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
            }),
            overlay: Some(ServerPortOverlaySetup {
                ip: "127.0.0.1".to_owned(),
                port: 0,
                limit: 0,
                secure: false,
                ssl_key: String::new(),
                ssl_cert: String::new(),
                ssl_chain: String::new(),
                ssl_ciphers: String::new(),
            }),
            grpc: None,
        });
        app.attach_server_ports_setup(setup);

        let runtime =
            ServerRuntime::from_application_root(&app).expect("runtime should build from app");

        assert_eq!(runtime.fd_required(), 1);
        assert!(runtime.dispatcher.path_requests.is_some());
        assert!(runtime.dispatcher.path_source.is_some());
        let tuning = runtime
            .dispatcher
            .path_source
            .as_ref()
            .expect("path source should be attached")
            .path_find_tuning();
        assert_eq!(tuning.old, 2);
        assert_eq!(tuning.search, 2);
        assert_eq!(tuning.fast, 2);
        assert_eq!(tuning.max, 3);
    }

    /// rippled 3.5.0 `checkDisabledPublicRpcs` runs before the server
    /// handler is set up: an unknown method stops startup.
    #[test]
    fn server_runtime_refuses_unknown_disabled_public_rpcs() {
        let mut app = ApplicationRoot::new(1).expect("root shell should build");
        app.set_disabled_public_rpcs(["ping".to_owned(), "no_such_method".to_owned()].into());
        let error = ServerRuntime::from_application_root(&app)
            .err()
            .expect("an unknown method must stop startup");
        assert_eq!(
            error,
            "Unknown methods in [disabled_public_rpcs]: 'no_such_method'"
        );
    }

    #[test]
    fn server_runtime_bridges_published_accepted_transactions_exactly_once() {
        let mut app = ApplicationRoot::new(0).expect("root shell should build");
        app.attach_server_ports_setup(Arc::new(ServerPortsSetup {
            ports: vec![ServerPortSetup {
                name: "port_rpc".to_owned(),
                ip: "127.0.0.1".to_owned(),
                port: 0,
                limit: 0,
                protocols: vec!["http".to_owned(), "ws".to_owned()],
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
                ssl_key: String::new(),
                ssl_cert: String::new(),
                ssl_chain: String::new(),
                ssl_ciphers: String::new(),
                admin_nets_v4: Vec::new(),
                admin_nets_v6: Vec::new(),
                secure_gateway_nets_v4: Vec::new(),
                secure_gateway_nets_v6: Vec::new(),
                standalone_mode: false,
                send_queue_limit: 100,
            }],
            client: None,
            overlay: None,
            grpc: None,
        }));
        let runtime =
            ServerRuntime::from_application_root(&app).expect("runtime should build from app");
        let mut receiver = runtime
            .subscriptions()
            .subscribe(crate::StreamKind::Transactions);

        let source = protocol::AccountID::from_array([0x11; 20]);
        let destination = protocol::AccountID::from_array([0x22; 20]);
        let tx = Arc::new(STTx::new(TxType::PAYMENT, |object| {
            object.set_account_id(get_field_by_symbol("sfAccount"), source);
            object.set_account_id(get_field_by_symbol("sfDestination"), destination);
            object.set_field_amount(
                get_field_by_symbol("sfAmount"),
                STAmount::new_native(1_000, false),
            );
            object.set_field_amount(
                get_field_by_symbol("sfFee"),
                STAmount::new_native(10, false),
            );
            object.set_field_u32(get_field_by_symbol("sfSequence"), 1);
        }));
        let mut meta = TxMeta::new(tx.get_transaction_id(), 500);
        meta.set_delivered_amount(Some(STAmount::new_native(800, false)));
        let mut raw_meta = Serializer::default();
        meta.add_raw(&mut raw_meta, Ter::TES_SUCCESS, 0);

        let mut ledger = Ledger::from_ledger_seq_and_close_time(500, 500_000_000, false);
        ledger
            .raw_tx_insert(
                tx.get_transaction_id(),
                Arc::new(Serializer::from_bytes(tx.get_serializer().data())),
                Some(Arc::new(raw_meta)),
            )
            .expect("accepted transaction should insert");
        app.on_published_ledger(Arc::new(ledger));

        let event = receiver
            .try_recv()
            .expect("runtime subscriber should receive accepted transaction");
        assert!(
            receiver.try_recv().is_err(),
            "a published ledger must produce exactly one transaction event"
        );
        let event: JsonValue = sonic_rs::from_slice(&event.payload).expect("event JSON");
        let JsonValue::Object(event) = event else {
            panic!("transaction event should be an object")
        };
        assert_eq!(
            event.get("type"),
            Some(&JsonValue::String("transaction".to_owned()))
        );
        assert_eq!(event.get("validated"), Some(&JsonValue::Bool(true)));
        let JsonValue::Object(meta) = event.get("meta").expect("event metadata") else {
            panic!("event metadata should be an object")
        };
        assert_eq!(meta.get("DeliveredAmount"), meta.get("delivered_amount"));
        assert_eq!(
            meta.get("DeliveredAmount"),
            Some(&JsonValue::String("800".to_owned()))
        );
    }

    #[test]
    fn server_runtime_routes_validated_mpt_transactions_to_mpt_subscribers() {
        let mut app = ApplicationRoot::new(0).expect("root shell should build");
        app.attach_server_ports_setup(Arc::new(ServerPortsSetup {
            ports: vec![ServerPortSetup {
                name: "port_rpc".to_owned(),
                ip: "127.0.0.1".to_owned(),
                port: 0,
                limit: 0,
                protocols: vec!["http".to_owned(), "ws".to_owned()],
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
                ssl_key: String::new(),
                ssl_cert: String::new(),
                ssl_chain: String::new(),
                ssl_ciphers: String::new(),
                admin_nets_v4: Vec::new(),
                admin_nets_v6: Vec::new(),
                secure_gateway_nets_v4: Vec::new(),
                secure_gateway_nets_v6: Vec::new(),
                standalone_mode: false,
                send_queue_limit: 100,
            }],
            client: None,
            overlay: None,
            grpc: None,
        }));
        let runtime =
            ServerRuntime::from_application_root(&app).expect("runtime should build from app");
        let mut mpt_receiver = runtime.subscriptions().subscribe_routed();

        let issuer = protocol::AccountID::from_array([0x33; 20]);
        let tx = Arc::new(STTx::new(TxType::MPTOKEN_ISSUANCE_CREATE, |object| {
            object.set_account_id(get_field_by_symbol("sfAccount"), issuer);
            object.set_field_amount(
                get_field_by_symbol("sfFee"),
                STAmount::new_native(10, false),
            );
            object.set_field_u32(get_field_by_symbol("sfSequence"), 7);
        }));
        let mut new_fields = protocol::STObject::new(get_field_by_symbol("sfNewFields"));
        new_fields.set_field_u32(get_field_by_symbol("sfSequence"), 7);
        new_fields.set_account_id(get_field_by_symbol("sfIssuer"), issuer);
        let mut created = protocol::STObject::new(get_field_by_symbol("sfCreatedNode"));
        created.set_field_h256(
            get_field_by_symbol("sfLedgerIndex"),
            basics::base_uint::Uint256::from_array([0x55; 32]),
        );
        created.set_field_u16(
            get_field_by_symbol("sfLedgerEntryType"),
            protocol::LedgerEntryType::MPTokenIssuance.code(),
        );
        created.set_field_object(get_field_by_symbol("sfNewFields"), new_fields);
        let mut affected = protocol::STArray::new(get_field_by_symbol("sfAffectedNodes"));
        affected.push_back(created);
        let mut meta_object = protocol::STObject::new(get_field_by_symbol("sfTransactionMetaData"));
        meta_object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
        meta_object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), 0);
        meta_object.set_field_array(get_field_by_symbol("sfAffectedNodes"), affected);
        let mut meta = TxMeta::from_stobject(tx.get_transaction_id(), 500, meta_object);
        let mut raw_meta = Serializer::default();
        meta.add_raw(&mut raw_meta, Ter::TES_SUCCESS, 0);

        let mut ledger = Ledger::from_ledger_seq_and_close_time(500, 500_000_000, false);
        ledger
            .raw_tx_insert(
                tx.get_transaction_id(),
                Arc::new(Serializer::from_bytes(tx.get_serializer().data())),
                Some(Arc::new(raw_meta)),
            )
            .expect("accepted transaction should insert");
        app.on_published_ledger(Arc::new(ledger));

        let event = mpt_receiver
            .try_recv()
            .expect("MPT subscribers should receive the validated transaction");
        assert!(mpt_receiver.try_recv().is_err());
        assert_eq!(
            event.mpt_ids,
            std::collections::BTreeSet::from([protocol::make_mpt_id(7, issuer)])
        );
        // pubAccountTransaction keys: the metadata's affected accounts.
        assert!(event.accounts.contains(&issuer));
        assert!(event.validated);
        assert!(event.last_in_ledger);
        let payload: JsonValue = sonic_rs::from_slice(&event.payload).expect("event JSON");
        let JsonValue::Object(payload) = payload else {
            panic!("MPT event should be an object")
        };
        assert_eq!(
            payload.get("type"),
            Some(&JsonValue::String("transaction".to_owned()))
        );
        assert_eq!(payload.get("validated"), Some(&JsonValue::Bool(true)));
    }

    /// One published ledger with two transactions: account A's
    /// (TransactionIndex 1, tecUNFUNDED_OFFER) and account B's (index 0,
    /// tesSUCCESS). Both metadata touch an offer in the XRP->USD book.
    fn publish_two_offer_transactions(app: &ApplicationRoot) {
        let usd = protocol::Issue::new(
            protocol::Currency::from_hex("0000000000000000000000005553440000000000")
                .expect("currency"),
            protocol::AccountID::from_array([0x44; 20]),
        );
        let mut ledger = Ledger::from_ledger_seq_and_close_time(600, 600_000_000, false);
        for (byte, index, result) in [
            (0x21_u8, 1_u32, Ter::TEC_UNFUNDED_OFFER),
            (0x22_u8, 0_u32, Ter::TES_SUCCESS),
        ] {
            let account = protocol::AccountID::from_array([byte; 20]);
            let tx = Arc::new(STTx::new(TxType::OFFER_CREATE, |object| {
                object.set_account_id(get_field_by_symbol("sfAccount"), account);
                object.set_field_amount(
                    get_field_by_symbol("sfFee"),
                    STAmount::new_native(10, false),
                );
                object.set_field_u32(get_field_by_symbol("sfSequence"), u32::from(byte));
            }));
            let mut fields = protocol::STObject::new(get_field_by_symbol("sfNewFields"));
            fields.set_account_id(get_field_by_symbol("sfAccount"), account);
            fields.set_field_amount(
                get_field_by_symbol("sfTakerGets"),
                STAmount::new_native(1_000, false),
            );
            fields.set_field_amount(
                get_field_by_symbol("sfTakerPays"),
                STAmount::new_with_asset(get_field_by_symbol("sfTakerPays"), usd, 5, 0, false),
            );
            let mut created = protocol::STObject::new(get_field_by_symbol("sfCreatedNode"));
            created.set_field_h256(
                get_field_by_symbol("sfLedgerIndex"),
                basics::base_uint::Uint256::from_array([byte; 32]),
            );
            created.set_field_u16(
                get_field_by_symbol("sfLedgerEntryType"),
                protocol::LedgerEntryType::Offer.code(),
            );
            created.set_field_object(get_field_by_symbol("sfNewFields"), fields);
            let mut affected = protocol::STArray::new(get_field_by_symbol("sfAffectedNodes"));
            affected.push_back(created);
            let mut meta_object =
                protocol::STObject::new(get_field_by_symbol("sfTransactionMetaData"));
            meta_object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
            meta_object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), index);
            meta_object.set_field_array(get_field_by_symbol("sfAffectedNodes"), affected);
            let mut meta = TxMeta::from_stobject(tx.get_transaction_id(), 600, meta_object);
            let mut raw_meta = Serializer::default();
            meta.add_raw(&mut raw_meta, result, index);
            ledger
                .raw_tx_insert(
                    tx.get_transaction_id(),
                    Arc::new(Serializer::from_bytes(tx.get_serializer().data())),
                    Some(Arc::new(raw_meta)),
                )
                .expect("accepted transaction should insert");
        }
        app.on_published_ledger(Arc::new(ledger));
    }

    /// rippled pubLedger publishes in AcceptedLedger order (TransactionIndex),
    /// pubBookTransaction only for tesSUCCESS, and `last` on the final one.
    #[test]
    fn server_runtime_routes_published_transactions_in_transaction_index_order() {
        let mut app = ApplicationRoot::new(0).expect("root shell should build");
        app.attach_server_ports_setup(Arc::new(ServerPortsSetup {
            ports: vec![ServerPortSetup {
                name: "port_rpc".to_owned(),
                ip: "127.0.0.1".to_owned(),
                port: 0,
                limit: 0,
                protocols: vec!["ws".to_owned()],
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
                ssl_key: String::new(),
                ssl_cert: String::new(),
                ssl_chain: String::new(),
                ssl_ciphers: String::new(),
                admin_nets_v4: Vec::new(),
                admin_nets_v6: Vec::new(),
                secure_gateway_nets_v4: Vec::new(),
                secure_gateway_nets_v6: Vec::new(),
                standalone_mode: false,
                send_queue_limit: 100,
            }],
            client: None,
            overlay: None,
            grpc: None,
        }));
        let runtime =
            ServerRuntime::from_application_root(&app).expect("runtime should build from app");
        let mut routed = runtime.subscriptions().subscribe_routed();
        let mut transactions = runtime
            .subscriptions()
            .subscribe(crate::StreamKind::Transactions);
        publish_two_offer_transactions(&app);

        let first = routed.try_recv().expect("first routed transaction");
        let second = routed.try_recv().expect("second routed transaction");
        assert!(routed.try_recv().is_err());
        let b = protocol::AccountID::from_array([0x22; 20]);
        let a = protocol::AccountID::from_array([0x21; 20]);
        assert!(first.accounts.contains(&b) && !first.last_in_ledger);
        assert!(second.accounts.contains(&a) && second.last_in_ledger);
        assert_eq!(first.books.len(), 1, "tesSUCCESS touches the book");
        assert!(
            second.books.is_empty(),
            "a tec result publishes no book change"
        );

        let order: Vec<String> = (0..2)
            .map(|_| {
                let event = transactions.try_recv().expect("transactions stream");
                let json: serde_json::Value = serde_json::from_slice(&event.payload).unwrap();
                json["transaction"]["Account"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(order, vec![protocol::to_base58(b), protocol::to_base58(a)]);
    }

    #[test]
    fn server_runtime_builds_from_current_thread_application_root() {
        let mut app = ApplicationRoot::new(0).expect("root shell should build");
        app.attach_server_ports_setup(Arc::new(ServerPortsSetup {
            ports: vec![ServerPortSetup {
                name: "port_rpc".to_owned(),
                ip: "127.0.0.1".to_owned(),
                port: 0,
                limit: 0,
                protocols: vec!["http".to_owned()],
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
                ssl_key: String::new(),
                ssl_cert: String::new(),
                ssl_chain: String::new(),
                ssl_ciphers: String::new(),
                admin_nets_v4: Vec::new(),
                admin_nets_v6: Vec::new(),
                secure_gateway_nets_v4: Vec::new(),
                secure_gateway_nets_v6: Vec::new(),
                standalone_mode: false,
                send_queue_limit: 100,
            }],
            client: Some(ServerPortClientSetup {
                secure: false,
                ip: "127.0.0.1".to_owned(),
                port: 0,
                user: String::new(),
                password: String::new(),
                admin_user: String::new(),
                admin_password: String::new(),
            }),
            overlay: None,
            grpc: None,
        }));

        let runtime =
            ServerRuntime::from_application_root(&app).expect("current-thread app should build");
        runtime
            .start()
            .expect("current-thread runtime should start");
        assert_eq!(runtime.bound_listener_addrs().len(), 1);
        runtime.stop();
    }
}
