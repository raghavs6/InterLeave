//! Phase 3 step 2: record mode's HTTP proxy (D-078 to D-080).
//!
//! These tests use a tiny test app written with hyper, so they need no Python
//! and no Postgres. The app echoes what it got and counts how many requests it
//! is serving at the same moment.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// What the test app saw: requests served, the most served at once, and
/// requests now in progress.
#[derive(Default)]
struct Seen {
    total: AtomicUsize,
    max_at_once: AtomicUsize,
    now: AtomicUsize,
}

/// The test app's handler. It answers with "METHOD PATH|x-test header|body".
/// `/slow` waits 100 ms first, so requests would overlap without the proxy's turn.
async fn echo(
    seen: Arc<Seen>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    seen.total.fetch_add(1, Ordering::SeqCst);
    let now = seen.now.fetch_add(1, Ordering::SeqCst) + 1;
    seen.max_at_once.fetch_max(now, Ordering::SeqCst);
    let (parts, body) = request.into_parts();
    if parts.uri.path() == "/slow" {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let body = body
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    let header = parts
        .headers
        .get("x-test")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    let text = format!(
        "{} {}|{header}|{}",
        parts.method,
        parts.uri,
        String::from_utf8_lossy(&body)
    );
    seen.now.fetch_sub(1, Ordering::SeqCst);
    let mut response = Response::new(Full::new(Bytes::from(text)));
    response
        .headers_mut()
        .insert("x-app", "echo".parse().expect("valid header value"));
    Ok(response)
}

/// Start the test app on a free port.
async fn start_app() -> (SocketAddr, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind app");
    let addr = listener.local_addr().expect("app address");
    let seen = Arc::new(Seen::default());
    let app_seen = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let seen = Arc::clone(&app_seen);
            tokio::spawn(async move {
                let service = service_fn(move |r| echo(Arc::clone(&seen), r));
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

/// Start record mode's HTTP proxy in front of `app`. Dropping the sender stops it.
async fn start_proxy(app: SocketAddr, max_body: usize) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid address"))
        .await
        .expect("bind proxy");
    let addr = listener.local_addr().expect("proxy address");
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(interleave::serve_http(
        listener,
        app,
        max_body,
        async move {
            let _ = stopped.await;
        },
    ));
    (addr, stop)
}

/// Send raw request bytes, read until the server closes, and return
/// (status, headers, body). Raw bytes let a test send a chunked body.
async fn send(addr: SocketAddr, raw: &[u8]) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw).await.expect("send request");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("answer within 5 s")
        .expect("read answer");
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("a head and a body");
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("not an HTTP answer: {text:?}"));
    (status, head.to_ascii_lowercase(), body.to_owned())
}

#[tokio::test]
async fn requests_and_answers_pass_through_unchanged() {
    let (app, seen) = start_app().await;
    let (proxy, _stop) = start_proxy(app, 1024).await;

    // GET with a query and a custom header.
    let (status, head, body) = send(
        proxy,
        b"GET /hello?x=1 HTTP/1.1\r\nHost: shop.test\r\nX-Test: kept\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body, "GET /hello?x=1|kept|");
    assert!(
        head.contains("x-app: echo"),
        "the app's headers come back: {head}"
    );

    // POST with a JSON body and Content-Length.
    let json = r#"{"src": 1, "dst": 2, "amount": 50}"#;
    let raw = format!(
        "POST /transfer HTTP/1.1\r\nHost: shop.test\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    let (status, _, body) = send(proxy, raw.as_bytes()).await;
    assert_eq!(status, 200);
    assert_eq!(body, format!("POST /transfer|-|{json}"));

    // POST with a chunked body: two pieces, "hello " and "world".
    let (status, _, body) = send(
        proxy,
        b"POST /chunked HTTP/1.1\r\nHost: shop.test\r\nTransfer-Encoding: chunked\r\n\
          Connection: close\r\n\r\n6\r\nhello \r\n5\r\nworld\r\n0\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body, "POST /chunked|-|hello world");
    assert_eq!(seen.total.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn one_connection_carries_many_requests() {
    let (app, seen) = start_app().await;
    let (proxy, _stop) = start_proxy(app, 1024).await;
    // Two requests on one connection (keep-alive), the 2nd one closes it.
    let (status, _, body) = send(
        proxy,
        b"GET /a HTTP/1.1\r\nHost: shop.test\r\n\r\nGET /b HTTP/1.1\r\nHost: shop.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.contains("GET /a|-|"), "first answer: {body:?}");
    assert!(body.contains("GET /b|-|"), "second answer: {body:?}");
    assert_eq!(seen.total.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_body_over_the_limit_gets_413_and_never_reaches_the_app() {
    let (app, seen) = start_app().await;
    let (proxy, _stop) = start_proxy(app, 10).await;
    let (status, _, body) = send(
        proxy,
        b"POST /big HTTP/1.1\r\nHost: shop.test\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world",
    )
    .await;
    assert_eq!(status, 413);
    assert!(body.contains("over 10 bytes"), "body: {body:?}");
    // Exactly at the limit is fine.
    let (status, _, _) = send(
        proxy,
        b"POST /ok HTTP/1.1\r\nHost: shop.test\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhelloworld",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        seen.total.load(Ordering::SeqCst),
        1,
        "only the 2nd request reached the app"
    );
}

#[tokio::test]
async fn an_app_that_is_down_gives_502_and_frees_the_turn() {
    // Bind a port, then close it, so nothing listens there.
    let gone = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let gone_addr = gone.local_addr().expect("address");
    drop(gone);
    let (proxy, _stop) = start_proxy(gone_addr, 1024).await;
    for _ in 0..2 {
        // The 2nd request would hang if the 1st kept the turn.
        let (status, _, body) = send(
            proxy,
            b"GET /x HTTP/1.1\r\nHost: shop.test\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert!(body.contains("could not reach the app"), "body: {body:?}");
    }
}

/// Send 5 `/slow` requests at the same moment to `addr`; return the most
/// the app served at once.
async fn five_at_once(addr: SocketAddr, seen: &Seen) -> usize {
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..5 {
        requests.spawn(send(
            addr,
            b"GET /slow HTTP/1.1\r\nHost: shop.test\r\nConnection: close\r\n\r\n",
        ));
    }
    while let Some(result) = requests.join_next().await {
        assert_eq!(result.expect("request task").0, 200);
    }
    assert_eq!(seen.total.load(Ordering::SeqCst), 5);
    seen.max_at_once.load(Ordering::SeqCst)
}

#[tokio::test]
async fn requests_reach_the_app_one_at_a_time() {
    // Control: straight to the app, the 5 requests overlap. This shows the
    // check below can see an overlap.
    let (app, seen) = start_app().await;
    assert!(
        five_at_once(app, &seen).await > 1,
        "direct requests overlap"
    );

    let (app, seen) = start_app().await;
    let (proxy, _stop) = start_proxy(app, 1024).await;
    assert_eq!(
        five_at_once(proxy, &seen).await,
        1,
        "through the proxy, one at a time"
    );
}
