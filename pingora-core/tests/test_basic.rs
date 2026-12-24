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

mod utils;

#[cfg(all(unix, feature = "any_tls"))]
use hyper_util::client::legacy::Client;
#[cfg(all(unix, feature = "any_tls"))]
use hyperlocal::{UnixClientExt, Uri};

#[tokio::test]
async fn test_http() {
    utils::init();
    let res = reqwest::get("http://127.0.0.1:6145").await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
}

#[cfg(feature = "any_tls")]
#[tokio::test]
async fn test_https_http2() {
    utils::init();

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();

    let res = client.get("https://127.0.0.1:6146").send().await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(res.version(), reqwest::Version::HTTP_2);

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .http1_only()
        .build()
        .unwrap();

    let res = client.get("https://127.0.0.1:6146").send().await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(res.version(), reqwest::Version::HTTP_11);
}

#[cfg(unix)]
#[cfg(feature = "any_tls")]
#[tokio::test]
async fn test_uds() {
    utils::init();
    let url = Uri::new("/tmp/echo.sock", "/").into();
    let client: Client<hyperlocal::UnixConnector, http_body_util::Empty<bytes::Bytes>> =
        Client::unix();

    let res = client.get(url).await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
}

#[cfg(feature = "any_tls")]
#[tokio::test]
async fn test_h1_tls_with_h2c_enabled() {
    utils::init();

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .http1_only()
        .build()
        .unwrap();

    let res = client.get("https://127.0.0.1:6161").send().await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(res.version(), reqwest::Version::HTTP_11);
}

#[cfg(feature = "any_tls")]
#[tokio::test]
async fn test_h2_tls_with_h2c_enabled() {
    utils::init();

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();

    let res = client.get("https://127.0.0.1:6161").send().await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(res.version(), reqwest::Version::HTTP_2);
}

#[tokio::test]
async fn test_h2c_tcp_still_works() {
    utils::init();

    let res = reqwest::get("http://127.0.0.1:6160").await.unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(res.version(), reqwest::Version::HTTP_11);
}

#[tokio::test]
async fn test_http10_without_keepalive_closes_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::time::{timeout, Duration};

    utils::init();

    // An HTTP/1.0 request without `Connection: keep-alive` is not persistent (RFC 9112
    // section 9.3), so the server closes the connection after the response. A client that
    // reads to EOF, as HTTP/1.0 clients do, must see that close rather than an idle connection.
    let mut stream = TcpStream::connect("127.0.0.1:6145").await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.0\r\nHost: pingora.org\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("connection still open after the response")
        .unwrap();
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(
        response
            .to_ascii_lowercase()
            .contains("\r\nconnection: close\r\n"),
        "{response}"
    );
}

#[tokio::test]
async fn test_http10_with_keepalive_reuses_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::time::{timeout, Duration};

    utils::init();

    // An HTTP/1.0 request with `Connection: keep-alive` may persist (RFC 9112 section 9.3):
    // a second request on the same connection gets a response.
    let mut stream = TcpStream::connect("127.0.0.1:6145").await.unwrap();
    for _ in 0..2 {
        stream
            .write_all(b"GET / HTTP/1.0\r\nHost: pingora.org\r\nConnection: keep-alive\r\n\r\n")
            .await
            .unwrap();
        // EchoApp answers a request without a body with "no body!" and a Content-Length.
        let mut response = Vec::new();
        timeout(Duration::from_secs(5), async {
            let mut buf = [0u8; 1024];
            while !response.ends_with(b"no body!") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed after a keep-alive request");
                response.extend_from_slice(&buf[..n]);
            }
        })
        .await
        .expect("no complete response");
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    }
}
