//! Phase 3: record mode's HTTP proxy (D-078 to D-080, D-090, D-095).
//!
//! These tests use a tiny test app written with hyper, so they need no Python
//! and no Postgres. The app echoes what it got, counts how many requests it
//! is serving at the same moment, and notes the request number it sees in
//! `current` (what the SQL proxy would tag its statements with).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
    /// The value of `current` at each request, in order.
    tags: Mutex<Vec<u64>>,
    current: interleave::CurrentRequest,
}

/// The test app's handler. It answers with "METHOD PATH|x-test header|body".
/// `/slow` waits 100 ms first, so requests would overlap without the proxy's turn.
async fn echo(
    seen: Arc<Seen>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    seen.total.fetch_add(1, Ordering::SeqCst);
    let tag = seen.current.load(Ordering::SeqCst);
    seen.tags.lock().expect("never poisoned").push(tag);
    let now = seen.now.fetch_add(1, Ordering::SeqCst) + 1;
    seen.max_at_once.fetch_max(now, Ordering::SeqCst);
    let (parts, body) = request.into_parts();
    if parts.uri.path() == "/slow" {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if parts.uri.path() == "/stuck" {
        // An app that never answers this request.
        std::future::pending::<()>().await;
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

/// A record-mode HTTP proxy under test.
struct Proxy {
    addr: SocketAddr,
    scenario: PathBuf,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<interleave::Recorded>>,
}

/// Start record mode's HTTP proxy in front of `app`, sharing the app's `current`.
async fn start_proxy(app: SocketAddr, seen: &Seen, max_body: usize) -> Proxy {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid address"))
        .await
        .expect("bind proxy");
    let addr = listener.local_addr().expect("proxy address");
    let scenario = std::env::temp_dir().join(format!(
        "interleave-rec-{}-{}.yaml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after 1970")
            .as_nanos()
    ));
    let config = interleave::HttpConfig {
        app,
        max_body,
        scenario: scenario.clone(),
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(interleave::serve_http(
        listener,
        config,
        seen.current.clone(),
        async move {
            let _ = stopped.await;
        },
    ));
    // serve_http writes the empty scenario before it accepts; wait for it.
    for _ in 0..100 {
        if scenario.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Proxy {
        addr,
        scenario,
        stop,
        task,
    }
}

impl Proxy {
    /// Stop the proxy and read its scenario.
    async fn finish(self) -> (interleave::Recorded, interleave::Scenario) {
        drop(self.stop);
        let recorded = self.task.await.expect("proxy task").expect("proxy result");
        let scenario = interleave::Scenario::load(&self.scenario).expect("read scenario");
        std::fs::remove_file(&self.scenario).ok();
        (recorded, scenario)
    }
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
    let running = start_proxy(app, &seen, 1024).await;
    let proxy = running.addr;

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
    let running = start_proxy(app, &seen, 1024).await;
    let proxy = running.addr;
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
    let running = start_proxy(app, &seen, 10).await;
    let proxy = running.addr;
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
    // Bind a port but never listen on it: a connection is refused, and no
    // other socket can take the port while `gone` lives. (Binding, then
    // closing, let the next bind, such as the proxy's own, get the same
    // port; the proxy then forwarded to itself and hung. Seen on CI.)
    let gone = tokio::net::TcpSocket::new_v4().expect("socket");
    gone.bind("127.0.0.1:0".parse().expect("valid literal address"))
        .expect("bind");
    let gone_addr = gone.local_addr().expect("address");
    let running = start_proxy(gone_addr, &Seen::default(), 1024).await;
    let proxy = running.addr;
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
    let running = start_proxy(app, &seen, 1024).await;
    let proxy = running.addr;
    assert_eq!(
        five_at_once(proxy, &seen).await,
        1,
        "through the proxy, one at a time"
    );
}

#[tokio::test]
async fn each_answered_request_goes_in_the_scenario_with_its_id() {
    let (app, seen) = start_app().await;
    let running = start_proxy(app, &seen, 10).await;
    let proxy = running.addr;
    send(
        proxy,
        b"GET /hello?x=1 HTTP/1.1\r\nHost: shop.test\r\nX-Test: kept\r\nCookie: a=1\r\n\
          Connection: close\r\n\r\n",
    )
    .await;
    // Not UTF-8: stored as hex.
    send(
        proxy,
        b"POST /bin HTTP/1.1\r\nHost: shop.test\r\nContent-Length: 3\r\nConnection: close\r\n\r\n\xff\x00A",
    )
    .await;
    // Over the limit: 413, never forwarded, not recorded, no id used.
    let (status, _, _) = send(
        proxy,
        b"POST /big HTTP/1.1\r\nHost: shop.test\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world",
    )
    .await;
    assert_eq!(status, 413);
    // Chunked: stored as one body.
    send(
        proxy,
        b"POST /chunked HTTP/1.1\r\nHost: shop.test\r\nTransfer-Encoding: chunked\r\n\
          Connection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
    )
    .await;

    // The app saw ids 1, 2, 3 in `current` while each request was at it,
    // and `current` is back to 0 now.
    assert_eq!(*seen.tags.lock().unwrap(), [1, 2, 3]);
    assert_eq!(seen.current.load(Ordering::SeqCst), 0);

    let (recorded, scenario) = running.finish().await;
    assert_eq!(
        recorded,
        interleave::Recorded {
            requests: 3,
            has_login_headers: true
        }
    );
    assert_eq!(scenario.app, app.to_string());
    let r = &scenario.requests;
    assert_eq!(r.len(), 3);
    assert_eq!(
        (r[0].id, r[0].method.as_str(), r[0].path.as_str()),
        (1, "GET", "/hello?x=1")
    );
    assert_eq!(r[0].status, 200);
    let names: Vec<&str> = r[0].headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["host", "x-test", "cookie"],
        "hop-by-hop headers left out"
    );
    assert_eq!((r[1].body.as_str(), r[1].body_hex), ("ff0041", true));
    assert_eq!(
        (r[2].id, r[2].body.as_str(), r[2].body_hex),
        (3, "abc", false)
    );
    assert!(
        r[2].headers.iter().all(|(n, _)| n != "transfer-encoding"),
        "the body is stored whole, so its old framing is not kept"
    );
}

#[tokio::test]
async fn the_scenario_is_on_disk_after_each_request_not_only_at_the_end() {
    let (app, seen) = start_app().await;
    let running = start_proxy(app, &seen, 1024).await;
    for i in 1..=3 {
        send(
            running.addr,
            b"GET /x HTTP/1.1\r\nHost: shop.test\r\nConnection: close\r\n\r\n",
        )
        .await;
        // H2 (D-095): a hard kill now would lose nothing.
        let on_disk = interleave::Scenario::load(&running.scenario).expect("read scenario");
        assert_eq!(on_disk.requests.len(), i);
    }
    running.finish().await;
}

#[tokio::test]
async fn a_driver_that_hangs_up_mid_request_frees_the_turn_and_the_tag() {
    let (app, seen) = start_app().await;
    let running = start_proxy(app, &seen, 1024).await;
    // Send a slow request and hang up while the app works on it.
    let mut stream = TcpStream::connect(running.addr).await.expect("connect");
    stream
        .write_all(b"GET /slow HTTP/1.1\r\nHost: shop.test\r\n\r\n")
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(stream);
    // The next request still gets through (the turn was given back), and the
    // tag it sees is its own.
    let (status, _, _) = tokio::time::timeout(
        Duration::from_secs(5),
        send(
            running.addr,
            b"GET /after HTTP/1.1\r\nHost: shop.test\r\nConnection: close\r\n\r\n",
        ),
    )
    .await
    .expect("not stuck behind the dropped request");
    assert_eq!(status, 200);
    assert_eq!(seen.tags.lock().unwrap().last(), Some(&2));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(seen.current.load(Ordering::SeqCst), 0, "no stale tag left");
    running.finish().await;
}

#[tokio::test]
async fn a_scenario_path_that_cannot_be_written_fails_at_start() {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid address"))
        .await
        .expect("bind proxy");
    let config = interleave::HttpConfig {
        app: "127.0.0.1:9".parse().expect("valid address"),
        max_body: 10,
        scenario: PathBuf::from("/no/such/dir/scenario.yaml"),
    };
    let result = interleave::serve_http(
        listener,
        config,
        interleave::CurrentRequest::default(),
        std::future::pending(),
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn an_app_that_never_answers_does_not_block_the_next_request_forever() {
    let (app, seen) = start_app().await;
    let running = start_proxy(app, &seen, 1024).await;
    // The driver gives up on a stuck request and hangs up.
    let mut stream = TcpStream::connect(running.addr).await.expect("connect");
    stream
        .write_all(b"GET /stuck HTTP/1.1\r\nHost: shop.test\r\n\r\n")
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(stream);
    let (status, _, _) = tokio::time::timeout(
        Duration::from_secs(5),
        send(
            running.addr,
            b"GET /after HTTP/1.1\r\nHost: shop.test\r\nConnection: close\r\n\r\n",
        ),
    )
    .await
    .expect("the next request is not stuck behind the abandoned one");
    assert_eq!(status, 200);
    running.finish().await;
}
