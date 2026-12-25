//! A whole `record` or `attack` session: the proxies, the trace writer, and
//! their clean stop. `main.rs` runs one session per command; `interleave run`
//! runs a record session and then an attack session (D-136).

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use crate::attack::{self, AttackConfig};
use crate::gate::Gate;
use crate::http::{self, HttpConfig, Recorded};
use crate::locks::Monitor;
use crate::scenario::Scenario;
use crate::snapshot::{Db, Snapshot};
use crate::trace::{self, CurrentRequest, Written};
use crate::verdict::{self, Report};
use crate::{AttackArgs, ProxyArgs, RecordArgs};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Print each failed connection to stderr (D-059), from a task that ends
/// when the proxy drops its last sender.
fn print_conn_errors() -> crate::ErrorSender {
    let (errors, mut failed) = crate::error_channel();
    tokio::spawn(async move {
        while let Some(e) = failed.recv().await {
            eprintln!("interleave: conn {} from {}: {}", e.conn, e.peer, e.error);
        }
    });
    errors
}

/// Run the SQL proxy until `stop` finishes, then flush the trace. Statements
/// are tagged from `current`. Returns what the trace writer wrote.
pub async fn proxy(
    args: ProxyArgs,
    current: CurrentRequest,
    stop: impl Future<Output = ()>,
) -> Result<Written, BoxError> {
    let listener = crate::bind(args.listen).await?;
    let (trace, events) = trace::channel();
    let writer = trace::spawn_writer(&args.trace, events)?;
    eprintln!("interleave: trace file {}", args.trace.display());
    crate::serve(
        listener,
        args.upstream,
        args.startup_timeout,
        trace,
        current,
        None,
        print_conn_errors(),
        stop,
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

/// What a record session saw.
pub struct RecordOutcome {
    pub recorded: Recorded,
    pub written: Written,
}

/// Record mode: the HTTP proxy and the SQL proxy side by side until `stop`
/// finishes. `stop` is first polled after both ports listen, so
/// `interleave run` passes its whole record step as `stop`: start the app,
/// send the requests, stop the app.
pub async fn record(
    args: RecordArgs,
    stop: impl Future<Output = ()>,
) -> Result<RecordOutcome, BoxError> {
    // Bind first, so a busy port fails before anything runs.
    let http_listener = crate::bind(args.http_listen).await?;
    let config = HttpConfig {
        app: args.app,
        max_body: args.max_body,
        scenario: args.scenario,
    };
    // Write the empty scenario here too, so a bad path stops the program at
    // start instead of failing inside the HTTP task.
    Scenario::new(config.app.to_string())
        .save(&config.scenario)
        .await?;
    // One stop must end both halves. A watch channel lets many tasks wait
    // for one change: the HTTP half waits on a receiver, and the SQL half's
    // stop future sends the change when it fires.
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(());
    let http_stopped = async move {
        // An error means the sender is gone, which also means "stop".
        let _ = stop_rx.changed().await;
    };
    // The number both halves share: the request at the app now (D-076).
    let current = CurrentRequest::default();
    let scenario_path = config.scenario.clone();
    let http_task = tokio::spawn(http::serve_http(
        http_listener,
        config,
        current.clone(),
        http_stopped,
    ));
    let written = proxy(args.sql, current, async move {
        stop.await;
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
    Ok(RecordOutcome { recorded, written })
}

/// Run the SQL proxy with the gate, wait for the app, save the start data,
/// judge each candidate, write the reports, put the start data back, and
/// stop. If `stop` finishes first (a signal), the data is still put back
/// and there is no verdict (an error, so CI never reads it as a pass).
///
/// `app_ready` is first polled once the proxy listens, and finishes when the
/// app accepts connections (`attack::wait_for_app` for `interleave attack`).
/// `interleave run` starts the app there and fails at once if it exits.
/// `interleave run` also passes `start`, the start data it saved before it
/// recorded. Then the caller owns the saved data: this function resets to it
/// but neither puts it back at the end nor removes it.
pub async fn attack(
    args: AttackArgs,
    start: Option<(&Db, &Snapshot)>,
    app_ready: impl Future<Output = Result<(), String>>,
    stop: impl Future<Output = ()>,
) -> Result<Report, BoxError> {
    let candidates = crate::analyze::load_candidates(&args.candidates)?;
    let scenario =
        Scenario::load(&args.scenario).map_err(|e| format!("{}: {e}", args.scenario.display()))?;
    tokio::pin!(stop);
    let listener = crate::bind(args.listen).await?;
    let (trace, events) = trace::channel();
    let writer = trace::spawn_writer(&args.trace, events)?;
    // The lock watcher uses the same login as the resets: one flag (D-125).
    let monitor = Monitor {
        dsn: args.db.clone(),
        poll: Duration::from_millis(args.lock_poll_ms.max(1)),
    };
    let gate = Gate::new(args.hold_timeout, Some(monitor));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let proxy = tokio::spawn(crate::serve(
        listener,
        args.upstream,
        args.startup_timeout,
        trace,
        CurrentRequest::default(),
        Some(gate.clone()),
        print_conn_errors(),
        async {
            let _ = stop_rx.await;
        },
    ));
    let config = AttackConfig {
        app: args.app,
        only: args.only,
        spread: Duration::from_millis(args.spread_ms),
        answer_timeout: args.answer_timeout,
        hold_timeout: args.hold_timeout,
        reset_timeout: args.reset_timeout,
    };
    // Snapshot after the app is up: an app may write at start (migrations, seeds).
    // The guard, the claim and any recovery come first, before the app is
    // waited for: a recovery after the app is up would undo what it wrote
    // at start.
    let setup = async {
        match start {
            Some(_) => {
                app_ready.await?;
                Ok(None)
            }
            None => {
                let db = Db::connect(&args.db).await?;
                crate::safety::check(&db, &args.db, args.upstream, args.confirm_test_database)
                    .await?;
                db.claim().await?;
                if Snapshot::recover(&db).await? {
                    eprintln!("interleave: {}", crate::run::RECOVERED);
                }
                app_ready.await?;
                let snapshot = Snapshot::take(&db, args.reset_timeout).await?;
                Ok::<_, String>(Some((db, snapshot)))
            }
        }
    };
    let ready = tokio::select! {
        ready = setup => Some(ready),
        () = &mut stop => None,
    };
    let stopped = || Err("stopped by a signal before the verdict".to_string());
    let mut outcome: Result<Report, String> = stopped();
    match ready {
        None => {}
        Some(Err(e)) => outcome = Err(e),
        Some(Ok(owned)) => {
            // `setup` took the start data exactly when none was given.
            let Some((db, snapshot)) = owned.as_ref().map(|(d, s)| (d, s)).or(start) else {
                return Err("no start data".into());
            };
            let driver = attack::run(&candidates, &scenario, &gate, db, snapshot, &config);
            outcome = tokio::select! {
                report = driver => report,
                () = &mut stop => stopped(),
            };
            // A signal can stop the driver mid-pair: let go of a held copy
            // first, or its open transaction would block the reset.
            gate.disarm();
            // Leave the database as it was at the start, then drop the copy,
            // if it is ours.
            if owned.is_some()
                && let Err(e) = put_back(db, snapshot).await
                && outcome.is_ok()
            {
                outcome = Err(e);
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
    write_reports(&report, &args.report_md, &args.report_json)?;
    Ok(report)
}

/// Restore the start data and drop the saved copy. An error is printed too,
/// because the caller may already be on an error path.
pub async fn put_back(db: &Db, snapshot: &Snapshot) -> Result<(), String> {
    let result = async {
        snapshot.restore(db).await?;
        snapshot.remove(db).await
    }
    .await;
    if let Err(e) = &result {
        eprintln!("interleave: {e}");
    }
    result
}

/// Write `report.md` and `report.json`.
pub fn write_reports(report: &Report, md: &Path, json: &Path) -> Result<(), BoxError> {
    let text = serde_json::to_string_pretty(report)? + "\n";
    std::fs::write(json, text).map_err(|e| format!("{}: {e}", json.display()))?;
    std::fs::write(md, verdict::markdown(report)).map_err(|e| format!("{}: {e}", md.display()))?;
    eprintln!("interleave: wrote {} and {}", md.display(), json.display());
    Ok(())
}
