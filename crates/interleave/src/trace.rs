//! The tracer: one writer owns `trace.jsonl`; connections send it events (D-047).
//!
//! ```text
//! conn tasks --Event--> bounded channel (1024) --> writer (blocking pool) --> trace.jsonl
//! ```

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::task::JoinHandle;

use crate::track::Run;

/// How many events can wait for the writer. When it is full, connections wait
/// (backpressure), so no event is ever dropped (D-047).
const CHANNEL_CAPACITY: usize = 1024;

/// One statement run on one connection, as sent to the writer.
#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    /// Wall-clock time when the proxy forwarded the message, in microseconds since 1970 (D-050).
    pub ts_us: u64,
    /// Connection number (D-043).
    pub conn: u64,
    /// The record-mode request that held the turn when the statement was
    /// forwarded; `None` outside any request and always under `proxy` (D-090, D-091).
    pub request: Option<u64>,
    pub run: Run,
}

/// The request being served now, shared by record mode's two halves (D-076).
/// 0 means "no request". Under `interleave proxy` it stays 0.
pub type CurrentRequest = std::sync::Arc<std::sync::atomic::AtomicU64>;

/// Read the current request: 0 becomes `None`.
pub fn request_now(current: &CurrentRequest) -> Option<u64> {
    match current.load(std::sync::atomic::Ordering::SeqCst) {
        0 => None,
        id => Some(id),
    }
}

/// What the writer wrote: all lines, and the lines with no request (D-091).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub lines: u64,
    pub untagged: u64,
}

pub type TraceSender = mpsc::Sender<Event>;
pub type TraceReceiver = mpsc::Receiver<Event>;

/// Make the channel between the connections and the writer.
pub fn channel() -> (TraceSender, TraceReceiver) {
    mpsc::channel(CHANNEL_CAPACITY)
}

/// Microseconds since 1970. A clock set before 1970 gives 0; `seq` still orders lines.
pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// One line of `trace.jsonl` (D-049).
#[derive(Serialize)]
struct Line<'a> {
    seq: u64,
    ts_us: u64,
    conn: u64,
    request: Option<u64>,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    statement: Option<&'a str>,
    sql: &'a str,
}

/// Create (or truncate) the trace file now, so a bad path fails at startup, then
/// start the writer on Tokio's blocking pool. The writer ends when every sender
/// is dropped; its result is the number of lines written.
pub fn spawn_writer(
    path: &Path,
    events: TraceReceiver,
) -> io::Result<JoinHandle<io::Result<Written>>> {
    let file = File::create(path)?;
    Ok(tokio::task::spawn_blocking(move || {
        write_lines(file, events)
    }))
}

/// The writer loop: number each event, write it as one JSON line, and flush
/// whenever no more events are waiting (D-048).
fn write_lines(file: File, mut events: TraceReceiver) -> io::Result<Written> {
    let mut out = BufWriter::new(file);
    let mut seq = 0;
    let mut untagged = 0;
    loop {
        let event = match events.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => {
                // Idle: push what we have to the file, then sleep until the next event.
                out.flush()?;
                match events.blocking_recv() {
                    Some(event) => event,
                    None => break,
                }
            }
            Err(TryRecvError::Disconnected) => break,
        };
        seq += 1;
        if event.request.is_none() {
            untagged += 1;
        }
        let (kind, statement, sql) = match &event.run {
            Run::Query { sql } => ("query", None, sql.as_str()),
            Run::Execute { statement, sql } => ("execute", Some(statement.as_str()), sql.as_str()),
        };
        let line = Line {
            seq,
            ts_us: event.ts_us,
            conn: event.conn,
            request: event.request,
            kind,
            statement,
            sql,
        };
        serde_json::to_writer(&mut out, &line)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(Written {
        lines: seq,
        untagged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writes_numbered_json_lines_and_stops_when_senders_drop() {
        let path = std::env::temp_dir().join(format!(
            "interleave-trace-test-{}-{}.jsonl",
            std::process::id(),
            now_us()
        ));
        let (tx, rx) = channel();
        let writer = spawn_writer(&path, rx).expect("create trace file");
        let runs = [
            Run::Query {
                sql: "SELECT 1".into(),
            },
            Run::Execute {
                statement: "P_1".into(),
                sql: "SELECT \"used\" FROM coupons\nWHERE code = 'SAVE10'".into(),
            },
            Run::Query {
                sql: "SELECT 'é'".into(),
            },
        ];
        for (i, run) in runs.into_iter().enumerate() {
            let event = Event {
                ts_us: 1000 + i as u64,
                conn: 7,
                // The 2nd statement came while request 4 held the turn.
                request: (i == 1).then_some(4),
                run,
            };
            tx.send(event).await.expect("writer is running");
        }
        drop(tx); // the stop signal: the channel closes, the writer drains and flushes
        let written = writer
            .await
            .expect("writer task ran")
            .expect("writer had no I/O error");
        assert_eq!(
            written,
            Written {
                lines: 3,
                untagged: 2
            }
        );

        let text = std::fs::read_to_string(&path).expect("read trace file");
        std::fs::remove_file(&path).ok();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("each line is valid JSON"))
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            serde_json::json!({"seq": 1, "ts_us": 1000, "conn": 7, "request": null,
                "kind": "query", "sql": "SELECT 1"})
        );
        assert_eq!(
            lines[1],
            serde_json::json!({"seq": 2, "ts_us": 1001, "conn": 7, "request": 4, "kind": "execute",
                "statement": "P_1", "sql": "SELECT \"used\" FROM coupons\nWHERE code = 'SAVE10'"})
        );
        assert_eq!(lines[2]["sql"], "SELECT 'é'");
        assert_eq!(lines[2]["seq"], 3);
    }

    #[tokio::test]
    async fn bad_path_fails_at_start() {
        let (_tx, rx) = channel();
        let err = spawn_writer(Path::new("/no/such/dir/trace.jsonl"), rx).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
