//! End-to-end tests: real `psql` and `pgbench` through the proxy to a real Postgres.
//!
//! Needs a running Postgres (a test database only, never production):
//!
//! ```text
//! docker compose -f docker-compose.test.yml up -d
//! export INTERLEAVE_TEST_PG=127.0.0.1:55432
//! export PGUSER=postgres
//! cargo test
//! ```
//!
//! User, password and database come from the standard libpq env vars
//! (`PGUSER`, `PGPASSWORD`, `PGDATABASE`), which `psql`, `pgbench` and psycopg
//! read themselves.
//!
//! The psycopg test also needs Python with psycopg (D-053):
//!
//! ```text
//! pip install -r crates/interleave/tests/drivers/requirements.txt
//! export INTERLEAVE_PYTHON=python3   # the default; point it at a venv if needed
//! ```

use std::net::SocketAddr;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use interleave::{Event, Run};
use tokio::process::Command;

const PG_ENV: &str = "INTERLEAVE_TEST_PG";

/// Upper bound for one client run. A broken proxy can drop replies, and then the
/// client waits forever; this turns that hang into a test failure.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Address of the test Postgres. Fails (never skips) when it is not set,
/// so a green run always means the tests really ran.
fn upstream() -> SocketAddr {
    let value = std::env::var(PG_ENV).unwrap_or_else(|_| {
        panic!(
            "{PG_ENV} is not set. Start a test Postgres (docker compose -f docker-compose.test.yml up -d) \
             and set {PG_ENV}=127.0.0.1:55432 and PGUSER=postgres"
        )
    });
    value
        .parse()
        .unwrap_or_else(|e| panic!("{PG_ENV}={value:?} is not host:port: {e}"))
}

/// Startup time limit in tests. Short, so the idle test below proves that it
/// does not apply after login.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(1);

/// Every statement run and every connection error the proxy reported,
/// collected by tasks in the test.
struct Events {
    runs: Arc<Mutex<Vec<Event>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl Events {
    /// Wait until at least `n` runs have arrived (or 5 s pass), then return all of them.
    /// The proxy sends a run right after it forwards the message, so the last runs
    /// can arrive a moment after the client exits.
    async fn at_least(&self, n: usize) -> Vec<Run> {
        for _ in 0..500 {
            if self.runs.lock().expect("collector never panics").len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let events = self.runs.lock().expect("collector never panics");
        events.iter().map(|e| e.run.clone()).collect()
    }

    /// The connection errors reported so far, as text.
    fn errors(&self) -> Vec<String> {
        self.errors.lock().expect("collector never panics").clone()
    }
}

/// Start the proxy on a free port. Return the address the app should use, and the
/// runs it reports. The collector drains the channel, so the proxy never waits on it.
async fn start_proxy() -> (SocketAddr, Events) {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid literal address"))
        .await
        .expect("bind to a free port");
    let addr = listener
        .local_addr()
        .expect("bound listener has an address");
    let (trace, mut receiver) = interleave::trace_channel();
    let collected = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&collected);
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            sink.lock()
                .expect("test thread never panics while holding it")
                .push(event);
        }
    });
    let (errors, mut error_receiver) = interleave::error_channel();
    let error_list = Arc::new(Mutex::new(Vec::new()));
    let error_sink = Arc::clone(&error_list);
    tokio::spawn(async move {
        while let Some(e) = error_receiver.recv().await {
            error_sink
                .lock()
                .expect("test thread never panics while holding it")
                .push(format!("conn {}: {}", e.conn, e.error));
        }
    });
    // These tasks end when the test's runtime shuts down at the end of the test.
    tokio::spawn(interleave::serve(
        listener,
        upstream(),
        STARTUP_TIMEOUT,
        trace,
        interleave::CurrentRequest::default(),
        None,
        errors,
        std::future::pending(), // never shuts down; the test's runtime ends it
    ));
    (
        addr,
        Events {
            runs: collected,
            errors: error_list,
        },
    )
}

/// Start a Postgres client tool against `addr`, with `kill_on_drop` so a timeout
/// or a failed test never leaves it running.
fn client(tool: &str, addr: SocketAddr, args: &[&str]) -> Command {
    let mut cmd = Command::new(tool);
    cmd.args(["-h", &addr.ip().to_string(), "-p", &addr.port().to_string()])
        .args(args)
        .kill_on_drop(true);
    cmd
}

/// Run a client tool to the end, within `CLIENT_TIMEOUT`, and return its output.
async fn output(tool: &str, addr: SocketAddr, args: &[&str]) -> Output {
    tokio::time::timeout(CLIENT_TIMEOUT, client(tool, addr, args).output())
        .await
        .unwrap_or_else(|_| panic!("{tool} {args:?} took longer than {CLIENT_TIMEOUT:?}"))
        .unwrap_or_else(|e| panic!("could not run {tool} (is it on PATH?): {e}"))
}

/// Like `output`, and fail the test with the tool's output if it did not succeed.
async fn run(tool: &str, addr: SocketAddr, args: &[&str]) -> Output {
    let out = output(tool, addr, args).await;
    assert!(
        out.status.success(),
        "{tool} {args:?} failed: {}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[tokio::test]
async fn psql_select_1() {
    let (addr, _) = start_proxy().await;
    let out = run("psql", addr, &["-X", "-tA", "-c", "SELECT 1"]).await;
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
}

#[tokio::test]
async fn pgbench_8_clients() {
    let (addr, _) = start_proxy().await;
    run("pgbench", addr, &["-i", "-q"]).await;
    // A fixed count (8 clients x 50) gives the same work and an exact total on every run.
    let out = run("pgbench", addr, &["-c", "8", "-j", "2", "-t", "50"]).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("number of transactions actually processed: 400/400"),
        "unexpected pgbench output:\n{stdout}"
    );
    assert!(
        stdout.contains("number of failed transactions: 0 "),
        "pgbench reported failures:\n{stdout}"
    );
}

#[tokio::test]
async fn psql_sslmode_require_is_refused() {
    let (addr, _) = start_proxy().await;
    // sslmode=require: psql must fail, because the proxy answers N to SSLRequest.
    let out = output("psql", addr, &["-X", "-c", "SELECT 1", "sslmode=require"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "psql should fail, got: {stderr}");
    assert!(
        stderr.contains("server does not support SSL"),
        "unexpected psql error: {stderr}"
    );
}

#[tokio::test]
async fn ctrl_c_cancels_query_through_proxy() {
    let (addr, _) = start_proxy().await;
    let mut psql = client("psql", addr, &["-X", "-c", "SELECT pg_sleep(30)"]);
    let child = psql
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start psql");
    let pid = child.id().expect("running child has a pid");
    // Give psql time to log in and send the query.
    tokio::time::sleep(Duration::from_secs(1)).await;
    // SIGINT is what Ctrl-C sends. psql reacts by sending a CancelRequest on a new connection.
    let kill = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .await
        .expect("run kill");
    assert!(kill.success());
    // Without a working cancel, psql would sleep for 30 s and hit the timeout below.
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("psql ends within 10 s after Ctrl-C")
        .expect("wait for psql");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("canceling statement due to user request"),
        "unexpected psql error: {stderr}"
    );
}

#[tokio::test]
async fn ten_megabyte_row() {
    let (addr, _) = start_proxy().await;
    // One DataRow message of about 10 MB: its body is streamed through in pieces.
    let out = run(
        "psql",
        addr,
        &["-X", "-tA", "-c", "SELECT repeat('x', 10000000)"],
    )
    .await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim_end().len(), 10_000_000);
    assert!(stdout.trim_end().bytes().all(|b| b == b'x'));
}

#[tokio::test]
async fn copy_in_and_out_round_trip() {
    let (addr, _) = start_proxy().await;
    // COPY FROM STDIN sends CopyData messages app -> Postgres; COPY TO STDOUT sends
    // them Postgres -> app. Both must survive framing unchanged.
    let script = "\
        DROP TABLE IF EXISTS il_copy_test;\n\
        CREATE TABLE il_copy_test (n int, s text);\n\
        COPY il_copy_test FROM STDIN;\n\
        1\tone\n\
        2\ttwo\n\
        3\tthree\n\
        \\.\n\
        COPY il_copy_test TO STDOUT;\n\
        DROP TABLE il_copy_test;\n";
    let mut psql = client("psql", addr, &["-X", "-q", "-v", "ON_ERROR_STOP=1"]);
    let mut child = psql
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start psql");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    tokio::io::AsyncWriteExt::write_all(&mut stdin, script.as_bytes())
        .await
        .expect("write script to psql");
    drop(stdin); // end of input: psql runs the script and exits
    let out = tokio::time::timeout(CLIENT_TIMEOUT, child.wait_with_output())
        .await
        .expect("psql finishes in time")
        .expect("wait for psql");
    assert!(out.status.success(), "psql failed: {out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "1\tone\n2\ttwo\n3\tthree\n"
    );
}

#[tokio::test]
async fn trace_has_exactly_the_sql_psql_sent() {
    // The D-035 guard: a framing or decoding bug changes or loses these strings.
    let (addr, events) = start_proxy().await;
    let sent = [
        "SELECT 1",
        "SELECT 'it''s', 'é', '\u{1F600}'",
        "SELECT 3 AS \"x y\"",
    ];
    let mut args = vec!["-X", "-q"];
    for sql in &sent {
        args.extend(["-c", sql]);
    }
    run("psql", addr, &args).await;
    let runs = events.at_least(sent.len()).await;
    let expected: Vec<Run> = sent
        .iter()
        .map(|sql| Run::Query {
            sql: sql.to_string(),
        })
        .collect();
    assert_eq!(runs, expected);
}

#[tokio::test]
async fn trace_has_every_prepared_run() {
    let (addr, events) = start_proxy().await;
    // Own database: pgbench_8_clients runs `pgbench -i` at the same time, and two
    // inits in one database drop each other's tables.
    let db = "il_prepared_test";
    let drop = format!("DROP DATABASE IF EXISTS {db}");
    let create = format!("CREATE DATABASE {db}");
    run("psql", addr, &["-X", "-q", "-c", &drop, "-c", &create]).await;
    run("pgbench", addr, &["-i", "-q", "-n", db]).await;
    // 2 clients x 25 transactions x 7 statements, all through Bind and Execute.
    let bench = ["-M", "prepared", "-n", "-c", "2", "-t", "25", db];
    run("pgbench", addr, &bench).await;
    let executes = |runs: &[Run]| {
        runs.iter()
            .filter(|r| matches!(r, Run::Execute { .. }))
            .count()
    };
    let runs = events.at_least(350).await;
    assert_eq!(executes(&runs), 350);
    // Wait a little longer: there must be no extra runs either.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(executes(&events.at_least(0).await), 350);
}

/// Kind and SQL of a run, without the statement name: names are each driver's
/// own choice and change between versions (D-054).
fn kind_and_sql(run: &Run) -> (&'static str, &str) {
    match run {
        Run::Query { sql } => ("query", sql),
        Run::Execute { sql, .. } => ("execute", sql),
    }
}

/// The prepared statement name of an Execute run ("" is the unnamed statement).
fn statement_name(run: &Run) -> &str {
    match run {
        Run::Execute { statement, .. } => statement,
        Run::Query { .. } => panic!("expected an Execute run, got {run:?}"),
    }
}

#[tokio::test]
async fn tokio_postgres_runs_are_traced() {
    let (addr, events) = start_proxy().await;
    let user = std::env::var("PGUSER").unwrap_or_else(|_| "postgres".into());
    let config = format!("host={} port={} user={user}", addr.ip(), addr.port());
    let (client, connection) = tokio_postgres::connect(&config, tokio_postgres::NoTls)
        .await
        .expect("tokio-postgres connects through the proxy");
    // The connection future does the socket I/O; it ends when `client` is dropped.
    let io = tokio::spawn(connection);

    let row = client
        .query_one("SELECT $1::int + 1", &[&41i32])
        .await
        .expect("query with a binary value");
    assert_eq!(row.get::<_, i32>(0), 42);
    let stmt = client.prepare("SELECT $1::text").await.expect("prepare");
    for i in 0..3 {
        client
            .query(&stmt, &[&format!("v{i}")])
            .await
            .expect("run prepared");
    }
    // Started together: the driver pipelines them, in an order of its choosing.
    let (a, b, c) = tokio::join!(
        client.query_one("SELECT 1::int", &[]),
        client.query_one("SELECT 2::int", &[]),
        client.query_one("SELECT 3::int", &[]),
    );
    for (row, want) in [(a, 1), (b, 2), (c, 3)] {
        assert_eq!(row.expect("pipelined query").get::<_, i32>(0), want);
    }
    client
        .batch_execute("SELECT 'simple'; SELECT 'two'")
        .await
        .expect("simple query with two statements");
    drop(client);
    io.await.expect("connection task").expect("clean close");

    let runs = events.at_least(8).await;
    assert_eq!(runs.len(), 8, "runs: {runs:?}");
    let pairs: Vec<_> = runs.iter().map(kind_and_sql).collect();
    assert_eq!(pairs[0], ("execute", "SELECT $1::int + 1"));
    assert_eq!(pairs[1..4], [("execute", "SELECT $1::text"); 3]);
    let mut group = pairs[4..7].to_vec();
    group.sort();
    assert_eq!(
        group,
        [
            ("execute", "SELECT 1::int"),
            ("execute", "SELECT 2::int"),
            ("execute", "SELECT 3::int")
        ]
    );
    // One Query message holds both statements; the analyzer splits them later.
    assert_eq!(pairs[7], ("query", "SELECT 'simple'; SELECT 'two'"));
    // tokio-postgres names every statement.
    assert!(runs[..7].iter().all(|r| !statement_name(r).is_empty()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(events.errors(), Vec::<String>::new());
}

#[tokio::test]
async fn psycopg_runs_are_traced() {
    let (addr, events) = start_proxy().await;
    let python = std::env::var("INTERLEAVE_PYTHON").unwrap_or_else(|_| "python3".into());
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/drivers/psycopg_script.py"
    );
    let child = Command::new(&python)
        .args([script, &addr.port().to_string()])
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(CLIENT_TIMEOUT, child)
        .await
        .unwrap_or_else(|_| panic!("psycopg script took longer than {CLIENT_TIMEOUT:?}"))
        .unwrap_or_else(|e| {
            panic!(
                "could not run {python:?}: {e}. Install Python and \
                 `pip install -r crates/interleave/tests/drivers/requirements.txt`, \
                 or set INTERLEAVE_PYTHON to a Python that has psycopg"
            )
        });
    assert!(
        out.status.success(),
        "psycopg script failed: {}\nstderr: {}\n(needs psycopg: \
         pip install -r crates/interleave/tests/drivers/requirements.txt)",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let runs = events.at_least(16).await;
    let pairs: Vec<_> = runs.iter().map(kind_and_sql).collect();
    let mut expected = vec![
        ("query", "BEGIN"),
        ("query", "SELECT 1"),
        ("execute", "SELECT $1::int + 1"),
    ];
    expected.extend([("execute", "SELECT $1::text"); 6]);
    expected.extend([("execute", "SELECT $1::int * 2"); 3]); // the pipeline
    expected.extend([("execute", "SELECT $1::int"); 3]); // executemany
    expected.push(("query", "COMMIT"));
    assert_eq!(pairs, expected);
    // psycopg uses the unnamed statement 5 times, then prepares a named one.
    let names: Vec<_> = runs[3..9].iter().map(statement_name).collect();
    assert!(names[..5].iter().all(|n| n.is_empty()), "names: {names:?}");
    assert!(!names[5].is_empty(), "names: {names:?}");
}

/// Connect with tokio-postgres to `addr` (the proxy, or Postgres itself).
/// The connection task ends when the returned client is dropped.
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

/// How many server processes have `application_name = app`, asked of Postgres
/// directly (not through the proxy).
async fn backends_named(side: &tokio_postgres::Client, app: &str) -> i64 {
    side.query_one(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1",
        &[&app],
    )
    .await
    .expect("query pg_stat_activity")
    .get(0)
}

/// Poll `backends_named` until it equals `want`, for at most 5 s. Returns the last count.
async fn wait_for_backends(side: &tokio_postgres::Client, app: &str, want: i64) -> i64 {
    let mut count = -1;
    for _ in 0..100 {
        count = backends_named(side, app).await;
        if count == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    count
}

#[tokio::test]
async fn tokio_postgres_close_is_not_an_error() {
    // The step 9 "Broken pipe": a program that uses tokio-postgres returns from
    // main. Its runtime stops, so tokio-postgres sends Close, Sync and Terminate
    // and the socket closes without reading the answers. That is a normal close
    // (D-057). This runs that program shape on its own runtime in its own thread.
    let (addr, events) = start_proxy().await;
    for _ in 0..3 {
        let program = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build a runtime");
            runtime.block_on(async {
                let (client, _io) = connect(addr).await;
                let stmt = client.prepare("SELECT $1::text").await.expect("prepare");
                client.query(&stmt, &[&"v"]).await.expect("run");
            });
            // `runtime` is dropped here, like the end of `#[tokio::main]`.
        });
        tokio::task::spawn_blocking(move || program.join())
            .await
            .expect("join task")
            .expect("program thread");
    }
    // Give the proxy a moment to finish its side of each connection.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(events.errors(), Vec::<String>::new());
}

#[tokio::test]
async fn client_killed_mid_query_frees_postgres() {
    let (addr, _) = start_proxy().await;
    let (side, _side_io) = connect(upstream()).await;
    let app = "il_kill_test";
    let mut psql = client("psql", addr, &["-X", "-c", "SELECT pg_sleep(2)"]);
    psql.env("PGAPPNAME", app);
    let mut child = psql.spawn().expect("start psql");
    assert_eq!(
        wait_for_backends(&side, app, 1).await,
        1,
        "psql never reached Postgres"
    );
    child.kill().await.expect("kill psql"); // SIGKILL: no Terminate message
    // The proxy closes its Postgres socket. Postgres sees that when pg_sleep ends
    // and its answer cannot be delivered, and it ends that server process.
    assert_eq!(
        wait_for_backends(&side, app, 0).await,
        0,
        "the server process of the killed client is still there after 5 s"
    );
}

#[tokio::test]
async fn postgres_drop_mid_transaction_reaches_client() {
    let (addr, events) = start_proxy().await;
    let (side, _side_io) = connect(upstream()).await;
    let app = "il_term_test";
    let mut psql = client(
        "psql",
        addr,
        &[
            "-X",
            "-c",
            "BEGIN",
            "-c",
            "SELECT pg_sleep(10)",
            "-c",
            "COMMIT",
        ],
    );
    psql.env("PGAPPNAME", app)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = psql.spawn().expect("start psql");
    // Wait until psql is inside pg_sleep, then end its server process.
    let mut sleeping = false;
    for _ in 0..100 {
        let row = side
            .query_one(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE application_name = $1 AND query = 'SELECT pg_sleep(10)'",
                &[&app],
            )
            .await
            .expect("query pg_stat_activity");
        if row.get::<_, i64>(0) == 1 {
            sleeping = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(sleeping, "psql never started pg_sleep");
    side.execute(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1",
        &[&app],
    )
    .await
    .expect("pg_terminate_backend");

    // psql must see the real Postgres error at once, not wait out the 10 s sleep.
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("psql did not exit within 5 s of the drop")
        .expect("psql output");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "psql should fail; stderr: {stderr}");
    assert!(
        stderr.contains("terminating connection due to administrator command"),
        "stderr: {stderr}"
    );
    // Postgres closed the session after its error. That is a normal end for the proxy.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(events.errors(), Vec::<String>::new());
}

#[tokio::test]
async fn idle_after_login_is_not_closed() {
    // The startup timeout covers only the startup phase (D-058). A pooled
    // connection may sit idle much longer.
    let (addr, events) = start_proxy().await;
    let (client, _io) = connect(addr).await;
    tokio::time::sleep(STARTUP_TIMEOUT * 2).await;
    let row = client
        .query_one("SELECT 1::int", &[])
        .await
        .expect("query after idling past the startup timeout");
    assert_eq!(row.get::<_, i32>(0), 1);
    assert_eq!(events.errors(), Vec::<String>::new());
}
