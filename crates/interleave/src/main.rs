use clap::Parser;
use interleave::{Cli, Command, ProxyArgs, RecordArgs};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => run_proxy(args).await,
        Command::Record(args) => run_record(args).await,
    }
}

/// Run the HTTP proxy and the SQL proxy side by side until SIGINT or SIGTERM.
async fn run_record(args: RecordArgs) -> Result<(), Box<dyn std::error::Error>> {
    // Bind first, so a busy port fails before anything runs.
    let http = interleave::bind(args.http_listen).await?;
    // One signal must stop both halves. A watch channel lets many tasks wait
    // for one change: the HTTP half waits on a receiver, and `run_proxy`'s
    // signal future sends the change when it fires.
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(());
    let http_stopped = async move {
        // An error means the sender is gone, which also means "stop".
        let _ = stop_rx.changed().await;
    };
    let http_task = tokio::spawn(interleave::serve_http(
        http,
        args.app,
        args.max_body,
        http_stopped,
    ));
    let result = run_proxy_until(args.sql, move || {
        let _ = stop_tx.send(());
    })
    .await;
    http_task.await??;
    result
}

/// Run the SQL proxy until SIGINT or SIGTERM, then flush the trace.
async fn run_proxy(args: ProxyArgs) -> Result<(), Box<dyn std::error::Error>> {
    run_proxy_until(args, || {}).await
}

/// Like `run_proxy`, and call `on_stop` when the signal comes.
async fn run_proxy_until(
    args: ProxyArgs,
    on_stop: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    // Set up the signal handlers first, so a signal that comes during
    // startup is not missed (D-062).
    let signal = shutdown_signal()?;
    let shutdown = async move {
        signal.await;
        on_stop();
    };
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
