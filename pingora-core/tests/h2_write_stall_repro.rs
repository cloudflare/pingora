use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use pingora_core::protocols::http::v2::server::{
    self, H2Accept, HttpSession, DEFAULT_H2_WRITE_TIMEOUT,
};
use pingora_core::protocols::l4::stream::Stream as L4Stream;
use pingora_core::protocols::l4::virt::{VirtualSockOpt, VirtualSocket, VirtualSocketStream};
use pingora_core::protocols::{Digest, Stream};
use pingora_error::ErrorType;
use pingora_http::ResponseHeader;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::timeout;

const BOUND: Duration = Duration::from_secs(2);
const BODY_CHUNK: usize = 128 * 1024;

struct StallSocket {
    inner: tokio::io::DuplexStream,
}

impl fmt::Debug for StallSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StallSocket")
    }
}

impl AsyncRead for StallSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for StallSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl VirtualSocket for StallSocket {
    fn set_socket_option(&self, _opt: VirtualSockOpt) -> std::io::Result<()> {
        Ok(())
    }
}

fn server_stream(io: tokio::io::DuplexStream) -> Stream {
    Box::new(L4Stream::from(VirtualSocketStream::new(Box::new(
        StallSocket { inner: io },
    ))))
}

async fn spawn_write_stalled_client(io: tokio::io::DuplexStream) -> tokio::task::JoinHandle<()> {
    let (send_req, conn) = h2::client::handshake(io).await.unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut send_req = send_req.ready().await.unwrap();
    let req = http::Request::builder()
        .method("POST")
        .uri("http://example.com/")
        .header("content-length", "4")
        .body(())
        .unwrap();
    let (resp, mut body) = send_req.send_request(req, false).unwrap();
    body.send_data(Bytes::from_static(b"ping"), true).unwrap();

    tokio::spawn(async move {
        let _keep_alive = (send_req, resp, body);
        std::future::pending::<()>().await;
    });

    conn_task
}

async fn accept_one_session(conn: &mut h2::server::Connection<Stream, Bytes>) -> HttpSession {
    loop {
        match HttpSession::from_h2_conn(conn, Arc::new(Digest::default()))
            .await
            .expect("accept failed")
        {
            Some(H2Accept::Session(session)) => return session,
            Some(H2Accept::Rejected) => continue,
            None => panic!("connection closed before a stream was accepted"),
        }
    }
}

#[tokio::test]
async fn h2_response_body_write_times_out_and_resets_stream() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client = spawn_write_stalled_client(client_io).await;

    let mut conn = timeout(BOUND, server::handshake(server_stream(server_io), None))
        .await
        .expect("server h2 handshake timed out")
        .expect("server h2 handshake failed");

    let mut session = timeout(BOUND, accept_one_session(&mut conn))
        .await
        .expect("stream accept timed out");

    assert_eq!(session.get_write_timeout(), Some(DEFAULT_H2_WRITE_TIMEOUT));
    session.set_write_timeout(Some(Duration::from_millis(100)));

    let mut header = ResponseHeader::build(200, None).unwrap();
    header
        .append_header("content-length", BODY_CHUNK.to_string())
        .unwrap();
    session
        .write_response_header(Box::new(header), false)
        .unwrap();

    let write = timeout(
        BOUND,
        session.write_body(Bytes::from(vec![b'x'; BODY_CHUNK]), false),
    )
    .await
    .expect("write did not honor its deadline");

    let err = write.expect_err("write must time out on a stalled client");
    assert_eq!(err.etype(), &ErrorType::WriteTimedout);
    assert!(session.is_response_complete());
    assert!(session.take_response_body_writer().is_none());

    client.abort();
}
