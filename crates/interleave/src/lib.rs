//! interLeave: a Postgres proxy that finds race bugs in web backends.
//!
//! The proxy logic lives in this library so that tests in `tests/` can call it.
//! `main.rs` only parses flags and calls into here.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

mod decode;
mod frame;
mod startup;
mod trace;
mod track;

pub use trace::{Event, TraceReceiver, TraceSender, channel as trace_channel, spawn_writer};
pub use track::Run;

use frame::Direction;
use startup::FirstMessage;

/// Command-line interface for the `interleave` program.
#[derive(Debug, Parser)]
#[command(name = "interleave", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a passthrough proxy between the app and Postgres.
    Proxy(ProxyArgs),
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
}

/// Open the listening port. Pass port 0 to let the OS pick a free port
/// (tests do this), then read it back with `TcpListener::local_addr`.
pub async fn bind(listen: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(listen).await
}

/// Accept app connections on `listener` and relay each one to `upstream`.
/// Every statement run goes to `trace`.
///
/// Runs until the process ends. Shutdown comes in phase 1, step 10.
pub async fn serve(
    listener: TcpListener,
    upstream: SocketAddr,
    trace: TraceSender,
) -> io::Result<()> {
    eprintln!(
        "interleave: listening on {}, upstream {upstream}",
        listener.local_addr()?
    );
    // Connection numbers for log and trace lines (D-043). Only this loop touches
    // the counter, so a plain integer is enough.
    let mut next_conn: u64 = 0;
    loop {
        let (client, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                // One failed accept (for example, too many open files) must not stop the proxy.
                eprintln!("interleave: accept failed: {e}");
                continue;
            }
        };
        next_conn += 1;
        let conn = next_conn;
        let trace = trace.clone();
        tokio::spawn(async move {
            if let Err(e) = relay(client, upstream, conn, trace).await {
                eprintln!("interleave: conn {conn} from {peer}: {e}");
            }
        });
    }
}

/// Handle the startup phase, then open one upstream connection for this client
/// and forward whole messages both ways until both sides close.
async fn relay(
    mut client: TcpStream,
    upstream: SocketAddr,
    conn: u64,
    trace: TraceSender,
) -> io::Result<()> {
    // Postgres messages are small and each one waits for an answer, so Nagle's
    // algorithm only adds delay. Postgres sets TCP_NODELAY on its side too.
    client.set_nodelay(true)?;
    // Finish the TLS question first, so a client that only asks never costs a Postgres connection.
    let first = startup::read_first_message(&mut client).await?;
    let mut server = TcpStream::connect(upstream).await?;
    server.set_nodelay(true)?;
    match first {
        FirstMessage::Startup(bytes) => {
            server.write_all(&bytes).await?;
            // Two frame loops, one per direction, in this one task (D-037).
            let (client_read, mut client_write) = client.split();
            let (server_read, mut server_write) = server.split();
            let mut client_read = BufReader::new(client_read);
            let mut server_read = BufReader::new(server_read);
            tokio::try_join!(
                frame::forward_frames(
                    &mut client_read,
                    &mut server_write,
                    Direction::FromApp { conn, trace }
                ),
                frame::forward_frames(&mut server_read, &mut client_write, Direction::FromServer),
            )?;
        }
        // Postgres reads the cancel key, acts on it, and closes. Nothing comes back.
        FirstMessage::Cancel(bytes) => server.write_all(&bytes).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn proxy_uses_defaults() {
        let cli = parse(&["interleave", "proxy"]).expect("no flags is valid");
        let Command::Proxy(args) = cli.command;
        assert_eq!(args.listen, "127.0.0.1:6432".parse().unwrap());
        assert_eq!(args.upstream, "127.0.0.1:5432".parse().unwrap());
        assert_eq!(args.trace, PathBuf::from("trace.jsonl"));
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
        let Command::Proxy(args) = cli.command;
        assert_eq!(args.listen, "0.0.0.0:7000".parse().unwrap());
        assert_eq!(args.upstream, "10.0.0.5:5433".parse().unwrap());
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
