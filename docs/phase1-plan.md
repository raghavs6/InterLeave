# Phase 1 plan: passthrough proxy and trace

**Phase goal (from `PROJECT.md`):** `psql` and `pgbench -c 8` work through the proxy. Every SQL statement goes to `trace.jsonl`.

We build it in small steps. Each step adds one new thing. After each step, I stop, explain it, and wait for your go.

## Words used in this file

| Word | Meaning |
|---|---|
| Package | One folder with a `Cargo.toml`. It holds at most one library crate and any number of program crates. |
| Crate | One unit the compiler builds: a library (`lib.rs`) or a program (`main.rs`). |
| Workspace | A group of packages that build together and share one `Cargo.lock`. |
| Relay | Code that copies bytes from one socket to another, in both directions. |
| Frame | One complete Postgres message: a 1-byte type, a 4-byte length, then the body. |
| Startup phase | The first messages on a new connection, before the first query. They have no type byte. |

## The steps

```text
 1. Workspace + CLI skeleton        -> verify: `interleave proxy --help`; bad flag gives an error
 2. Raw byte relay (Tokio)          -> verify: psql `SELECT 1` and `pgbench -c 8` through port 6432
 3. Test harness with real Postgres -> verify: `cargo test` starts Postgres and runs step 2's check
 4. Startup phase                   -> verify: proxy answers `N` to SSLRequest; cancel (Ctrl-C in psql) still works
 5. Message framing                 -> verify: frames are forwarded byte-for-byte; tests still pass
 6. Decode statements               -> verify: proxy logs the SQL of Query and Parse messages
 7. Tracer writes trace.jsonl       -> verify: one JSON line per statement, for psql and pgbench
 8. Extended protocol tests         -> verify: `pgbench -M extended` and `-M prepared`, tokio-postgres
 9. Shutdown and failure paths      -> verify: Ctrl-C, client drops, Postgres drops; no hung tasks
10. Phase PR                        -> verify: fmt, clippy, tests clean; PR explains D-numbers
```

Why this order:
- Steps 1 to 3 give a working path end to end before any parsing. If the relay is wrong, we see it early.
- Step 3 comes before parsing so that every later step has an automatic check.
- Steps 4 and 5 change how bytes move. Step 6 only reads a copy of them. So a decode bug cannot break the relay.

## Step 1 in detail: workspace + CLI skeleton

**What it does.** It creates the Cargo workspace and one program, `interleave`. The program has one subcommand, `proxy`, with two flags. It parses the flags, prints them, and exits. It does not open any socket yet.

```text
$ interleave proxy --listen 127.0.0.1:6432 --upstream 127.0.0.1:5432
listen=127.0.0.1:6432 upstream=127.0.0.1:5432
```

**Why it matters.** Every later step needs a place to put code and a way to pass ports. Ports must be flags, never hard-coded (AGENTS.md, Rust conventions).

### Decisions in step 1

**A. Layout: one workspace with one crate, `crates/interleave`, that has both `lib.rs` and `main.rs`.**
- Rust rule you need here: tests in a crate's `tests/` folder can call only the crate's *library* (`lib.rs`). They cannot call into `main.rs`. So the proxy logic goes in `lib.rs`, and `main.rs` only reads flags and calls the library. Step 3's tests then call the proxy directly.
- Rejected: several crates now (`interleave-proxy`, `interleave-cli`, ...). That is structure for code that does not exist yet. We split a crate out when a second part needs its own dependencies (for example the analyzer with `pg_query`, which builds C code).
- Rejected: a plain crate with no workspace. The brief says one workspace, and it costs one 5-line file now.

**B. CLI: subcommand `interleave proxy`, built with `clap`'s derive API.**
- `clap` is already approved in D-006. "Derive" means you write a plain struct, and `clap` builds the parser from the struct's fields. It is less code than the "builder" API, and the struct documents the flags.
- The subcommand is named `proxy`, not `capture`. In `PROJECT.md`, *capture* means "send each request one at a time and record". That needs the proxy *and* a request driver (phase 3). `proxy` is the honest name for what phase 1 builds. Later `capture` can start the proxy inside itself.
- Rejected: flat flags with no subcommand. The brief already plans `init`, `record`, `capture`, `analyze`, `attack`, so a subcommand now avoids a breaking change later.

**C. Flags: `--listen` (default `127.0.0.1:6432`) and `--upstream` (default `127.0.0.1:5432`). Both are typed as `SocketAddr`.**
- The default listen address is `127.0.0.1`, not `0.0.0.0`. The MVP has no TLS, so it must not accept connections from other machines by default. Docker users can pass `--listen 0.0.0.0:6432` on purpose.
- `SocketAddr` means `clap` rejects `--listen banana` before our code runs.
- Rejected: a hostname for upstream (for example `db:5432` in Docker compose). `SocketAddr` needs an IP. We change the type to a string when the Docker service needs it (phase 8). Not now.
- The `--trace` flag comes in step 7, when something uses it.

**D. Errors: `main` returns `Result<(), Box<dyn std::error::Error>>` for now. No `anyhow` crate.**
- `Box<dyn Error>` means "any error type, stored on the heap". It is in the standard library. `?` works on it.
- Rejected: `anyhow` now. It gives nicer error context, but it is a new crate (needs your sign-off), and step 1 has no error to give context to. We can revisit at step 2 or 9.

**E. Rust edition 2024. No `rust-toolchain.toml` pin.**
- Edition 2024 is the current edition. An edition is a set of language rules a crate opts in to; crates of different editions still work together.
- Rejected: a toolchain pin file. It helps teams keep one compiler version. For now, any recent stable Rust works, and CI can pin later.

**F. Branch `phase-1-proxy`, started from PR #2's branch, not from `main`.**
- PR #2 (co-author and branch rules, D-015 and D-016) is not merged yet. If phase 1 started from `main`, my new DECISIONS.md entries would also be numbered D-015 and up, and the two PRs would clash.
- Effect: when PR #2 merges, the phase 1 PR shows only the phase 1 changes. If PR #2 changes before merge, I rebase.

### Step 1 check
1. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` are clean.
2. `cargo run -- proxy --help` lists both flags with defaults.
3. `cargo run -- proxy --listen banana` exits with an error that names the flag.

### DECISIONS.md entries this step adds
D-017 (crate layout), D-018 (CLI shape and flags), D-019 (std errors for now), D-020 (phase 1 step order and base branch).

## Step 2 in detail: raw byte relay (Tokio)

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

### New words

| Word | Meaning |
|---|---|
| Future | A value that says "this work will finish later". Nothing runs until something `.await`s it. |
| `.await` | "Pause this function here until the future is done. Let other work run meanwhile." |
| Task | A future that Tokio runs on its own, like a very cheap thread. `tokio::spawn` starts one. |
| Runtime | The Tokio engine that runs tasks on a few OS threads and wakes them when a socket has data. |

Go comparison: a Tokio task is like a goroutine, and `.await` is like a blocking call inside a goroutine. The difference: in Rust you must write `.await` at every point where the task can pause, so you can see every pause point in the code. That matters a lot for the gate later: the gate *is* one deliberate `.await`.

### Decisions in step 2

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

### Step 2 check
1. Start a local Postgres 16 in a temp folder (`initdb` + `pg_ctl`, ssl off).
2. `interleave proxy --upstream 127.0.0.1:<pg port>`.
3. `psql -h 127.0.0.1 -p 6432 -c 'SELECT 1'` prints `1`.
4. `pgbench -i` and then `pgbench -c 8 -j 2 -T 10` through port 6432 finish with 0 failed transactions.
5. fmt, clippy, test clean.

### DECISIONS.md entries this step adds
D-021 (Tokio and its features), D-022 (1-to-1 connections, no pool), D-023 (task per connection with `copy_bidirectional`), D-024 (TCP_NODELAY), D-025 (per-connection errors to stderr; shutdown deferred to step 9).

### Step 2 result (2026-10-22)
- `psql -p 6432 -c 'SELECT 1'` printed `1`. `pg_stat_ssl` showed `ssl = f` for the connection.
- `pgbench -i`, then `pgbench -c 8 -j 2 -T 10` through the proxy: 15,960 transactions, 0 failed.
- With upstream down, each client got "server closed the connection", the proxy printed `Connection refused`, and it kept running.
- One unbenchmarked side note: in a debug build, one 10-second run had 5.0 ms average latency through the proxy and 3.3 ms direct. That is one run, not a finding (AGENTS.md: 5 runs, release build). Phase 9 measures overhead properly.

## Step 3 in detail: test harness with real Postgres

**What it does.** `cargo test` starts the proxy inside the test, points it at a real Postgres, and runs step 2's checks automatically: `psql -c 'SELECT 1'` and `pgbench -c 8` through the proxy.

**Why it matters.** In step 2, I ran the checks by hand. From step 4 on, every change touches the bytes, and a hand check is easy to forget. With this step, every later step gets the same check for free.

### Decisions in step 3

**A. Where the test Postgres comes from: an already-running Postgres, named by an env var `INTERLEAVE_TEST_PG` (for example `postgres://postgres@127.0.0.1:5432/postgres`).** The test fails with a clear message if the var is missing.
- On your laptop: one `docker compose up -d` with a small `docker-compose.yml` that I add (Postgres 16).
- In GitHub Actions later: a `services: postgres` block, which is Docker on the runner. A matrix can run Postgres 16, 17 and 18.
- In this cloud machine (no Docker): I start a local Postgres 16 by hand, the same way I did for step 2.
- Rejected: **testcontainers** (the test starts a Docker container itself). It is the nicest on a laptop, but it cannot run here (no Docker), and it adds a crate.
- Rejected: **the test runs `initdb` and `pg_ctl` itself** (a fresh Postgres per run, no Docker). It works on Linux CI, but it needs Postgres server binaries on every machine (on a Mac, `brew install postgresql@16`), and `initdb` refuses to run as root, which breaks in containers like this one.
- Rejected: **skip the test when the var is missing.** A skipped test looks green. We would think the proxy works when nothing ran.

**B. The test starts the proxy on port 0.** Port 0 means "OS, pick any free port". Then two tests never fight over 6432. For this, I split `run_proxy` into two parts: `bind` (open the port) and `serve` (accept and relay). The test calls `bind` first, asks the OS which port it got, then starts `serve` in a task. `main` still calls both, so the CLI does not change.

**C. The test runs the real `psql` and `pgbench` programs as child processes.** It does not use a Rust Postgres client yet.
- Why: these are the exact tools in the phase goal. A real Rust driver (tokio-postgres) comes in step 8 for the extended protocol.
- Cost: the machine that runs `cargo test` needs the Postgres *client* tools (`psql`, `pgbench`) on its PATH. On a Mac: `brew install libpq`. On Ubuntu CI they are already installed.

**D. pgbench runs a fixed count (`-t 50` per client), not a fixed time (`-T 10`).** A count gives the same work on every run and an exact expected number (8 × 50 = 400 transactions). A time gives a different count each run and makes the test slower.

**E. The test uses `#[tokio::test(flavor = "multi_thread")]`.** Running `psql` blocks the test's own thread while it waits. With the multi-thread runtime, the proxy's tasks keep running on the other threads. With the default single-thread test runtime, the proxy would freeze while the test waits for `psql`, and the test would hang.

### Step 3 check
1. With `INTERLEAVE_TEST_PG` set, `cargo test` runs the two end-to-end tests and they pass.
2. Without it, the test fails with a message that says how to set it.
3. I break the relay on purpose (drop the server-to-client copy) and confirm that the test fails. Then I undo it. This proves the test can catch a broken proxy.
4. fmt, clippy, test clean.

### DECISIONS.md entries this step adds
D-026 (test Postgres from an env var, not testcontainers), D-027 (bind/serve split and port 0), D-028 (real psql and pgbench as child processes, fixed transaction count).

### Step 3 result (2026-10-22)
- With `INTERLEAVE_TEST_PG=127.0.0.1:55432 PGUSER=postgres`, `cargo test` runs `psql_select_1` and `pgbench_8_clients` (400/400 transactions, 0 failed) in about 0.5 s.
- Without the var, the tests fail with the setup message.
- Broken on purpose (only app to Postgres copied): the first version **hung**, because psql waited forever for a reply. So the tests now run the clients with a 20 s time limit (D-028). Broken again: both tests fail in 20 s, no leftover processes. Then the relay was restored.
- Two changes from the design above: the env var is `host:port` plus the standard `PGUSER`/`PGPASSWORD` vars, not a URL (D-026); and the clients run as async child processes, so the multi-thread test runtime (decision E) is no longer needed (D-028).
- Not verified here: `docker-compose.test.yml`, because this machine has no Docker.

## Step 4 in detail: startup phase (answer `N` to SSLRequest)

**What it does.** Before the copy starts, the proxy reads the first message the app sends. It handles three cases itself, then starts the plain byte copy from step 2.

```text
app connects
   │
   v
read first message: [length: 4 bytes][code: 4 bytes][rest]
   │
   ├─ code 80877103 SSLRequest    ─> proxy answers "N" (no TLS), read the next message again
   ├─ code 80877104 GSSENCRequest ─> proxy answers "N" (no GSS encryption), read again
   ├─ code 80877102 CancelRequest ─> connect to Postgres, forward it, close
   ├─ code 196608   StartupMessage (protocol 3.0, or 3.x) ─> connect to Postgres, forward it,
   │                                                        then copy both ways (step 2)
   └─ anything else (for example a TLS hello, first byte 0x16) ─> print an error, close
```

### New words

| Word | Meaning |
|---|---|
| TLS | Encryption for a TCP connection (the "S" in HTTPS). With TLS on, the proxy sees only scrambled bytes. |
| SSLRequest | An 8-byte message that asks "can we switch to TLS?". The server answers one byte: `S` (yes) or `N` (no). |
| StartupMessage | The first real message. It says the protocol version and the user and database names. |
| CancelRequest | A message on a *new* connection that says "stop the query on connection X". psql sends it when you press Ctrl-C. |
| BackendKeyData | A message Postgres sends at login: the server's process id and a secret key. The client uses them later in a CancelRequest. |

**Why it matters.** Many clients ask for TLS first. If Postgres says `S`, the rest of the connection is encrypted, and steps 5 to 7 cannot read the SQL. So the proxy must answer the TLS question itself, and say no. (Settled: "MVP declines TLS".)

**What I checked already (hex dump, real psql 16).** I ran a tiny fake server and printed the first bytes psql sends:
`00 00 00 08 04 d2 16 2f`. That is length 8 and code `0x04d2162f` = 80877103, the SSLRequest. After I answered `N`, psql sent `00 00 00 3f 00 03 00 00 user\0postgres\0database\0postgres\0...`: length 63, protocol 3.0, then the settings. This matches the protocol docs: https://www.postgresql.org/docs/16/protocol-message-formats.html

### Decisions in step 4

**A. Answer `N` to SSLRequest *and* to GSSENCRequest.** GSSENCRequest is the same question for Kerberos encryption. libpq sends it first when the machine has Kerberos tickets. If we only handled SSLRequest, those users would fail.

**B. Read these 8-byte headers by hand. Do not add the `pgwire` crate yet.**
- Why: the startup phase is two integers. Named constants and `read_exact` are about 40 lines and easy to read. `pgwire` is built for writing Postgres *servers*; it is a big crate, and we would use 1% of it here.
- We decide about `pgwire` in step 6, where we decode real messages (Query, Parse) and it can save real work.
- Rejected: `pgwire` now. Adds a large dependency before it pays off.

**C. Connect to Postgres only after the first real message.** Today the proxy connects upstream at once. After this step, it first finishes the TLS question. So a client that only asks about TLS and leaves never opens a Postgres connection, and the SSLRequest test needs no Postgres.

**D. Forward the StartupMessage and the CancelRequest byte-for-byte.** We do not rebuild them.
- Cancel works with no extra code. The proxy uses one Postgres connection per app connection (D-022), and it passes BackendKeyData through unchanged. So the app's cancel key is the real server's key, and Postgres accepts it.
- Rejected: parse the user and database now. Nothing uses them yet. The tracer may want them in step 7.

**E. Limit the first message to 10,000 bytes, the same limit as Postgres.** Postgres rejects bigger startup packets (`MAX_STARTUP_PACKET_LENGTH` = 10000). Without a limit, a bad length like 2 GB would make the proxy try to allocate 2 GB.

**F. A TLS hello sent directly (Postgres 17 `sslnegotiation=direct`) is closed with a clear error.** The first byte is `0x16`, not a length. We do not support TLS, so we close. Clients use this mode only when told to.

**G. Known gap (step 9):** a client that connects and never sends anything keeps one task waiting forever. Step 9 adds a startup timeout with the other timeouts.

### Step 4 check
1. New test: a raw TCP client sends SSLRequest and reads back exactly `N`. No Postgres needed.
2. New test: psql with `sslmode=require` through the proxy fails with "server does not support SSL". This proves the proxy, not Postgres, answered.
3. By hand: turn TLS on in the test Postgres (self-signed cert). Without the proxy, `pg_stat_ssl` says `ssl = t`. Through the proxy it says `ssl = f`. This proves the bytes after the proxy are plain.
4. New test: start `SELECT pg_sleep(30)` with psql, send it SIGINT (what Ctrl-C does), and check that psql prints "canceling statement due to user request" within a few seconds.
5. Step 3 tests still pass. fmt, clippy, test clean.

### DECISIONS.md entries this step adds
D-029 (decline SSL and GSS encryption in the proxy), D-030 (hand-read startup headers; pgwire decision waits for step 6), D-031 (connect upstream after the startup message; forward startup and cancel unchanged), D-032 (10,000-byte startup limit; close on direct TLS).
