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

use std::{net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use pingora_cache::{CacheKey, CacheMeta, MemCache, RespCacheable};
use pingora_core::{
    apps::HttpServerApp,
    protocols::{
        http::{server::Session as HttpSession, v2::server},
        Digest,
    },
    server::configuration::ServerConf,
    upstreams::peer::HttpPeer,
    Result,
};
use pingora_http::ResponseHeader;
use pingora_proxy::{http_proxy, HttpProxy, ProxyHttp, Session};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
    time::timeout,
};

struct TestProxy {
    address: SocketAddr,
    version: u8,
    cache: bool,
}

#[async_trait]
impl ProxyHttp for TestProxy {
    type CTX = ();
    fn new_ctx(&self) {}

    async fn upstream_peer(&self, _: &mut Session, _: &mut ()) -> Result<Box<HttpPeer>> {
        let mut peer = HttpPeer::new(self.address, false, String::new())?;
        peer.options.set_http_version(self.version, self.version);
        Ok(Box::new(peer))
    }

    fn request_cache_filter(&self, session: &mut Session, _: &mut ()) -> Result<()> {
        if self.cache {
            static STORAGE: std::sync::LazyLock<MemCache> = std::sync::LazyLock::new(MemCache::new);
            session.cache.enable(&*STORAGE, None, None, None, None);
        }
        Ok(())
    }

    fn cache_key_callback(&self, session: &Session, _: &mut ()) -> Result<CacheKey> {
        Ok(CacheKey::new(session.req_header().uri.path(), ""))
    }

    fn response_cache_filter(
        &self,
        _: &Session,
        header: &ResponseHeader,
        _: &mut (),
    ) -> Result<RespCacheable> {
        let now = std::time::SystemTime::now();
        Ok(RespCacheable::Cacheable(CacheMeta::new(
            now + Duration::from_secs(300),
            now,
            0,
            0,
            header.clone(),
        )))
    }
}

async fn setup(version: u8, cache: bool) -> (Arc<HttpProxy<TestProxy>>, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = http_proxy(
        &Arc::new(ServerConf::default()),
        TestProxy {
            address: listener.local_addr().unwrap(),
            version,
            cache,
        },
    );
    (Arc::new(proxy), listener)
}

async fn open_request(
    proxy: Arc<HttpProxy<TestProxy>>,
    method: &str,
    upload: bool,
) -> (
    h2::client::ResponseFuture,
    h2::SendStream<Bytes>,
    tokio::task::JoinHandle<()>,
) {
    let (client, server) = tokio::io::duplex(65536);
    let (mut h2, connection) = h2::client::handshake(client).await.unwrap();
    tokio::spawn(connection);
    let request = http::Request::builder()
        .method(method)
        .uri("https://example.com/")
        .body(())
        .unwrap();
    let (response, writer) = h2.send_request(request, !upload).unwrap();
    let mut conn = server::handshake(Box::new(server), None).await.unwrap();
    let session = server::HttpSession::from_h2_conn(&mut conn, Arc::new(Digest::default()))
        .await
        .unwrap()
        .unwrap();
    let server::H2Accept::Session(session) = session else {
        panic!("expected a session")
    };
    tokio::spawn(async move { conn.accept().await });
    let done = tokio::spawn(async move {
        let (_shutdown, rx) = watch::channel(false);
        proxy
            .process_new_http(HttpSession::new_http2(session), &rx)
            .await;
    });
    (response, writer, done)
}

#[tokio::test]
async fn bodyless_headers_release_stalled_h2_origin() {
    for (method, status, length) in [
        ("HEAD", 404, Some("7")),
        ("GET", 204, None),
        ("GET", 205, Some("0")),
        ("GET", 304, Some("7")),
    ] {
        timeout(Duration::from_secs(5), async {
            let (proxy, listener) = setup(2, false).await;
            let (response, _writer, done) = open_request(proxy, method, false).await;
            let (stream, _) = listener.accept().await.unwrap();
            let mut origin = h2::server::handshake(stream).await.unwrap();
            let (_request, mut respond) = origin.accept().await.unwrap().unwrap();
            tokio::spawn(async move { origin.accept().await });
            let headers = http::Response::builder()
                .status(status)
                .header("content-length", "7")
                .header("trailer", "x-test")
                .body(())
                .unwrap();
            let mut body = respond.send_response(headers, false).unwrap();
            let response = response.await.unwrap();
            assert_eq!(response.status(), status);
            assert!(response.body().is_end_stream());
            assert_eq!(
                response
                    .headers()
                    .get("content-length")
                    .map(|v| v.to_str().unwrap()),
                length
            );
            assert!(!response.headers().contains_key("trailer"));
            let reason = std::future::poll_fn(|cx| body.poll_reset(cx))
                .await
                .unwrap();
            assert_eq!(reason, h2::Reason::CANCEL);
            done.await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn close_unfinished_h1_response() {
    timeout(Duration::from_secs(5), async {
        let (proxy, listener) = setup(1, false).await;
        let (response, _writer, done) = open_request(proxy, "GET", false).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
        }
        stream
            .write_all(b"HTTP/1.1 205 Reset Content\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        let response = response.await.unwrap();
        assert_eq!(response.status(), 205);
        assert!(response.body().is_end_stream());
        assert_eq!(stream.read_buf(&mut request).await.unwrap(), 0);
        done.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn early_204_preserves_upload() {
    timeout(Duration::from_secs(5), async {
        let (proxy, listener) = setup(2, false).await;
        let (response, mut writer, done) = open_request(proxy, "POST", true).await;
        let (stream, _) = listener.accept().await.unwrap();
        let mut origin = h2::server::Builder::new()
            .initial_window_size(1)
            .handshake::<_, Bytes>(stream)
            .await
            .unwrap();
        let (request, mut respond) = origin.accept().await.unwrap().unwrap();
        tokio::spawn(async move { origin.accept().await });
        let headers = http::Response::builder().status(204).body(()).unwrap();
        let mut body = respond.send_response(headers, false).unwrap();
        let response = response.await.unwrap();
        assert_eq!(response.status(), 204);
        assert!(!response.body().is_end_stream());
        writer
            .send_data(Bytes::from_static(b"upload"), true)
            .unwrap();
        let mut incoming = request.into_body();
        let mut received = Vec::new();
        while let Some(chunk) = incoming.data().await {
            let chunk = chunk.unwrap();
            received.extend_from_slice(&chunk);
            incoming
                .flow_control()
                .release_capacity(chunk.len())
                .unwrap();
        }
        assert_eq!(received, b"upload");
        body.send_data(Bytes::new(), true).unwrap();
        done.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn head_miss_fills_cache_for_get() {
    timeout(Duration::from_secs(5), async {
        let (proxy, listener) = setup(2, true).await;
        let (head, _writer, done) = open_request(proxy.clone(), "HEAD", false).await;
        let (stream, _) = listener.accept().await.unwrap();
        let mut origin = h2::server::handshake(stream).await.unwrap();
        let (request, mut respond) = origin.accept().await.unwrap().unwrap();
        assert_eq!(request.method(), "GET");
        tokio::spawn(async move { origin.accept().await });
        let mut body = respond
            .send_response(http::Response::new(()), false)
            .unwrap();
        body.send_data(Bytes::from_static(b"cached"), true).unwrap();
        assert_eq!(head.await.unwrap().status(), 200);
        done.await.unwrap();

        let (get, _writer, done) = open_request(proxy, "GET", false).await;
        let mut response = get.await.unwrap().into_body();
        assert_eq!(response.data().await.unwrap().unwrap(), "cached");
        done.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn streaming_response_preserves_trailers() {
    timeout(Duration::from_secs(5), async {
        let (proxy, listener) = setup(2, false).await;
        let (response, _writer, done) = open_request(proxy, "GET", false).await;
        let (stream, _) = listener.accept().await.unwrap();
        let mut origin = h2::server::handshake(stream).await.unwrap();
        let (_request, mut respond) = origin.accept().await.unwrap().unwrap();
        tokio::spawn(async move { origin.accept().await });
        let mut body = respond
            .send_response(http::Response::new(()), false)
            .unwrap();
        let mut downstream = response.await.unwrap().into_body();
        assert!(!downstream.is_end_stream());
        body.send_data(Bytes::from_static(b"message"), false)
            .unwrap();
        assert_eq!(downstream.data().await.unwrap().unwrap(), "message");
        let mut trailers = http::HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        body.send_trailers(trailers).unwrap();
        assert_eq!(
            downstream.trailers().await.unwrap().unwrap()["grpc-status"],
            "0"
        );
        done.await.unwrap();
    })
    .await
    .unwrap();
}
