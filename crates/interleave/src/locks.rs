//! The lock watcher: is anyone waiting on a lock that the held copy owns? (D-007, D-113)
//!
//! It runs only while the gate holds a connection, inside that connection's
//! own wait, so it needs no task of its own and stops when the hold ends.

use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

/// How to reach Postgres for the side connection, and how often to ask.
#[derive(Debug, Clone)]
pub struct Monitor {
    /// A libpq-style connection string, for example
    /// `host=127.0.0.1 port=5432 user=postgres dbname=postgres`.
    pub dsn: String,
    pub poll: Duration,
}

/// Backends that wait on a lock `$1` holds. Postgres docs: `pg_blocking_pids`
/// lists the pids that block a given pid
/// (<https://www.postgresql.org/docs/16/functions-info.html>).
const WAITERS: &str = "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))";

/// Finishes when some backend waits on a lock held by backend `pid`. Never
/// finishes if there is no monitor, no pid, or the side connection fails:
/// the hard timeout is then the release (a note goes to stderr).
pub async fn someone_waits_on(monitor: Option<Arc<Monitor>>, pid: Option<u32>) {
    let (Some(monitor), Some(pid)) = (monitor, pid) else {
        return pending().await;
    };
    let Ok(pid) = i32::try_from(pid) else {
        return pending().await;
    };
    let (client, connection) =
        match tokio_postgres::connect(&monitor.dsn, tokio_postgres::NoTls).await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!(
                    "interleave: lock watcher cannot connect ({e}); only the timeout can release"
                );
                return pending().await;
            }
        };
    let ask = async {
        loop {
            match client.query_one(WAITERS, &[&pid]).await {
                Ok(row) if row.get::<_, i64>(0) > 0 => return,
                Ok(_) => {}
                Err(e) => {
                    eprintln!(
                        "interleave: lock watcher query failed ({e}); only the timeout can release"
                    );
                    return pending().await;
                }
            }
            tokio::time::sleep(monitor.poll).await;
        }
    };
    tokio::select! {
        () = ask => {}
        // The connection future does the socket work; it ends only on error.
        _ = connection => pending().await,
    }
}
