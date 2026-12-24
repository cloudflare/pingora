use bytes::Bytes;
use pingora_core::protocols::http::{v1, v2};
use pingora_http::ResponseHeader;
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

const LIMIT: Duration = Duration::from_secs(5);
const WINDOW: usize = 4096;
const BODY: &[u8] = &[42; WINDOW * 4];

#[tokio::test]
async fn h1_partial_write() {
    for chunked in [false, true] {
        for tasks in [false, true] {
            interrupted_h1(chunked, tasks).await;
        }
    }
}

async fn interrupted_h1(chunked: bool, tasks: bool) {
    tokio::time::timeout(LIMIT, async {
        let (mut client, server) = duplex(WINDOW);
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: fixture\r\n\r\n")
            .await
            .unwrap();
        let mut session = v1::server::HttpSession::new(Box::new(server));
        session.read_request().await.unwrap().unwrap();
        let mut header = ResponseHeader::build(200, None).unwrap();
        let framing = if chunked {
            header
                .insert_header("transfer-encoding", "chunked")
                .unwrap();
            b"4000\r\n".as_slice()
        } else {
            header
                .insert_header("content-length", BODY.len().to_string())
                .unwrap();
            b"".as_slice()
        };
        session
            .write_response_header(Box::new(header))
            .await
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(client.read_u8().await.unwrap());
        }
        // Fill the pipe in one poll. Drop the reader before another write can run.
        let writer = async {
            if tasks {
                use pingora_core::protocols::http::HttpTask;
                session.send_proxy_task(HttpTask::Body(Some(Bytes::from_static(BODY)), true));
                session.write_proxy_tasks().await.map(|_| ())
            } else {
                session.write_body(BODY).await.map(|_| ())
            }
        };
        let reader = async move {
            let mut data = [0; WINDOW];
            client.read_exact(&mut data).await.unwrap();
            assert!(data.starts_with(framing));
            assert_eq!(data[framing.len()..], BODY[..WINDOW - framing.len()]);
            drop(client);
        };
        let (result, ()) = tokio::join!(writer, reader);
        assert!(result.is_err());
        assert_eq!(session.body_bytes_sent(), WINDOW - framing.len());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn h2_reset_during_flow_control() {
    use v2::server::{H2Accept, HttpSession};
    tokio::time::timeout(LIMIT, async {
        let (client, server) = duplex(65536);
        let peer = async {
            let (sender, connection) = h2::client::Builder::new()
                .initial_window_size(WINDOW as u32)
                .handshake::<_, Bytes>(client)
                .await
                .unwrap();
            let driver = tokio::spawn(connection);
            let request = http::Request::get("https://fixture/").body(()).unwrap();
            let (response, mut send) = sender
                .ready()
                .await
                .unwrap()
                .send_request(request, true)
                .unwrap();
            let mut body = response.await.unwrap().into_body();
            let data = body.data().await.unwrap().unwrap();
            assert_eq!(data, BODY[..WINDOW]);
            send.send_reset(h2::Reason::CANCEL);
            driver.abort_handle()
        };
        let edge = async {
            let mut conn = v2::server::handshake(Box::new(server), None).await.unwrap();
            let Some(H2Accept::Session(mut session)) =
                HttpSession::from_h2_conn(&mut conn, Default::default())
                    .await
                    .unwrap()
            else {
                panic!("expected request")
            };
            let driver = tokio::spawn(async move { conn.accept().await });
            session
                .write_response_header(Box::new(ResponseHeader::build(200, None).unwrap()), false)
                .unwrap();
            let result = session.write_body(Bytes::from_static(BODY), true).await;
            driver.abort();
            assert!(result.is_err());
            session.body_bytes_sent()
        };
        let (driver, sent) = tokio::join!(peer, edge);
        driver.abort();
        assert_eq!(sent, WINDOW);
    })
    .await
    .unwrap();
}
