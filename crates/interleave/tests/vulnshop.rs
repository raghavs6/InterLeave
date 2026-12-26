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
    start_proxy_tagged(interleave::CurrentRequest::default()).await
}

/// Like `start_proxy`, with statements tagged from `current` (record mode).
async fn start_proxy_tagged(
    current: interleave::CurrentRequest,
) -> (SocketAddr, Arc<Mutex<Vec<Event>>>, Arc<Mutex<Vec<String>>>) {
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
        current,
        None,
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

const APP_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/vulnshop");

fn python() -> String {
    std::env::var("INTERLEAVE_PYTHON").unwrap_or_else(|_| "python3".into())
}

/// Build `<db>_template` from vulnshop's schema and seed, and a fresh `<db>` from it,
/// with `reset.py` straight on the test Postgres (D-069). Each test uses its own `db`,
/// so tests that run at the same time do not reset each other's data.
async fn fresh_db(db: &str) {
    let pg = upstream();
    let run = Command::new(python())
        .args([&format!("{APP_DIR}/reset.py"), "--template", "--db", db])
        .env("PGHOST", pg.ip().to_string())
        .env("PGPORT", pg.port().to_string())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(APP_TIMEOUT, run)
        .await
        .expect("reset.py finishes in time")
        .expect("can run reset.py");
    assert!(
        out.status.success(),
        "reset.py --db {db} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Start vulnshop with uvicorn, with DATABASE_URL pointed at the proxy.
/// `db` names the database; `None` leaves it to libpq (PGDATABASE, then the user name).
/// `kill_on_drop` stops it when the test ends, also on a failure.
/// stderr goes to a file, not a pipe: nobody reads a pipe while the test runs, so
/// an app that logs a lot (one traceback per failed request) fills it and freezes.
fn start_app(proxy: SocketAddr, port: u16, db: Option<&str>) -> Child {
    let python = python();
    let app_dir = APP_DIR;
    // No user in the URL: libpq reads PGUSER, like the other tests.
    let database_url = match db {
        Some(db) => format!("postgresql://{proxy}/{db}"),
        None => format!("postgresql://{proxy}"),
    };
    let log = std::fs::File::create(stderr_path(port))
        .unwrap_or_else(|e| panic!("can create the app's stderr file: {e}"));
    Command::new(&python)
        .args(["-m", "uvicorn", "--app-dir", app_dir, "app:app"])
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .env("DATABASE_URL", database_url)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap_or_else(|e| panic!("could not run {python:?}: {e}"))
}

/// Where `start_app` writes the app's stderr. The port makes the name unique per test.
fn stderr_path(port: u16) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("interleave-vulnshop-{port}.stderr"))
}

/// Send one HTTP/1.1 request and return (status code, body). We write the request
/// by hand: the tests need only a status and a small JSON body, so no HTTP crate yet.
/// A request that takes longer than `APP_TIMEOUT` is an error, so a stuck app fails
/// the test instead of hanging it.
async fn http(port: u16, method: &str, path: &str) -> std::io::Result<(u16, String)> {
    tokio::time::timeout(APP_TIMEOUT, http_no_timeout(port, method, path))
        .await
        .unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{method} {path}: no answer within {APP_TIMEOUT:?}"),
            ))
        })
}

async fn http_no_timeout(port: u16, method: &str, path: &str) -> std::io::Result<(u16, String)> {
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
        let last = http(port, "GET", "/health").await;
        if let Ok((200, _)) = last {
            return app;
        }
        let exited = app.try_wait().expect("can poll the child").is_some();
        if exited || start.elapsed() > APP_TIMEOUT {
            app.start_kill().ok();
            app.wait().await.ok();
            let stderr = std::fs::read_to_string(stderr_path(port)).unwrap_or_default();
            panic!(
                "vulnshop did not start (exited: {exited}, last /health: {last:?}). Install its \
                 packages with `pip install -r examples/vulnshop/requirements.txt`, or set \
                 INTERLEAVE_PYTHON.\nstderr: {stderr}"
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
    let _app = wait_until_ready(start_app(proxy, port, None), port).await;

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

/// (kind, SQL) of a run, for comparing with expected lists.
fn kind_and_sql(run: &Run) -> (&'static str, String) {
    match run {
        Run::Query { sql } => ("query", sql.clone()),
        Run::Execute { sql, .. } => ("execute", sql.clone()),
    }
}

/// Send one request, and return its status and the runs it caused, in order.
/// Call only when no other request is running, so every new run belongs to this one.
async fn traced(
    port: u16,
    runs: &Mutex<Vec<Event>>,
    path: &str,
) -> (u16, Vec<(&'static str, String)>) {
    runs.lock().expect("never poisoned").clear();
    let (status, body) = http(port, "POST", path).await.expect("app answers");
    assert!(status == 200 || status == 409, "{path}: {status} {body}");
    // The transaction ends before the app answers. Its last line can arrive a moment
    // after the answer, because the proxy reports a run right after it forwards it.
    for _ in 0..500 {
        let done =
            runs.lock().expect("never poisoned").iter().any(
                |e| matches!(&e.run, Run::Query { sql } if sql == "COMMIT" || sql == "ROLLBACK"),
            );
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let got = runs
        .lock()
        .expect("never poisoned")
        .iter()
        .map(|e| kind_and_sql(&e.run))
        .collect();
    (status, got)
}

/// Build an expected list from short lines: "Q sql" for a simple Query, "E sql" for an Execute.
fn expected(lines: &[&str]) -> Vec<(&'static str, String)> {
    lines
        .iter()
        .map(|line| match line.split_once(' ') {
            Some(("Q", sql)) => ("query", sql.to_string()),
            Some(("E", sql)) => ("execute", sql.to_string()),
            _ => panic!("bad expected line {line:?}"),
        })
        .collect()
}

/// (request, expected status, expected runs, table that the racy pattern reads
/// and writes), for the 10 requests in order, starting from a fresh database.
#[allow(clippy::type_complexity)]
fn endpoint_cases() -> Vec<(
    &'static str,
    u16,
    Vec<(&'static str, String)>,
    Option<&'static str>,
)> {
    vec![
        (
            "/redeem?code=SAVE10",
            200,
            expected(&[
                "Q BEGIN",
                "E SELECT used FROM coupons WHERE code = $1",
                "E INSERT INTO redemptions (code) VALUES ($1)",
                "E UPDATE coupons SET used = true WHERE code = $1",
                "Q COMMIT",
            ]),
            Some("coupons"),
        ),
        // Refused: the app raises inside the transaction, so psycopg rolls it back.
        (
            "/redeem?code=SAVE10",
            409,
            expected(&[
                "Q BEGIN",
                "E SELECT used FROM coupons WHERE code = $1",
                "Q ROLLBACK",
            ]),
            None,
        ),
        (
            "/redeem_safe?code=SAFE10",
            200,
            expected(&[
                "Q BEGIN",
                "E SELECT used FROM coupons WHERE code = $1",
                "E INSERT INTO redemptions_safe (code) VALUES ($1)",
                "E UPDATE coupons SET used = true WHERE code = $1",
                "Q COMMIT",
            ]),
            None,
        ),
        (
            "/buy?product=1",
            200,
            expected(&[
                "Q BEGIN",
                "E SELECT stock FROM products WHERE id = $1",
                "E UPDATE products SET stock = $1 WHERE id = $2",
                "E INSERT INTO orders (product_id) VALUES ($1)",
                "Q COMMIT",
            ]),
            Some("products"),
        ),
        (
            "/buy_safe?product=2",
            200,
            expected(&[
                "Q BEGIN",
                "E SELECT stock FROM products WHERE id = $1 FOR UPDATE",
                "E UPDATE products SET stock = $1 WHERE id = $2",
                "E INSERT INTO orders (product_id) VALUES ($1)",
                "Q COMMIT",
            ]),
            None,
        ),
        (
            "/transfer?src=1&dst=2&amount=60",
            200,
            expected(&[
                "Q BEGIN",
                "E SELECT balance FROM accounts WHERE id = $1",
                "E UPDATE accounts SET balance = $1 WHERE id = $2",
                "E UPDATE accounts SET balance = balance + $1 WHERE id = $2",
                "Q COMMIT",
            ]),
            Some("accounts"),
        ),
        // No read before the write: nothing for the analyzer to flag.
        (
            "/transfer_safe?src=3&dst=4&amount=60",
            200,
            expected(&[
                "Q BEGIN",
                "E UPDATE accounts SET balance = balance - $1 WHERE id = $2 AND balance >= $3",
                "E UPDATE accounts SET balance = balance + $1 WHERE id = $2",
                "Q COMMIT",
            ]),
            None,
        ),
        (
            "/oncall/leave?doctor=1",
            200,
            expected(&[
                "Q BEGIN",
                "E SELECT shift FROM doctors WHERE id = $1",
                "E SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
                "E UPDATE doctors SET on_call = false WHERE id = $1",
                "Q COMMIT",
            ]),
            Some("doctors"),
        ),
        (
            "/oncall/leave_safe?doctor=3",
            200,
            expected(&[
                "Q BEGIN",
                "Q SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "E SELECT shift FROM doctors WHERE id = $1",
                "E SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
                "E UPDATE doctors SET on_call = false WHERE id = $1",
                "Q COMMIT",
            ]),
            None,
        ),
        (
            "/oncall/leave_safe?doctor=4",
            409,
            expected(&[
                "Q BEGIN",
                "Q SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "E SELECT shift FROM doctors WHERE id = $1",
                "E SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
                "Q ROLLBACK",
            ]),
            None,
        ),
    ]
}

/// The pattern the analyzer will look for (phase 4): a SELECT that reads `table`,
/// and after it an UPDATE or INSERT that writes `table`.
fn reads_then_writes(trace: &[(&'static str, String)], table: &str) -> bool {
    let read = trace
        .iter()
        .position(|(_, sql)| sql.starts_with("SELECT") && sql.contains(&format!("FROM {table} ")));
    let write = trace.iter().rposition(|(_, sql)| {
        sql.starts_with(&format!("UPDATE {table} "))
            || sql.starts_with(&format!("INSERT INTO {table} "))
    });
    matches!((read, write), (Some(r), Some(w)) if r < w)
}

#[tokio::test]
async fn every_endpoint_has_its_sql_in_the_trace() {
    fresh_db("vulnshop_test_trace").await;
    let (proxy, runs, errors) = start_proxy().await;
    let port = free_port();
    let _app = wait_until_ready(start_app(proxy, port, Some("vulnshop_test_trace")), port).await;

    let cases = endpoint_cases();
    for (path, want_status, want_runs, racy_table) in cases {
        let (status, got) = traced(port, &runs, path).await;
        assert_eq!(status, want_status, "{path}");
        assert_eq!(got, want_runs, "{path}");
        if let Some(table) = racy_table {
            assert!(
                reads_then_writes(&got, table),
                "{path} should read, then write {table}"
            );
        }
    }
    assert_eq!(
        *errors.lock().expect("never poisoned"),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn two_requests_at_once_go_through_the_proxy() {
    fresh_db("vulnshop_test_pair").await;
    let (proxy, runs, errors) = start_proxy().await;
    let port = free_port();
    let _app = wait_until_ready(start_app(proxy, port, Some("vulnshop_test_pair")), port).await;

    // FOR UPDATE: the second request waits at its read for the first one's row lock,
    // through the proxy. Both must finish (no hang), and exactly one buys the last item.
    runs.lock().expect("never poisoned").clear();
    let (a, b) = tokio::join!(
        http(port, "POST", "/buy_safe?product=2"),
        http(port, "POST", "/buy_safe?product=2")
    );
    let mut statuses = [a.expect("answer").0, b.expect("answer").0];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);

    // The two requests ran on two different proxied connections at the same time.
    let reads: std::collections::HashSet<u64> = runs
        .lock()
        .expect("never poisoned")
        .iter()
        .filter(|e| matches!(&e.run, Run::Execute { sql, .. } if sql.contains("FOR UPDATE")))
        .map(|e| e.conn)
        .collect();
    assert_eq!(reads.len(), 2, "two requests, two connections: {reads:?}");
    assert_eq!(
        *errors.lock().expect("never poisoned"),
        Vec::<String>::new()
    );
}

/// Phase 3: record vulnshop's 10 requests through `interleave record`'s two
/// halves. Each statement carries the id of the request that sent it, each
/// request's statements are exactly its D-074 list, and `scenario.yaml` lists
/// the 10 requests in order (D-076, D-090, D-095).
#[tokio::test]
async fn record_tags_every_statement_and_writes_the_scenario() {
    fresh_db("vulnshop_test_record").await;
    let current = interleave::CurrentRequest::default();
    let (proxy, runs, errors) = start_proxy_tagged(current.clone()).await;
    let port = free_port();
    let _app = wait_until_ready(start_app(proxy, port, Some("vulnshop_test_record")), port).await;
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid literal address"))
        .await
        .expect("bind to a free port");
    let record_port = listener.local_addr().expect("bound").port();
    let scenario_path = std::env::temp_dir().join(format!(
        "interleave-record-{}-{}.yaml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after 1970")
            .as_nanos()
    ));
    let config = interleave::HttpConfig {
        app: ([127, 0, 0, 1], port).into(),
        max_body: 1024 * 1024,
        scenario: scenario_path.clone(),
    };
    tokio::spawn(interleave::serve_http(
        listener,
        config,
        current,
        std::future::pending(),
    ));
    // The readiness checks went straight to the app; forget their lines.
    tokio::time::sleep(Duration::from_millis(200)).await;
    runs.lock().expect("never poisoned").clear();

    let cases = endpoint_cases();
    for (path, want_status, _, _) in &cases {
        let (status, body) = http(record_port, "POST", path).await.expect("answer");
        assert_eq!(status, *want_status, "{path}: {body}");
    }
    // A line can reach the test a moment after its answer; its tag was taken
    // when the statement was forwarded, so it is right anyway.
    let total: usize = cases.iter().map(|(_, _, want, _)| want.len()).sum();
    for _ in 0..500 {
        if runs.lock().expect("never poisoned").len() >= total {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let events = std::mem::take(&mut *runs.lock().expect("never poisoned"));
    assert_eq!(events.len(), total, "no extra and no missing statements");
    for (i, (path, _, want, _)) in cases.iter().enumerate() {
        let id = i as u64 + 1;
        let got: Vec<_> = events
            .iter()
            .filter(|e| e.request == Some(id))
            .map(|e| kind_and_sql(&e.run))
            .collect();
        assert_eq!(&got, want, "request {id} ({path})");
    }
    assert_eq!(
        *errors.lock().expect("never poisoned"),
        Vec::<String>::new()
    );

    let scenario = interleave::Scenario::load(&scenario_path).expect("read scenario.yaml");
    std::fs::remove_file(&scenario_path).ok();
    assert_eq!(scenario.app, format!("127.0.0.1:{port}"));
    let got: Vec<_> = scenario
        .requests
        .iter()
        .map(|r| {
            (
                r.id,
                r.method.as_str(),
                r.path.as_str(),
                r.status,
                r.body.as_str(),
            )
        })
        .collect();
    let want: Vec<_> = cases
        .iter()
        .enumerate()
        .map(|(i, (path, status, _, _))| (i as u64 + 1, "POST", *path, *status, ""))
        .collect();
    assert_eq!(got, want);
}

/// Phase 4, end to end with the real binary: `interleave record` records
/// vulnshop's 10 requests into real files, then `interleave analyze` reads
/// them. Every planted bug is a candidate, `/transfer_safe` (no read) is
/// not, and the other safe twins carry their protection label (D-102..D-110).
/// Record vulnshop's 10 requests (`endpoint_cases`) with the real
/// `interleave record` binary into `trace` and `scenario`, on database `db`.
#[cfg(unix)]
async fn record_vulnshop(db: &str, trace: &std::path::Path, scenario: &std::path::Path) {
    use tokio::io::AsyncBufReadExt;

    let (http_port, app_port) = (free_port(), free_port());
    let mut record = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .args(["record", "--listen", "127.0.0.1:0", "--upstream"])
        .arg(upstream().to_string())
        .arg("--trace")
        .arg(trace)
        .args(["--http-listen", &format!("127.0.0.1:{http_port}")])
        .args(["--app", &format!("127.0.0.1:{app_port}")])
        .arg("--scenario")
        .arg(scenario)
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start interleave record");
    let mut stderr =
        tokio::io::BufReader::new(record.stderr.take().expect("stderr is piped")).lines();
    // It prints "interleave: listening on ADDR, upstream ..." once bound.
    let sql: SocketAddr = loop {
        let line = tokio::time::timeout(Duration::from_secs(5), stderr.next_line())
            .await
            .expect("record started in time")
            .expect("read stderr")
            .expect("record printed its address before it exited");
        if let Some(rest) = line.strip_prefix("interleave: listening on ") {
            break rest
                .split(',')
                .next()
                .expect("has a first part")
                .parse()
                .expect("address");
        }
    };
    // Keep reading stderr so the pipe never fills.
    tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });
    let _app = wait_until_ready(start_app(sql, app_port, Some(db)), app_port).await;

    for (path, want_status, _, _) in endpoint_cases() {
        let (status, body) = http(http_port, "POST", path).await.expect("answer");
        assert_eq!(status, want_status, "{path}: {body}");
    }
    let pid = record.id().expect("record is running").to_string();
    let kill = Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .await
        .expect("run kill");
    assert!(kill.success());
    let status = tokio::time::timeout(Duration::from_secs(5), record.wait())
        .await
        .expect("record stopped within 5 s")
        .expect("wait for record");
    assert!(status.success(), "record exit status: {status}");
}

#[cfg(unix)]
#[tokio::test]
async fn analyze_finds_every_planted_bug_in_a_recording() {
    fresh_db("vulnshop_test_analyze").await;
    let dir = std::env::temp_dir().join(format!("interleave-analyze-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let (trace, scenario, out) = (
        dir.join("trace.jsonl"),
        dir.join("scenario.yaml"),
        dir.join("candidates.json"),
    );
    record_vulnshop("vulnshop_test_analyze", &trace, &scenario).await;

    let analyze = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("analyze")
        .arg("--trace")
        .arg(&trace)
        .arg("--scenario")
        .arg(&scenario)
        .arg("--out")
        .arg(&out)
        .output()
        .await
        .expect("run interleave analyze");
    let stdout = String::from_utf8_lossy(&analyze.stdout);
    assert!(
        analyze.status.success(),
        "analyze failed: {}",
        String::from_utf8_lossy(&analyze.stderr)
    );
    let found: interleave::Candidates =
        serde_json::from_str(&std::fs::read_to_string(&out).expect("read candidates.json"))
            .expect("candidates.json parses");
    std::fs::remove_dir_all(&dir).ok();

    let got: Vec<_> = found
        .candidates
        .iter()
        .map(|c| {
            let labels = serde_json::to_value(&c.protection).expect("labels serialize");
            (
                c.request,
                c.path.as_str(),
                c.table.as_str(),
                labels.to_string(),
                c.gateable,
            )
        })
        .collect();
    let want = vec![
        (1, "/redeem?code=SAVE10", "coupons", "[]".to_string(), true),
        (3, "/redeem_safe?code=SAFE10", "coupons", "[]".into(), true),
        (4, "/buy?product=1", "products", "[]".into(), true),
        (
            5,
            "/buy_safe?product=2",
            "products",
            r#"["for_update"]"#.into(),
            true,
        ),
        (
            6,
            "/transfer?src=1&dst=2&amount=60",
            "accounts",
            "[]".into(),
            true,
        ),
        (8, "/oncall/leave?doctor=1", "doctors", "[]".into(), true),
        (
            9,
            "/oncall/leave_safe?doctor=3",
            "doctors",
            r#"["serializable"]"#.into(),
            true,
        ),
    ];
    assert_eq!(got, want, "summary:\n{stdout}");
    // The hold points: right after each request's read of the table.
    let holds: Vec<_> = found
        .candidates
        .iter()
        .map(|c| c.read.sql.as_str())
        .collect();
    assert_eq!(
        holds,
        [
            "SELECT used FROM coupons WHERE code = $1",
            "SELECT used FROM coupons WHERE code = $1",
            "SELECT stock FROM products WHERE id = $1",
            "SELECT stock FROM products WHERE id = $1 FOR UPDATE",
            "SELECT balance FROM accounts WHERE id = $1",
            "SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
            "SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
        ]
    );
    // The app's readiness checks ran before any request: untagged, counted.
    assert!(found.skipped.untagged > 0);
    assert_eq!(found.skipped.no_scenario, Vec::<u64>::new());
    assert_eq!(found.skipped.unparsed.len(), 0);
}

/// Run one invariant from `scenario.example.yaml` on `db`, straight to Postgres.
async fn invariant(db: &str, sql: &str) -> bool {
    let pg = upstream();
    let config = format!(
        "host={} port={} user=postgres dbname={db}",
        pg.ip(),
        pg.port()
    );
    let (client, connection) = tokio_postgres::connect(&config, tokio_postgres::NoTls)
        .await
        .expect("connect to the test database");
    tokio::spawn(connection);
    client
        .query_one(sql, &[])
        .await
        .expect("run the invariant")
        .get(0)
}

/// Record vulnshop into `dir`, add the example invariants, run analyze.
/// Returns (scenario path, candidates path, the invariants block).
#[cfg(unix)]
async fn record_and_analyze(
    db: &str,
    dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let (trace, scenario, candidates) = (
        dir.join("trace.jsonl"),
        dir.join("scenario.yaml"),
        dir.join("candidates.json"),
    );
    record_vulnshop(db, &trace, &scenario).await;
    // The scenario's invariants, written by hand (D-010).
    let invariants = std::fs::read_to_string(format!("{APP_DIR}/scenario.example.yaml"))
        .expect("read the example scenario");
    let invariants =
        invariants[invariants.find("\ninvariants:").expect("invariants") + 1..].to_string();
    let recorded = std::fs::read_to_string(&scenario).expect("read the scenario");
    std::fs::write(&scenario, recorded.replace("invariants: []\n", &invariants))
        .expect("write the invariants");
    let analyze = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("analyze")
        .arg("--trace")
        .arg(&trace)
        .arg("--scenario")
        .arg(&scenario)
        .arg("--out")
        .arg(&candidates)
        .output()
        .await
        .expect("run interleave analyze");
    assert!(
        analyze.status.success(),
        "{}",
        String::from_utf8_lossy(&analyze.stderr)
    );
    (scenario, candidates, invariants)
}

/// Run `interleave attack` on vulnshop (fresh data) at a start spread.
/// Returns the exit code, stdout and report.json.
#[cfg(unix)]
async fn attack_vulnshop(
    db: &str,
    dir: &std::path::Path,
    scenario: &std::path::Path,
    candidates: &std::path::Path,
    spread: &str,
) -> (Option<i32>, String, serde_json::Value) {
    let pg = upstream();
    let dsn = format!(
        "host={} port={} user=postgres dbname={db}",
        pg.ip(),
        pg.port()
    );
    fresh_db(db).await;
    let (sql_port, app_port) = (free_port(), free_port());
    let report = dir.join(format!("report-{spread}.json"));
    let attack = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .args(["attack", "--listen", &format!("127.0.0.1:{sql_port}")])
        .arg("--upstream")
        .arg(pg.to_string())
        .args(["--db", &dsn])
        .args(["--app", &format!("127.0.0.1:{app_port}")])
        .arg("--candidates")
        .arg(candidates)
        .arg("--scenario")
        .arg(scenario)
        .arg("--trace")
        .arg(dir.join("attack-trace.jsonl"))
        .arg("--report-json")
        .arg(&report)
        .arg("--report-md")
        .arg(dir.join("report.md"))
        .args(["--spread-ms", spread, "--app-wait", "20"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start interleave attack");
    // Give the proxy a moment to bind; the app's pool connects at start.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _app = start_app(([127, 0, 0, 1], sql_port).into(), app_port, Some(db));
    let out = tokio::time::timeout(Duration::from_secs(120), attack.wait_with_output())
        .await
        .expect("attack finished within 120 s")
        .expect("attack ran");
    let stdout = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = serde_json::from_str(&std::fs::read_to_string(&report).expect("read report.json"))
        .expect("report.json is JSON");
    (out.status.code(), stdout, json)
}

/// (endpoint without query, verdict, release) per candidate.
fn verdicts(json: &serde_json::Value) -> Vec<(String, String, String)> {
    json["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|c| {
            let path = c["path"].as_str().unwrap_or_default();
            let endpoint = path.split('?').next().unwrap_or_default().to_string();
            (
                endpoint,
                c["verdict"].as_str().unwrap_or_default().to_string(),
                c["gated"]["release"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

fn triples(want: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    want.iter()
        .map(|(e, v, r)| (e.to_string(), v.to_string(), r.to_string()))
        .collect()
}

/// Phase 6, end to end with the real binaries: record vulnshop, analyze,
/// then `interleave attack` judges each candidate (D-121..D-125). Three runs
/// (start spreads 0, 50 and 100 ms). Every run: `/redeem`, `/buy` and
/// `/transfer` are race bugs; every safe twin is safe; `/oncall/leave` is
/// safe too, because two copies of one doctor cannot break the rota (D-118).
/// The exit code is 1, and the data is back at its start state afterwards.
#[cfg(unix)]
#[tokio::test]
async fn attack_proves_each_planted_bug_on_every_run() {
    let db = "vulnshop_test_attack";
    fresh_db(db).await;
    let dir = std::env::temp_dir().join(format!("interleave-attack-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let (scenario, candidates, invariants) = record_and_analyze(db, &dir).await;
    for spread in ["0", "50", "100"] {
        let (code, stdout, json) = attack_vulnshop(db, &dir, &scenario, &candidates, spread).await;
        assert_eq!(
            code,
            Some(1),
            "spread {spread}: a race bug exits 1\n{stdout}"
        );
        let want = triples(&[
            ("/redeem", "race", "second_copy"),
            ("/redeem_safe", "safe", "lock_wait"),
            ("/buy", "race", "second_copy"),
            ("/buy_safe", "safe", "lock_wait"),
            ("/transfer", "race", "second_copy"),
            ("/oncall/leave", "safe", "second_copy"),
            ("/oncall/leave_safe", "safe", "second_copy"),
        ]);
        assert_eq!(verdicts(&json), want, "spread {spread}:\n{stdout}");
        // Each race is proved by its own invariant, and is its own finding.
        for c in json["candidates"].as_array().expect("candidates") {
            if c["verdict"] == "race" {
                assert_eq!(
                    c["proof"]["invariants_failed"].as_array().map(Vec::len),
                    Some(1),
                    "spread {spread}: {c}"
                );
            }
        }
        assert_eq!(
            json["findings"].as_array().map(Vec::len),
            Some(3),
            "{stdout}"
        );
        // The attack put the start data back and dropped its copy.
        for line in invariants.lines().filter_map(|l| l.strip_prefix("- ")) {
            let sql = line.trim_matches('"');
            assert!(invariant(db, sql).await, "spread {spread}: {sql}");
        }
        assert!(
            !invariant(
                db,
                "SELECT count(*) > 0 FROM pg_namespace WHERE nspname = 'interleave_snapshot'"
            )
            .await
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Phase 7 (D-131, D-132): write skew needs two different doctors. Pair
/// `/oncall/leave?doctor=1` with a hand-added `doctor=2` request, and the
/// safe twin's `doctor=3` with the recorded `doctor=4`. The racy pair breaks
/// the rota invariant; the SERIALIZABLE twin matches one serial order.
#[cfg(unix)]
#[tokio::test]
async fn hand_named_pairs_find_write_skew() {
    let db = "vulnshop_test_pairs";
    fresh_db(db).await;
    let dir = std::env::temp_dir().join(format!("interleave-pairs-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let (scenario_path, candidates, _) = record_and_analyze(db, &dir).await;
    let mut scenario = interleave::Scenario::load(&scenario_path).expect("load the scenario");
    let id_of = |s: &interleave::Scenario, path: &str| {
        s.requests
            .iter()
            .find(|r| r.path == path)
            .map(|r| r.id)
            .unwrap_or_else(|| panic!("{path} was recorded"))
    };
    let (one, three, four) = (
        id_of(&scenario, "/oncall/leave?doctor=1"),
        id_of(&scenario, "/oncall/leave_safe?doctor=3"),
        id_of(&scenario, "/oncall/leave_safe?doctor=4"),
    );
    let mut two = scenario
        .requests
        .iter()
        .find(|r| r.id == one)
        .expect("doctor 1")
        .clone();
    two.id = 1000;
    two.path = "/oncall/leave?doctor=2".into();
    scenario.requests.push(two);
    for r in &mut scenario.requests {
        if r.id == one {
            r.pair_with = Some(1000);
        }
        if r.id == three {
            r.pair_with = Some(four);
        }
    }
    scenario
        .save(&scenario_path)
        .await
        .expect("save the scenario");

    let (code, stdout, json) = attack_vulnshop(db, &dir, &scenario_path, &candidates, "0").await;
    assert_eq!(code, Some(1), "{stdout}");
    let got: Vec<_> = verdicts(&json)
        .into_iter()
        .filter(|(e, _, _)| e.starts_with("/oncall"))
        .collect();
    assert_eq!(
        got,
        triples(&[
            ("/oncall/leave", "race", "second_copy"),
            ("/oncall/leave_safe", "safe", "second_copy"),
        ]),
        "{stdout}"
    );
    let leave = json["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .find(|c| c["path"] == "/oncall/leave?doctor=1")
        .expect("the racy candidate");
    assert_eq!(leave["pair_with"], 1000, "{leave}");
    assert_eq!(leave["serial"].as_array().map(Vec::len), Some(4), "{leave}");
    assert_eq!(
        leave["proof"]["invariants_failed"][0],
        "SELECT count(*) >= 1 FROM doctors WHERE shift = 'racy' AND on_call"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Phase 8, the whole tool in one command (D-135..D-139): `interleave run`
/// with vulnshop's own `interleave.yaml` (only ports, paths and the database
/// changed for the test). It starts the app itself, records with
/// `record_demo.py`, analyzes and attacks. Every planted bug is a race,
/// including the write skew, which needs no hand-named pair: the recording
/// has both doctors, and the attack pairs them by route. Every safe twin is
/// safe, the exit code is 1, and the data is back at its start state.
#[cfg(unix)]
#[tokio::test]
async fn run_finds_every_planted_bug_from_the_example_settings() {
    let db = "vulnshop_test_run";
    fresh_db(db).await;
    let dir = std::env::temp_dir().join(format!("interleave-run-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let example = std::fs::read_to_string(format!("{APP_DIR}/interleave.yaml"))
        .expect("read the example settings");
    let pg = upstream();
    let python = python();
    let (app_port, proxy_port, recorder_port) = (free_port(), free_port(), free_port());
    let mut text = String::new();
    for line in example.lines() {
        let line = if line.starts_with("database:") {
            format!("database: postgresql://postgres@{pg}/{db}")
        } else if line.trim_start().starts_with("command:") {
            format!("  command: {python} -m uvicorn --app-dir {APP_DIR} app:app --port {app_port}")
        } else if line.trim_start().starts_with("address:") {
            format!("  address: 127.0.0.1:{app_port}")
        } else if line.starts_with("record:") {
            format!("record: {python} {APP_DIR}/record_demo.py")
        } else {
            line.to_string()
        };
        text += &line;
        text.push('\n');
    }
    text += &format!(
        "proxy: 127.0.0.1:{proxy_port}\nrecorder: 127.0.0.1:{recorder_port}\nout: {}\n",
        dir.display()
    );
    let config = dir.join("interleave.yaml");
    std::fs::write(&config, &text).expect("write the settings");

    let run = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("run")
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(180), run)
        .await
        .expect("run finished within 180 s")
        .expect("run ran");
    let output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "a race bug exits 1\n{output}");
    let json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("report.json")).expect("read report.json"),
    )
    .expect("report.json is JSON");
    let got: Vec<_> = verdicts(&json)
        .into_iter()
        .map(|(e, v, _)| (e, v))
        .collect();
    let want: Vec<_> = [
        ("/redeem", "race"),
        ("/redeem_safe", "safe"),
        ("/buy", "race"),
        ("/buy_safe", "safe"),
        ("/transfer", "race"),
        ("/oncall/leave", "race"),
        ("/oncall/leave_safe", "safe"),
    ]
    .iter()
    .map(|(e, v)| (e.to_string(), v.to_string()))
    .collect();
    assert_eq!(got, want, "{output}");
    assert_eq!(
        json["findings"].as_array().map(Vec::len),
        Some(4),
        "{output}"
    );
    // The plain result names both requests of a paired race (D-146).
    let stdout = String::from_utf8_lossy(&out.stdout);
    let result = stdout
        .lines()
        .find(|l| l.starts_with("RESULT:"))
        .unwrap_or_default();
    assert!(result.contains("found 4 race bugs"), "{output}");
    assert!(
        result.contains("/oncall/leave?doctor=1, paired with request"),
        "{result}"
    );
    // The recording stays out of git (D-145).
    assert_eq!(
        std::fs::read_to_string(dir.join(".gitignore"))
            .ok()
            .as_deref(),
        Some("*\n")
    );
    // The data is back, the saved copy is gone, and the app was stopped.
    assert!(invariant(db, "SELECT count(*) = 0 FROM redemptions").await);
    assert!(
        invariant(
            db,
            "SELECT count(*) = 2 FROM doctors WHERE shift = 'racy' AND on_call"
        )
        .await
    );
    assert!(
        !invariant(
            db,
            "SELECT count(*) > 0 FROM pg_namespace WHERE nspname = 'interleave_snapshot'"
        )
        .await
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", app_port))
            .await
            .is_err(),
        "the app was stopped"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// An app that starts for the record step but crashes when it is started
/// again for the attack: `interleave run` must say so at once, not after
/// `app.wait_seconds` (here 120 s), and still put the data back.
#[cfg(unix)]
#[tokio::test]
async fn run_reports_an_app_that_crashes_on_its_second_start_at_once() {
    let db = "vulnshop_test_run_crash";
    fresh_db(db).await;
    let dir = std::env::temp_dir().join(format!("interleave-run-crash-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let flag = dir.join("started-once");
    let pg = upstream();
    let python = python();
    let (app_port, proxy_port, recorder_port) = (free_port(), free_port(), free_port());
    let text = format!(
        "version: 1
database: postgresql://postgres@{pg}/{db}
app:
  command: \"if [ -e {flag} ]; then echo crash >&2; exit 3; fi; touch {flag}; exec {python} -m uvicorn --app-dir {APP_DIR} app:app --port {app_port}\"
  address: 127.0.0.1:{app_port}
  wait_seconds: 120
record: {python} {APP_DIR}/record_demo.py
proxy: 127.0.0.1:{proxy_port}
recorder: 127.0.0.1:{recorder_port}
out: {out}
",
        flag = flag.display(),
        out = dir.display()
    );
    let config = dir.join("interleave.yaml");
    std::fs::write(&config, &text).expect("write the settings");
    let run = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("run")
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("run gave up well before app.wait_seconds")
        .expect("run ran");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("the app exited"), "{stderr}");
    assert!(stderr.contains("app-attack.log"), "{stderr}");
    assert!(invariant(db, "SELECT count(*) = 0 FROM redemptions").await);
    std::fs::remove_dir_all(&dir).ok();
}

/// A request that needs data an earlier recorded request made (D-142): the
/// recording creates coupon NEW1, then redeems it. The attack must rebuild
/// the data `/redeem` saw (replay the create first); from the start data
/// alone, NEW1 does not exist and no race can show.
#[cfg(unix)]
#[tokio::test]
async fn run_replays_the_earlier_requests_a_candidate_depends_on() {
    let db = "vulnshop_test_run_prefix";
    fresh_db(db).await;
    let dir = std::env::temp_dir().join(format!("interleave-run-prefix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let driver = dir.join("drive.py");
    std::fs::write(
        &driver,
        "import os, urllib.request\n\
         base = os.environ['INTERLEAVE_URL']\n\
         for path in ['/coupons?code=NEW1', '/redeem?code=NEW1']:\n\
         \x20   urllib.request.urlopen(urllib.request.Request(base + path, data=b'', method='POST'))\n",
    )
    .expect("write the driver");
    let pg = upstream();
    let python = python();
    let (app_port, proxy_port, recorder_port) = (free_port(), free_port(), free_port());
    let text = format!(
        "version: 1
database: postgresql://postgres@{pg}/{db}
app:
  command: {python} -m uvicorn --app-dir {APP_DIR} app:app --port {app_port}
  address: 127.0.0.1:{app_port}
record: {python} {driver}
invariants:
  - \"SELECT count(*) <= 1 FROM redemptions WHERE code = 'NEW1'\"
proxy: 127.0.0.1:{proxy_port}
recorder: 127.0.0.1:{recorder_port}
out: {out}
",
        driver = driver.display(),
        out = dir.display()
    );
    let config = dir.join("interleave.yaml");
    std::fs::write(&config, &text).expect("write the settings");
    let run = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("run")
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .expect("run finished in time")
        .expect("run ran");
    let output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{output}");
    let json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("report.json")).expect("read report.json"),
    )
    .expect("report.json is JSON");
    let got: Vec<_> = verdicts(&json)
        .into_iter()
        .map(|(e, v, _)| (e, v))
        .collect();
    assert_eq!(
        got,
        [("/redeem".to_string(), "race".to_string())],
        "{output}"
    );
    // The start data is back: NEW1 is gone again, and so are both copies.
    assert!(invariant(db, "SELECT count(*) = 0 FROM coupons WHERE code = 'NEW1'").await);
    assert!(
        !invariant(
            db,
            "SELECT count(*) > 0 FROM pg_namespace WHERE nspname LIKE 'interleave_snapshot%'"
        )
        .await
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A database that does not look like a test copy (here: a table with more
/// rows than test data has) stops the run before anything changes (D-143):
/// exit 2, the app never starts, no saved copy is made.
#[cfg(unix)]
#[tokio::test]
async fn run_refuses_a_database_that_does_not_look_like_a_test_copy() {
    let db = "vulnshop_test_run_guard";
    fresh_db(db).await;
    let pg = upstream();
    let (client, connection) = tokio_postgres::connect(
        &format!(
            "host={} port={} user=postgres dbname={db}",
            pg.ip(),
            pg.port()
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect to the test database");
    tokio::spawn(connection);
    client
        .batch_execute(
            "CREATE TABLE big AS SELECT g AS id FROM generate_series(1, 150000) g; ANALYZE big;",
        )
        .await
        .expect("make a big table");
    let dir = std::env::temp_dir().join(format!("interleave-run-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let flag = dir.join("app-started");
    let (app_port, proxy_port, recorder_port) = (free_port(), free_port(), free_port());
    let text = format!(
        "version: 1
database: postgresql://postgres@{pg}/{db}
app:
  command: \"touch {flag}; sleep 30\"
  address: 127.0.0.1:{app_port}
proxy: 127.0.0.1:{proxy_port}
recorder: 127.0.0.1:{recorder_port}
out: {out}
",
        flag = flag.display(),
        out = dir.display()
    );
    let config = dir.join("interleave.yaml");
    std::fs::write(&config, &text).expect("write the settings");
    let run = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("run")
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("run stops at once")
        .expect("run ran");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("stopped before changing anything"),
        "{stderr}"
    );
    assert!(
        stderr.contains("table big has about 150000 rows"),
        "{stderr}"
    );
    assert!(!flag.exists(), "the app was started");
    assert!(
        invariant(
            db,
            "SELECT NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname LIKE 'interleave_snapshot%')"
        )
        .await
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// An app left running by a killed run still answers at app.address: the
/// new run must stop instead of recording and attacking that old process.
#[cfg(unix)]
#[tokio::test]
async fn run_refuses_when_something_already_answers_at_the_app_address() {
    let db = "vulnshop_test_run_busy";
    fresh_db(db).await;
    let old_app = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let app_addr = old_app.local_addr().expect("addr");
    let dir = std::env::temp_dir().join(format!("interleave-run-busy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let flag = dir.join("app-started");
    let pg = upstream();
    let (proxy_port, recorder_port) = (free_port(), free_port());
    let text = format!(
        "version: 1
database: postgresql://postgres@{pg}/{db}
app:
  command: \"touch {flag}; sleep 30\"
  address: {app_addr}
proxy: 127.0.0.1:{proxy_port}
recorder: 127.0.0.1:{recorder_port}
out: {out}
",
        flag = flag.display(),
        out = dir.display()
    );
    let config = dir.join("interleave.yaml");
    std::fs::write(&config, &text).expect("write the settings");
    let run = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("run")
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("run stops at once")
        .expect("run ran");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("already answers at app.address"),
        "{stderr}"
    );
    assert!(!flag.exists(), "the app was started");
    drop(old_app);
    std::fs::remove_dir_all(&dir).ok();
}
