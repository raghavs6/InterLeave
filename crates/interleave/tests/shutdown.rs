//! Shutdown tests (phase 1, step 11): Ctrl-C and SIGTERM stop the proxy, close
//! open connections, and flush the whole trace.
//!
//! Needs the test Postgres, like `passthrough.rs` (INTERLEAVE_TEST_PG, PGUSER).

use std::net::SocketAddr;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

fn upstream() -> SocketAddr {
    let value = std::env::var("INTERLEAVE_TEST_PG")
        .expect("INTERLEAVE_TEST_PG is not set; see tests/passthrough.rs");
    value.parse().expect("INTERLEAVE_TEST_PG is host:port")
}

/// A fresh path in the temp directory for one test's trace file.
fn temp_trace(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "interleave-{name}-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after 1970")
            .as_nanos()
    ))
}

/// Connect with tokio-postgres. The returned task ends when the connection closes.
async fn connect(addr: SocketAddr) -> (tokio_postgres::Client, tokio::task::JoinHandle<()>) {
    let user = std::env::var("PGUSER").unwrap_or_else(|_| "postgres".into());
    let config = format!("host={} port={} user={user}", addr.ip(), addr.port());
    let (client, connection) = tokio_postgres::connect(&config, tokio_postgres::NoTls)
        .await
        .unwrap_or_else(|e| panic!("tokio-postgres connects to {addr}: {e}"));
    let io = tokio::spawn(async move {
        let _ = connection.await;
    });
    (client, io)
}

/// Run psql against `addr` and require success.
async fn psql(addr: SocketAddr, args: &[&str]) {
    let out = Command::new("psql")
        .args([
            "-X",
            "-h",
            &addr.ip().to_string(),
            "-p",
            &addr.port().to_string(),
        ])
        .args(args)
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(20), out)
        .await
        .expect("psql finished in time")
        .expect("run psql");
    assert!(
        out.status.success(),
        "psql {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Start the real `interleave` binary (`subcommand` is `proxy` or `record`) on a
/// free port, run 3 statements through it, keep one more connection open, send
/// `signal`, and check the result.
#[cfg(unix)]
async fn signal_flushes_the_whole_trace(subcommand: &str, signal: &str) {
    let trace = temp_trace(&format!("{subcommand}-{signal}"));
    let mut proxy = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .args([subcommand, "--listen", "127.0.0.1:0", "--upstream"])
        .arg(upstream().to_string())
        .arg("--trace")
        .arg(&trace)
        // Record mode's HTTP half also needs a free port (D-078).
        .args(if subcommand == "record" {
            vec![
                "--http-listen".into(),
                "127.0.0.1:0".into(),
                "--scenario".into(),
                trace.with_extension("yaml").into_os_string(),
            ]
        } else {
            vec![]
        })
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start interleave");
    let mut stderr = BufReader::new(proxy.stderr.take().expect("stderr is piped")).lines();
    // The proxy prints "interleave: listening on ADDR, upstream ..." once it is bound.
    let addr: SocketAddr = loop {
        let line = tokio::time::timeout(Duration::from_secs(5), stderr.next_line())
            .await
            .expect("proxy started in time")
            .expect("read proxy stderr")
            .expect("proxy printed its address before it exited");
        if let Some(rest) = line.strip_prefix("interleave: listening on ") {
            let addr = rest.split(',').next().expect("split has a first part");
            break addr.parse().expect("the printed address parses");
        }
    };

    psql(addr, &["-c", "SELECT 1", "-c", "SELECT 2"]).await;
    psql(addr, &["-c", "SELECT 3"]).await;
    // An app's pooled connection, idle and open when the signal comes.
    let (client, open_conn) = connect(addr).await;

    let pid = proxy.id().expect("proxy is running").to_string();
    let kill = Command::new("kill")
        .args([&format!("-{signal}"), &pid])
        .status()
        .await
        .expect("run kill");
    assert!(kill.success());
    let status = tokio::time::timeout(Duration::from_secs(5), proxy.wait())
        .await
        .expect("proxy stopped within 5 s")
        .expect("wait for proxy");
    assert!(status.success(), "proxy exit status: {status}");

    // The open connection was closed by the proxy.
    tokio::time::timeout(Duration::from_secs(5), open_conn)
        .await
        .expect("the open connection was closed")
        .expect("connection task");
    assert!(client.is_closed());

    let mut rest = Vec::new();
    while let Ok(Some(line)) = stderr.next_line().await {
        rest.push(line);
    }
    assert!(
        rest.iter()
            .any(|l| l.starts_with("interleave: stopped; wrote 3 trace lines")),
        "stderr after the signal: {rest:?}"
    );

    if subcommand == "record" {
        // psql went straight to the SQL half, so no request was at the app:
        // 3 untagged statements, and an empty scenario (D-091).
        assert!(
            rest.iter()
                .any(|l| l.starts_with("interleave: 3 of 3 statements came while no request")),
            "stderr after the signal: {rest:?}"
        );
        let scenario = interleave::Scenario::load(&trace.with_extension("yaml")).expect("scenario");
        let _ = std::fs::remove_file(trace.with_extension("yaml"));
        assert!(scenario.requests.is_empty());
    }
    let text = std::fs::read_to_string(&trace).expect("read trace file");
    let _ = std::fs::remove_file(&trace);
    let sql: Vec<String> = text
        .lines()
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
            value["sql"].as_str().expect("sql is a string").to_owned()
        })
        .collect();
    assert_eq!(sql, ["SELECT 1", "SELECT 2", "SELECT 3"]);
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_flushes_the_whole_trace() {
    signal_flushes_the_whole_trace("proxy", "TERM").await;
}

#[cfg(unix)]
#[tokio::test]
async fn sigint_flushes_the_whole_trace() {
    signal_flushes_the_whole_trace("proxy", "INT").await;
}

/// Phase 3: `record` runs the same SQL proxy, with the same flags, trace and
/// clean shutdown (D-077); one signal also stops its HTTP half (D-080).
#[cfg(unix)]
#[tokio::test]
async fn record_runs_the_sql_proxy() {
    signal_flushes_the_whole_trace("record", "INT").await;
}

#[tokio::test]
async fn serve_stops_on_shutdown_with_open_connection() {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid literal address"))
        .await
        .expect("bind to a free port");
    let addr = listener
        .local_addr()
        .expect("bound listener has an address");
    let trace = temp_trace("serve");
    let (sender, events) = interleave::trace_channel();
    let writer = interleave::spawn_writer(&trace, events).expect("create trace file");
    let (errors, mut failed) = interleave::error_channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(interleave::serve(
        listener,
        upstream(),
        Duration::from_secs(5),
        sender,
        interleave::CurrentRequest::default(),
        None,
        errors,
        async {
            let _ = stopped.await;
        },
    ));

    let (client, open_conn) = connect(addr).await;
    client.simple_query("SELECT 'before'").await.expect("query");
    stop.send(()).expect("serve is still running");
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .expect("serve returned within 1 s")
        .expect("serve task")
        .expect("serve result");
    // serve dropped every trace sender, so the writer ends and reports its count.
    let lines = writer.await.expect("writer task").expect("writer result");
    assert_eq!(lines.lines, 1);
    tokio::time::timeout(Duration::from_secs(5), open_conn)
        .await
        .expect("the open connection was closed")
        .expect("connection task");
    // An aborted connection is not an error.
    assert!(failed.try_recv().is_err(), "no connection error expected");
    let _ = std::fs::remove_file(&trace);
}

/// A signal during `attack` gives no verdict, so it must not look like a pass
/// in CI: exit 2 (D-123). Here the app never comes up; the signal comes while
/// `attack` waits for it.
#[cfg(unix)]
#[tokio::test]
async fn a_signal_during_attack_exits_2() {
    let base = temp_trace("attack-signal");
    let candidates = base.with_extension("json");
    let scenario = base.with_extension("yaml");
    std::fs::write(
        &candidates,
        r#"{"version":3,"candidates":[],"skipped":{"untagged":0,"no_scenario":[],"unparsed":[]}}"#,
    )
    .expect("write candidates");
    std::fs::write(
        &scenario,
        "version: 1\napp: 127.0.0.1:9\nrequests: []\ninvariants: []\n",
    )
    .expect("write scenario");
    let mut attack = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .args(["attack", "--listen", "127.0.0.1:0", "--upstream"])
        .arg(upstream().to_string())
        // A real login: the guard and the claim run before the wait for the
        // app (port 9 never answers), so the signal lands during that wait.
        .arg("--db")
        .arg(format!(
            "host={} port={} user=postgres dbname=postgres",
            upstream().ip(),
            upstream().port()
        ))
        .args(["--app", "127.0.0.1:9"])
        .arg("--candidates")
        .arg(&candidates)
        .arg("--scenario")
        .arg(&scenario)
        .arg("--trace")
        .arg(&base)
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start interleave attack");
    let mut stderr = BufReader::new(attack.stderr.take().expect("stderr is piped")).lines();
    loop {
        let line = tokio::time::timeout(Duration::from_secs(5), stderr.next_line())
            .await
            .expect("attack started in time")
            .expect("read stderr")
            .expect("attack printed its address before it exited");
        if line.starts_with("interleave: listening on ") {
            break;
        }
    }
    let pid = attack.id().expect("attack is running").to_string();
    let kill = Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .await
        .expect("run kill");
    assert!(kill.success());
    let mut rest = Vec::new();
    while let Ok(Some(line)) = stderr.next_line().await {
        rest.push(line);
    }
    let status = tokio::time::timeout(Duration::from_secs(5), attack.wait())
        .await
        .expect("attack stopped within 5 s")
        .expect("wait for attack");
    assert_eq!(status.code(), Some(2), "{rest:?}");
    assert!(
        rest.iter()
            .any(|l| l.contains("stopped by a signal before the verdict")),
        "{rest:?}"
    );
}
