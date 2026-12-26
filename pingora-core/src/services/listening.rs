// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The listening service
//!
//! A [Service] (listening service) responds to incoming requests on its endpoints.
//! Each [Service] can be configured with custom application logic (e.g. an `HTTPProxy`) and one or
//! more endpoints to listen to.

use crate::apps::ServerApp;
use crate::listeners::tls::TlsSettings;
#[cfg(feature = "connection_filter")]
use crate::listeners::AcceptAllFilter;
use crate::listeners::{
    ConnectionFilter, HandshakeFailure, ListenerConfig, Listeners, ServerAddress, TcpSocketOptions,
    TransportStack,
};
use crate::protocols::http::custom::server::Session as CustomServerSession;
use crate::protocols::Stream;
#[cfg(unix)]
use crate::server::ListenFds;
use crate::server::{RuntimeOpts, ShutdownWatch};
use crate::services::{Service as ServiceTrait, ServiceReadyWatch};

use async_trait::async_trait;
use log::{debug, error, info};
use pingora_error::Result;
use pingora_runtime::current_handle;
use std::fs::Permissions;
use std::marker::PhantomData;
use std::sync::Arc;

/// Override the runtime options used to run a listening service.
pub type RuntimeOptsOverride = Arc<dyn Fn(&RuntimeOpts) -> Option<RuntimeOpts> + Send + Sync>;

/// The type of service that is associated with a list of listening endpoints and a particular application
pub struct Service<A, DS = ()>
where
    DS: CustomServerSession,
{
    name: String,
    listeners: Listeners,
    listening: Option<tokio::sync::watch::Sender<bool>>,
    app_logic: Option<A>,
    _custom_session: PhantomData<fn() -> DS>,
    /// The number of preferred threads. `None` to follow global setting.
    pub threads: Option<usize>,
    runtime_opts_override: Option<RuntimeOptsOverride>,
    runtime_group: Option<String>,
    #[cfg(feature = "connection_filter")]
    connection_filter: Arc<dyn ConnectionFilter>,
}

impl<A, DS> Service<A, DS>
where
    DS: CustomServerSession,
{
    /// Create a new [`Service`] with a concrete custom downstream session type.
    pub fn new_with_custom_session(name: String, app_logic: A) -> Self {
        Service {
            name,
            listeners: Listeners::new(),
            listening: None,
            app_logic: Some(app_logic),
            _custom_session: PhantomData,
            threads: None,
            runtime_opts_override: None,
            runtime_group: None,
            #[cfg(feature = "connection_filter")]
            connection_filter: Arc::new(AcceptAllFilter),
        }
    }

    /// Create a new [`Service`] with listeners and a concrete custom downstream session type.
    pub fn with_listeners_and_custom_session(
        name: String,
        listeners: Listeners,
        app_logic: A,
    ) -> Self {
        Service {
            name,
            listeners,
            listening: None,
            app_logic: Some(app_logic),
            _custom_session: PhantomData,
            threads: None,
            runtime_opts_override: None,
            runtime_group: None,
            #[cfg(feature = "connection_filter")]
            connection_filter: Arc::new(AcceptAllFilter),
        }
    }

    /// Set a runtime options override for this service.
    ///
    /// Returning [`None`] from the override uses the global runtime options.
    pub fn set_runtime_opts_override(&mut self, override_fn: RuntimeOptsOverride) {
        self.runtime_opts_override = Some(override_fn);
    }

    /// Run this service in the named runtime group.
    ///
    /// Services in the same group share one runtime. See
    /// [`ServiceWithDependents::runtime_group`](crate::services::ServiceWithDependents::runtime_group).
    pub fn set_runtime_group(&mut self, group: impl Into<String>) {
        self.runtime_group = Some(group.into());
    }

    /// Set a custom connection filter for this service.
    ///
    /// The connection filter will be applied to all incoming connections
    /// on all endpoints of this service. Connections that don't pass the
    /// filter will be dropped immediately at the TCP level, before TLS
    /// handshake or any HTTP processing.
    ///
    /// # Feature Flag
    ///
    /// This method requires the `connection_filter` feature to be enabled.
    /// When the feature is disabled, this method is a no-op.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use std::sync::Arc;
    /// # use pingora_core::listeners::{ConnectionFilter, AcceptAllFilter};
    /// # struct MyService;
    /// # impl MyService {
    /// #   fn new() -> Self { MyService }
    /// # }
    /// let mut service = MyService::new();
    /// let filter = Arc::new(AcceptAllFilter);
    /// service.set_connection_filter(filter);
    /// ```
    #[cfg(feature = "connection_filter")]
    pub fn set_connection_filter(&mut self, filter: Arc<dyn ConnectionFilter>) {
        self.connection_filter = filter.clone();
        self.listeners.set_connection_filter(filter);
    }

    #[cfg(not(feature = "connection_filter"))]
    pub fn set_connection_filter(&mut self, _filter: Arc<dyn ConnectionFilter>) {}

    /// Watch whether this service is listening on all configured endpoints.
    ///
    /// Subscribe before adding the service to the server. The watch starts at
    /// `false`, becomes `true` once all listeners are bound and their accept loops
    /// have been spawned, and returns to `false` when those loops finish.
    /// A failed bind never signals readiness. This does not change when
    /// dependent services start.
    pub fn listening_watch(&mut self) -> ServiceReadyWatch {
        self.listening
            .get_or_insert_with(|| tokio::sync::watch::Sender::new(false))
            .subscribe()
    }

    /// Get the [`Listeners`], mostly to add more endpoints.
    pub fn endpoints(&mut self) -> &mut Listeners {
        &mut self.listeners
    }

    // the follow add* function has no effect if the server is already started

    /// Add a TCP listening endpoint with the given address (e.g., `127.0.0.1:8000`).
    pub fn add_tcp(&mut self, addr: &str) {
        self.listeners.add_tcp(addr);
    }

    /// Add a listening endpoint configured by a [`ListenerConfig`].
    pub fn add_listener(&mut self, endpoint: ListenerConfig) {
        self.listeners.add_listener(endpoint);
    }

    /// Add a TCP listening endpoint with the given [`TcpSocketOptions`].
    pub fn add_tcp_with_settings(&mut self, addr: &str, sock_opt: TcpSocketOptions) {
        self.listeners.add_tcp_with_settings(addr, sock_opt);
    }

    /// Add a Unix domain socket listening endpoint with the given path.
    ///
    /// Optionally take a permission of the socket file. The default is read and write access for
    /// everyone (0o666).
    #[cfg(unix)]
    pub fn add_uds(&mut self, addr: &str, perm: Option<Permissions>) {
        self.listeners.add_uds(addr, perm);
    }

    /// Add a TLS listening endpoint with the given certificate and key paths.
    pub fn add_tls(&mut self, addr: &str, cert_path: &str, key_path: &str) -> Result<()> {
        self.listeners.add_tls(addr, cert_path, key_path)
    }

    /// Add a TLS listening endpoint with the given [`TlsSettings`] and [`TcpSocketOptions`].
    pub fn add_tls_with_settings(
        &mut self,
        addr: &str,
        sock_opt: Option<TcpSocketOptions>,
        settings: TlsSettings,
    ) {
        self.listeners
            .add_tls_with_settings(addr, sock_opt, settings)
    }

    /// Add an endpoint according to the given [`ServerAddress`]
    pub fn add_address(&mut self, addr: ServerAddress) {
        self.listeners.add_address(addr);
    }

    /// Get a reference to the application inside this service
    pub fn app_logic(&self) -> Option<&A> {
        self.app_logic.as_ref()
    }

    /// Get a mutable reference to the application inside this service
    pub fn app_logic_mut(&mut self) -> Option<&mut A> {
        self.app_logic.as_mut()
    }
}

impl<A> Service<A, ()> {
    /// Create a new [`Service`] with the given application (see [`crate::apps`]).
    pub fn new(name: String, app_logic: A) -> Self {
        Self::new_with_custom_session(name, app_logic)
    }

    /// Create a new [`Service`] with the given application (see [`crate::apps`]) and the given
    /// [`Listeners`].
    pub fn with_listeners(name: String, listeners: Listeners, app_logic: A) -> Self {
        Self::with_listeners_and_custom_session(name, listeners, app_logic)
    }
}

impl<A, DS> Service<A, DS>
where
    A: ServerApp<DS> + Send + Sync + 'static,
    DS: CustomServerSession,
{
    pub async fn handle_event(event: Stream, app_logic: Arc<A>, shutdown: ShutdownWatch) {
        debug!("new event!");
        let mut reuse_event = app_logic.process_new(event, &shutdown).await;
        while let Some(event) = reuse_event {
            // TODO: with no steal runtime, consider spawn() the next event on
            // another thread for more evenly load balancing
            debug!("new reusable event!");
            reuse_event = app_logic.process_new(event, &shutdown).await;
        }
    }

    async fn run_endpoint(
        app_logic: Arc<A>,
        mut stack: TransportStack,
        mut shutdown: ShutdownWatch,
    ) {
        // the accept loop, until the system is shutting down
        loop {
            let new_io = tokio::select! { // TODO: consider biased for perf reason?
                new_io = stack.accept() => new_io,
                shutdown_signal = shutdown.changed() => {
                    match shutdown_signal {
                        Ok(()) => {
                            if !*shutdown.borrow() {
                                // happen in the initial read
                                continue;
                            }
                            info!("Shutting down {}", stack.as_str());
                            break;
                        }
                        Err(e) => {
                            error!("shutdown_signal error {e}");
                            break;
                        }
                    }
                }
            };
            match new_io {
                Ok(io) => {
                    // At one of the endpoint's limits: the connection is already closed.
                    let Some(io) = stack.admit(io) else {
                        continue;
                    };
                    let app = app_logic.clone();
                    let shutdown = shutdown.clone();
                    current_handle().spawn(async move {
                        let peer_addr = io.peer_addr();
                        match io.handshake_with_limits().await {
                            Ok(io) => Self::handle_event(io, app, shutdown).await,
                            Err(HandshakeFailure::Skipped(reason)) => {
                                debug!(
                                    "Closed a downstream connection before its handshake: {reason}"
                                );
                            }
                            Err(HandshakeFailure::Error(e)) => {
                                // TODO: Maybe IOApp trait needs a fn to handle/filter out this error
                                if let Some(addr) = peer_addr {
                                    error!("Downstream handshake error from {}: {e}", addr);
                                } else {
                                    error!("Downstream handshake error: {e}");
                                }
                            }
                            Err(HandshakeFailure::TimedOut) => {
                                error!("Downstream handshake timeout");
                            }
                        }
                    });
                }
                Err(e) => {
                    error!("Accept() failed {e}");
                    if let Some(io_error) = e
                        .root_cause()
                        .downcast_ref::<std::io::Error>()
                        .and_then(|e| e.raw_os_error())
                    {
                        // 24: too many open files. In this case accept() will continue return this
                        // error without blocking, which could use up all the resources
                        if io_error == 24 {
                            // call sleep to calm the thread down and wait for others to release
                            // some resources
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        }
                    }
                }
            }
        }

        stack.cleanup();
    }
}

#[async_trait]
impl<A, DS> ServiceTrait for Service<A, DS>
where
    A: ServerApp<DS> + Send + Sync + 'static,
    DS: CustomServerSession,
{
    async fn start_service(
        &mut self,
        #[cfg(unix)] fds: Option<ListenFds>,
        shutdown: ShutdownWatch,
        listeners_per_fd: usize,
    ) {
        let runtime = current_handle();
        let endpoints = self
            .listeners
            .build(
                #[cfg(unix)]
                fds,
            )
            .await
            .expect("Failed to build listeners");

        let app_logic = self
            .app_logic
            .take()
            .expect("can only start_service() once");
        let app_logic = Arc::new(app_logic);

        let mut handlers = Vec::new();

        endpoints.into_iter().for_each(|endpoint| {
            for _ in 0..listeners_per_fd {
                let shutdown = shutdown.clone();
                let my_app_logic = app_logic.clone();
                let endpoint = endpoint.clone();

                let jh = runtime.spawn(async move {
                    Self::run_endpoint(my_app_logic, endpoint, shutdown).await;
                });

                handlers.push(jh);
            }
        });

        let listening = self.listening.as_ref().filter(|_| !handlers.is_empty());
        if let Some(listening) = listening {
            listening.send_replace(true);
        }
        futures::future::join_all(handlers).await;
        if let Some(listening) = listening {
            listening.send_replace(false);
        }
        self.listeners.cleanup();
        app_logic.cleanup().await;
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn threads(&self) -> Option<usize> {
        self.threads
    }

    fn runtime_opts_override(&self, global: &RuntimeOpts) -> Option<RuntimeOpts> {
        self.runtime_opts_override
            .as_ref()
            .and_then(|override_fn| override_fn(global))
    }

    fn runtime_group(&self) -> Option<&str> {
        self.runtime_group.as_deref()
    }

    fn listen_addresses(&self) -> Option<Vec<String>> {
        Some(self.listeners.addresses())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listeners::{AcceptLimits, AcceptStats};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Keeps each connection until its client sends a byte, then closes it.
    struct HoldUntilByte;

    #[async_trait]
    impl ServerApp for HoldUntilByte {
        async fn process_new(
            self: &Arc<Self>,
            mut session: Stream,
            _shutdown: &ShutdownWatch,
        ) -> Option<Stream> {
            let mut buf = [0; 1];
            let _ = session.read(&mut buf).await;
            None
        }
    }

    /// Sends each connection to the test and returns at once, like an application that serves
    /// connections on tasks of its own.
    struct HandOff(tokio::sync::mpsc::UnboundedSender<Stream>);

    #[async_trait]
    impl ServerApp for HandOff {
        async fn process_new(
            self: &Arc<Self>,
            session: Stream,
            _shutdown: &ShutdownWatch,
        ) -> Option<Stream> {
            let _ = self.0.send(session);
            None
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_listening_watch_tracks_service_lifetime() {
        let mut service = Service::new("test".into(), HoldUntilByte);
        service.add_tcp("127.0.0.1:0");
        service.add_tcp("127.0.0.1:0");
        let mut listening = service.listening_watch();
        let second = service.listening_watch();
        assert!(!*listening.borrow());

        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            service
                .start_service(
                    #[cfg(unix)]
                    None,
                    shutdown,
                    1,
                )
                .await;
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), listening.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*listening.borrow());
        assert!(*second.borrow());
        shutdown_tx.send(true).unwrap();
        task.await.unwrap();
        assert!(!*listening.borrow());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn test_listening_watch_stays_false_if_second_bind_fails() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut service = Service::new("test".into(), HoldUntilByte);
        service.add_tcp("127.0.0.1:0");
        service.add_tcp(&occupied.local_addr().unwrap().to_string());
        let mut listening = service.listening_watch();
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);

        let task = tokio::spawn(async move {
            service.start_service(None, shutdown, 1).await;
        });
        assert!(task.await.unwrap_err().is_panic());
        assert!(listening.changed().await.is_err());
        assert!(!*listening.borrow());
    }

    /// An endpoint that keeps at most one connection open.
    async fn build_one_connection_endpoint(stats: &Arc<AcceptStats>) -> TransportStack {
        let mut listeners = Listeners::new();
        listeners.add_listener(
            ListenerConfig::tcp("127.0.0.1:0").accept_limits(AcceptLimits {
                max_connections: Some(1),
                stats: Some(stats.clone()),
                ..Default::default()
            }),
        );
        listeners
            .build(
                #[cfg(unix)]
                None,
            )
            .await
            .unwrap()
            .pop()
            .unwrap()
    }

    async fn wait_for(what: &str, cond: impl Fn() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn test_connection_limit_holds_until_the_session_ends() {
        let stats = Arc::new(AcceptStats::default());
        let stack = build_one_connection_endpoint(&stats).await;
        let addr = stack.local_addr().unwrap();
        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let endpoint = tokio::spawn(Service::<HoldUntilByte>::run_endpoint(
            Arc::new(HoldUntilByte),
            stack,
            shutdown,
        ));

        let mut first = TcpStream::connect(addr).await.unwrap();
        wait_for("the first session", || {
            stats.pending_handshakes() == 0 && stats.open_connections() == 1
        })
        .await;

        // The session is still running, so the second connection is over the limit.
        let mut second = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0; 1];
        assert!(matches!(second.read(&mut buf).await, Ok(0) | Err(_)));
        assert_eq!(stats.closed_at_connection_limit(), 1);

        // Ending the session frees the slot.
        first.write_all(b"x").await.unwrap();
        wait_for("the first session to end", || stats.open_connections() == 0).await;
        let _third = TcpStream::connect(addr).await.unwrap();
        wait_for("the third session", || stats.open_connections() == 1).await;
        assert_eq!(stats.closed_at_connection_limit(), 1);

        shutdown_tx.send(true).unwrap();
        endpoint.await.unwrap();
    }

    #[tokio::test]
    async fn test_connection_limit_holds_while_the_app_keeps_the_stream() {
        let stats = Arc::new(AcceptStats::default());
        let stack = build_one_connection_endpoint(&stats).await;
        let addr = stack.local_addr().unwrap();
        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let (streams_tx, mut streams) = tokio::sync::mpsc::unbounded_channel();
        let endpoint = tokio::spawn(Service::<HandOff>::run_endpoint(
            Arc::new(HandOff(streams_tx)),
            stack,
            shutdown,
        ));

        let _first = TcpStream::connect(addr).await.unwrap();
        let held = streams.recv().await.unwrap();
        // `process_new` has returned, but the stream is still open, so it still counts.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(stats.open_connections(), 1);
        let mut second = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0; 1];
        assert!(matches!(second.read(&mut buf).await, Ok(0) | Err(_)));
        assert_eq!(stats.closed_at_connection_limit(), 1);

        // Dropping the stream frees the slot.
        drop(held);
        assert_eq!(stats.open_connections(), 0);
        let _third = TcpStream::connect(addr).await.unwrap();
        let _held = streams.recv().await.unwrap();
        assert_eq!(stats.open_connections(), 1);
        assert_eq!(stats.closed_at_connection_limit(), 1);

        shutdown_tx.send(true).unwrap();
        endpoint.await.unwrap();
    }
}
