use std::process::ExitCode;

use clap::Parser;
use interleave::{AnalyzeArgs, AttackArgs, Cli, Command, ProxyArgs, RecordArgs};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Proxy(args) => run_proxy(args).await,
        Command::Record(args) => run_record(args).await,
        Command::Analyze(args) => run_analyze(args),
        // Its own exit codes: 1 is a proved race bug, so a tool error is 2 (D-123).
        Command::Attack(args) => {
            return match run_attack(args).await {
                Ok(true) => ExitCode::from(1),
                Ok(false) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("interleave: {e}");
                    ExitCode::from(2)
                }
            };
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // The same words Rust prints when `main` returns an error.
            eprintln!("Error: {e:?}");
            ExitCode::FAILURE
        }
    }
}

/// Run the SQL proxy with the gate, wait for the app, save the start data,
/// judge each candidate, write the reports, put the start data back, and
/// stop. SIGINT or SIGTERM stops it early: the data is still put back, and
/// there is no verdict (an error, exit 2).
/// `Ok(true)` if a race bug was proved.
async fn run_attack(args: AttackArgs) -> Result<bool, Box<dyn std::error::Error>> {
    let candidates = interleave::load_candidates(&args.candidates)?;
    let scenario = interleave::Scenario::load(&args.scenario)
        .map_err(|e| format!("{}: {e}", args.scenario.display()))?;
    let signal = shutdown_signal()?;
    tokio::pin!(signal);
    let listener = interleave::bind(args.listen).await?;
    let (trace, events) = interleave::trace_channel();
    let writer = interleave::spawn_writer(&args.trace, events)?;
    let (errors, mut failed) = interleave::error_channel();
    tokio::spawn(async move {
        while let Some(e) = failed.recv().await {
            eprintln!("interleave: conn {} from {}: {}", e.conn, e.peer, e.error);
        }
    });
    // The lock watcher uses the same login as the resets: one flag (D-125).
    let monitor = interleave::Monitor {
        dsn: args.db.clone(),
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
        hold_timeout: args.hold_timeout,
    };
    // Snapshot after the app is up: an app may write at start (migrations, seeds).
    let setup = async {
        interleave::wait_for_app(args.app, args.app_wait)
            .await
            .map_err(|e| e.to_string())?;
        let db = interleave::Db::connect(&args.db).await?;
        let snapshot = interleave::Snapshot::take(&db, args.reset_timeout).await?;
        Ok::<_, String>((db, snapshot))
    };
    let ready = tokio::select! {
        ready = setup => Some(ready),
        () = &mut signal => None,
    };
    // A stop by a signal gives no verdict: exit 2, so CI never reads it as a pass.
    let stopped = || Err("stopped by a signal before the verdict".to_string());
    let mut outcome: Result<interleave::Report, String> = stopped();
    match ready {
        None => {}
        Some(Err(e)) => outcome = Err(e),
        Some(Ok((db, snapshot))) => {
            let driver =
                interleave::run_attack(&candidates, &scenario, &gate, &db, &snapshot, &config);
            outcome = tokio::select! {
                report = driver => report,
                () = &mut signal => stopped(),
            };
            // A signal can stop the driver mid-pair: let go of a held copy
            // first, or its open transaction would block the reset.
            gate.disarm();
            // Leave the database as it was at the start, then drop the copy.
            let cleanup = async {
                snapshot.restore(&db).await?;
                snapshot.remove(&db).await
            };
            if let Err(e) = cleanup.await {
                eprintln!("interleave: {e}");
                if outcome.is_ok() {
                    outcome = Err(e);
                }
            }
        }
    }
    // Stop the proxy (it closes every connection) and flush the trace.
    let _ = stop_tx.send(());
    proxy.await??;
    let written = writer.await??;
    eprintln!(
        "interleave: wrote {} trace lines to {}",
        written.lines,
        args.trace.display()
    );
    let report = outcome?;
    let json = serde_json::to_string_pretty(&report)? + "\n";
    std::fs::write(&args.report_json, json)
        .map_err(|e| format!("{}: {e}", args.report_json.display()))?;
    std::fs::write(&args.report_md, interleave::report_markdown(&report))
        .map_err(|e| format!("{}: {e}", args.report_md.display()))?;
    eprintln!(
        "interleave: wrote {} and {}",
        args.report_md.display(),
        args.report_json.display()
    );
    let text = interleave::report_summary(&report);
    match std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e.into()),
        _ => {}
    }
    Ok(report.races() > 0)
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
