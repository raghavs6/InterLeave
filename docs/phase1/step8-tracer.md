# Phase 1, step 8: the tracer writes trace.jsonl

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** Every statement run that step 7 prints to stderr now also goes to a file, `trace.jsonl`, one JSON object per line. Notes and errors stay on stderr.

```text
{"seq":1,"ts_us":1761955200123456,"conn":1,"kind":"query","sql":"SELECT 1"}
{"seq":2,"ts_us":1761955200130001,"conn":2,"kind":"execute","statement":"P_1","sql":"UPDATE pgbench_accounts SET abalance = abalance + $1 WHERE aid = $2;"}
```

**Why it matters.** This file is the phase 1 goal ("every statement goes to trace.jsonl"). The analyzer (phase 4) reads it to find "read, then write" patterns. It also gives us the end-to-end check that D-035 asked for: the SQL in the trace must equal the SQL the client sent.

## New words

| Word | Meaning |
|---|---|
| JSON Lines (`.jsonl`) | A text file with one complete JSON object on each line. Easy to append, and easy to read line by line. |
| Channel | A queue between tasks. Senders put values in; one receiver takes them out, in order. |
| Bounded channel | A channel with a fixed size. When it is full, a sender waits until there is space. |
| Backpressure | "Slow down, I am full." The waiting sender in a bounded channel. |
| `serde` | The standard Rust crate to turn structs into formats like JSON. `serde_json` is its JSON part. |
| Blocking pool | A set of extra threads that Tokio keeps for work that blocks, like file writes, so the async threads keep serving sockets. |

## The data flow

```text
conn 1 task ─┐
conn 2 task ─┼─ run events ─> [ bounded channel, 1024 ] ─> writer (blocking pool) ─> trace.jsonl
conn 3 task ─┘                 (full? sender waits)          adds seq, writes a line,
                                                              flushes when idle
```

## Decisions in step 8

**A. One writer owns the file. Connections send events over a bounded Tokio channel (1024 events), and wait when it is full.**
- One owner means lines never interleave and no lock is needed.
- Bounded, and the sender waits: **no line is ever lost**. A trace with a missing line could hide a race. The cost: if the disk is very slow, the proxy slows down too. For a test tool, a complete trace is worth more than speed.
- Rejected: an unbounded channel. Never waits, but memory grows without limit if the writer falls behind.
- Rejected: drop events when full. Fast, but a silent gap in the trace.
- This needs Tokio's `sync` feature (channels). Not a new crate.

**B. The writer runs on Tokio's blocking pool (`spawn_blocking`), with a normal `std::fs::File` in a `BufWriter`.**
- File writes block the thread. On an async thread, that would also pause every connection on it. The blocking pool exists for this.
- `BufWriter` collects lines in memory and writes them in big pieces. The writer flushes (pushes the buffer to the file) whenever the channel is empty, and at the end. So under load it writes big pieces, and when idle the file is up to date.
- Rejected: `tokio::fs`. It sends every single write to the blocking pool, one at a time. That is slower for many small lines.
- Rejected: flush after every line. Simple, but one system call per statement.

**C. Format: JSON Lines with `serde` and `serde_json`. These are two new crates in `Cargo.toml`, already chosen in D-006 for traces; I need your sign-off to add them now.**
- Fields: `seq` (1, 2, 3, ... in the order the writer receives them), `ts_us` (time in microseconds), `conn` (D-043), `kind` (`"query"` or `"execute"`), `statement` (only for execute), `sql`.
- Why `serde_json`: SQL text can hold quotes, new lines and any Unicode. Correct JSON escaping by hand is easy to get wrong. `serde_json` is the standard.
- Rejected: hand-written JSON. Fewer crates, but an escaping bug corrupts the trace.
- Rejected: CSV. SQL with commas and new lines makes CSV fragile.

**D. `ts_us` is wall-clock time (microseconds since 1970), taken in the connection task when the message is forwarded. `seq` gives the exact order.**
- Wall-clock time lets you match a trace line with the app's own logs.
- Two lines can have the same `ts_us`, and wall-clock time can jump (for example when the clock is corrected). So the order is `seq`, not `ts_us`. Within one connection, `seq` order is send order, because each connection sends its events in order.
- Rejected: time since the proxy started (monotonic). Never jumps, but cannot be matched to app logs.

**E. Flag `--trace <path>`, default `trace.jsonl`. The file is replaced (truncated) when the proxy starts.**
- One proxy run is one trace. Appending would mix runs, and `seq` would restart in the middle of the file.
- Rejected: append. Rejected: no default (a required flag). A default keeps `interleave proxy` working with no flags.

**F. Only statement runs go to the trace. Notes ("unknown portal", "could not decode") stay on stderr.**
- The trace is data for the analyzer. Notes are for the developer.
- Tradeoff: a reader of the trace alone cannot see a gap. Revisit if the analyzer needs to know about gaps.

**G. `serve` takes the channel's sender. Tests pass their own channel and read events directly.**
- So the end-to-end tests check events in memory, without files and without waiting for a flush. A separate unit test checks the writer: send events, close the channel, read the file.
- The writer stops when every sender is gone (the channel closes), then it flushes. That is its stop signal (AGENTS.md task rule).

**H. Known gap until step 10 (shutdown):** Ctrl-C kills the process at once. Lines still in the channel or the buffer are lost. Because the writer flushes whenever it is idle, the loss is only the last moment of traffic. Step 10 stops the proxy cleanly, so the writer drains first.

## Step 8 check
1. Unit test: the writer turns 3 events (one with quotes and a new line in the SQL) into 3 valid JSON lines, with `seq` 1, 2, 3, and stops when the channel closes.
2. End-to-end test (the D-035 guard): psql sends 3 known statements, including one with quotes and Unicode. The events have exactly that SQL, in that order.
3. End-to-end test: `pgbench -M prepared -c 2 -t 25` gives exactly 350 execute events (2 × 25 × 7).
4. By hand: `interleave proxy --trace /tmp/t.jsonl`, run psql and pgbench, and check every line with `jq` (each line parses; `seq` has no gaps).
5. Break on purpose: the body length off by one in the frame loop (as in step 5). This time the end-to-end tests must fail.
6. All earlier tests pass. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-047 (bounded channel to one writer; never drop), D-048 (writer on the blocking pool with BufWriter, flush when idle), D-049 (JSON Lines with serde and serde_json; fields), D-050 (wall-clock `ts_us` plus `seq`), D-051 (`--trace` flag, truncate; notes stay on stderr).

## Step 8 result (2026-11-15)
- **New module `src/trace.rs`:** the channel, the writer, and the JSON line. `serve` takes a `TraceSender`; `main` starts the writer from `--trace`. Two new crates: `serde` and `serde_json` (signed off, D-049).
- **Unit tests (2 new):** the writer turns 3 events (one SQL with `"`, a new line and `é`) into 3 valid JSON lines with `seq` 1, 2, 3, and stops when the senders drop; a bad path fails at start.
- **Frame tests:** the app-direction tests now also check the runs sent to the tracer (only the readable Query is a run; Parse and a lone Bind are not; a Query over 16 MiB sends nothing).
- **End-to-end tests (2 new, the D-035 guard):**
  - psql sends `SELECT 1`, `SELECT 'it''s', 'é', '😀'` and `SELECT 3 AS "x y"`. The tracer gets exactly those 3 strings, in order.
  - `pgbench -M prepared -c 2 -t 25` gives exactly 350 execute runs, and no extra ones 200 ms later.
- **By hand:** `interleave proxy --trace /tmp/ilpg/t.jsonl` with psql and `pgbench -M prepared -c 8 -j 2 -t 100` (800/800 transactions, 0 failed): 5,603 lines (5,600 execute = 800 × 7, plus 3 queries), every line parses with `jq`, `seq` is 1 to 5,603 with no gaps, 10 connections, each connection's statements in the right order, and an old line in the file was gone (truncated).
- **Break on purpose (body length off by one):** in step 5 all end-to-end tests still passed. Now **7 of 8 fail**, including both trace tests. The 8th (`sslmode=require`) never gets past the startup phase, so it cannot see framing. The D-035 gap is closed.
- **A test bug I hit and fixed:** the new pgbench test first ran `pgbench -i` in the same database as `pgbench_8_clients`. When cargo ran them in parallel, one init dropped the other's tables (`relation "pgbench_branches" does not exist`). Postgres's statement log showed both inits in `db=postgres`. The new test now uses its own database, `il_prepared_test`. 5 full runs in a row passed.
- All 45 tests pass. fmt and clippy clean.
