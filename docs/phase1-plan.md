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
