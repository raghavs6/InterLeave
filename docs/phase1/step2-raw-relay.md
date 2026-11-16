# Phase 1, step 2: raw byte relay (Tokio)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** The proxy waits for connections on `--listen`. For each app connection, it opens one new connection to `--upstream`. Then it copies bytes both ways until one side closes. It does not look at the bytes at all.

```text
app (psql) ──TCP──> [ listener :6432 ]
                         │ accept
                         v
                   spawn one task per connection
                         │
                         ├─ connect to Postgres :5432
                         └─ copy bytes both ways until one side closes
                              app ──bytes──> Postgres
                              app <──bytes── Postgres
```

**Why it matters.** This is the thinnest proxy that works. If `psql` and `pgbench -c 8` work through it, the plumbing (sockets, tasks, async) is right. Every later step changes only what happens *inside* the copy.

## New words

| Word | Meaning |
|---|---|
| Future | A value that says "this work will finish later". Nothing runs until something `.await`s it. |
| `.await` | "Pause this function here until the future is done. Let other work run meanwhile." |
| Task | A future that Tokio runs on its own, like a very cheap thread. `tokio::spawn` starts one. |
| Runtime | The Tokio engine that runs tasks on a few OS threads and wakes them when a socket has data. |

Go comparison: a Tokio task is like a goroutine, and `.await` is like a blocking call inside a goroutine. The difference: in Rust you must write `.await` at every point where the task can pause, so you can see every pause point in the code. That matters a lot for the gate later: the gate *is* one deliberate `.await`.

## Decisions in step 2

**A. Add Tokio, with only the features we use: `rt-multi-thread`, `macros`, `net`, `io-util`.**
- Tokio is approved in D-006. Its features are opt-in parts. `net` gives sockets, `io-util` gives the copy helper, `macros` gives `#[tokio::main]`, `rt-multi-thread` gives the runtime.
- Rejected: `features = ["full"]`. It works, but it compiles parts we do not use and hides what we depend on.

**B. One upstream connection for each app connection (1 to 1). No pooling.**
- The gate must hold *one transaction*. A Postgres transaction lives on one server connection. If the proxy shared server connections between app connections (like PgBouncer does), one app transaction could move between server connections, and the gate could not hold it cleanly.
- Rejected: a connection pool in the proxy. Faster for real apps, but wrong for our job, and a lot of code.

**C. One Tokio task per app connection, and `tokio::io::copy_bidirectional` inside it.**
- `copy_bidirectional` copies both directions at once and returns when both sides are done. It is about 1 line instead of about 30.
- Rejected: two tasks per connection (one for each direction). More code, and we must then join two tasks and stop one when the other fails. We will need our own loop in step 5 (framing), so we replace this then, not now.
- Rejected: one OS thread per connection. Works for `pgbench -c 8`, but the gate holds connections that wait a long time, and tasks make that cheap.

**D. Turn off Nagle's algorithm (`set_nodelay(true)`) on both sockets.**
- Nagle's algorithm makes the OS wait a little to combine small writes into one packet. Postgres messages are small, and the client waits for each answer, so Nagle adds delay. Postgres itself turns Nagle off on its sockets. A proxy that leaves it on adds latency that is not Postgres's.
- Rejected: leave the OS default. Simpler, but it can add up to about 40 ms per round trip in bad cases (Nagle plus delayed ACK).

**E. Errors on one connection are printed to stderr and end only that connection. The proxy keeps running.**
- One bad client must not kill the proxy for the other 7 pgbench clients.
- Print with `eprintln!` for now. Rejected for now: the `tracing` crate (structured logs). It is the standard for Tokio apps and we will likely want it, but it is a new crate for your sign-off, and `eprintln!` is enough to see errors in step 2.

**F. Known gap, on purpose: spawned tasks have no stop signal yet.**
- AGENTS.md says every task needs an owner and a way to stop. In step 2, Ctrl-C ends the process, and the OS closes every socket. That is safe, but not clean. Step 9 adds a real shutdown signal and tests for it. I flag it here so it is not forgotten.

**G. Bytes pass through unchanged, including SSLRequest.**
- So in step 2, if the upstream Postgres has TLS on, `psql` and Postgres agree on TLS *through* the proxy, and the proxy sees only encrypted bytes. That still "works" for step 2. Step 4 makes the proxy answer `N` itself, so the bytes stay readable.

## Step 2 check
1. Start a local Postgres 16 in a temp folder (`initdb` + `pg_ctl`, ssl off).
2. `interleave proxy --upstream 127.0.0.1:<pg port>`.
3. `psql -h 127.0.0.1 -p 6432 -c 'SELECT 1'` prints `1`.
4. `pgbench -i` and then `pgbench -c 8 -j 2 -T 10` through port 6432 finish with 0 failed transactions.
5. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-021 (Tokio and its features), D-022 (1-to-1 connections, no pool), D-023 (task per connection with `copy_bidirectional`), D-024 (TCP_NODELAY), D-025 (per-connection errors to stderr; shutdown deferred to step 9).

## Step 2 result (2026-10-22)
- `psql -p 6432 -c 'SELECT 1'` printed `1`. `pg_stat_ssl` showed `ssl = f` for the connection.
- `pgbench -i`, then `pgbench -c 8 -j 2 -T 10` through the proxy: 15,960 transactions, 0 failed.
- With upstream down, each client got "server closed the connection", the proxy printed `Connection refused`, and it kept running.
- One unbenchmarked side note: in a debug build, one 10-second run had 5.0 ms average latency through the proxy and 3.3 ms direct. That is one run, not a finding (AGENTS.md: 5 runs, release build). Phase 9 measures overhead properly.
