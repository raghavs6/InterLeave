use clap::Parser;
use interleave::{Cli, Command, ProxyArgs};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => run_proxy(args).await,
        // Step 1 of phase 3: record mode runs only the SQL side for now (D-077).
        Command::Record(args) => run_proxy(args.sql).await,
    }
}

/// Run the SQL proxy until SIGINT or SIGTERM, then flush the trace.
async fn run_proxy(args: ProxyArgs) -> Result<(), Box<dyn std::error::Error>> {
    // Set up the signal handlers first, so a signal that comes during
    // startup is not missed (D-062).
    let shutdown = shutdown_signal()?;
    let listener = interleave::bind(args.listen).await?;
    let (trace, events) = interleave::trace_channel();
    let writer = interleave::spawn_writer(&args.trace, events)?;
    eprintln!("interleave: trace file {}", args.trace.display());
    // Connection errors are for people: print each one to stderr (D-059).
    let (errors, mut failed) = interleave::error_channel();
    tokio::spawn(async move {
        while let Some(e) = failed.recv().await {
            eprintln!("interleave: conn {} from {}: {}", e.conn, e.peer, e.error);
        }
    });
    let startup = args.startup_timeout;
    interleave::serve(listener, args.upstream, startup, trace, errors, shutdown).await?;
    // `serve` has ended every connection and dropped its trace senders, and
    // it took the last one. So the writer now writes what is queued,
    // flushes, and ends (D-060).
    let lines = writer.await??;
    eprintln!(
        "interleave: stopped; wrote {lines} trace lines to {}",
        args.trace.display()
    );
    Ok(())
}

/// A future that finishes on Ctrl-C (SIGINT) or, on Unix, SIGTERM (what
/// `docker stop` and `kill` send). The handlers are installed when this
/// function runs, before the future is first awaited (D-062).
fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // SIGINT through `signal` too, not `ctrl_c()`: `signal` installs its handler
    // now, while `ctrl_c()` installs it only when it is first awaited.
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    Ok(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = interrupt.recv() => eprintln!("interleave: got SIGINT, shutting down"),
            _ = terminate.recv() => eprintln!("interleave: got SIGTERM, shutting down"),
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("interleave: got Ctrl-C, shutting down");
        }
    })
}
