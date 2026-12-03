// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use super::{Client, RetryPolicy};
use crate::auth::AuthedClient;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use wiremock::matchers::{body_bytes, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Debug, Serialize, Deserialize)]
struct DummyReq {
    payload: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct DummyRes {
    ok: bool,
}

fn zero_delay_policy(max_count: u32, statuses: &'static [StatusCode]) -> RetryPolicy {
    RetryPolicy {
        max_count,
        base_delay: Duration::from_millis(0),
        max_delay: Duration::from_millis(0),
        retry_on_statuses: statuses,
    }
}

static RETRYABLE: &[StatusCode] =
    &[StatusCode::TOO_MANY_REQUESTS, StatusCode::INTERNAL_SERVER_ERROR];

#[derive(Clone, Default)]
struct FlakyResponder {
    attempts: Arc<AtomicUsize>,
    fail_until: usize,
}

impl Respond for FlakyResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let prev = self.attempts.fetch_add(1, Ordering::SeqCst);
        if prev < self.fail_until {
            ResponseTemplate::new(429)
        } else {
            ResponseTemplate::new(200).set_body_json(DummyRes { ok: true })
        }
    }
}

#[tokio::test]
async fn retries_until_success_then_returns_ok() {
    let server = MockServer::start().await;

    let responder = FlakyResponder { attempts: Arc::new(AtomicUsize::new(0)), fail_until: 2 };

    let attempts_counter = responder.attempts.clone();

    let body = DummyReq { payload: "ping".into() };
    Mock::given(method("POST"))
        .and(path("/test"))
        .and(body_bytes(serde_json::to_vec(&body).unwrap()))
        .respond_with(responder)
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    let client = Client::new(server.uri(), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(5, RETRYABLE));

    let res = client.post("/test", &body).await.expect("request should eventually succeed");
    let res: DummyRes = serde_json::from_str(&res.body).expect("response body should decode");

    assert_eq!(res, DummyRes { ok: true });
    assert_eq!(attempts_counter.load(Ordering::SeqCst), 3);
}

#[derive(Clone, Default)]
struct Always500Responder {
    attempts: Arc<AtomicUsize>,
}

impl Respond for Always500Responder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(500)
    }
}

#[tokio::test]
async fn gives_up_after_max_retries_and_returns_raw_response() {
    let server = MockServer::start().await;

    let responder = Always500Responder { attempts: Arc::new(AtomicUsize::new(0)) };
    let attempts_counter = responder.attempts.clone();

    Mock::given(method("POST")).and(path("/test")).respond_with(responder).mount(&server).await;

    let http = reqwest::Client::new();
    let client = Client::new(server.uri(), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(2, RETRYABLE));

    let response = client
        .post("/test", &DummyReq { payload: "ping".into() })
        .await
        .expect("exhausted status retries should return the raw response");

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(attempts_counter.load(Ordering::SeqCst), 3);
}

/// Serves 429 with a `Retry-After` header for the first `fail_until` requests,
/// then 200.
#[derive(Clone)]
struct RetryAfterResponder {
    attempts: Arc<AtomicUsize>,
    fail_until: usize,
    retry_after_secs: u64,
}

impl Respond for RetryAfterResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let prev = self.attempts.fetch_add(1, Ordering::SeqCst);
        if prev < self.fail_until {
            ResponseTemplate::new(429)
                .insert_header("retry-after", self.retry_after_secs.to_string().as_str())
        } else {
            ResponseTemplate::new(200).set_body_json(DummyRes { ok: true })
        }
    }
}

#[tokio::test]
async fn retry_after_beyond_delay_cap_skips_inline_retries() {
    // The server mandates a wait far beyond the policy's delay cap. Truncating
    // it and retrying would hammer a provider that asked for room, so the
    // inline layer must not retry at all: the raw response comes back on the
    // first attempt for the caller to classify (and its caller-level retry to
    // honor the wait).
    let server = MockServer::start().await;

    let responder = RetryAfterResponder {
        attempts: Arc::new(AtomicUsize::new(0)),
        fail_until: usize::MAX,
        retry_after_secs: 300,
    };
    let attempts_counter = responder.attempts.clone();

    Mock::given(method("POST")).and(path("/test")).respond_with(responder).mount(&server).await;

    let http = reqwest::Client::new();
    let client = Client::new(server.uri(), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(5, RETRYABLE));

    let response = client
        .post("/test", &DummyReq { payload: "ping".into() })
        .await
        .expect("a wait beyond the cap should surface the raw response, not an error");

    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(attempts_counter.load(Ordering::SeqCst), 1, "must not retry inline");
}

#[tokio::test]
async fn retry_after_within_delay_cap_is_served_inline() {
    // A `Retry-After` within the policy's cap stays this layer's job: wait it
    // out quietly and retry.
    let server = MockServer::start().await;

    let responder = RetryAfterResponder {
        attempts: Arc::new(AtomicUsize::new(0)),
        fail_until: 1,
        retry_after_secs: 0,
    };
    let attempts_counter = responder.attempts.clone();

    Mock::given(method("POST")).and(path("/test")).respond_with(responder).mount(&server).await;

    let http = reqwest::Client::new();
    let client = Client::new(server.uri(), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(2, RETRYABLE));

    let res = client
        .post("/test", &DummyReq { payload: "ping".into() })
        .await
        .expect("a wait within the cap should be retried to success");
    let res: DummyRes = serde_json::from_str(&res.body).expect("response body should decode");

    assert_eq!(res, DummyRes { ok: true });
    assert_eq!(attempts_counter.load(Ordering::SeqCst), 2);
}

/// Serves 200 responses whose body is truncated (Content-Length larger than
/// the bytes actually sent, then the connection closes) for the first
/// `fail_first_n` connections, then complete JSON responses. wiremock cannot
/// simulate a mid-body connection drop, hence the raw TCP server.
async fn spawn_truncating_server(fail_first_n: usize) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    let attempts = Arc::new(AtomicUsize::new(0));
    let server_attempts = attempts.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let n = server_attempts.fetch_add(1, Ordering::SeqCst);

            // Read the (small) request before responding.
            read_http_request(&mut socket).await;

            let body = br#"{"ok":true}"#;
            if n < fail_first_n {
                // Claim more bytes than we send, then close mid-body.
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    body.len() + 64
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body[..4]).await;
            } else {
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body).await;
            }
        }
    });

    (addr, attempts)
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) {
    let mut buf = vec![0u8; 4096];
    let mut read = 0;
    loop {
        if read == buf.len() {
            break;
        }
        match socket.read(&mut buf[read..]).await {
            Ok(0) | Err(_) => break,
            Ok(k) => {
                read += k;
                if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") && buf[..read].ends_with(b"}") {
                    break;
                }
            }
        }
    }
}

async fn spawn_status_then_truncating_server() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    let attempts = Arc::new(AtomicUsize::new(0));
    let server_attempts = attempts.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let n = server_attempts.fetch_add(1, Ordering::SeqCst);

            read_http_request(&mut socket).await;

            if n == 0 {
                let head = "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
            } else {
                let body = br#"{"ok":true}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    body.len() + 64
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body[..4]).await;
            }
        }
    });

    (addr, attempts)
}

#[tokio::test]
async fn retries_body_read_when_connection_drops_mid_body() {
    let (addr, attempts) = spawn_truncating_server(1).await;

    let http = reqwest::Client::new();
    let client = Client::new(format!("http://{addr}"), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(3, RETRYABLE));

    let res = client
        .post("/test", &DummyReq { payload: "ping".into() })
        .await
        .expect("truncated body should be retried until success");
    let res: DummyRes = serde_json::from_str(&res.body).expect("response body should decode");

    assert_eq!(res, DummyRes { ok: true });
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn gives_up_body_read_retries_after_max_count() {
    let (addr, attempts) = spawn_truncating_server(usize::MAX).await;

    let http = reqwest::Client::new();
    let client = Client::new(format!("http://{addr}"), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(2, RETRYABLE));

    let err = client
        .post("/test", &DummyReq { payload: "ping".into() })
        .await
        .expect_err("should give up after exhausting body-read retries");

    assert!(format!("{err:#}").contains("error"));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(
        err.retry_delay(1).is_some(),
        "an exhausted retryable failure must stay retryable for the caller-level retry"
    );
}

#[tokio::test]
async fn status_and_body_retries_share_max_count() {
    let (addr, attempts) = spawn_status_then_truncating_server().await;

    let http = reqwest::Client::new();
    let client = Client::new(format!("http://{addr}"), AuthedClient::unauthenticated(http))
        .with_retry_policy(zero_delay_policy(2, RETRYABLE));

    let err = client
        .post("/test", &DummyReq { payload: "ping".into() })
        .await
        .expect_err("status and body read retries should share one retry budget");

    assert!(format!("{err:#}").contains("error"));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}
