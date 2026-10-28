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
//! (`PGUSER`, `PGPASSWORD`, `PGDATABASE`), which `psql` and `pgbench` read themselves.

use std::net::SocketAddr;
use std::process::Output;
use std::time::Duration;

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

/// Start the proxy on a free port and return the address the app should use.
async fn start_proxy() -> SocketAddr {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid literal address"))
        .await
        .expect("bind to a free port");
    let addr = listener
        .local_addr()
        .expect("bound listener has an address");
    // The task ends when the test's runtime shuts down at the end of the test.
    tokio::spawn(interleave::serve(listener, upstream()));
    addr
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
    let addr = start_proxy().await;
    let out = run("psql", addr, &["-X", "-tA", "-c", "SELECT 1"]).await;
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
}

#[tokio::test]
async fn pgbench_8_clients() {
    let addr = start_proxy().await;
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
    let addr = start_proxy().await;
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
    let addr = start_proxy().await;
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
    let addr = start_proxy().await;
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
    let addr = start_proxy().await;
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
