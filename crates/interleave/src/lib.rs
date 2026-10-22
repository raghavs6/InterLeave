//! interLeave: a Postgres proxy that finds race bugs in web backends.
//!
//! The proxy logic lives in this library so that tests in `tests/` can call it.
//! `main.rs` only parses flags and calls into here.

use std::net::SocketAddr;

use clap::{Args, Parser, Subcommand};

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
