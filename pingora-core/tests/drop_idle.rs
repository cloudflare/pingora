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

use pingora_core::connectors::http::Connector;
use pingora_core::upstreams::peer::{HttpPeer, Peer};
use pingora_http::RequestHeader;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[tokio::test]
async fn drop_idle_closes_http1_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut peer = HttpPeer::new(listener.local_addr().unwrap(), false, String::new()).unwrap();
    peer.options.set_http_version(1, 1);
    let connector = Connector::new(None);
    let (mut session, _) = connector.get_http_session(&peer).await.unwrap();
    let (mut server, _) = listener.accept().await.unwrap();
    let request = RequestHeader::build("GET", b"/", None).unwrap();
    session
        .write_request_header(Box::new(request))
        .await
        .unwrap();
    server
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    session.read_response_header().await.unwrap();
    assert!(session.read_response_body().await.unwrap().is_none());
    connector.release_http_session(session, &peer, None).await;

    connector.drop_idle(peer.reuse_hash());

    timeout(Duration::from_secs(5), server.read_to_end(&mut Vec::new()))
        .await
        .expect("idle HTTP/1 socket should close")
        .unwrap();
}

#[tokio::test]
async fn drop_idle_preserves_active_http2_stream_and_other_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut peer = HttpPeer::new(listener.local_addr().unwrap(), false, String::new()).unwrap();
    peer.options.set_http_version(2, 2);
    peer.options.max_h2_streams = 2;
    let mut other = peer.clone();
    other.group_key = 1;

    let (requests, mut received) = mpsc::unbounded_channel();
    let (closed, mut disconnected) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        loop {
            let (socket, address) = listener.accept().await.unwrap();
            let requests = requests.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                let mut conn = h2::server::handshake(socket).await.unwrap();
                while let Some(Ok((_request, respond))) = conn.accept().await {
                    requests.send(respond).unwrap();
                }
                let _ = closed.send(address);
            });
        }
    });

    let connector = Connector::new(None);
    let (mut active, _) = connector.get_http_session(&peer).await.unwrap();
    let active_fd = active.as_http2().unwrap().fd();
    let mut request = RequestHeader::build("GET", b"/", None).unwrap();
    request.append_header("host", "localhost").unwrap();
    active
        .write_request_header(Box::new(request))
        .await
        .unwrap();
    active.finish_request_body().await.unwrap();
    let mut response = timeout(Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();

    // Fill both stream slots, forcing a second connection under the same key.
    let (second_stream, reused) = connector.get_http_session(&peer).await.unwrap();
    assert!(reused);
    let (idle, reused) = connector.get_http_session(&peer).await.unwrap();
    assert!(!reused);
    let idle_address = *idle.client_addr().unwrap().as_inet().unwrap();
    connector.release_http_session(idle, &peer, None).await;
    connector
        .release_http_session(second_stream, &peer, None)
        .await;
    let (other_session, _) = connector.get_http_session(&other).await.unwrap();
    connector
        .release_http_session(other_session, &other, None)
        .await;

    connector.drop_idle(peer.reuse_hash());
    let (second_stream, reused) = connector.get_http_session(&peer).await.unwrap();
    assert!(reused);
    assert_eq!(second_stream.as_http2().unwrap().fd(), active_fd);
    let closed_address = timeout(Duration::from_secs(5), disconnected.recv())
        .await
        .expect("idle HTTP/2 connection should close")
        .unwrap();
    assert_eq!(closed_address, idle_address);
    let (_other, reused) = connector.get_http_session(&other).await.unwrap();
    assert!(
        reused,
        "the other key should still have its idle connection"
    );

    response
        .send_response(http::Response::new(()), true)
        .unwrap();
    active.set_read_timeout(Some(Duration::from_secs(5)));
    active.read_response_header().await.unwrap();
    assert_eq!(active.response_header().unwrap().status, 200);
    assert!(active.read_response_body().await.unwrap().is_none());
    connector
        .release_http_session(second_stream, &peer, None)
        .await;
    connector.release_http_session(active, &peer, None).await;
    let (later, reused) = connector.get_http_session(&peer).await.unwrap();
    assert!(reused);
    assert_eq!(later.as_http2().unwrap().fd(), active_fd);
    server.abort();
}
