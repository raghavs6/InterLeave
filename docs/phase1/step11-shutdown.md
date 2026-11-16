# Phase 1, step 11: clean shutdown (Ctrl-C and SIGTERM)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

You said "go and build it" for this step, so this file explains the design and the result together. The decisions below are the ones I took; tell me if you want any of them changed.

**What it does.** When you press Ctrl-C, or Docker stops the container (it sends SIGTERM), the proxy:
1. stops accepting new connections,
2. closes every open connection,
3. writes every trace line that is still waiting, flushes `trace.jsonl`, and
4. exits with code 0 and prints how many lines it wrote.

**Why it matters.** Today Ctrl-C kills the process at once. The tracer writes lines in batches and flushes when it is idle (D-048), so the last lines can be lost. The trace is the input to the analyzer in phase 2. A trace that misses the last statements can hide the race we look for.

## New words

| Word | Meaning |
|---|---|
| Signal | A short message from the operating system to a process. Ctrl-C sends SIGINT. `docker stop` and `kill` send SIGTERM. |
| SIGKILL | A signal that a process cannot catch. The process dies at once. `docker stop` sends it 10 seconds after SIGTERM. |
| Abort (a task) | Tokio stops the task at its next `.await`. Its local values are dropped, so its sockets close. |
| `JoinSet` | A Tokio set of tasks. You can abort all of them, and wait until each one has ended. |
| Permit | A reserved place in a bounded channel. Sending with a permit never waits. |

## The shutdown, in order

```text
SIGINT / SIGTERM
      |
      v
serve: stop the accept loop, drop the listener      (no new connections)
      |
      v
serve: abort every connection task, wait for each   (sockets close; each task's
      |                                               trace sender is dropped)
      v
serve returns; main drops the last trace sender
      |
      v
writer: the channel says "no more senders"          (it writes what is queued,
      |                                               flushes, returns the count)
      v
main: print "wrote N trace lines", exit 0
```

The writer ends by itself when the last sender is gone. That rule already exists (step 8). So the shutdown only has to make sure that every sender is dropped, and then wait for the writer.

## Decisions in step 11

**A. Open connections are closed at once. The proxy does not wait for them to finish (D-060).**
- interLeave is a test tool. When you stop it, the test run is over.
- Apps keep pooled connections open for hours. "Wait until every connection closes" could wait forever. So a wait would also need a time limit and a second path for connections that pass it.
- Postgres has the same choice. Its "fast" shutdown (the default for `pg_ctl stop`) closes sessions and rolls back open transactions. Apps already handle this, because it is what they see when Postgres restarts.
- Closing a socket to Postgres in the middle of a transaction makes Postgres roll it back. So nothing half-done stays in the database.
- Rejected: wait for connections, with a time limit. More code and a second flag, for a case (stopping during a test) where nobody needs the sessions to finish.
- How: `serve` keeps its connection tasks in a `JoinSet`. On shutdown it calls `abort_all`, then waits until each task has ended. A connection that was aborted is not reported as an error.

**B. Reserve room in the trace channel before forwarding a statement (D-061).**
- The problem: an abort stops a task at its next `.await`. Today a connection forwards a statement first, then sends its trace event, and that send can wait when the channel is full. An abort during that wait would lose the line of a statement that Postgres did get.
- The fix: for a message we trace, the connection first reserves a place in the channel (it can wait here), then decodes, then forwards, then sends the event with the permit. The last send never waits, so there is no `.await` between "forwarded" and "line queued".
- So the rule is exact: **if the whole message went to Postgres, its line is in the trace.** An abort before or during the forward means no line, and Postgres never runs a message it did not fully receive.
- Normal behaviour does not change. Backpressure works as before (D-047): a full channel still makes the connection wait, only a moment earlier.
- Rejected: accept the gap. It is small (only when 1024 events are already queued), but it breaks the promise that the trace is complete.

**C. Catch SIGINT and SIGTERM with Tokio's `signal` feature (D-062).**
- `tokio::signal::ctrl_c()` catches SIGINT. `tokio::signal::unix::signal(SignalKind::terminate())` catches SIGTERM. Both are in Tokio. We only turn on its `signal` feature, so there is no new crate.
- `serve` takes the shutdown as a future argument ("finish when this future finishes"). `main` passes the signal future. Tests pass a channel they control. So the same `serve` code runs in both.
- On Windows there is no SIGTERM; there the proxy reacts to Ctrl-C only.
- Rejected: `tokio-util`'s `CancellationToken`. It is a good tool, but it is a new crate, and one future plus a `JoinSet` is enough here.
- Not in this step: a second Ctrl-C to force an exit. The shutdown takes milliseconds, and SIGKILL still works.

**D. Test the signals with the real binary (D-063).**
- A signal goes to a whole process. A test that sends SIGTERM to its own process would stop the test. So the signal test runs `interleave proxy` as a child process, the same way the tests already run psql (D-028).
- `serve`'s own shutdown path is also tested in the test process, with a channel as the shutdown future.

## Step 11 check
1. `sigterm_flushes_the_whole_trace` and `sigint_flushes_the_whole_trace`: start the binary, run 2 psql commands (3 statements), keep a tokio-postgres connection open, send the signal. The proxy exits with code 0 within 5 s. `trace.jsonl` has exactly the 3 lines, each one valid JSON. The open connection sees its socket close.
2. `serve_stops_on_shutdown_with_open_connection`: in process; an idle connection is open; the shutdown future finishes; `serve` returns within 1 s, and the writer ends with the right count.
3. Unit test: the trace send no longer waits after the forward (the permit order), and a full channel still makes the connection wait.
4. All earlier tests pass. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-060 (close open connections at once on shutdown), D-061 (reserve trace room before forwarding), D-062 (SIGINT and SIGTERM through Tokio's `signal` feature; shutdown as a future argument), D-063 (signal tests run the real binary).

## Step 11 result (2026-11-16)
- **Code:** `serve` takes a `shutdown` future and keeps connection tasks in a `JoinSet` (`src/lib.rs`). `main` installs the signal handlers, waits for the writer at the end, and prints `interleave: stopped; wrote N trace lines to ...` (`src/main.rs`). The frame loop reserves the trace place before it forwards (`src/frame.rs`). Tokio's `signal` feature is on.
- **New tests:** `tests/shutdown.rs` (`sigterm_flushes_the_whole_trace`, `sigint_flushes_the_whole_trace`, `serve_stops_on_shutdown_with_open_connection`) and the unit test `full_trace_channel_holds_the_statement_before_it_is_forwarded`.
- **Results:** on SIGTERM and on SIGINT, the binary exits with code 0, prints "wrote 3 trace lines", the trace has exactly `SELECT 1`, `SELECT 2`, `SELECT 3`, and the open connection is closed. In process, `serve` returns within 1 s with an idle connection open, the writer reports 1 line, and no connection error is reported.
- **Break on purpose:** without `abort_all`, all 3 shutdown tests fail. With the old "forward, then wait for room" order, the unit test fails. Both undone.
- **Stable:** 5 full `cargo test` runs in a row: 36 unit, 14 end-to-end, 3 shutdown, 7 startup tests, all passing. fmt and clippy clean.
