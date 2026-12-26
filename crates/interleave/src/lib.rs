//! interLeave: a Postgres proxy that finds race bugs in web backends.
//!
//! The proxy logic lives in this library so that tests in `tests/` can call it.
//! `main.rs` only parses flags and calls into here.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

mod analyze;
mod attack;
mod decode;
mod frame;
mod gate;
mod http;
mod locks;
pub mod run;
mod safety;
mod scenario;
pub mod session;
mod snapshot;
mod startup;
mod trace;
mod track;
mod verdict;

// What `main.rs` and the tests use. Everything else stays inside the crate.
pub use analyze::{Candidates, analyze, analyze_files, summary};
pub use attack::run as run_attack;
pub use attack::wait_for_app;
pub use gate::Gate;
pub use http::{HttpConfig, Recorded, serve_http};
pub use scenario::Scenario;
pub use snapshot::{Db, Snapshot};
pub use trace::{CurrentRequest, Event, Written, channel as trace_channel, spawn_writer};
pub use track::Run;
pub use verdict::{Report, summary as report_summary};

use frame::Direction;
use gate::BackendPid;
use startup::FirstMessage;
use trace::TraceSender;

/// Command-line interface for the `interleave` program.
#[derive(Debug, Parser)]
#[command(name = "interleave", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Write a commented interleave.yaml to fill in. Start here.
    Init(InitArgs),
    /// Do it all, from interleave.yaml: start the app through the proxy,
    /// record the requests that the record command sends, find the
    /// candidates, and prove each one. Exit 1 if a race bug is proved, 2 on
    /// a tool error.
    Run(RunArgs),
    /// Run a passthrough proxy between the app and Postgres.
    Proxy(ProxyArgs),
    /// Record mode: an HTTP proxy in front of the app and the SQL proxy behind
    /// it, in one program. Requests go to the app one at a time.
    Record(RecordArgs),
    /// Read a recorded trace and scenario; list each request that reads a
    /// table and later writes it (a candidate for the attack). No database.
    Analyze(AnalyzeArgs),
    /// Prove each candidate: run two copies of its request one after the
    /// other, then together while the gate holds the first copy before its
    /// write, and compare. Exit 1 if a race bug is proved, 2 on a tool error.
    Attack(AttackArgs),
}

/// Flags for `interleave init`.
#[derive(Debug, Args)]
pub struct InitArgs {
    /// The file to write. An existing file is never replaced: it is checked.
    #[arg(long, default_value = "interleave.yaml")]
    pub config: PathBuf,
}

/// Flags for `interleave run`. Everything else is in the settings file (D-135).
#[derive(Debug, Args)]
pub struct RunArgs {
    /// The settings file (`interleave init` writes one).
    #[arg(long, default_value = "interleave.yaml")]
    pub config: PathBuf,
}

/// Flags for `interleave attack` (D-117, D-125). The SQL side has the proxy's flags,
/// except that the trace goes to `attack-trace.jsonl`, so the recording's
/// `trace.jsonl` is never replaced.
#[derive(Debug, Args)]
pub struct AttackArgs {
    /// Address where the app connects. Keep it on localhost: the proxy has no TLS.
    #[arg(long, default_value = "127.0.0.1:6432")]
    pub listen: SocketAddr,

    /// Address of the real Postgres (a test database only, never production).
    #[arg(long, default_value = "127.0.0.1:5432")]
    pub upstream: SocketAddr,

    /// File for the statement trace during the attack. Replaced on start.
    #[arg(long, default_value = "attack-trace.jsonl")]
    pub trace: PathBuf,

    /// Seconds a new client has to finish the startup phase.
    #[arg(long, default_value = "60", value_parser = parse_seconds)]
    pub startup_timeout: Duration,

    /// Address of your app's HTTP server (plain HTTP/1.1, no TLS).
    #[arg(long, default_value = "127.0.0.1:8000")]
    pub app: SocketAddr,

    /// The candidates that `interleave analyze` wrote.
    #[arg(long, default_value = "candidates.json")]
    pub candidates: PathBuf,

    /// The scenario that `interleave record` wrote (the requests to send).
    #[arg(long, default_value = "scenario.yaml")]
    pub scenario: PathBuf,

    /// Attack only candidate N (numbered as `interleave analyze` prints them).
    #[arg(long)]
    pub only: Option<usize>,

    /// Start the second copy this many milliseconds after the first (D-073).
    #[arg(long, default_value = "0")]
    pub spread_ms: u64,

    /// Seconds the gate holds a copy at most, if nothing else releases it.
    #[arg(long, default_value = "3", value_parser = parse_seconds)]
    pub hold_timeout: Duration,

    /// Connection string for the app's database, as a superuser, straight to
    /// Postgres (a test database only). InterLeave saves the start data there,
    /// resets it before each run, reads it after, and watches lock waits.
    /// Example: "host=127.0.0.1 port=5432 user=postgres dbname=shop".
    #[arg(long)]
    pub db: String,

    /// Skip the test-database checks (a local or private host, under 1 GB,
    /// no table over 100,000 rows). Only for a throwaway test database.
    #[arg(long)]
    pub confirm_test_database: bool,

    /// Seconds a reset waits for the app's locks before it fails.
    #[arg(long, default_value = "10", value_parser = parse_seconds)]
    pub reset_timeout: Duration,

    /// The report for people. Replaced on each run.
    #[arg(long, default_value = "report.md")]
    pub report_md: PathBuf,

    /// The report for programs and CI. Replaced on each run.
    #[arg(long, default_value = "report.json")]
    pub report_json: PathBuf,

    /// Milliseconds between two lock checks while a copy is held.
    #[arg(long, default_value = "10")]
    pub lock_poll_ms: u64,

    /// Seconds to wait for the app to accept connections before the first pair.
    #[arg(long, default_value = "30", value_parser = parse_seconds)]
    pub app_wait: Duration,

    /// Seconds to wait for one answer from the app.
    #[arg(long, default_value = "30", value_parser = parse_seconds)]
    pub answer_timeout: Duration,
}

/// Flags for `interleave analyze` (D-108). The defaults are the files
/// `interleave record` writes, so in the same folder no flag is needed.
#[derive(Debug, Args)]
pub struct AnalyzeArgs {
    /// The trace that `interleave record` wrote.
    #[arg(long, default_value = "trace.jsonl")]
    pub trace: PathBuf,

    /// The scenario that `interleave record` wrote.
    #[arg(long, default_value = "scenario.yaml")]
    pub scenario: PathBuf,

    /// File for the candidates. Replaced if it exists.
    #[arg(long, default_value = "candidates.json")]
    pub out: PathBuf,
}

/// Flags for `interleave record`. The SQL side takes the same flags as
/// `interleave proxy`, with the same names and defaults (D-077).
#[derive(Debug, Args)]
pub struct RecordArgs {
    #[command(flatten)]
    pub sql: ProxyArgs,

    /// Address where the driver (your tests, a script, a browser) sends HTTP requests.
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub http_listen: SocketAddr,

    /// Address of your app's HTTP server (plain HTTP/1.1, no TLS).
    #[arg(long, default_value = "127.0.0.1:8000")]
    pub app: SocketAddr,

    /// Largest request body to accept, in bytes. A larger one gets 413 (D-079).
    #[arg(long, default_value = "1048576")]
    pub max_body: usize,

    /// File for the recorded requests. Replaced on start, rewritten after each request.
    #[arg(long, default_value = "scenario.yaml")]
    pub scenario: PathBuf,
}

#[derive(Debug, Args)]
pub struct ProxyArgs {
    /// Address where the app connects. Keep it on localhost: the proxy has no TLS.
    #[arg(long, default_value = "127.0.0.1:6432")]
    pub listen: SocketAddr,

    /// Address of the real Postgres (a test database only, never production).
    #[arg(long, default_value = "127.0.0.1:5432")]
    pub upstream: SocketAddr,

    /// File for the statement trace, one JSON object per line. Replaced on start.
    #[arg(long, default_value = "trace.jsonl")]
    pub trace: PathBuf,

    /// Seconds a new client has to finish the startup phase (TLS question and
    /// first message). The default matches Postgres's `authentication_timeout`.
    #[arg(long, default_value = "60", value_parser = parse_seconds)]
    pub startup_timeout: Duration,
}

/// Parse a positive number of seconds, for example `60` or `0.3`.
fn parse_seconds(text: &str) -> Result<Duration, String> {
    let seconds: f64 = text
        .parse()
        .map_err(|e| format!("{text:?} is not a number: {e}"))?;
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|d| !d.is_zero())
        .ok_or_else(|| format!("{text:?} must be a positive number of seconds"))
}

/// A connection that ended with an error. `serve` sends these to a channel so
/// that `main` prints them and tests can check them (D-059).
#[derive(Debug)]
pub struct ConnError {
    pub conn: u64,
    pub peer: SocketAddr,
    pub error: io::Error,
}

pub type ErrorSender = mpsc::UnboundedSender<ConnError>;
pub type ErrorReceiver = mpsc::UnboundedReceiver<ConnError>;

/// Make the channel for connection errors. Unbounded: there is at most one
/// error per connection, so it cannot grow faster than connections are accepted.
pub fn error_channel() -> (ErrorSender, ErrorReceiver) {
    mpsc::unbounded_channel()
}

/// Open the listening port. Pass port 0 to let the OS pick a free port
/// (tests do this), then read it back with `TcpListener::local_addr`.
pub async fn bind(listen: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(listen).await
}

/// Accept app connections on `listener` and relay each one to `upstream`.
/// Every statement run goes to `trace`, tagged with the request in `current`
/// (record mode; it stays 0 under `proxy`). Under `attack`, `gate` can hold a
/// connection (D-111). Every connection that fails goes to `errors`.
/// A client that does not finish the startup phase within `startup_timeout` is closed.
///
/// Runs until `shutdown` finishes. Then it stops accepting, closes every open
/// connection, and returns once all connection tasks have ended (D-060). At that
/// point this function has dropped every clone of `trace` it made.
// One more argument than clippy's limit of 7. The callers are `main.rs` and
// the tests, and each passes plain values, so a flat list reads best.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    listener: TcpListener,
    upstream: SocketAddr,
    startup_timeout: Duration,
    trace: TraceSender,
    current: CurrentRequest,
    gate: Option<Gate>,
    errors: ErrorSender,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    eprintln!(
        "interleave: listening on {}, upstream {upstream}",
        listener.local_addr()?
    );
    // Connection numbers for log and trace lines (D-043). Only this loop touches
    // the counter, so a plain integer is enough.
    let mut next_conn: u64 = 0;
    // Every connection task, so shutdown can stop them all and wait for them.
    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        let (client, peer) = tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    // One failed accept (for example, too many open files) must not stop the proxy.
                    eprintln!("interleave: accept failed: {e}");
                    continue;
                }
            },
            // Remove tasks that have ended, so the set does not grow forever.
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        next_conn += 1;
        let conn = next_conn;
        let trace = trace.clone();
        let current = current.clone();
        let gate = gate.clone();
        let errors = errors.clone();
        tasks.spawn(async move {
            let taps = Taps {
                conn,
                trace,
                current,
                gate,
            };
            if let Err(error) = relay(client, upstream, startup_timeout, taps).await {
                // If nobody listens for errors (a test that does not care), drop it.
                let _ = errors.send(ConnError { conn, peer, error });
            }
        });
    }
    // No new connections from here on.
    drop(listener);
    // Close open connections at once, like Postgres's fast shutdown (D-060).
    // An aborted task stops at its next `.await` and drops its sockets and its
    // trace sender. Aborted connections are not errors, so nothing is reported.
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

/// Handle the startup phase, then open one upstream connection for this client
/// and forward whole messages both ways until both sides close.
/// What a connection reports to and asks of the rest of the proxy.
struct Taps {
    conn: u64,
    trace: TraceSender,
    current: CurrentRequest,
    gate: Option<Gate>,
}

async fn relay(
    mut client: TcpStream,
    upstream: SocketAddr,
    startup_timeout: Duration,
    taps: Taps,
) -> io::Result<()> {
    let Taps {
        conn,
        trace,
        current,
        gate,
    } = taps;
    // Postgres messages are small and each one waits for an answer, so Nagle's
    // algorithm only adds delay. Postgres sets TCP_NODELAY on its side too.
    client.set_nodelay(true)?;
    // Finish the TLS question first, so a client that only asks never costs a Postgres connection.
    // Only the startup phase has a time limit. After login a connection may idle
    // for hours in an app's pool, and that is normal (D-058).
    let first = tokio::time::timeout(startup_timeout, startup::read_first_message(&mut client))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("client did not finish startup within {startup_timeout:?}"),
            )
        })??;
    let mut server = TcpStream::connect(upstream).await?;
    server.set_nodelay(true)?;
    match first {
        FirstMessage::Startup(bytes) => {
            server.write_all(&bytes).await?;
            // The backend pid, from BackendKeyData: the server loop writes it,
            // the app loop reads it for the lock watcher (D-115).
            let pid = BackendPid::default();
            // Two frame loops, one per direction, in this one task (D-037).
            let (client_read, mut client_write) = client.split();
            let (server_read, mut server_write) = server.split();
            let mut client_read = BufReader::new(client_read);
            let mut server_read = BufReader::new(server_read);
            let to_server = frame::forward_frames(
                &mut client_read,
                &mut server_write,
                Direction::FromApp {
                    conn,
                    trace,
                    current,
                    gate,
                    pid: pid.clone(),
                },
            );
            let to_client = frame::forward_frames(
                &mut server_read,
                &mut client_write,
                Direction::FromServer { pid },
            );
            tokio::pin!(to_server, to_client);
            // How the two directions end (D-057):
            tokio::select! {
                result = &mut to_server => {
                    // The app finished sending (or failed). On failure, stop now:
                    // dropping `to_client` closes both sockets.
                    result?;
                    // Postgres still answers what the app sent. If the app has
                    // already hung up, forwarding that answer fails, and that is a
                    // normal close, not an error.
                    match to_client.await {
                        Err(e) if peer_gone(&e) => {}
                        other => other?,
                    }
                }
                result = &mut to_client => match result {
                    // Forwarding an answer failed because the app is gone. The app
                    // may have finished sending first, and its loop has not seen
                    // the end yet. Its socket is dead, so that loop ends at once:
                    // it decides if this was a normal close or an error.
                    Err(e) if peer_gone(&e) => to_server.await?,
                    // Postgres closed (or failed): the session is over, so close the app too.
                    other => other?,
                },
            }
        }
        // Postgres reads the cancel key, acts on it, and closes. Nothing comes back.
        FirstMessage::Cancel(bytes) => server.write_all(&bytes).await?,
    }
    Ok(())
}

/// The other end of a socket is gone: writing to it failed for that reason.
fn peer_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn analyze_uses_record_files_by_default() {
        let cli = parse(&["interleave", "analyze"]).expect("no flags is valid");
        let Command::Analyze(args) = cli.command else {
            panic!("expected the analyze command");
        };
        assert_eq!(args.trace, PathBuf::from("trace.jsonl"));
        assert_eq!(args.scenario, PathBuf::from("scenario.yaml"));
        assert_eq!(args.out, PathBuf::from("candidates.json"));
        let cli = parse(&[
            "interleave",
            "analyze",
            "--trace",
            "t",
            "--scenario",
            "s",
            "--out",
            "o",
        ])
        .expect("all flags");
        let Command::Analyze(args) = cli.command else {
            panic!("expected the analyze command");
        };
        assert_eq!(
            (args.trace, args.scenario, args.out),
            ("t".into(), "s".into(), "o".into())
        );
    }

    #[test]
    fn attack_uses_safe_defaults() {
        // --db has no default: only the user knows which database is a test one.
        assert!(parse(&["interleave", "attack"]).is_err());
        let cli =
            parse(&["interleave", "attack", "--db", "dbname=t"]).expect("only --db is needed");
        let Command::Attack(args) = cli.command else {
            panic!("expected the attack command");
        };
        // Never the recording's trace.jsonl.
        assert_eq!(args.trace, PathBuf::from("attack-trace.jsonl"));
        assert_eq!(args.candidates, PathBuf::from("candidates.json"));
        assert_eq!(args.hold_timeout, Duration::from_secs(3));
        assert_eq!(
            (args.only, args.spread_ms, args.lock_poll_ms),
            (None, 0, 10)
        );
        assert_eq!(args.report_md, PathBuf::from("report.md"));
        assert_eq!(args.report_json, PathBuf::from("report.json"));
        assert_eq!(args.reset_timeout, Duration::from_secs(10));
        assert!(
            parse(&[
                "interleave",
                "attack",
                "--db",
                "dbname=t",
                "--hold-timeout",
                "0"
            ])
            .is_err()
        );
    }

    #[test]
    fn proxy_uses_defaults() {
        let cli = parse(&["interleave", "proxy"]).expect("no flags is valid");
        let Command::Proxy(args) = cli.command else {
            panic!("expected the proxy command");
        };
        assert_eq!(args.listen, "127.0.0.1:6432".parse().unwrap());
        assert_eq!(args.upstream, "127.0.0.1:5432".parse().unwrap());
        assert_eq!(args.trace, PathBuf::from("trace.jsonl"));
        assert_eq!(args.startup_timeout, Duration::from_secs(60));
    }

    #[test]
    fn startup_timeout_accepts_fractions_and_rejects_nonsense() {
        let cli =
            parse(&["interleave", "proxy", "--startup-timeout", "0.3"]).expect("0.3 is valid");
        let Command::Proxy(args) = cli.command else {
            panic!("expected the proxy command");
        };
        assert_eq!(args.startup_timeout, Duration::from_millis(300));
        for bad in ["0", "-1", "soon", "inf", "NaN"] {
            assert!(
                parse(&["interleave", "proxy", "--startup-timeout", bad]).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn proxy_reads_flags() {
        let cli = parse(&[
            "interleave",
            "proxy",
            "--listen",
            "0.0.0.0:7000",
            "--upstream",
            "10.0.0.5:5433",
        ])
        .expect("both flags are valid addresses");
        let Command::Proxy(args) = cli.command else {
            panic!("expected the proxy command");
        };
        assert_eq!(args.listen, "0.0.0.0:7000".parse().unwrap());
        assert_eq!(args.upstream, "10.0.0.5:5433".parse().unwrap());
    }

    #[test]
    fn record_uses_the_proxy_defaults() {
        let cli = parse(&["interleave", "record"]).expect("no flags is valid");
        let Command::Record(args) = cli.command else {
            panic!("expected the record command");
        };
        assert_eq!(args.sql.listen, "127.0.0.1:6432".parse().unwrap());
        assert_eq!(args.sql.upstream, "127.0.0.1:5432".parse().unwrap());
        assert_eq!(args.sql.trace, PathBuf::from("trace.jsonl"));
        assert_eq!(args.sql.startup_timeout, Duration::from_secs(60));
        assert_eq!(args.http_listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(args.app, "127.0.0.1:8000".parse().unwrap());
        assert_eq!(args.max_body, 1024 * 1024);
        assert_eq!(args.scenario, PathBuf::from("scenario.yaml"));
    }

    #[test]
    fn record_reads_the_http_flags() {
        let cli = parse(&[
            "interleave",
            "record",
            "--http-listen",
            "127.0.0.1:9090",
            "--app",
            "127.0.0.1:3000",
            "--max-body",
            "10",
            "--scenario",
            "s.yaml",
        ])
        .expect("all flags are valid");
        let Command::Record(args) = cli.command else {
            panic!("expected the record command");
        };
        assert_eq!(args.http_listen, "127.0.0.1:9090".parse().unwrap());
        assert_eq!(args.app, "127.0.0.1:3000".parse().unwrap());
        assert_eq!(args.max_body, 10);
        assert_eq!(args.scenario, PathBuf::from("s.yaml"));
    }

    #[test]
    fn record_reads_the_proxy_flags() {
        let cli = parse(&[
            "interleave",
            "record",
            "--listen",
            "0.0.0.0:7000",
            "--upstream",
            "10.0.0.5:5433",
            "--trace",
            "rec.jsonl",
            "--startup-timeout",
            "5",
        ])
        .expect("all flags are valid");
        let Command::Record(args) = cli.command else {
            panic!("expected the record command");
        };
        assert_eq!(args.sql.listen, "0.0.0.0:7000".parse().unwrap());
        assert_eq!(args.sql.upstream, "10.0.0.5:5433".parse().unwrap());
        assert_eq!(args.sql.trace, PathBuf::from("rec.jsonl"));
        assert_eq!(args.sql.startup_timeout, Duration::from_secs(5));
    }

    #[test]
    fn proxy_rejects_bad_address() {
        let err = parse(&["interleave", "proxy", "--listen", "banana"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn subcommand_is_required() {
        assert!(parse(&["interleave"]).is_err());
    }

    /// clap's own self-check: catches mistakes in the attributes above.
    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
