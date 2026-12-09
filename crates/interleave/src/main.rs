use clap::Parser;
use interleave::{AnalyzeArgs, AttackArgs, Cli, Command, ProxyArgs, RecordArgs};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => run_proxy(args).await,
        Command::Record(args) => run_record(args).await,
        Command::Analyze(args) => run_analyze(args),
        Command::Attack(args) => run_attack(args).await,
    }
}

/// Run the SQL proxy with the gate, wait for the app, send each candidate's
/// pair, print what happened, and stop. SIGINT or SIGTERM stops it early.
async fn run_attack(args: AttackArgs) -> Result<(), Box<dyn std::error::Error>> {
    let candidates = interleave::load_candidates(&args.candidates)?;
    let scenario = interleave::Scenario::load(&args.scenario)
        .map_err(|e| format!("{}: {e}", args.scenario.display()))?;
    let signal = shutdown_signal()?;
    let listener = interleave::bind(args.listen).await?;
    let (trace, events) = interleave::trace_channel();
    let writer = interleave::spawn_writer(&args.trace, events)?;
    let (errors, mut failed) = interleave::error_channel();
    tokio::spawn(async move {
        while let Some(e) = failed.recv().await {
            eprintln!("interleave: conn {} from {}: {}", e.conn, e.peer, e.error);
        }
    });
    let monitor = interleave::Monitor {
        dsn: args.monitor.clone().unwrap_or_else(|| {
            format!(
                "host={} port={} user=postgres dbname=postgres",
                args.upstream.ip(),
                args.upstream.port()
            )
        }),
        poll: std::time::Duration::from_millis(args.lock_poll_ms.max(1)),
    };
    let gate = interleave::Gate::new(args.hold_timeout, Some(monitor));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let proxy = tokio::spawn(interleave::serve(
        listener,
        args.upstream,
        args.startup_timeout,
        trace,
        interleave::CurrentRequest::default(),
        Some(gate.clone()),
        errors,
        async {
            let _ = stop_rx.await;
        },
    ));
    let config = interleave::AttackConfig {
        app: args.app,
        only: args.only,
        spread: std::time::Duration::from_millis(args.spread_ms),
        answer_timeout: args.answer_timeout,
    };
    let driver = async {
        interleave::wait_for_app(args.app, args.app_wait).await?;
        Ok::<_, std::io::Error>(
            interleave::run_attack(&candidates, &scenario, &gate, &config).await,
        )
    };
    let results = tokio::select! {
        results = driver => Some(results),
        () = signal => None,
    };
    // Stop the proxy (it closes every connection) and flush the trace.
    let _ = stop_tx.send(());
    proxy.await??;
    let written = writer.await??;
    eprintln!(
        "interleave: wrote {} trace lines to {}",
        written.lines,
        args.trace.display()
    );
    match results {
        Some(results) => {
            let text = interleave::attack_summary(&results?, args.hold_timeout);
            match std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes()) {
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
                _ => Ok(()),
            }
        }
        None => Ok(()),
    }
}

/// Read the recorded files, write the candidates, print a summary. Exit 0
/// even with candidates: a candidate is a suspect, not a proven bug (D-108).
fn run_analyze(args: AnalyzeArgs) -> Result<(), Box<dyn std::error::Error>> {
    let found = interleave::analyze_files(&args.trace, &args.scenario, &args.out)?;
    eprintln!("interleave: wrote {}", args.out.display());
    // `print!` panics when stdout is closed (`interleave analyze | head`).
    // A reader that stopped reading is not an error: the file is written.
    let summary = interleave::summary(&found);
    match std::io::Write::write_all(&mut std::io::stdout(), summary.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

/// Run the HTTP proxy and the SQL proxy side by side until SIGINT or SIGTERM.
async fn run_record(args: RecordArgs) -> Result<(), Box<dyn std::error::Error>> {
    // Bind first, so a busy port fails before anything runs.
    let http = interleave::bind(args.http_listen).await?;
    // Write the empty scenario here too, so a bad path stops the program at
    // start instead of failing inside the HTTP task.
    let config = interleave::HttpConfig {
        app: args.app,
        max_body: args.max_body,
        scenario: args.scenario,
    };
    interleave::Scenario::new(config.app.to_string())
        .save(&config.scenario)
        .await?;
    // One signal must stop both halves. A watch channel lets many tasks wait
    // for one change: the HTTP half waits on a receiver, and `run_proxy`'s
    // signal future sends the change when it fires.
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(());
    let http_stopped = async move {
        // An error means the sender is gone, which also means "stop".
        let _ = stop_rx.changed().await;
    };
    // The number both halves share: the request at the app now (D-076).
    let current = interleave::CurrentRequest::default();
    let scenario_path = config.scenario.clone();
    let http_task = tokio::spawn(interleave::serve_http(
        http,
        config,
        current.clone(),
        http_stopped,
    ));
    let written = run_proxy_until(args.sql, current, move || {
        let _ = stop_tx.send(());
    })
    .await;
    let recorded = http_task.await??;
    let written = written?;
    eprintln!(
        "interleave: wrote {} requests to {}",
        recorded.requests,
        scenario_path.display()
    );
    if written.untagged > 0 {
        // C1 (D-091): kept in the trace with "request": null, and counted here.
        eprintln!(
            "interleave: {} of {} statements came while no request was at the app \
             (\"request\": null in the trace)",
            written.untagged, written.lines
        );
    }
    if recorded.has_login_headers {
        eprintln!(
            "interleave: {} holds Authorization or Cookie headers as sent; \
             do not commit it if they are real logins (D-092)",
            scenario_path.display()
        );
    }
    Ok(())
}

/// Run the SQL proxy until SIGINT or SIGTERM, then flush the trace.
async fn run_proxy(args: ProxyArgs) -> Result<(), Box<dyn std::error::Error>> {
    // Nobody sets the request number here, so every line gets "request": null.
    run_proxy_until(args, interleave::CurrentRequest::default(), || {}).await?;
    Ok(())
}

/// Like `run_proxy`, with statements tagged from `current`; calls `on_stop`
/// when the signal comes and returns what the trace writer wrote.
async fn run_proxy_until(
    args: ProxyArgs,
    current: interleave::CurrentRequest,
    on_stop: impl FnOnce(),
) -> Result<interleave::Written, Box<dyn std::error::Error>> {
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
    interleave::serve(
        listener,
        args.upstream,
        startup,
        trace,
        current,
        None,
        errors,
        shutdown,
    )
    .await?;
    // `serve` has ended every connection and dropped its trace senders, and
    // it took the last one. So the writer now writes what is queued,
    // flushes, and ends (D-060).
    let written = writer.await??;
    eprintln!(
        "interleave: stopped; wrote {} trace lines to {}",
        written.lines,
        args.trace.display()
    );
    Ok(written)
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
