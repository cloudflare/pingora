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

//! Connecting to servers

pub mod admission;
pub mod http;
pub mod l4;
#[cfg(feature = "any_tls")]
mod tls;

#[cfg(not(feature = "any_tls"))]
use crate::tls::connectors as tls;

use crate::protocols::http::v1::ResponseParserConfig;
use crate::protocols::l4::ext::attach_connect_local_addr;
use crate::protocols::l4::stream::Stream as L4Stream;
use crate::protocols::{GetSocketDigest, Stream};
use crate::server::configuration::ServerConf;
use crate::upstreams::peer::{Peer, ALPN};

use crate::offload::OffloadRuntime;
use admission::{Admission, Took};
pub use admission::{
    AdmissionCallback, AdmissionEvent, ConnectAdmission, DialOutcome, ServedFrom, SharedAdmission,
    TripCause, CONNECT_ADMISSION_OVERFLOW,
};
pub use l4::Connect as L4Connect;
use l4::{connect as l4_connect, BindTo};
use log::{debug, warn};
use parking_lot::RwLock;
use pingora_error::{Error, ErrorType::*, OrErr, Result};
use pingora_pool::{ConnectionMeta, ConnectionPool, IdlePollOutcome};
use std::collections::HashMap;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{ready, Poll};
use std::time::{Duration, Instant};
use tls::TlsConnector;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, Mutex, Notify, TryLockError};
use tokio::time::Instant as TokioInstant;

#[derive(Clone, Debug)]
pub(crate) struct IdleConnection {
    connection: ConnectionMeta,
    idle_since: Instant,
}

impl IdleConnection {
    pub(crate) fn new(connection: ConnectionMeta) -> Self {
        Self {
            connection,
            idle_since: Instant::now(),
        }
    }

    fn elapsed(&self) -> Duration {
        self.idle_since.elapsed()
    }
}

/// Callback invoked when an idle upstream connection leaves the keep-alive pool
/// without being reused.
pub type PoolCallback = Arc<dyn Fn(Duration) + Send + Sync>;

/// The options to configure a [TransportConnector]
#[derive(Clone)]
pub struct ConnectorOptions {
    /// Path to the CA file used to validate server certs.
    ///
    /// If `None`, the CA in the [default](https://www.openssl.org/docs/manmaster/man3/SSL_CTX_set_default_verify_paths.html)
    /// locations will be loaded
    pub ca_file: Option<String>,
    /// The maximum number of unique s2n configs to cache. Creating a new s2n config is an
    /// expensive operation, so we cache and re-use config objects with identical configurations.
    /// Defaults to a cache size of 10. A value of 0 disables the cache.
    ///
    /// WARNING: Disabling the s2n config cache can result in poor performance
    #[cfg(feature = "s2n")]
    pub s2n_config_cache_size: Option<usize>,
    /// The default client cert and key to use for mTLS
    ///
    /// Each individual connection can use their own cert key to override this.
    pub cert_key_file: Option<(String, String)>,
    /// When enabled allows TLS keys to be written to a file specified by the SSLKEYLOG
    /// env variable. This can be used by tools like Wireshark to decrypt traffic
    /// for debugging purposes.
    pub debug_ssl_keylog: bool,
    /// Effective global cap for the keepalive pool. Derived from
    /// `server_conf.upstream_keepalive_pool_size * server_conf.threads`
    /// in [`Self::from_server_conf`] so that operator-facing config keeps
    /// its per-worker meaning even though the pool itself now uses a single
    /// global LRU.
    pub keepalive_pool_size: usize,
    /// Configuration for parsing HTTP/1 response heads.
    ///
    /// By default, at most 256 fields are accepted and obsolete response syntax is rejected.
    /// The field-count limit does not replace Pingora's byte-size limit for the complete
    /// response head.
    pub h1_response_parser_config: ResponseParserConfig,
    /// Optionally offload the connection establishment to dedicated thread pools
    ///
    /// TCP and TLS connection establishment can be CPU intensive. Sometimes such tasks can slow
    /// down the entire service, which causes timeouts which leads to more connections which
    /// snowballs the issue. Use this option to isolate these CPU intensive tasks from impacting
    /// other traffic.
    ///
    /// Syntax: (#pools, #thread in each pool)
    pub offload_threadpool: Option<(usize, usize)>,
    /// Bind to any of the given source IPv6 addresses
    pub bind_to_v4: Vec<SocketAddr>,
    /// Bind to any of the given source IPv4 addresses
    pub bind_to_v6: Vec<SocketAddr>,
    /// Optional callback for observing how long upstream connections stayed idle
    /// before leaving the keep-alive pool without reuse.
    pub keepalive_pool_callback: Option<PoolCallback>,
    /// Optional callback for observing connection admission, for peers that set
    /// [`PeerOptions::connect_admission`](crate::upstreams::peer::PeerOptions::connect_admission).
    pub admission_callback: Option<AdmissionCallback>,
    /// Admission state to share with other connectors, see [`SharedAdmission`]. `None` gives
    /// this connector its own.
    pub shared_admission: Option<SharedAdmission>,
}

impl ConnectorOptions {
    /// Derive the [ConnectorOptions] from a [ServerConf]
    pub fn from_server_conf(server_conf: &ServerConf) -> Self {
        // create SocketAddrs with port 0 for src addr bind

        let bind_to_v4 = server_conf
            .client_bind_to_ipv4
            .iter()
            .map(|v4| {
                let ip = v4.parse().unwrap();
                SocketAddr::new(ip, 0)
            })
            .collect();

        let bind_to_v6 = server_conf
            .client_bind_to_ipv6
            .iter()
            .map(|v6| {
                let ip = v6.parse().unwrap();
                SocketAddr::new(ip, 0)
            })
            .collect();
        ConnectorOptions {
            ca_file: server_conf.ca_file.clone(),
            cert_key_file: None, // TODO: use it
            #[cfg(feature = "s2n")]
            s2n_config_cache_size: server_conf.s2n_config_cache_size,
            debug_ssl_keylog: server_conf.upstream_debug_ssl_keylog,
            keepalive_pool_size: server_conf
                .upstream_keepalive_pool_size
                .saturating_mul(server_conf.threads.max(1)),
            h1_response_parser_config: ResponseParserConfig::default(),
            offload_threadpool: server_conf.upstream_connect_offload_threadpool(),
            bind_to_v4,
            bind_to_v6,
            keepalive_pool_callback: None,
            admission_callback: None,
            shared_admission: None,
        }
    }

    /// Create a new [ConnectorOptions] with the given keepalive pool size
    pub fn new(keepalive_pool_size: usize) -> Self {
        ConnectorOptions {
            ca_file: None,
            #[cfg(feature = "s2n")]
            s2n_config_cache_size: None,
            cert_key_file: None,
            debug_ssl_keylog: false,
            keepalive_pool_size,
            h1_response_parser_config: ResponseParserConfig::default(),
            offload_threadpool: None,
            bind_to_v4: vec![],
            bind_to_v6: vec![],
            keepalive_pool_callback: None,
            admission_callback: None,
            shared_admission: None,
        }
    }
}

#[cfg(test)]
mod response_parser_config_tests {
    use super::*;

    #[test]
    fn connector_options_use_strict_response_parser_defaults() {
        assert_eq!(
            ConnectorOptions::new(1).h1_response_parser_config,
            ResponseParserConfig::default()
        );
    }
}

type PooledStream = Arc<IdleStream>;

struct IdleStream {
    /// Held for one nonblocking read poll, or to move the stream out. The idle watch releases
    /// it before it yields, so a checkout waits for at most the read poll it overlaps.
    stream: Mutex<Option<Stream>>,
    /// When the connection stops being reusable. It stays the same when the connection is passed
    /// on or returned to the pool.
    deadline: Option<TokioInstant>,
}

/// The idle deadline of a pooled stream has passed.
struct Expired;

/// When a connection released now with `idle_timeout` stops being reusable. `None` if never.
fn idle_deadline(idle_timeout: Option<Duration>) -> Option<TokioInstant> {
    idle_timeout.and_then(|timeout| TokioInstant::now().checked_add(timeout))
}

/// Whether an idle `deadline` has passed.
fn idle_expired(deadline: Option<TokioInstant>) -> bool {
    deadline.is_some_and(|deadline| deadline <= TokioInstant::now())
}

impl IdleStream {
    /// The idle timeout that is left, if the stream has one.
    fn remaining(&self) -> Result<Option<Duration>, Expired> {
        let Some(deadline) = self.deadline else {
            return Ok(None);
        };
        deadline
            .checked_duration_since(TokioInstant::now())
            .filter(|left| !left.is_zero())
            .map(Some)
            .ok_or(Expired)
    }

    /// Takes the stream without waiting. `Ok(None)` if it was already taken or its deadline has
    /// passed, which closes it. `Err` while a read poll of the idle watch holds the stream.
    fn try_take_unexpired(&self) -> Result<Option<Stream>, TryLockError> {
        let stream = self.stream.try_lock()?.take();
        Ok(self.unexpired(stream))
    }

    /// Like [`Self::try_take_unexpired`], but waits for a read poll that holds the stream.
    async fn take_unexpired(&self) -> Option<Stream> {
        let stream = self.stream.lock().await.take();
        self.unexpired(stream)
    }

    /// A stream taken out of the slot, unless its deadline has passed: then it is dropped, which
    /// closes it.
    fn unexpired(&self, stream: Option<Stream>) -> Option<Stream> {
        stream.filter(|_| !idle_expired(self.deadline))
    }

    /// Takes the stream for the idle watch, whose lock is only contended once a checkout has
    /// removed the connection from the pool.
    fn take_for_watch(&self) -> Option<Stream> {
        self.stream.try_lock().ok()?.take()
    }
}

/// [TransportConnector] provides APIs to connect to servers via TCP or TLS with connection reuse
pub struct TransportConnector {
    tls_ctx: tls::Connector,
    connection_pool: Arc<ConnectionPool<PooledStream>>,
    offload: Option<Arc<OffloadRuntime>>,
    bind_to_v4: Vec<SocketAddr>,
    bind_to_v6: Vec<SocketAddr>,
    preferred_http_version: Arc<PreferredHttpVersion>,
    /// Wrapped in `Arc` so external consumers (e.g. proxy services) can clone a reference
    /// for periodic metric reporting without needing access to the connector itself.
    unexpected_data_conn_count: Arc<AtomicU64>,
    /// Waiters and dials of peers that set
    /// [`PeerOptions::connect_admission`](crate::upstreams::peer::PeerOptions::connect_admission).
    admission: Arc<Admission>,
}

const DEFAULT_POOL_SIZE: usize = 128;

impl TransportConnector {
    /// Create a new [TransportConnector] with the given [ConnectorOptions]
    pub fn new(mut options: Option<ConnectorOptions>) -> Self {
        let pool_size = options
            .as_ref()
            .map_or(DEFAULT_POOL_SIZE, |c| c.keepalive_pool_size);
        // Take the offloading setting there because this layer has implement offloading,
        // so no need for stacks at lower layer to offload again.
        let offload = options.as_mut().and_then(|o| o.offload_threadpool.take());
        let bind_to_v4 = options
            .as_ref()
            .map_or_else(Vec::new, |o| o.bind_to_v4.clone());
        let bind_to_v6 = options
            .as_ref()
            .map_or_else(Vec::new, |o| o.bind_to_v6.clone());
        let keepalive_pool_callback = options
            .as_ref()
            .and_then(|o| o.keepalive_pool_callback.clone());
        let admission_callback = options.as_ref().and_then(|o| o.admission_callback.clone());
        let shared_admission = options.as_mut().and_then(|o| o.shared_admission.take());
        let tls_ctx = tls::Connector::new(options);
        let connection_pool = Arc::new(ConnectionPool::new(pool_size));
        let offload =
            offload.map(|v| Arc::new(OffloadRuntime::new("upstream connect offload", v.0, v.1)));
        let preferred_http_version = Arc::new(PreferredHttpVersion::new());
        let unexpected_data_conn_count = Arc::new(AtomicU64::new(0));
        let admission = Arc::new(Admission::new(
            shared_admission,
            admission::DialContext {
                tls_ctx: tls_ctx.clone(),
                offload: offload.clone(),
                bind_to_v4: bind_to_v4.clone(),
                bind_to_v6: bind_to_v6.clone(),
                preferred_http_version: preferred_http_version.clone(),
            },
            connection_pool.clone(),
            unexpected_data_conn_count.clone(),
            keepalive_pool_callback,
            admission_callback,
        ));
        TransportConnector {
            tls_ctx,
            connection_pool,
            offload,
            bind_to_v4,
            bind_to_v6,
            preferred_http_version,
            unexpected_data_conn_count,
            admission,
        }
    }

    /// Connect to the given server [Peer]
    ///
    /// No connection is reused, and [connection admission](admission) does not apply.
    pub async fn new_stream<P: Peer + Send + Sync + 'static>(&self, peer: &P) -> Result<Stream> {
        let rt = self
            .offload
            .as_ref()
            .map(|o| o.get_runtime(peer.reuse_hash()));
        let bind_to = l4::bind_to_random(peer, &self.bind_to_v4, &self.bind_to_v6);
        let alpn_override = self.preferred_http_version.get(peer);
        let stream = if let Some(rt) = rt {
            let peer = peer.clone();
            let tls_ctx = self.tls_ctx.clone();
            let offload_start = Instant::now();
            rt.spawn(async move {
                let offload_wait = offload_start.elapsed();
                do_connect(
                    &peer,
                    bind_to,
                    alpn_override,
                    &tls_ctx.ctx,
                    Some(offload_wait),
                )
                .await
            })
            .await
            .or_err(InternalError, "offload runtime failure")??
        } else {
            do_connect(peer, bind_to, alpn_override, &self.tls_ctx.ctx, None).await?
        };

        Ok(stream)
    }

    /// Try to find a reusable connection to the given server [Peer]
    ///
    /// This only waits when it overlaps a read poll of the connection's idle watch, and then
    /// for that poll alone. Dropping it meanwhile passes the connection on, to a request waiting
    /// under [connection admission](admission) or back to the idle pool.
    pub async fn reused_stream<P: Peer + Send + Sync>(&self, peer: &P) -> Option<Stream> {
        match self.connection_pool.get(&peer.reuse_hash()) {
            Some(s) => {
                debug!("find reusable stream, trying to acquire it");
                match self.admission.take_for(s, peer, None).await {
                    Took::Stream(stream) => Some(stream),
                    Took::Unusable | Took::Late => None,
                }
            }
            None => {
                debug!("No reusable connection found for {peer}");
                None
            }
        }
    }

    /// Return the [Stream] to the [TransportConnector] for connection reuse.
    ///
    /// Not all TCP/TLS connections can be reused. It is the caller's responsibility to make sure
    /// that protocol over the [Stream] supports connection reuse and the [Stream] itself is ready
    /// to be reused.
    ///
    /// A zero `idle_timeout` closes the stream on release. For other timeouts, a request waiting
    /// for a connection under the same `key` (see [connection admission](admission)) gets the
    /// [Stream] directly. If nobody waits, the stream goes into the idle pool.
    ///
    /// If a [Stream] is dropped instead of being returned via this function. it will be closed.
    pub fn release_stream(
        &self,
        mut stream: Stream,
        key: u64, // usually peer.reuse_hash()
        idle_timeout: Option<Duration>,
    ) {
        if idle_timeout == Some(Duration::ZERO) {
            return;
        }
        if !test_reusable_stream(&mut stream, &self.unexpected_data_conn_count) {
            return;
        }
        // The caller's runtime watches the connection while it is idle.
        let runtime = pingora_runtime::current_handle();
        let deadline = idle_deadline(idle_timeout);
        self.admission.release(&runtime, key, stream, deadline);
    }

    /// Get a stream to the given server [Peer]
    ///
    /// This function will try to find a reusable [Stream] first. If there is none, a new connection
    /// will be made to the server, unless the peer sets
    /// [`PeerOptions::connect_admission`](crate::upstreams::peer::PeerOptions::connect_admission):
    /// then the request waits for a released or newly dialed connection, see [admission].
    ///
    /// The returned boolean will indicate whether the stream is reused.
    pub async fn get_stream<P: Peer + Send + Sync + 'static>(
        &self,
        peer: &P,
    ) -> Result<(Stream, bool)> {
        let reused_stream = self.reused_stream(peer).await;
        if let Some(s) = reused_stream {
            return Ok((s, true));
        }
        match peer
            .get_peer_options()
            .and_then(|o| o.connect_admission.as_ref())
        {
            None => {
                let s = self.new_stream(peer).await?;
                Ok((s, false))
            }
            Some(adm) => self.admission.wait(peer, adm).await,
        }
    }

    /// Tell the connector to always send h1 for ALPN for the given peer in the future.
    ///
    /// The preference applies to every peer with the same [`Peer::reuse_hash`]. An
    /// [`HttpPeer`](crate::upstreams::peer::HttpPeer) whose ALPN allows a different minimum HTTP
    /// version has a different reuse hash, so it keeps its own preference: preferring h1 for a
    /// peer that allows HTTP/1.1 leaves an HTTP/2-only peer on HTTP/2.
    pub fn prefer_h1(&self, peer: &impl Peer) {
        self.preferred_http_version.add(peer, 1);
    }

    /// Return the number of times a pooled connection was found to contain unexpected data
    /// from the server.
    pub fn unexpected_data_connection_count(&self) -> u64 {
        self.unexpected_data_conn_count.load(Ordering::Relaxed)
    }

    /// Return a shared reference to the unexpected data connection counter.
    ///
    /// This allows external consumers (e.g. proxy services) to clone the `Arc` and
    /// periodically read the counter for metric reporting without needing ongoing
    /// access to the connector.
    pub fn unexpected_data_connection_counter(&self) -> Arc<AtomicU64> {
        self.unexpected_data_conn_count.clone()
    }
}

// Perform the actual L4 and tls connection steps while respecting the peer's
// connection timeout if there is one
async fn do_connect<P: Peer + Send + Sync>(
    peer: &P,
    bind_to: Option<BindTo>,
    alpn_override: Option<ALPN>,
    tls_ctx: &TlsConnector,
    offload_wait_duration: Option<Duration>,
) -> Result<Stream> {
    // Create the future that does the connections, but don't evaluate it until
    // we decide if we need a timeout or not
    let connect_future =
        do_connect_inner(peer, bind_to, alpn_override, tls_ctx, offload_wait_duration);

    match peer.total_connection_timeout() {
        Some(t) => match pingora_timeout::timeout(t, connect_future).await {
            Ok(res) => res,
            Err(_) => Error::e_explain(
                ConnectTimedout,
                format!("connecting to server {peer}, total-connection timeout {t:?}"),
            ),
        },
        None => connect_future.await,
    }
}

// Perform the actual L4 and tls connection steps with no timeout
async fn do_connect_inner<P: Peer + Send + Sync>(
    peer: &P,
    bind_to: Option<BindTo>,
    alpn_override: Option<ALPN>,
    tls_ctx: &TlsConnector,
    offload_wait_duration: Option<Duration>,
) -> Result<Stream> {
    // The same steps as `connect_l4` and `connect_tls`, inline: calling them would make every
    // connect future larger.
    let l4_connect_start = Instant::now();
    let mut stream = l4_connect(peer, bind_to).await?;
    stream.set_establishment_timing(l4_connect_start.elapsed(), offload_wait_duration);
    if peer.tls() {
        // Capture the local address before the handshake consumes the stream, so a TLS failure
        // can still report the address we connected from.
        // Arc clone plus a copy of the small SocketAddr, negligible next to the handshake.
        let local_addr = stream
            .get_socket_digest()
            .and_then(|digest| digest.local_addr().and_then(|addr| addr.as_inet()).copied());
        let tls_stream = tls::connect(stream, peer, alpn_override, tls_ctx)
            .await
            .map_err(|e| attach_connect_local_addr(e, local_addr))?;
        Ok(Box::new(tls_stream))
    } else {
        Ok(Box::new(stream))
    }
}

/// Dial for [connection admission](admission): `connection_timeout`, or `handshake_timeout`
/// without it, bounds the TCP connect or custom L4 connect, `handshake_timeout` bounds the TLS
/// handshake, and `total_connection_timeout` does not apply.
async fn admission_dial<P: Peer + Send + Sync>(
    peer: &P,
    bind_to: Option<BindTo>,
    alpn_override: Option<ALPN>,
    tls_ctx: &TlsConnector,
    offload_wait_duration: Option<Duration>,
    handshake_timeout: Duration,
) -> Result<Stream> {
    // `connection_timeout` bounds only a plain TCP connect, so cap the others, and a TCP connect
    // without it, so that a dial cannot hold its admission slot indefinitely.
    let custom_l4 = peer
        .get_peer_options()
        .is_some_and(|o| o.custom_l4.is_some());
    let l4 = connect_l4(peer, bind_to, offload_wait_duration);
    let stream = match peer.connection_timeout() {
        Some(_) if !custom_l4 => l4.await?,
        timeout => {
            let cap = timeout.unwrap_or(handshake_timeout);
            match pingora_timeout::timeout(cap, l4).await {
                Ok(res) => res?,
                Err(_) => {
                    return Error::e_explain(
                        ConnectTimedout,
                        format!("connecting to server {peer}, admission dial timeout {cap:?}"),
                    )
                }
            }
        }
    };
    if !peer.tls() {
        return Ok(Box::new(stream));
    }
    // tls::connect bounds the handshake by `connection_timeout()`, so a copy of the peer carries
    // the handshake timeout there. Peers without mutable options get it applied on top instead,
    // and then the shorter of the two applies.
    let mut tls_peer = peer.clone();
    let carried = match tls_peer.get_mut_peer_options() {
        Some(options) => {
            options.connection_timeout = Some(handshake_timeout);
            true
        }
        None => false,
    };
    if carried {
        return connect_tls(stream, &tls_peer, alpn_override, tls_ctx).await;
    }
    match pingora_timeout::timeout(
        handshake_timeout,
        connect_tls(stream, peer, alpn_override, tls_ctx),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Error::e_explain(
            ConnectTimedout,
            format!("TLS handshake with server {peer}, handshake timeout {handshake_timeout:?}"),
        ),
    }
}

async fn connect_l4<P: Peer + Send + Sync>(
    peer: &P,
    bind_to: Option<BindTo>,
    offload_wait_duration: Option<Duration>,
) -> Result<L4Stream> {
    let l4_connect_start = Instant::now();
    let mut stream = l4_connect(peer, bind_to).await?;
    stream.set_establishment_timing(l4_connect_start.elapsed(), offload_wait_duration);
    Ok(stream)
}

async fn connect_tls<P: Peer + Send + Sync>(
    stream: L4Stream,
    peer: &P,
    alpn_override: Option<ALPN>,
    tls_ctx: &TlsConnector,
) -> Result<Stream> {
    // Capture the local address before the handshake consumes the stream, so a TLS failure
    // can still report the address we connected from.
    // Arc clone plus a copy of the small SocketAddr, negligible next to the handshake.
    let local_addr = stream
        .get_socket_digest()
        .and_then(|digest| digest.local_addr().and_then(|addr| addr.as_inet()).copied());
    let tls_stream = tls::connect(stream, peer, alpn_override, tls_ctx)
        .await
        .map_err(|e| attach_connect_local_addr(e, local_addr))?;
    Ok(Box::new(tls_stream))
}

/// Put a reusable `stream` into the idle `pool` and watch it on `runtime` until it is reused,
/// evicted, closed or its idle `deadline` passes.
fn pool_stream(
    pool: &Arc<ConnectionPool<PooledStream>>,
    runtime: &Handle,
    stream: Stream,
    key: u64,
    deadline: Option<TokioInstant>,
    keepalive_pool_callback: &Option<PoolCallback>,
) {
    pool_put(pool, stream, key, deadline).spawn(runtime, keepalive_pool_callback);
}

/// A connection just put into the idle pool, to watch until it is reused, evicted, closed or idle
/// for too long.
struct IdleWatch {
    pool: Arc<ConnectionPool<PooledStream>>,
    pooled: PooledStream,
    idle_meta: IdleConnection,
    notify_close: Arc<Notify>,
    watch_use: oneshot::Receiver<bool>,
}

/// Put a reusable `stream` into the idle `pool`. Spawn the returned watch right away.
fn pool_put(
    pool: &Arc<ConnectionPool<PooledStream>>,
    stream: Stream,
    key: u64,
    deadline: Option<TokioInstant>,
) -> IdleWatch {
    let id = stream.id();
    let meta = ConnectionMeta::new(key, id);
    debug!("Try to keepalive client session");
    let pooled = Arc::new(IdleStream {
        stream: Mutex::new(Some(stream)),
        deadline,
    });
    // Keep the watcher's reference so an eviction can unlink the entry while
    // holding an admission shard lock without also dropping the last reference.
    let (notify_close, watch_use) = pool.put(&meta, pooled.clone());
    IdleWatch {
        pool: pool.clone(),
        pooled,
        idle_meta: IdleConnection::new(meta),
        notify_close,
        watch_use,
    }
}

impl IdleWatch {
    /// Watches the connection on `runtime`.
    fn spawn(self, runtime: &Handle, keepalive_pool_callback: &Option<PoolCallback>) {
        let keepalive_pool_callback = keepalive_pool_callback.clone();
        runtime.spawn(async move { self.run(&keepalive_pool_callback).await });
    }

    async fn run(self, keepalive_pool_callback: &Option<PoolCallback>) {
        let IdleWatch {
            pool,
            pooled,
            idle_meta,
            notify_close,
            watch_use,
        } = self;
        if pool
            .idle_poll_with(
                &idle_meta.connection,
                notify_close,
                watch_use,
                observe_idle(&pooled),
            )
            .await
        {
            if let Some(callback) = keepalive_pool_callback {
                callback(idle_meta.elapsed());
            }
        }
    }
}

/// Read from the idle stream without holding its lock between polls.
async fn observe_idle(pooled: &IdleStream) -> IdlePollOutcome<Stream> {
    let read = poll_fn(|cx| {
        // This lock is only contended once checkout has removed the entry.
        let Ok(mut slot) = pooled.stream.try_lock() else {
            return Poll::Ready(IdlePollOutcome::Unavailable);
        };
        let Some(stream) = slot.as_mut() else {
            return Poll::Ready(IdlePollOutcome::Unavailable);
        };
        let mut byte = [0];
        let mut buf = ReadBuf::new(&mut byte);
        let result = ready!(Pin::new(stream).poll_read(cx, &mut buf));
        // Hold on to the stream until the pool removes its FD. Take it while
        // locked so a concurrent checkout cannot reuse a stream we just read.
        Poll::Ready(match slot.take() {
            Some(stream) => IdlePollOutcome::Read(stream, result.map(|()| buf.filled().len())),
            None => IdlePollOutcome::Unavailable,
        })
    });

    match pooled.remaining() {
        Ok(None) => return read.await,
        Ok(Some(remaining)) => {
            if let Ok(outcome) = pingora_timeout::timeout(remaining, read).await {
                return outcome;
            }
        }
        // Remove an expired stream without a read poll or a timer.
        Err(Expired) => {}
    }
    match pooled.take_for_watch() {
        Some(stream) => IdlePollOutcome::TimedOut(stream),
        None => IdlePollOutcome::Unavailable,
    }
}

/// A stream taken out of the idle pool, if it is still usable for `peer`.
fn usable_for<P: Peer + Send + Sync>(
    mut stream: Stream,
    peer: &P,
    unexpected_data_conn_count: &AtomicU64,
) -> Option<Stream> {
    (stream_matches_peer(&stream, peer)
        && test_reusable_stream(&mut stream, unexpected_data_conn_count))
    .then_some(stream)
}

/// Whether `stream` is connected to the address of `peer`.
fn stream_matches_peer<P: Peer>(stream: &Stream, peer: &P) -> bool {
    #[cfg(unix)]
    {
        peer.matches_fd(stream.id())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawSocket, RawSocket};
        struct WrappedRawSocket(RawSocket);
        impl AsRawSocket for WrappedRawSocket {
            fn as_raw_socket(&self) -> RawSocket {
                self.0
            }
        }
        peer.matches_sock(WrappedRawSocket(stream.id() as RawSocket))
    }
}

struct PreferredHttpVersion {
    // TODO: shard to avoid the global lock
    versions: RwLock<HashMap<u64, u8>>, // <hash of peer, version>
}

// TODO: limit the size of this

impl PreferredHttpVersion {
    pub fn new() -> Self {
        PreferredHttpVersion {
            versions: RwLock::default(),
        }
    }

    pub fn add(&self, peer: &impl Peer, version: u8) {
        let key = peer.reuse_hash();
        let mut v = self.versions.write();
        v.insert(key, version);
    }

    pub fn get(&self, peer: &impl Peer) -> Option<ALPN> {
        let key = peer.reuse_hash();
        let v = self.versions.read();
        v.get(&key)
            .copied()
            .map(|v| if v == 1 { ALPN::H1 } else { ALPN::H2H1 })
    }
}

use futures::future::FutureExt;
use tokio::io::AsyncReadExt;

/// Test whether a stream is already closed or not reusable (server sent unexpected data)
fn test_reusable_stream(stream: &mut Stream, unexpected_data_conn_count: &AtomicU64) -> bool {
    let mut buf = [0; 1];
    // tokio::task::unconstrained because now_or_never may yield None when the future is ready
    let result = tokio::task::unconstrained(stream.read(&mut buf[..])).now_or_never();
    if let Some(data_result) = result {
        match data_result {
            Ok(n) => {
                if n == 0 {
                    debug!("Idle connection is closed");
                } else {
                    warn!("Unexpected data read in idle connection");
                    unexpected_data_conn_count.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(e) => {
                debug!("Idle connection is broken: {e:?}");
            }
        }
        false
    } else {
        true
    }
}

/// Test utilities for creating TCP mock acceptors.
#[cfg(test)]
pub(crate) mod test_mock_tcp_server {
    #[cfg(feature = "rustls")]
    use pingora_rustls::{load_certs_and_key_files, TlsAcceptor};
    use tokio::task::JoinSet;

    #[cfg(feature = "rustls")]
    use std::sync::Arc;

    #[cfg(feature = "rustls")]
    pub async fn spawn_mock_tls_tcp_server(
        response: &'static [u8],
        alpn_protocols: Vec<Vec<u8>>,
    ) -> Result<
        (
            std::net::SocketAddr,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
            tokio::task::JoinHandle<()>,
        ),
        Box<dyn std::error::Error>,
    > {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let local_addr = listener.local_addr()?;

        let cert_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pingora-core/src/connectors/test-certs/server.crt"
        );
        let key_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pingora-core/src/connectors/test-certs/server.key"
        );

        let (certs, key) = load_certs_and_key_files(cert_path, key_path)?.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Certs or key missing")
        })?;

        let provider = rustls::crypto::ring::default_provider();

        let mut server_config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("Safe default protocol failed")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("Single cert failed");

        server_config.alpn_protocols = alpn_protocols;

        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let server_handle = tokio::spawn(async move {
            let mut handlers = JoinSet::<()>::new();
            let _ = ready_tx.send(());

            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,

                    result = listener.accept() => {
                        let Ok((stream, _)) = result else {
                            break;
                        };

                        let acceptor = acceptor.clone();

                        handlers.spawn(async move {
                            let mut stream = match acceptor.accept(stream).await {
                                Ok(stream) => stream,
                                Err(e) => {
                                    eprintln!("TLS Handshake failed: {}", e);
                                    return;
                                }
                            };

                            if let Err(e) = read_request_headers(&mut stream).await {
                                eprintln!("Request reading failed: {}", e);
                                return;
                            }

                            if let Err(e) = stream.write_all(response).await {
                                eprintln!("Writing response error: {}", e);
                                return;
                            }

                            let mut buf = [0u8; 1024];
                            while stream.read(&mut buf).await.unwrap_or(0) > 0 {}
                        });
                    }

                    Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
                }
            }

            handlers.shutdown().await;
        });

        Ok((local_addr, ready_rx, shutdown_tx, server_handle))
    }

    pub async fn spawn_mock_tcp_server(
        response: &'static [u8],
    ) -> Result<
        (
            std::net::SocketAddr,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
            tokio::task::JoinHandle<()>,
        ),
        Box<dyn std::error::Error>,
    > {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::oneshot,
        };

        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let local_addr = listener.local_addr()?;

        let server_handle = tokio::spawn(async move {
            let mut handlers = JoinSet::new();
            let _ = ready_tx.send(());

            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,

                    result = listener.accept() => {
                        let Ok((mut stream, _)) = result else {
                            break;
                        };

                        handlers.spawn(async move {
                            if read_request_headers(&mut stream).await.is_err() {
                                return;
                            }

                            if stream.write_all(response).await.is_err() {
                                return;
                            }

                            let mut buf = [0u8; 1024];
                            while stream.read(&mut buf).await.unwrap_or(0) > 0 {}
                        });
                    }

                    Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
                }
            }

            handlers.shutdown().await;
        });

        Ok((local_addr, ready_rx, shutdown_tx, server_handle))
    }

    pub async fn read_request_headers<S>(stream: &mut S) -> std::io::Result<()>
    where
        S: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;

        let mut matched = 0;
        let mut buf = [0u8; 1024];

        loop {
            let n = stream.read(&mut buf).await?;

            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }

            for &byte in &buf[..n] {
                matched = match (matched, byte) {
                    (0, b'\r') => 1,
                    (1, b'\n') => 2,
                    (2, b'\r') => 3,
                    (3, b'\n') => return Ok(()),
                    (_, b'\r') => 1,
                    _ => 0,
                };
            }
        }
    }
}

/// Test utilities for creating mock acceptors.
#[cfg(all(test, unix))]
pub(crate) mod test_utils {
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    /// Generates a unique socket path for testing to avoid conflicts when running in parallel
    pub fn unique_uds_path(test_name: &str) -> String {
        format!(
            "/tmp/test_{test_name}_{:?}_{}.sock",
            std::thread::current().id(),
            std::process::id()
        )
    }

    /// A mock UDS server that accepts one connection, sends data, and waits for shutdown signal
    ///
    /// Returns: (ready_rx, shutdown_tx, server_handle)
    /// - ready_rx: Wait on this to know when server is ready to accept connections
    /// - shutdown_tx: Send on this to tell server to shut down
    /// - server_handle: Join handle for the server task
    pub fn spawn_mock_uds_server(
        socket_path: String,
        response: &'static [u8],
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let server_handle = tokio::spawn(async move {
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path).unwrap();
            // Signal that the server is ready to accept connections
            let _ = ready_tx.send(());

            if let Ok((mut stream, _addr)) = listener.accept().await {
                let _ = stream.write_all(response).await;
                // Keep the connection open until the test tells us to shutdown
                let _ = shutdown_rx.await;
            }
            let _ = std::fs::remove_file(&socket_path);
        });

        (ready_rx, shutdown_tx, server_handle)
    }

    /// A mock UDS server that immediately closes connections (for testing error handling)
    ///
    /// Returns: (ready_rx, shutdown_tx, server_handle)
    pub fn spawn_mock_uds_server_close_immediate(
        socket_path: String,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let server_handle = tokio::spawn(async move {
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path).unwrap();
            // Signal that the server is ready to accept connections
            let _ = ready_tx.send(());

            if let Ok((mut stream, _addr)) = listener.accept().await {
                let _ = stream.shutdown().await;
                // Wait for shutdown signal before cleaning up
                let _ = shutdown_rx.await;
            }
            let _ = std::fs::remove_file(&socket_path);
        });

        (ready_rx, shutdown_tx, server_handle)
    }
}

#[cfg(test)]
#[cfg(feature = "any_tls")]
mod tests {
    use std::future;
    use std::time::Duration;

    use pingora_error::ErrorType;
    use tls::Connector;

    use super::*;
    use crate::connectors::test_mock_tcp_server::{
        spawn_mock_tcp_server, spawn_mock_tls_tcp_server,
    };
    use crate::protocols::l4::socket;
    use crate::upstreams::peer::BasicPeer;

    #[tokio::test]
    async fn test_connect() {
        use crate::connectors::test_mock_tcp_server::spawn_mock_tcp_server;
        let (addr, ready_rx, shutdown_tx, server_handle) =
            spawn_mock_tcp_server(b"").await.unwrap();
        ready_rx.await.unwrap();
        let connector = TransportConnector::new(None);
        let peer = BasicPeer::new(&addr.to_string());
        // make a new connection to the local mock server
        let stream = connector.new_stream(&peer).await.unwrap();
        let timing = stream.get_timing_digest();
        assert_eq!(timing.len(), 1);
        let l4_timing = timing[0].as_ref().unwrap();
        assert!(l4_timing.establishment_duration.is_some());
        assert!(l4_timing.offload_wait_duration.is_none());
        connector.release_stream(stream, peer.reuse_hash(), None);

        let (_, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);

        shutdown_tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_connect_with_offload_timing() {
        let (addr, ready_rx, shutdown_tx, server_handle) =
            spawn_mock_tcp_server(b"").await.unwrap();
        ready_rx.await.unwrap();

        let mut conf = ConnectorOptions::new(1);
        conf.offload_threadpool = Some((1, 1));
        let connector = TransportConnector::new(Some(conf));
        let addr_str = addr.to_string();
        let peer = BasicPeer::new(&addr_str);

        let stream = connector.new_stream(&peer).await.unwrap();
        let timing = stream.get_timing_digest();
        let l4_timing = timing[0].as_ref().unwrap();
        assert!(l4_timing.establishment_duration.is_some());
        assert!(l4_timing.offload_wait_duration.is_some());

        shutdown_tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[cfg(feature = "rustls")]
    #[tokio::test]
    async fn test_connect_tls() {
        let alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let (addr, ready_rx, shutdown_tx, server_handle) =
            spawn_mock_tls_tcp_server(b"", alpn_protocols)
                .await
                .unwrap();
        ready_rx.await.unwrap();

        let ca_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pingora-core/src/connectors/test-certs/ca.crt"
        );
        let mut options = ConnectorOptions::new(1);
        options.ca_file = Some(ca_path.to_string().to_owned());
        let connector = TransportConnector::new(Some(options));

        let addr_str = addr.to_string();
        let mut peer = BasicPeer::new(&addr_str);
        // BasicPeer will use tls when SNI is set
        peer.sni = "one.one.one.one".to_string();
        let stream = connector.new_stream(&peer).await.unwrap();
        let timing = stream.get_timing_digest();
        assert_eq!(timing.len(), 2);
        let l4_timing = timing[0].as_ref().unwrap();
        assert!(l4_timing.establishment_duration.is_some());
        assert!(l4_timing.offload_wait_duration.is_none());
        let tls_timing = timing[1].as_ref().unwrap();
        assert!(tls_timing.establishment_duration.is_some());
        assert!(tls_timing.offload_wait_duration.is_none());
        connector.release_stream(stream, peer.reuse_hash(), None);

        let (_, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);
        shutdown_tx.send(()).unwrap();
        server_handle.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn test_connect_uds() {
        let socket_path = test_utils::unique_uds_path("transport_connector");
        let (ready_rx, shutdown_tx, server_handle) =
            test_utils::spawn_mock_uds_server(socket_path.clone(), b"it works!");

        // Wait for the server to be ready before connecting
        ready_rx.await.unwrap();

        // create a new service at /tmp
        let connector = TransportConnector::new(None);
        let peer = BasicPeer::new_uds(&socket_path).unwrap();
        // make a new connection to mock uds
        let mut stream = connector.new_stream(&peer).await.unwrap();
        let mut buf = [0; 9];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"it works!");

        // Test connection reuse by releasing and getting the stream back
        connector.release_stream(stream, peer.reuse_hash(), None);
        let (stream, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused);

        // Clean up: drop the stream, tell server to shutdown, and wait for it
        drop(stream);
        let _ = shutdown_tx.send(());
        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_reuse_stream_without_repolling_idle_watch() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let (mut upstream, _) = listener.accept().await.unwrap();
        let id = stream.id();

        let watch = pool_put(&connector.connection_pool, stream, peer.reuse_hash(), None);
        let mut watch = std::pin::pin!(watch.run(&None));
        // Poll once to arm the read. Keep the watcher parked during checkout and the write.
        assert!(futures::poll!(watch.as_mut()).is_pending());

        let (mut stream, reused) = connector
            .get_stream(&peer)
            .now_or_never()
            .expect("checkout waited for the idle watcher")
            .unwrap();
        assert!(reused);
        assert_eq!(stream.id(), id);

        const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        stream.write_all(REQUEST).await.unwrap();
        stream.flush().await.unwrap();
        let mut received = [0; REQUEST.len()];
        upstream.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, REQUEST);
        assert!(watch.now_or_never().is_some());
    }

    #[tokio::test]
    async fn test_reuse_stream_without_yielding_on_exhausted_budget() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let id = stream.id();
        let _watch = pool_put(&connector.connection_pool, stream, peer.reuse_hash(), None);

        // With the task's cooperative budget used up, awaiting a tokio lock yields even when
        // the lock is free.
        while tokio::task::coop::has_budget_remaining() {
            tokio::task::consume_budget().await;
        }
        let reused = connector
            .reused_stream(&peer)
            .now_or_never()
            .expect("uncontended checkout yielded");
        assert_eq!(reused.unwrap().id(), id);
    }

    #[tokio::test]
    async fn test_reuse_stream_while_idle_read_holds_lock() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let id = stream.id();
        let watch = pool_put(&connector.connection_pool, stream, peer.reuse_hash(), None);

        let read_poll = watch.pooled.stream.try_lock().unwrap();
        let mut checkout = std::pin::pin!(connector.reused_stream(&peer));
        // The checkout waits as a task, which leaves its thread free for other work.
        assert!(futures::poll!(checkout.as_mut()).is_pending());
        drop(read_poll);
        let reused = checkout.await;
        assert_eq!(reused.expect("checkout lost the healthy socket").id(), id);
        assert_eq!(
            Arc::strong_count(&watch.pooled),
            1,
            "checkout passed on a connection it had taken"
        );
    }

    #[tokio::test]
    async fn test_checkout_misses_stream_removed_by_idle_read() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let watch = pool_put(&connector.connection_pool, stream, peer.reuse_hash(), None);

        let mut read_poll = watch.pooled.stream.try_lock().unwrap();
        let mut checkout = std::pin::pin!(connector.reused_stream(&peer));
        assert!(futures::poll!(checkout.as_mut()).is_pending());
        // The read poll finds the connection closed and removes it.
        let closed = read_poll.take();
        drop(read_poll);
        assert!(checkout.await.is_none());
        drop(closed);
    }

    #[tokio::test]
    async fn test_checkout_dropped_during_idle_read_returns_stream_to_pool() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let id = stream.id();
        let watch = pool_put(&connector.connection_pool, stream, peer.reuse_hash(), None);

        let read_poll = watch.pooled.stream.try_lock().unwrap();
        {
            let mut checkout = std::pin::pin!(connector.reused_stream(&peer));
            assert!(futures::poll!(checkout.as_mut()).is_pending());
        }
        drop(read_poll);
        let reused = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(stream) = connector.reused_stream(&peer).await {
                    break stream;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the dropped checkout lost the healthy socket");
        assert_eq!(reused.id(), id);
    }

    #[tokio::test]
    async fn test_zero_idle_release_preserves_reuse_of_live_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let key = peer.reuse_hash();
        let zero_idle = connector.new_stream(&peer).await.unwrap();
        let live = connector.new_stream(&peer).await.unwrap();
        let live_id = live.id();

        connector.release_stream(zero_idle, key, Some(Duration::ZERO));
        connector.release_stream(live, key, Some(Duration::from_secs(60)));
        let (stream, reused) = connector.get_stream(&peer).await.unwrap();
        assert!(reused, "checkout dialed past a live pooled socket");
        assert_eq!(stream.id(), live_id);
    }

    #[tokio::test]
    async fn test_zero_idle_release_does_not_probe_or_require_runtime() {
        use tokio::io::AsyncWriteExt;

        let (mut server, client) = tokio::io::duplex(64);
        server.write_all(b"unexpected").await.unwrap();
        tokio::task::yield_now().await;

        let connector = Arc::new(TransportConnector::new(None));
        let stream: Stream = Box::new(client);
        let connector_for_thread = connector.clone();
        std::thread::spawn(move || {
            connector_for_thread.release_stream(stream, 42, Some(Duration::ZERO));
        })
        .join()
        .expect("zero-idle release_stream should not panic outside a tokio runtime");
        assert_eq!(
            connector.unexpected_data_connection_count(),
            0,
            "zero-idle release_stream should not probe or count unexpected data"
        );
    }

    #[tokio::test]
    async fn test_idle_watch_removes_expired_stream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let key = peer.reuse_hash();
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let (_upstream, _) = listener.accept().await.unwrap();
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            key,
            idle_deadline(Some(Duration::ZERO)),
        );

        tokio::time::timeout(Duration::from_secs(5), watch.run(&None))
            .await
            .unwrap();
        assert!(connector.connection_pool.get(&key).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_idle_watch_removes_already_expired_stream_without_waiting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let key = peer.reuse_hash();
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let (_upstream, _) = listener.accept().await.unwrap();
        let idle_timeout = Duration::from_secs(1);
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            key,
            idle_deadline(Some(idle_timeout)),
        );

        tokio::time::advance(idle_timeout).await;
        assert!(
            watch.run(&None).now_or_never().is_some(),
            "idle watch waited on a timer for an already-expired stream"
        );
        assert!(connector.connection_pool.get(&key).is_none());
    }

    #[tokio::test]
    async fn test_idle_watch_removes_stream_when_idle_timer_fires() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let key = peer.reuse_hash();
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let (mut upstream, _) = listener.accept().await.unwrap();
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            key,
            idle_deadline(Some(Duration::from_millis(200))),
        );
        let mut watch = std::pin::pin!(watch.run(&None));
        // The deadline is still ahead, so the watch arms its timer instead of expiring at once.
        assert!(futures::poll!(watch.as_mut()).is_pending());

        tokio::time::timeout(Duration::from_secs(5), watch)
            .await
            .unwrap();
        assert!(connector.connection_pool.get(&key).is_none());
        let read = tokio::time::timeout(Duration::from_secs(5), upstream.read_u8())
            .await
            .expect("the idle timer left the socket open");
        assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn test_idle_watch_retains_socket_on_pool_eviction() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let key = peer.reuse_hash();
        let pool = Arc::new(ConnectionPool::new(1));
        let connector = TransportConnector::new(None);
        let first = connector.new_stream(&peer).await.unwrap();
        let first_watch = pool_put(&pool, first, key, None);
        let evicted = Arc::downgrade(&first_watch.pooled);

        let second = connector.new_stream(&peer).await.unwrap();
        let second_id = second.id();
        let second_watch = pool_put(&pool, second, key, None);
        let pooled = evicted
            .upgrade()
            .expect("eviction dropped the socket on insert");
        assert!(pooled.stream.try_lock().unwrap().is_some());
        drop(pooled);

        first_watch.run(&None).await;
        assert!(evicted.upgrade().is_none());
        let stream = pool
            .get(&key)
            .unwrap()
            .try_take_unexpired()
            .unwrap()
            .unwrap();
        assert_eq!(stream.id(), second_id);
        second_watch.run(&None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_idle_checkout_rejects_expired_stream_with_parked_watch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let (_upstream, _) = listener.accept().await.unwrap();

        let idle_timeout = Duration::from_secs(1);
        let watch = pool_put(
            &connector.connection_pool,
            stream,
            peer.reuse_hash(),
            idle_deadline(Some(idle_timeout)),
        );
        tokio::time::advance(idle_timeout).await;
        let reused = connector.reused_stream(&peer).now_or_never();
        assert!(matches!(reused, Some(None)));
        assert!(watch.run(&None).now_or_never().is_some());
    }

    #[tokio::test]
    async fn test_idle_watch_removes_stream_with_unexpected_data() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = BasicPeer::new(&listener.local_addr().unwrap().to_string());
        let key = peer.reuse_hash();
        let connector = TransportConnector::new(None);
        let stream = connector.new_stream(&peer).await.unwrap();
        let (mut upstream, _) = listener.accept().await.unwrap();
        let watch = pool_put(&connector.connection_pool, stream, key, None);
        let mut watch = std::pin::pin!(watch.run(&None));
        assert!(futures::poll!(watch.as_mut()).is_pending());

        upstream.write_all(b"x").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), watch)
            .await
            .unwrap();
        assert!(connector.connection_pool.get(&key).is_none());
    }

    // 192.0.2.1 is TEST-NET-1 (RFC 5737) — SYN packets are silently
    // dropped on Linux, producing ConnectTimedout. On macOS the kernel
    // may instead return ENETUNREACH (ConnectNoRoute).
    const BLACKHOLE: &str = "192.0.2.1:79";

    async fn do_test_conn_timeout(conf: Option<ConnectorOptions>) {
        let connector = TransportConnector::new(conf);
        let mut peer = BasicPeer::new(BLACKHOLE);
        peer.options.connection_timeout = Some(Duration::from_millis(1));
        let Err(e) = connector.new_stream(&peer).await else {
            panic!("should throw an error");
        };
        assert!(
            e.etype() == &ConnectTimedout || e.etype() == &ConnectNoRoute,
            "unexpected error type: {:?}",
            e.etype()
        );
    }

    #[tokio::test]
    async fn test_conn_timeout() {
        do_test_conn_timeout(None).await;
    }

    #[tokio::test]
    async fn test_conn_timeout_with_offload() {
        let mut conf = ConnectorOptions::new(8);
        conf.offload_threadpool = Some((2, 2));
        do_test_conn_timeout(Some(conf)).await;
    }

    #[tokio::test]
    async fn test_connector_bind_to() {
        // connect to remote while bind to localhost will fail
        let peer = BasicPeer::new("240.0.0.1:80");
        let mut conf = ConnectorOptions::new(1);
        conf.bind_to_v4.push("127.0.0.1:0".parse().unwrap());
        let connector = TransportConnector::new(Some(conf));

        let stream = connector.new_stream(&peer).await;
        let error = stream.unwrap_err();
        // The exact error varies by platform: Linux may return ConnectError,
        // some systems time out (ConnectTimedout), and macOS/others may
        // return ConnectNoRoute (ENETUNREACH) for unreachable addresses.
        assert!(
            error.etype() == &ConnectError
                || error.etype() == &ConnectTimedout
                || error.etype() == &ConnectNoRoute,
            "unexpected error type: {:?}",
            error.etype()
        )
    }

    /// Helper function for testing error handling in the `do_connect` function.
    /// This assumes that the connection will fail on the peer and returns
    /// the decomposed error type and message.
    async fn get_do_connect_failure_with_peer(peer: &BasicPeer) -> (ErrorType, String) {
        let tls_connector = Connector::new(None);
        let stream = do_connect(peer, None, None, &tls_connector.ctx, None).await;
        match stream {
            Ok(_) => panic!("should throw an error"),
            Err(e) => (
                e.etype().clone(),
                e.context
                    .as_ref()
                    .map(|ctx| ctx.as_str().to_owned())
                    .unwrap_or_default(),
            ),
        }
    }

    #[derive(Debug)]
    struct HangingL4;

    #[async_trait::async_trait]
    impl L4Connect for HangingL4 {
        async fn connect(
            &self,
            _addr: &socket::SocketAddr,
        ) -> Result<crate::protocols::l4::stream::Stream> {
            future::pending().await
        }
    }
    #[tokio::test]
    async fn test_do_connect_with_total_timeout() {
        let mut peer = BasicPeer::new(BLACKHOLE);
        peer.options.custom_l4 = Some(Arc::new(HangingL4));
        peer.options.total_connection_timeout = Some(Duration::from_millis(1));
        let (etype, context) = get_do_connect_failure_with_peer(&peer).await;
        assert!(etype == ConnectTimedout, "unexpected error type: {etype:?}");
        assert!(context.contains("total-connection timeout"));
    }

    #[tokio::test]
    async fn test_tls_connect_timeout_supersedes_total() {
        let mut peer = BasicPeer::new(BLACKHOLE);
        peer.options.total_connection_timeout = Some(Duration::from_millis(10));
        peer.options.connection_timeout = Some(Duration::from_millis(1));
        let (etype, context) = get_do_connect_failure_with_peer(&peer).await;
        assert!(
            etype == ConnectTimedout || etype == ConnectNoRoute,
            "unexpected error type: {etype:?}"
        );
        if etype == ConnectTimedout {
            assert!(!context.contains("total-connection timeout"));
        }
    }

    #[tokio::test]
    async fn test_do_connect_without_total_timeout() {
        let peer = BasicPeer::new(BLACKHOLE);
        let (etype, context) = get_do_connect_failure_with_peer(&peer).await;
        assert!(etype != ConnectTimedout || !context.contains("total-connection timeout"));
    }

    #[tokio::test]
    async fn test_tls_handshake_failure_records_local_addr() {
        use crate::connectors::l4::ConnectErrorExt;

        // A plaintext listener that closes each connection immediately, so the TLS handshake fails
        // after the TCP connection is established.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        // Non-empty SNI makes BasicPeer request TLS against the plaintext listener.
        let mut peer = BasicPeer::new(&server_addr.to_string());
        peer.sni = "openrusty.org".to_string();
        // Safety net so the test fails fast rather than hanging if a platform does not surface the
        // handshake failure immediately; a handshake timeout still exercises the same code path.
        peer.options.connection_timeout = Some(Duration::from_secs(5));

        let tls_connector = Connector::new(None);
        let err = do_connect(&peer, None, None, &tls_connector.ctx, None)
            .await
            .unwrap_err();

        let local_addr = err
            .connect_local_addr()
            .expect("TLS handshake failure should retain the assigned local address");
        assert_ne!(local_addr.port(), 0);
    }

    #[tokio::test]
    async fn test_unexpected_data_connection_count_increments() {
        // Create a duplex stream where we control both ends
        let (mut server, client) = tokio::io::duplex(64);

        let counter = AtomicU64::new(0);
        let mut stream: Stream = Box::new(client);

        // With no data available, the stream should be considered reusable
        assert!(test_reusable_stream(&mut stream, &counter));
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Write unexpected data from the server side
        use tokio::io::AsyncWriteExt;
        server.write_all(b"unexpected").await.unwrap();

        // Give the data a moment to be buffered
        tokio::task::yield_now().await;

        // Now test_reusable_stream should detect the unexpected data
        assert!(!test_reusable_stream(&mut stream, &counter));
        assert_eq!(
            counter.load(Ordering::Relaxed),
            1,
            "unexpected_data_connection_count should have incremented"
        );
    }

    #[test]
    fn test_preferred_http_version_does_not_apply_to_h2_only_peer() {
        use crate::upstreams::peer::HttpPeer;

        let mut h2_or_h1 = HttpPeer::new(("127.0.0.1", 443), true, "example.com".into()).unwrap();
        h2_or_h1.options.set_http_version(2, 1);
        let mut h2_only = h2_or_h1.clone();
        h2_only.options.set_http_version(2, 2);

        let preferred = PreferredHttpVersion::new();
        preferred.add(&h2_or_h1, 1);
        assert_eq!(preferred.get(&h2_or_h1), Some(ALPN::H1));
        assert_eq!(preferred.get(&h2_only), None);

        preferred.add(&h2_only, 1);
        assert_eq!(preferred.get(&h2_only), Some(ALPN::H1));
    }
}
