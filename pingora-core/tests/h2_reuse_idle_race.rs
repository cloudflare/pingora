use parking_lot::Mutex;
use pingora_core::connectors::http::v2::{ConnectionRef, Connector};
use pingora_core::protocols::http::v2::client::Http2Session;
use pingora_core::protocols::l4::socket::SocketAddr;
use pingora_core::protocols::Digest;
use pingora_core::upstreams::peer::{HttpPeer, Peer};
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[derive(Clone)]
struct ReleaseOnMatchPeer {
    reuse_hash: u64,
    address: SocketAddr,
    connector: Arc<Connector>,
    pending_session: Arc<Mutex<Option<Http2Session>>>,
    plain_peer: HttpPeer,
    idle_timeout: Duration,
}

impl Display for ReleaseOnMatchPeer {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{:?}", self.address)
    }
}

impl ReleaseOnMatchPeer {
    fn release_pending(&self) {
        if let Some(session) = self.pending_session.lock().take() {
            self.connector
                .release_http_session(session, &self.plain_peer, Some(self.idle_timeout));
        }
    }
}

impl Peer for ReleaseOnMatchPeer {
    fn address(&self) -> &SocketAddr {
        &self.address
    }

    fn tls(&self) -> bool {
        false
    }

    fn sni(&self) -> &str {
        ""
    }

    fn reuse_hash(&self) -> u64 {
        self.reuse_hash
    }

    #[cfg(unix)]
    fn matches_fd<V: std::os::unix::prelude::AsRawFd>(&self, _fd: V) -> bool {
        self.release_pending();
        true
    }

    #[cfg(windows)]
    fn matches_sock<V: std::os::windows::io::AsRawSocket>(&self, _sock: V) -> bool {
        self.release_pending();
        true
    }
}

#[tokio::test]
async fn test_reuse_skips_conn_released_to_idle_pool() {
    let (client_io, server_io) = tokio::io::duplex(65536);
    let (send_req, connection) = h2::client::handshake(client_io).await.unwrap();
    let (closed_tx, closed_rx) = watch::channel(false);
    let ping_timeout = Arc::new(AtomicBool::new(false));
    let conn = ConnectionRef::new(send_req, closed_rx, ping_timeout, 1, 10, Digest::default());

    let conn_task = tokio::spawn(async move {
        let _ = connection.await;
        let _ = closed_tx.send(true);
    });
    let server_task = tokio::spawn(async move {
        let mut server_conn = h2::server::handshake(server_io).await.unwrap();
        while let Some(Ok(_)) = server_conn.accept().await {}
    });

    let connector = Arc::new(Connector::new(None));
    let plain_peer = HttpPeer::new(("127.0.0.1", 8080), false, String::new()).unwrap();
    let reuse_hash = plain_peer.reuse_hash();

    let first_stream = conn.spawn_stream().await.unwrap().unwrap();
    connector.in_use_pool().insert(reuse_hash, conn.clone());

    let race_peer = ReleaseOnMatchPeer {
        reuse_hash,
        address: plain_peer.address().clone(),
        connector: connector.clone(),
        pending_session: Arc::new(Mutex::new(Some(first_stream))),
        plain_peer: plain_peer.clone(),
        idle_timeout: Duration::from_secs(5),
    };

    // `matches_fd`/`matches_sock` releases the only active stream after
    // `reused_http_session()` popped `conn` from `in_use_pool`, moving `conn`
    // into `idle_pool`. `reused_http_session()` must not open a stream on it.
    let second = connector.reused_http_session(&race_peer).await.unwrap();
    assert!(second.is_none());
    assert!(conn.is_idle());
    assert!(connector.in_use_pool().get(reuse_hash).is_none());

    // `conn` must remain retrievable from `idle_pool` exactly once.
    assert!(connector.idle_pool().get(&reuse_hash).is_some());
    assert!(connector.idle_pool().get(&reuse_hash).is_none());

    drop(conn);
    drop(connector);
    let _ = server_task.await;
    let _ = conn_task.await;
}
