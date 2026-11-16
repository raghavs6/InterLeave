# Phase 1, step 10: failure paths (clean close, drops, startup timeout)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** It makes the proxy behave correctly when a connection ends in a bad or unusual way, and it adds a test for each case:
1. A client closes without reading Postgres's last answer (the `Broken pipe` bug from step 9).
2. A client dies in the middle of a query.
3. Postgres drops the connection in the middle of a transaction.
4. A client connects and never sends anything.

**Why it matters.** AGENTS.md section 9 lists these as cases interLeave must always handle. Later the gate will **hold** connections on purpose, so a connection that ends while held is normal, not rare. Each case must end the connection's task cleanly: no hang, no leaked Postgres connection, no false error.

**Change to the plan.** The old step 10 was "shutdown and failure paths". That is two new things. So step 10 is the failure paths, and **step 11 is clean shutdown** (Ctrl-C and `docker stop` stop the proxy and flush the trace). The PR becomes step 12.

## New words

| Word | Meaning |
|---|---|
| Broken pipe (`EPIPE`) | The error you get when you write to a socket whose other end has already closed. |
| Connection reset (`ECONNRESET`) | The other end closed hard (it sent a "reset"), so the connection is gone. |
| Half-close | One side says "I will send no more" but still reads. A full close stops both directions. |
| Terminate (`X`) | The message a client sends to say "I am leaving". Postgres closes the connection after it. |
| `pg_terminate_backend(pid)` | A Postgres function that ends another connection's server process. We use it to simulate "Postgres dropped the connection". |

## Case 1: the Broken pipe bug, found

I added a debug print to each frame loop and ran the tokio-postgres probe 3 times, then traced the proxy's system calls with `strace`. The cause is the same every time:

```text
tokio-postgres (when the client is dropped):
   sends  C (Close statement s0), S (Sync), X (Terminate)
   then   closes its socket fully, without reading any answer

Postgres:  answers  3 (CloseComplete), Z (ReadyForQuery), then closes

proxy, Postgres -> app loop:
   sendto(app, "3...") = 5          ok
   sendto(app, "Z...") = EPIPE      <- the app is already gone
```

So the app->Postgres loop ends cleanly (`Ok`), and the Postgres->app loop fails with `BrokenPipe` because it forwards an answer the app will never read. psql does not do this: it waits for the answers, so both loops end `Ok`. Nothing is lost in either case. The proxy only reports a normal close as an error.

## Decisions in step 10

**A. A write to a peer that has gone away is a normal end, not an error, when that peer had already finished sending.**
- "Gone away" means the write fails with `BrokenPipe`, `ConnectionReset` or `ConnectionAborted`.
- The rule: if the app->Postgres loop ended cleanly (the app sent everything it wanted, often Terminate) and then the Postgres->app loop gets "gone away", the app left early. That is a normal close, so print nothing.
- Every other error is still printed. For example, if the app vanishes **in the middle** of its own messages, the app->Postgres loop fails first, and the proxy reports it.
- To know which loop ended how, the connection task waits for both loops with `tokio::join!` (both results), not `try_join!` (stops at the first error). `try_join!` cannot tell us that the other loop already ended cleanly.
- Rejected: hide all `BrokenPipe` errors. Simpler, but it would also hide real mid-session drops, which the gate will need to see.
- Rejected: keep reading answers after the client is gone, and drop them. More code for the same result.

**B. When one side's connection dies, the proxy closes the other side at once.**
- This already happens: when a loop fails, the task ends and both sockets are dropped (closed). Step 10 adds tests to prove it, for both directions.
- Client dies mid-query: the proxy closes its Postgres socket. Postgres notices when it next tries to send (here, when `pg_sleep` ends) and ends that server process. So no Postgres connection leaks.
- Postgres drops mid-transaction: Postgres first sends an error (`FATAL: terminating connection due to administrator command`), then closes. The proxy forwards the error, then closes the app's socket. The app sees the real Postgres error, as it would without the proxy.

**C. A startup timeout: a client that does not finish the startup phase in time is closed. Flag `--startup-timeout`, default 60 seconds.**
- This closes the known gap from D-033: today a client that connects and sends nothing keeps a task waiting forever.
- 60 seconds is Postgres's own default for the same thing (`authentication_timeout`; checked on our test server: `1min`). So the proxy is never stricter than Postgres.
- The timeout covers only the startup phase (TLS question and first real message). After login, a connection may be idle for hours, for example in an app's connection pool. That is normal and must not be cut.
- It is a flag because AGENTS.md says timeouts are flags, never hard-coded. Tests use a short value (300 ms).
- Rejected: no timeout. A slow leak of tasks and sockets.
- Rejected: an idle timeout for the whole connection. It would break connection pools.

## Step 10 check
1. `tokio_postgres_close_is_not_an_error`: run tokio-postgres and drop the client. The proxy reports no error for that connection. To check this in a test, the connection's error must be visible, so `serve` reports connection errors through the same place tests can read (I will pass errors back as a counted list in tests; stderr stays the output for people).
2. `client_killed_mid_query_frees_postgres`: psql runs `SELECT pg_sleep(2)` through the proxy; the test kills psql (SIGKILL). Within 5 s, that server process is gone from `pg_stat_activity`.
3. `postgres_drop_mid_transaction_reaches_client`: psql opens a transaction and sleeps; a side connection calls `pg_terminate_backend` on its server process. psql exits with "terminating connection due to administrator command", within the client time limit.
4. `silent_client_is_closed_after_startup_timeout`: a raw TCP client connects and sends nothing. With `--startup-timeout 300ms`, the proxy closes it within 1 s. A client that sends SSLRequest and then nothing is closed too.
5. An idle connection after login is **not** closed: psql connects, waits 1 s (longer than the 300 ms startup timeout), then runs `SELECT 1` successfully.
6. All earlier tests pass. fmt, clippy, test clean.

## A question in check 1

To test "no error was reported", the test must see the proxy's connection errors. Today they only go to stderr. Two options:
- **(Recommended)** `serve` takes an extra small channel for connection errors (or returns a count). Tests read it; `main` prints them to stderr as now.
- Capture stderr in the test by running the `interleave` binary as a child process instead of in-process. Real, but slower, and the other tests start the proxy in-process.

I will use the recommended option unless you prefer the other.

## DECISIONS.md entries this step adds
D-056 (split old step 10: failure paths now, shutdown in step 11), D-057 (a write to a peer that already finished sending is a normal close; `join!` instead of `try_join!`), D-058 (startup timeout flag, default 60 s like `authentication_timeout`), D-059 (connection errors also go to a channel tests can read).

## Step 10 result (2026-11-15)
- **Code** (`crates/interleave/src/lib.rs`, `src/main.rs`, `src/frame.rs`):
  - `--startup-timeout` flag (D-058), with a unit test for fractions and bad values.
  - `ConnError` and `error_channel` (D-059). `main` prints the errors.
  - How a connection ends (D-057): `select!` over the two loops, and the "app is gone" rules.
  - The frame loop treats a reset between messages as an end of stream. Two new unit tests: a reset after whole messages is `Ok`, and a reset at every cut point inside a message is an error.
- **New tests:** `tokio_postgres_close_is_not_an_error`, `client_killed_mid_query_frees_postgres`, `postgres_drop_mid_transaction_reaches_client`, `idle_after_login_is_not_closed` (in `tests/passthrough.rs`), `silent_client_is_closed_after_startup_timeout` and `ssl_request_then_silence_is_closed_after_startup_timeout` (in `tests/startup.rs`).
- **Changes from the design above:**
  1. `select!`, not `join!`. `join!` can hang when the app resets in the middle of a message while Postgres is idle.
  2. My first version of the tokio-postgres test passed even with the fix removed. It waited for the driver's connection task, and that task reads the answers. So I changed the test to the real program shape: tokio-postgres on its own runtime, and the runtime stops at the end, like the end of `#[tokio::main]`. Now the test fails without the fix (2 or 3 `Broken pipe` errors out of 3 connections).
  3. The stress runs found two more timing cases (the Postgres loop fails first; a reset instead of an end of stream). D-057 lists all three and how each is handled.
- **Test settings:** the end-to-end tests use a 1 s startup timeout. The idle test waits 2 s. The startup tests use 300 ms.
- **Client killed mid-query:** after `kill -KILL` of psql during `pg_sleep(2)`, its server process left `pg_stat_activity` within 5 s. So no Postgres connection leaks.
- **Postgres drop mid-transaction:** psql exits at once with `terminating connection due to administrator command`, not after the 10 s sleep. The proxy reports no error.
- **Break on purpose:** peer-gone rule off makes the tokio-postgres test fail; startup timeout ×1000 makes both silent-client tests fail. Both undone.
- **Stable:** `tokio_postgres_close_is_not_an_error` passed 30 runs in a row (90 connections). 5 full `cargo test` runs in a row: 35 unit, 14 end-to-end, 7 startup tests, all passing. fmt and clippy clean.
