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

/// Run a Postgres client tool against `addr`. Fail the test with its output on error,
/// and kill it if it runs longer than `CLIENT_TIMEOUT`.
async fn run(tool: &str, addr: SocketAddr, args: &[&str]) -> Output {
    let child = Command::new(tool)
        .args(["-h", &addr.ip().to_string(), "-p", &addr.port().to_string()])
        .args(args)
        // If the timeout fires, dropping the future kills the child process.
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(CLIENT_TIMEOUT, child)
        .await
        .unwrap_or_else(|_| panic!("{tool} {args:?} took longer than {CLIENT_TIMEOUT:?}"))
        .unwrap_or_else(|e| panic!("could not run {tool} (is it on PATH?): {e}"));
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
