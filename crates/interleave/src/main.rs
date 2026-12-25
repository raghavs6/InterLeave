use std::process::ExitCode;

use clap::Parser;
use interleave::{AnalyzeArgs, AttackArgs, Cli, Command, ProxyArgs, RecordArgs, RunArgs};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Proxy(args) => run_proxy(args).await,
        Command::Record(args) => run_record(args).await,
        Command::Analyze(args) => run_analyze(args),
        // Its own exit codes: 1 is a proved race bug, so a tool error is 2 (D-123).
        Command::Init(args) => interleave::run::init(&args.config).map_err(Into::into),
        // Its own exit codes, like attack's.
        Command::Run(args) => return verdict_exit(run_all(args).await),
        Command::Attack(args) => return verdict_exit(run_attack(args).await),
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

/// Exit codes for a verdict: 1 is a proved race bug, so a tool error is 2 (D-123).
fn verdict_exit(result: Result<bool, interleave::session::BoxError>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::from(1),
        Ok(false) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("interleave: {e}");
            ExitCode::from(2)
        }
    }
}

/// `interleave run`: the whole tool from interleave.yaml (D-136).
async fn run_all(args: RunArgs) -> Result<bool, interleave::session::BoxError> {
    let signal = shutdown_signal()?;
    let report = interleave::run::run(&args.config, signal).await?;
    print_stdout(&interleave::report_summary(&report))?;
    Ok(report.races() > 0)
}
/// `interleave attack`: one attack session, then the summary on stdout.
/// `Ok(true)` if a race bug was proved.
async fn run_attack(args: AttackArgs) -> Result<bool, interleave::session::BoxError> {
    let signal = shutdown_signal()?;
    let ready = interleave::wait_for_app(args.app, args.app_wait);
    let ready = async { ready.await.map_err(|e| e.to_string()) };
    let report = interleave::session::attack(args, None, ready, signal).await?;
    print_stdout(&interleave::report_summary(&report))?;
    Ok(report.races() > 0)
}

/// Print to stdout. `print!` panics when stdout is closed
/// (`interleave analyze | head`); a reader that stopped reading is not an
/// error, because the files are written.
fn print_stdout(text: &str) -> std::io::Result<()> {
    match std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e),
        _ => Ok(()),
    }
}

/// Read the recorded files, write the candidates, print a summary. Exit 0
/// even with candidates: a candidate is a suspect, not a proven bug (D-108).
fn run_analyze(args: AnalyzeArgs) -> Result<(), interleave::session::BoxError> {
    let found = interleave::analyze_files(&args.trace, &args.scenario, &args.out)?;
    eprintln!("interleave: wrote {}", args.out.display());
    print_stdout(&interleave::summary(&found))?;
    Ok(())
}

/// Run the HTTP proxy and the SQL proxy side by side until SIGINT or SIGTERM.
async fn run_record(args: RecordArgs) -> Result<(), interleave::session::BoxError> {
    // Set up the signal handlers first, so a signal that comes during
    // startup is not missed (D-062).
    let signal = shutdown_signal()?;
    interleave::session::record(args, signal).await?;
    Ok(())
}

/// Run the SQL proxy until SIGINT or SIGTERM, then flush the trace.
async fn run_proxy(args: ProxyArgs) -> Result<(), interleave::session::BoxError> {
    let signal = shutdown_signal()?;
    // Nobody sets the request number here, so every line gets "request": null.
    interleave::session::proxy(args, interleave::CurrentRequest::default(), signal).await?;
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
