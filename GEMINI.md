# GEMINI.md: review rules for InterLeave

Gemini CLI loads this file for the PR reviewer (`.github/workflows/gemini-review.yml`). The full rules are in `AGENTS.md`; this file lists what a reviewer must check.

## What InterLeave is

InterLeave is a Rust proxy between a web app and Postgres. It speaks the Postgres wire protocol. It records every SQL statement, finds "read, then write" patterns, and holds one transaction after its read until a second transaction also reads. This makes race bugs happen on every run. It is for test databases only, never production.

A bug in the proxy can corrupt the bytes between app and Postgres, or hang a test forever. Those two outcomes are the worst bugs here.

## Bugs to look for first

**Network bytes and protocol parsing**
- `unwrap()`, `expect()`, `panic!`, or slice indexing (`buf[a..b]`) on bytes from the network or on user input. These must return an error. (`expect` is fine in tests and for true invariants with a message.)
- A length field used before it is checked: negative, too small for the header, or larger than the buffer or the size limit.
- Code that assumes one read gives one whole message. TCP can split or join messages.
- A message forwarded, dropped, or reordered by mistake, so app and Postgres see different streams.
- SSLRequest / GSSENCRequest must get `N` (no TLS in the MVP).

**Async Rust and Tokio**
- A `std::sync::Mutex` guard, or any lock guard, held across `.await`.
- A spawned task with no owner and no way to stop (no cancellation token, no dropped channel, no `JoinHandle` kept).
- A wait with no timeout: a held connection must end on shutdown or on the hard timeout, so a test never hangs.
- Blocking calls (`std::fs`, `std::thread::sleep`, blocking I/O) inside async code.
- `select!` branches that lose data when another branch wins (not cancel-safe).

**The gate (when gate code exists)**
- The gate may hold a connection only at a message boundary, never in the middle of an extended-protocol pipeline (Parse/Bind/Execute/Sync).
- It must release on the second read, on a lock wait seen through `pg_blocking_pids`, or on the hard timeout. A missing release path is a hang.
- Client disconnect while held, and Postgres dropping the connection mid-transaction, must both clean up.

**Errors and config**
- Errors swallowed with `let _ =`, `.ok()`, or an empty `match` arm, where the caller needs to know.
- Hard-coded ports, timeouts, or file paths. They must be flags or config.
- New `unsafe` code. Flag every one.

**Tests**
- Tests must use real Postgres and real drivers (psql, pgbench, psycopg), never a mock.
- Unit tests for timing must not sleep for real; they should use `tokio::time::pause()` or injected time.
- A test that can pass without checking the behavior it names.
- New behavior with no test.

**Project rules**
- A new crate in `Cargo.toml` needs a reason and an entry in `DECISIONS.md`.
- `DECISIONS.md` entries are never rewritten; a changed decision gets a new entry that says "Supersedes D-NNN".
- Nothing may point InterLeave at a production database, in code, tests, examples, or docs.

## What not to comment on

- Formatting and lint: CI runs `cargo fmt --check` and `cargo clippy -- -D warnings`.
- Style preferences, naming, or "consider refactoring" without a concrete bug.
- The Python example app in `examples/` beyond real bugs; it is a test fixture.
