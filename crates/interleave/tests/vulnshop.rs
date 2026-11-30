//! End-to-end tests with the example app: vulnshop (FastAPI) talks to Postgres
//! through the proxy, and the tests check the trace (D-068).
//!
//! Needs the same test Postgres as `passthrough.rs` (`INTERLEAVE_TEST_PG`, `PGUSER`),
//! and a Python with vulnshop's packages:
//!
//! ```text
//! pip install -r examples/vulnshop/requirements.txt
//! export INTERLEAVE_PYTHON=python3   # the default; point it at a venv if needed
//! ```

use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use interleave::{Event, Run};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

const PG_ENV: &str = "INTERLEAVE_TEST_PG";

/// Upper bound for the app to start, and for one HTTP request.
const APP_TIMEOUT: Duration = Duration::from_secs(20);

/// Address of the test Postgres. Fails (never skips) when it is not set (D-026).
fn upstream() -> SocketAddr {
    let value = std::env::var(PG_ENV)
        .unwrap_or_else(|_| panic!("{PG_ENV} is not set; see the top of tests/passthrough.rs"));
    value
        .parse()
        .unwrap_or_else(|e| panic!("{PG_ENV}={value:?} is not host:port: {e}"))
}

/// Start the proxy on a free port. Return its address, the runs it reports,
/// and the connection errors it reports.
async fn start_proxy() -> (SocketAddr, Arc<Mutex<Vec<Event>>>, Arc<Mutex<Vec<String>>>) {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid literal address"))
        .await
        .expect("bind to a free port");
    let addr = listener
        .local_addr()
        .expect("bound listener has an address");
    let (trace, mut receiver) = interleave::trace_channel();
    let runs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&runs);
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            sink.lock().expect("never poisoned").push(event);
        }
    });
    let (errors, mut error_receiver) = interleave::error_channel();
    let error_list = Arc::new(Mutex::new(Vec::new()));
    let error_sink = Arc::clone(&error_list);
    tokio::spawn(async move {
        while let Some(e) = error_receiver.recv().await {
            error_sink
                .lock()
                .expect("never poisoned")
                .push(format!("conn {}: {}", e.conn, e.error));
        }
    });
    // These tasks end when the test's runtime shuts down at the end of the test.
    tokio::spawn(interleave::serve(
        listener,
        upstream(),
        Duration::from_secs(5),
        trace,
        errors,
        std::future::pending(),
    ));
    (addr, runs, error_list)
}

/// A free TCP port for the app. We bind port 0, read the port, and close it.
/// Another program could take the port in between; on a test machine that is rare.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("bind a free port")
        .port()
}

/// Start vulnshop with uvicorn, with DATABASE_URL pointed at the proxy.
/// `kill_on_drop` stops it when the test ends, also on a failure.
fn start_app(proxy: SocketAddr, port: u16) -> Child {
    let python = std::env::var("INTERLEAVE_PYTHON").unwrap_or_else(|_| "python3".into());
    let app_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/vulnshop");
    // No user or database in the URL: libpq reads PGUSER and PGDATABASE, like the other tests.
    let database_url = format!("postgresql://{proxy}");
    Command::new(&python)
        .args(["-m", "uvicorn", "--app-dir", app_dir, "app:app"])
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .env("DATABASE_URL", database_url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap_or_else(|e| panic!("could not run {python:?}: {e}"))
}

/// Send one HTTP/1.1 request and return (status code, body). We write the request
/// by hand: the tests need only a status and a small JSON body, so no HTTP crate yet.
async fn http(port: u16, method: &str, path: &str) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let text = String::from_utf8_lossy(&response);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("not an HTTP response: {text:?}"));
    Ok((status, body.to_string()))
}

/// Wait until the app answers `GET /health`. Fail with the app's stderr if it
/// exits first or does not answer within `APP_TIMEOUT`.
async fn wait_until_ready(app: Child, port: u16) -> Child {
    let mut app = app;
    let start = tokio::time::Instant::now();
    loop {
        if let Ok((200, _)) = http(port, "GET", "/health").await {
            return app;
        }
        let exited = app.try_wait().expect("can poll the child").is_some();
        if exited || start.elapsed() > APP_TIMEOUT {
            app.start_kill().ok();
            let out = app.wait_with_output().await.expect("can collect output");
            panic!(
                "vulnshop did not start (exited: {exited}). Install its packages with \
                 `pip install -r examples/vulnshop/requirements.txt`, or set INTERLEAVE_PYTHON.\n\
                 stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// (connection, SQL) for each simple Query in the trace.
fn queries(runs: &Mutex<Vec<Event>>) -> Vec<(u64, String)> {
    let runs = runs.lock().expect("never poisoned");
    runs.iter()
        .map(|e| match &e.run {
            Run::Query { sql } => (e.conn, sql.clone()),
            Run::Execute { sql, .. } => panic!("expected only simple queries, got execute {sql:?}"),
        })
        .collect()
}

#[tokio::test]
async fn health_goes_through_the_proxy_and_is_traced() {
    let (proxy, runs, errors) = start_proxy().await;
    let port = free_port();
    let _app = wait_until_ready(start_app(proxy, port), port).await;

    // The readiness check already called /health. Forget its lines, then call once more.
    tokio::time::sleep(Duration::from_millis(200)).await;
    runs.lock().expect("never poisoned").clear();
    let (status, body) = http(port, "GET", "/health").await.expect("app answers");
    assert_eq!((status, body.as_str()), (200, r#"{"ok":true}"#));

    // psycopg wraps the request's SQL in a transaction: BEGIN, SELECT 1, COMMIT,
    // all on one pooled connection. The proxy sends a run right after it forwards
    // the message, so the last line can arrive a moment after the HTTP answer.
    for _ in 0..500 {
        if runs.lock().expect("never poisoned").len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let got = queries(&runs);
    let sql: Vec<_> = got.iter().map(|(_, sql)| sql.as_str()).collect();
    assert_eq!(sql, ["BEGIN", "SELECT 1", "COMMIT"]);
    assert!(
        got.iter().all(|(conn, _)| *conn == got[0].0),
        "one request uses one connection: {got:?}"
    );
    assert_eq!(
        *errors.lock().expect("never poisoned"),
        Vec::<String>::new()
    );
}
