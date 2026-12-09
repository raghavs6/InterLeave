# Decisions

This file is a log of every decision in interLeave. Each entry says what we decided, why, which options we did not pick, and what to learn from it. Read it to see how the project got to where it is.

Rules (also in `AGENTS.md`):
- Add an entry after every decision, in the same PR as the work.
- Newest entry at the bottom. Number entries in order.
- Never rewrite an old entry. To change a decision, add a new entry that says "Supersedes D-00N". Then change only the old entry's **Status** line.

## Entry template

```markdown
## D-000: Short title

- **Date:** YYYY-MM-DD
- **Status:** Accepted | Superseded by D-00N
- **Decision:** What we chose, in one or two sentences.
- **Why:** The reasons, in plain words.
- **Rejected:**
  - Option A: why not.
  - Option B: why not.
- **Learn:** The idea behind the choice, so you can use it again.
```

---

## D-001: Build the race-bug finder first

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Build the Postgres race-bug finder (then called "Racehound") as the next project. It ranked first of 15 ideas.
- **Why:** It scored highest on usefulness, resume value, depth, and difference from other tools at the same time. The problem costs real money (double coupons, oversold stock). The research tools that do this (ACIDRain, IsoDiff) were never made into products. Its output is proof (a failing test), not a warning.
- **Rejected:**
  - Lockstep (Postgres migration rehearsal under load): easier to ship and good for users, but less depth. It stays as the backup plan if the wire protocol takes all the time.
  - Freshread (read-your-writes replica routing): strong distributed-systems signal, but a smaller user pain.
  - AI-infra ideas (Embedsync and others): less fit for a backend/distributed-systems internship goal.
- **Learn:** Pick a project where the hard part is also the useful part. Here the hard part (protocol proxy and controlled timing) is exactly what makes the product work.

## D-002: Rename Racehound to interLeave

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The project is called **interLeave**. The CLI command is `interleave`. The repo is `raghavs6/interleave`.
- **Why:** The name says what the tool does. An *interleaving* is the order in which the steps of two requests mix. interLeave picks the interleaving on purpose.
- **Rejected:**
  - Racehound: the old working name. It says "hunts races" but not how.
- **Learn:** A name that names the core mechanism helps people remember what the tool does.

## D-003: Intercept at the Postgres wire protocol

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** interLeave is a proxy that speaks the Postgres wire protocol. The app changes only its database port (5432 to 6432).
- **Why:** The wire protocol is the one thing every language and every ORM uses. So one proxy works for Django, Rails, Prisma, FastAPI and Go, with zero app code changes. The proxy sees every message, so it can hold one.
- **Rejected:**
  - ORM hooks: one plugin per ORM. Much more code, and each plugin breaks when the ORM changes.
  - A Postgres extension: needs install rights on the database server, and cannot see app-side timing.
- **Learn:** Put a tool at the narrowest shared layer. Everything above it then works with no extra effort. The cost: the proxy knows less about the app (it sees SQL, not function names).

## D-004: Write interLeave in Rust

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** All of interLeave is Rust. Go is the runner-up. Supersedes the earlier plan of a Go core.
- **Why:** Rust has a maintained Postgres protocol crate (`pgwire`) and bindings to the real Postgres parser (`pg_query`). With Tokio, "hold this connection" is a plain `.await` on a signal. PgDog and PgCat are Postgres proxies in Rust, so the design has prior art. Rust ships as one binary. It has no garbage collector and gives a strong signal for database and infrastructure roles.
- **Rejected:**
  - Go: fastest for me to build (I know it), with `pgproto3` and `pg_query_go`. But it has a garbage collector, needs cgo for the parser, and gives a weaker systems signal. Pick Go only if a working demo in 2 weeks matters more than the rest.
  - C++: no maintained server-side protocol library, so I would write the codec. Async I/O is harder, memory bugs in network parsing are likely, and packaging is slow for users.
  - Java: needs a JVM and has no well-known server-side Postgres protocol library.
  - Python: too slow for a byte relay and hard to ship as one binary. Used only for the example app.
- **Cost:** about 1 to 2 extra weeks to learn async Rust and the borrow checker (an estimate, not a measurement).
- **Learn:** Choose a language by the libraries that already exist for the hard part, then by your goal. Speed was not the reason: a test tool can add 100 microseconds per query and still be fine.

## D-005: No separate C++ part

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** interLeave has no C++ component. Supersedes the earlier plan of a C++ analyzer (`sqlscope`) next to a Go core.
- **Why:** Rust already calls libpg_query natively and already gives the systems-language signal. A C++ part would add a second toolchain and no product gain.
- **Rejected:**
  - Go core with a C++ analyzer: two toolchains, about 1 extra week. It made sense only while Rust was not an option.
  - All C++: about 3 to 4 extra weeks, mostly plumbing.
- **Learn:** Add a second language only when it does something the first cannot. "It looks good on a resume" is not enough if the main language already gives that signal.

## D-006: Rust crates for the core

- **Date:** 2026-10-22
- **Status:** Accepted, except the `pgwire` part, which is superseded by D-039
- **Decision:** Tokio (async runtime), `pgwire` (message types), `pg_query` (parser and fingerprints), `tokio-postgres` (side connection for `pg_blocking_pids`), `hyper` (HTTP record proxy), `clap` (CLI), `serde` and `serde_json` (YAML scenarios, JSONL traces). `axum` for the control API later. `testcontainers` for tests. `cargo-dist` for releases.
- **Why:** Each is the standard, maintained choice for its job. `pg_query` is the real Postgres parser, so it never disagrees with the server, and its fingerprints group the same query with different values.
- **Rejected:**
  - Writing the protocol codec by hand: weeks of edge cases (pipelining, COPY, notices).
  - Regex or `sqlparser-rs` for SQL: regex breaks on CTEs and subqueries; `sqlparser-rs` is generic SQL and can miss Postgres syntax.
  - async-std: no longer maintained.
  - A full web framework for the record proxy: more than a pass-through needs. `hyper` gives the low-level control to let one request through at a time.
- **Learn:** For anything that must match Postgres exactly (the parser, the protocol), reuse Postgres's own code or a library built on it. A look-alike will disagree in the edge cases you most need.

## D-007: Detect lock waits with pg_blocking_pids

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** While the gate holds request A, a side connection polls `pg_blocking_pids`. If B waits on a lock that A holds, the gate releases A at once and records "safe". A hard timeout is the backstop.
- **Why:** If the code is correct (for example it uses `SELECT ... FOR UPDATE`), B waits for A, and A waits for the gate. Without this check the test hangs forever. Postgres tells us directly who waits on whom.
- **Rejected:**
  - Timeouts only: slow, and a timeout cannot tell "safe" from "slow".
- **Learn:** When you hold one party in a test, you can create a deadlock that the real system never has. Always have a way to see "the other side is waiting on me".

## D-008: v1 records scenarios instead of asking developers to write them

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** v1 has `interleave record`. It starts a small HTTP proxy in front of the app. The developer runs their existing tests (or clicks through the app once). The proxy lets one request through at a time, and interLeave writes the scenario file itself. The attack then replays each risky request against a copy of itself.
- **Why:** Writing YAML for every endpoint is the main reason a developer would give up. Record mode cuts the work to two steps: change the database port, and run tests they already have. One request at a time means every SQL statement maps to exactly one request, with no guessing.
- **Rejected:**
  - Hand-written YAML for every endpoint as the only way: too much effort for a first try. It stays as the fallback (D-010).
  - OpenAPI import: deferred (D-009).
- **Learn:** Adoption is part of the design. Find the step where users quit, and remove it before you add features.

## D-009: Defer OpenAPI import

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Generating scenarios from the app's OpenAPI file is not in v1.
- **Why:** Generated request bodies often fail validation or need real ids from the database. Record mode (D-008) gives real, valid requests for less work.
- **Rejected:**
  - OpenAPI import in v1: zero effort for the user only in theory; in practice it needs fixes for each app.
- **Learn:** "Zero effort" features often move the effort to a worse place. Real recorded traffic beats generated guesses.

## D-010: Hand-written YAML is the fallback

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** A developer can still write a short YAML scenario (requests plus SQL invariants) by hand. Use it for a few risky endpoints and in CI. Developers also edit generated YAML to add an invariant or change a user id.
- **Why:** It is easy to read and review in a PR, and it needs no code.
- **Rejected:**
  - A code SDK only: higher cost for a first try. It may come later as an add-on.
- **Learn:** Keep a plain-file path even when you have automation. It is easy to debug and review.

## D-011: v1 setup helpers: init, one Docker service, reused login, ranked results

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** v1 also includes:
  - `interleave init`: reads `DATABASE_URL` from the app's env or config, saves the test database as the reset template, and writes a starter config with the ports filled in.
  - One Docker image that developers add as a service in their existing `docker-compose.yml`. They install nothing on their own machine.
  - Login once: the scenario names one login request. interLeave runs it once and reuses the token or cookie for every replayed request.
  - Ranked results: the analyzer ranks endpoints by risk, so the attack runs the likely bugs first and a short CI run still finds them.
- **Why:** Each one removes a setup step where a new user could get stuck.
- **Rejected:**
  - Leaving these for later: the tool would work but few people would get past setup.
- **Learn:** Count the steps from "I heard of this tool" to "I saw my first result". Each step you remove brings more users.

## D-012: Test database only; reset from a Postgres template each run

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** interLeave runs only against a test copy of the database, never production. Before each run it resets the database with `CREATE DATABASE ... TEMPLATE`.
- **Why:** The gate forces bugs to happen, so it breaks data on purpose. That is fine only on a copy. The oracle compares runs, so every run must start from the same state. A template copy of a small database takes under a second.
- **Rejected:**
  - `pg_dump` and restore: much slower.
  - Roll back a wrapping transaction: impossible, because the app commits its own transactions.
  - Docker volume snapshots: slower, and work only with Docker.
- **Learn:** A tool that compares runs needs a fast, exact reset. Find the cheapest reset the system already has (here, Postgres templates).

## D-013: Use CLAUDE.md to point agents at AGENTS.md

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Add a one-line `CLAUDE.md` that imports `AGENTS.md`. Keep all rules in `AGENTS.md`. File names are upper case (`AGENTS.md`, `PROJECT.md`, `DECISIONS.md`), the same as in quotad.
- **Why:** Many coding agents read `AGENTS.md`, but Claude Code reads `CLAUDE.md`. One import line means every agent gets the same rules from one file.
- **Rejected:**
  - Copy the rules into both files: they would drift apart.
  - Only `AGENTS.md`: Claude Code might not load it automatically.
- **Learn:** Keep one source of truth, and point other entry points at it.

## D-014: Commit often; open a PR only after each major phase

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Agents commit (and push) often, at least once per verified step. They open a pull request only when a major phase of the build plan is done, not for every change.
- **Why:** Small commits keep a clear history and make each step easy to undo. A PR per change means too many reviews. One PR per phase gives one review that tells a full story.
- **Rejected:**
  - A PR for every step: too much review noise for a solo project.
  - Few large commits: hard to see why each change was made, and hard to undo one step.
- **Learn:** Commits are for history and safety. PRs are for review. Size each one for its job.

## D-015: Raghav is a co-author on every commit

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Every commit ends with the trailer `Co-Authored-By: Raghav <206020275+raghavs6@users.noreply.github.com>`.
- **Why:** Agents write the code, but I design and approve every step. The trailer makes GitHub show me on each commit and in my contribution graph. The noreply address links the commit to my account without showing my real email.
- **Rejected:**
  - No trailer: commits would show only the agent, which hides my part in the work.
  - My university email: it would be public in the git history.
- **Not changed:** the commits already merged in PR #1 keep their old messages. Adding the trailer to them would mean rewriting `main`'s history, which breaks every existing clone.
- **Learn:** Git trailers are lines at the end of a commit message that tools read. `Co-Authored-By` is the one GitHub uses to credit more than one person.

## D-016: One branch per major phase

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Each major phase of the build plan gets its own branch, named `phase-N-short-name` (for example `phase-1-proxy`), started from the latest `main`. Only one agent or thread commits to a phase branch at a time. The phase ends with one PR from that branch (D-014).
- **Why:** One branch keeps all the commits of a phase together, so the PR tells one story. One writer at a time stops two agents from pushing over each other's work.
- **Rejected:**
  - One branch per step: too many branches and PRs for a solo project.
  - Everyone on one long-lived branch: phases mix, and a PR can no longer be reviewed as one unit.
- **Learn:** A branch is a unit of review. Match it to the size of the review you want.

## D-017: One workspace, one package, with a library crate and a program crate

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The repo is a Cargo workspace with one package, `crates/interleave`. The package has a library crate (`src/lib.rs`) that holds all logic, and a program crate (`src/main.rs`) that only parses flags and calls the library.
- **Why:** Tests in a package's `tests/` folder can call only its library crate, not `main.rs`. With the logic in `lib.rs`, the end-to-end tests (phase 1, step 3) can start the proxy directly. A workspace now costs one 3-line file and matches the brief ("one Cargo workspace").
- **Rejected:**
  - Several packages now (`interleave-proxy`, `interleave-cli`, ...): structure for code that does not exist yet. We split out a package when a part needs its own heavy dependencies (for example the analyzer, because `pg_query` builds C code).
  - One package with no workspace: a later split would move files and change paths.
  - Only `main.rs`: the logic could not be tested from `tests/`.
- **Learn:** In Rust, a *package* is a `Cargo.toml` folder and a *crate* is one compile unit inside it. Put logic in the library crate and keep `main.rs` thin, so tests can reach everything.

## D-018: CLI is `interleave proxy --listen --upstream`, built with clap derive

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The program has one subcommand for now, `proxy`, with two flags: `--listen` (default `127.0.0.1:6432`) and `--upstream` (default `127.0.0.1:5432`). Both are typed as `SocketAddr`. The parser uses clap's derive API.
- **Why:**
  - A subcommand now avoids a breaking change when `init`, `record`, `capture`, `analyze` and `attack` arrive.
  - The name is `proxy`, not `capture`. In `PROJECT.md`, capture means the proxy *plus* a request driver (phase 3). `proxy` names what phase 1 builds.
  - The listen default is `127.0.0.1`, not `0.0.0.0`. The MVP has no TLS, so by default no other machine can connect. Docker users pass `--listen 0.0.0.0:6432` on purpose.
  - `SocketAddr` makes clap reject a bad address (`--listen banana`) before our code runs.
  - Derive means we write a plain struct, and clap builds the parser and `--help` from it. Less code than the builder API, and the struct documents the flags.
- **Rejected:**
  - Flat flags with no subcommand: breaks the CLI later.
  - A hostname for upstream (`db:5432` in Docker compose): `SocketAddr` needs an IP. We change the type when the Docker service needs it (phase 8).
  - Adding `--trace` now: nothing uses it until step 7. A flag that does nothing misleads.
- **Learn:** Let the type system validate input at the edge. A typed flag turns a whole class of runtime errors into a clear message at startup.

## D-019: Standard-library errors for now, no anyhow

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** `main` returns `Result<(), Box<dyn std::error::Error>>`. We add no error crate yet.
- **Why:** `Box<dyn Error>` means "any error type, stored on the heap". It is in the standard library, and `?` works with it. Step 1 has no error that needs extra context.
- **Rejected:**
  - `anyhow`: nicer error messages with context, but a new crate, and nothing needs it yet. We revisit when real I/O errors appear (step 2 or step 9).
  - `thiserror` (custom error enums): useful when callers must match on error kinds. No caller does that yet.
- **Learn:** Start with the standard library. Add a crate when a real problem shows up, not before.

## D-020: Phase 1 goes in ten small steps, on a branch based on PR #2

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Phase 1 follows the ten steps in `docs/phase1-plan.md`: skeleton, raw relay, test harness, startup phase, framing, decode, tracer, extended-protocol tests, shutdown, PR. Each step is explained and approved before its code. The branch `phase-1-proxy` starts from PR #2's branch, not from `main`, and uses edition 2024 with no toolchain pin.
- **Why:**
  - A working end-to-end path (steps 1 to 3) comes before any parsing, so a relay bug shows up early.
  - The test harness (step 3) comes before parsing, so every later step has an automatic check.
  - Decoding (step 6) reads a copy of the bytes. A decode bug cannot break the relay.
  - PR #2 (D-015, D-016) was still open. Starting from `main` would make two PRs use the same D-numbers.
- **Rejected:**
  - All of phase 1 in one go: too much to review and learn at once (Raghav asked for step by step).
  - Parse messages first, relay later: nothing to test the parser against.
  - A `rust-toolchain.toml` pin: any recent stable Rust works now. CI can pin later.
- **Learn:** Order steps so that each one has a check that already works. Build the test path before the clever part.

## D-021: Add Tokio with only the features we use

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** Add `tokio` 1.x with the features `rt-multi-thread`, `macros`, `net` and `io-util`.
- **Why:** Tokio runs many waiting connections on a few OS threads (approved in D-006). Its features are opt-in parts: `rt-multi-thread` is the runtime, `macros` gives `#[tokio::main]`, `net` gives TCP sockets, `io-util` gives `copy_bidirectional`. Listing them shows exactly what we depend on.
- **Rejected:**
  - `features = ["full"]`: works, but compiles parts we do not use and hides our real dependencies.
  - The single-thread runtime: fine for tests, but `pgbench -c 8` and later the gate benefit from more than one thread.
- **Learn:** A Tokio *task* is like a goroutine. `.await` marks every point where a task can pause. In Rust you see every pause point in the code, which matters for the gate: the gate is one deliberate `.await`.

## D-022: One upstream connection for each app connection, no pool

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** For each app connection, the proxy opens exactly one new connection to Postgres. It never shares or reuses server connections.
- **Why:** A Postgres transaction lives on one server connection. The gate must hold one transaction. If the proxy pooled connections (like PgBouncer), one app transaction could be split across server connections, and the gate could not hold it cleanly. One to one also means one app connection maps to one server pid, which `pg_blocking_pids` needs (D-007).
- **Rejected:**
  - A connection pool in the proxy: faster for production apps, but wrong for a test tool whose job is to hold one transaction, and a lot of code.
- **Learn:** Pick the simplest mapping that keeps the unit you control (here, a transaction) in one place.

## D-023: One task per connection, using copy_bidirectional for now

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The accept loop starts one Tokio task per app connection. The task connects upstream and calls `tokio::io::copy_bidirectional`, which copies both directions until both sides close.
- **Why:** It is one line instead of about 30, and it handles half-close correctly (when one side stops sending, it shuts down that direction on the other side and keeps copying the other way). Step 5 (framing) replaces it with our own loop, because that is where we start to read messages.
- **Rejected:**
  - Two tasks per connection, one per direction: more code, and we must join them and stop one when the other fails.
  - One OS thread per connection: works for 8 clients, but the gate holds connections that wait a long time, and tasks make waiting cheap.
- **Learn:** Use the library helper until you need control it does not give. Then replace it, not before.

## D-024: Turn off Nagle's algorithm on both sockets

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The proxy calls `set_nodelay(true)` (TCP_NODELAY) on the client socket and the upstream socket.
- **Why:** Nagle's algorithm makes the OS hold small writes for a moment to send them together. Postgres messages are small, and the client waits for each answer, so holding only adds delay. Postgres itself sets TCP_NODELAY on every accepted socket. We checked this with `strace` on the postmaster during a `psql` connect: `setsockopt(9, SOL_TCP, TCP_NODELAY, [1], 4) = 0`. A Python check showed that a fresh socket has it off by default (`0`), so we must set it ourselves.
- **Rejected:**
  - The OS default (Nagle on): simpler, but it adds delay that Postgres does not have, which would distort the overhead numbers in phase 9.
- **Learn:** A proxy should copy the socket options of the thing it stands in for. Otherwise you measure your own settings, not your own code.

## D-025: A failed connection ends only itself; errors go to stderr; shutdown waits for step 9

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** If one connection fails (for example, Postgres refuses it), its task prints the error to stderr with `eprintln!` and ends. A failed `accept` is printed and the loop continues. Spawned tasks have no stop signal yet; Ctrl-C ends the process and the OS closes all sockets.
- **Why:** One bad client must not stop the proxy for the other clients. `eprintln!` is enough to see errors now. The missing stop signal is a known, temporary gap against the AGENTS.md task rule; step 9 adds a real shutdown and tests for it.
- **Rejected:**
  - Return the error and stop the proxy: one bad connection would kill all the others.
  - The `tracing` crate now: the standard structured logger for Tokio, and we will likely want it, but it is a new crate and step 2 does not need it.
  - A cancellation token now: correct, but a second new idea in this step. Step 9 is about shutdown alone.
- **Learn:** Isolate failures at the smallest unit that makes sense (here, one connection). Write down a known gap so that it gets closed on purpose.

## D-026: End-to-end tests use a running Postgres named by INTERLEAVE_TEST_PG

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The end-to-end tests read the test Postgres address from `INTERLEAVE_TEST_PG` (as `host:port`, for example `127.0.0.1:55432`). User, password and database come from the standard libpq env vars (`PGUSER`, `PGPASSWORD`, `PGDATABASE`), which `psql` and `pgbench` read themselves. If `INTERLEAVE_TEST_PG` is missing, the tests **fail** with a message that says how to set it. `docker-compose.test.yml` starts Postgres 16 on `127.0.0.1:55432` for a laptop.
- **Why:** It works in every place we run tests: a laptop with Docker, GitHub Actions (`services: postgres`, later with a 16/17/18 matrix), and a machine with no Docker (this cloud container, where Postgres runs from local binaries). A failing test, not a skipped one, means a green run always means the tests ran.
- **Changed from the plan:** the plan said a full URL (`postgres://...`). Parsing a URL needs a crate or fragile hand code, and the proxy needs only `host:port`. libpq already reads the other settings from its own env vars, so we reuse them.
- **Rejected:**
  - testcontainers: the test starts Docker itself. Nicest on a laptop, but it cannot run without Docker, and it adds a crate.
  - The test runs `initdb` and `pg_ctl` itself: needs Postgres server binaries everywhere, and `initdb` refuses to run as root, which breaks in containers.
  - Skip when the var is missing: a skipped test looks green while nothing ran.
- **Not yet verified:** the compose file itself. This machine has no Docker. Raghav runs it first on his laptop.
- **Learn:** Put the test's dependencies at the edge (an env var) so the same test runs on a laptop, in CI and in odd environments. Reuse the standard settings a tool already reads instead of inventing new ones.

## D-027: Split run_proxy into bind and serve; tests listen on port 0

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The library has `bind(addr)` (open the port) and `serve(listener, upstream)` (accept and relay). `main` calls both. Tests bind `127.0.0.1:0`, read the real port back with `local_addr()`, and start `serve` in a task.
- **Why:** Port 0 tells the OS to pick any free port. Tests run in parallel, so two tests never fight over 6432, and a proxy the developer already runs on 6432 does not break `cargo test`. To learn the port, the test needs the listener before serving starts, hence the split.
- **Rejected:**
  - Fixed test ports (6433, 6434, ...): collide with other programs and with each other.
  - `run_proxy` sends its port back on a channel: more moving parts for the same result.
- **Learn:** Let the OS assign ports in tests. Design the API so the caller can see what was assigned.

## D-028: Tests run real psql and pgbench as async child processes with a time limit

- **Date:** 2026-10-22
- **Status:** Accepted
- **Decision:** The tests start the real `psql` and `pgbench` programs with `tokio::process::Command`, wrapped in `tokio::time::timeout` (20 s) with `kill_on_drop(true)`. pgbench runs a fixed count: `-c 8 -j 2 -t 50`, and the test checks for `400/400` processed and 0 failed. These Tokio features (`process`, `time`) are dev-dependencies only, so the proxy binary does not include them.
- **Why:**
  - These are the exact tools in the phase goal. A Rust driver (tokio-postgres) comes in step 8 for the extended protocol.
  - A fixed count gives the same work and an exact expected total on every run. A fixed time (`-T 10`) does not.
  - **The time limit is required, and we found that by testing.** When we broke the proxy on purpose (only copy app to Postgres), psql waited forever for the server's reply, and the test hung for 60 s until an outer `timeout` killed it. With the limit, the same break fails both tests in 20 s, and no `psql` or `pgbench` process is left behind.
- **Changed from the plan:** the plan used blocking `std::process::Command` with a multi-thread test runtime, so the proxy could keep running while the test thread blocked. The std version has no way to time out a child process. The async version can, and it does not block, so the default test runtime is enough.
- **Rejected:**
  - `PGCONNECT_TIMEOUT` only (tried first): it fixed the hang in this break, because the reply was lost during login. It does not cover a reply lost *after* login, which is exactly what a step 5 framing bug would do.
  - Blocking std process plus multi-thread runtime: no timeout, so a broken proxy hangs the suite.
  - Assert only on the exit code: pgbench can exit 0 with fewer transactions than asked in some failure modes, so we check its numbers.
- **Learn:** A test for a network relay must have a time limit. "Lost bytes" never shows up as an error; it shows up as waiting forever. Break the code on purpose once to prove the test can fail.

## D-029: One design file per step

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** Each build step gets its own Markdown file, for example `docs/phase1/step4-startup.md`. The file holds the step's design (written before the code, for sign-off) and its result after the build. `docs/phase1-plan.md` is now only the index: the phase goal, the word list, the step list, and links to the step files. Steps 1 to 4, which were sections of the plan file, moved into their own files with no change to their content.
- **Why:** Raghav asked for it. One file per step is easier to read and review one at a time, a link can point at exactly one step, and the plan file no longer grows with every step. It also matches the `docs/stepN-...` idea in AGENTS.md section 10.
- **Rejected:**
  - Keep one growing plan file: it was already about 270 lines after four steps, and each new step was buried at the bottom.
  - Put each step in its PR or commit message only: hard to find later, and design text belongs next to the code.
- **Learn:** Give each unit of review its own file. A document that only grows becomes hard to read and hard to link to.

## D-030: The proxy declines TLS and GSS encryption itself

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** When a client sends SSLRequest (code 80877103) or GSSENCRequest (code 80877104), the proxy answers the single byte `N` itself and waits for the client's next startup message. It never forwards these requests to Postgres.
- **Why:** If Postgres answered `S`, the rest of the connection would be encrypted end to end, and the proxy could never read the SQL. The brief already settles "MVP declines TLS". We checked it on real Postgres 16 with TLS turned on: `pg_stat_ssl` showed `ssl = t` (TLSv1.3) for a direct connection, `t` through the old step 3 proxy, and `f` through the new proxy.
- **Rejected:**
  - Only handle SSLRequest: libpq sends GSSENCRequest first when the machine has Kerberos tickets, and those clients would break.
  - Terminate TLS in the proxy (accept TLS from the app, open TLS to Postgres): needs certificates and a TLS crate. Out of scope for the MVP, which runs on localhost or in CI.
- **Learn:** A proxy that must read traffic has to own the encryption decision. Look for the point in the protocol where the two sides agree on encryption, and answer it yourself.

## D-031: Read the startup headers by hand; decide on pgwire in step 6

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** The startup phase is read with `read_exact` and named constants in `src/startup.rs` (about 70 lines). We do not add the `pgwire` crate in this step.
- **Why:** A startup header is two big-endian `u32` values: length and code. Plain code is easy to read and shows the protocol directly. `pgwire` is built to write Postgres *servers*; we would use a tiny part of it here. Step 6 decodes real messages (Query, Parse), where a library can save real work, so the decision waits until then.
- **Rejected:**
  - `pgwire` now: a large dependency before it pays off.
- **Learn:** Hand-code a format when it is a few fixed fields. Reach for a library when the format has many message types and edge cases.

## D-032: Connect upstream after the first real message; forward it unchanged

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** The proxy connects to Postgres only after the client sends its StartupMessage or CancelRequest. It forwards that message byte-for-byte. A StartupMessage is followed by the step 2 byte copy. A CancelRequest is written to Postgres, and then the connection ends.
- **Why:**
  - A client that only asks about TLS and leaves never costs a Postgres connection. Also, the encryption tests need no Postgres at all.
  - Cancel needs no extra code. The proxy uses one Postgres connection per app connection (D-022) and passes BackendKeyData through unchanged, so the cancel key the app holds is the real server's key. Test: psql runs `SELECT pg_sleep(30)`, gets SIGINT (what Ctrl-C sends) after 1 s, and prints "canceling statement due to user request" well within 10 s.
- **Rejected:**
  - Connect upstream first (as in step 2): wastes a Postgres connection on clients that leave during the TLS question.
  - Parse the user and database from the StartupMessage now: nothing uses them yet. The tracer may in step 7.
- **Learn:** Do the cheap local work before you open expensive resources. And when you forward a message unchanged, any feature that depends on it (here, cancel keys) keeps working for free.

## D-033: Limit startup messages to 10,000 bytes; close on direct TLS or unknown codes

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** A startup message must be 8 to 10,000 bytes long, the same limit as Postgres (`MAX_STARTUP_PACKET_LENGTH`). A CancelRequest must be exactly 16 bytes. If the first byte is `0x16` (a TLS hello sent directly, Postgres 17 `sslnegotiation=direct`), or the code is unknown, the proxy prints an error and closes. A StartupMessage is any code whose major version (`code >> 16`) is 3, so protocol 3.0 and 3.2 (Postgres 18) both pass.
- **Why:** The length comes from the network, so it cannot be trusted. Without a limit, a length of 2 GB would make the proxy try to allocate 2 GB. Tests send a 2 GB length and a TLS hello, and the proxy closes both with no reply.
- **Rejected:**
  - No limit: one bad client could exhaust memory.
  - Only accept protocol 3.0 exactly: would break Postgres 18 clients that ask for 3.2. Postgres itself answers the version question, so the proxy only needs the major version.
- **Known gap:** a client that connects and sends nothing keeps one task waiting. Step 9 adds a startup timeout with the other timeouts.
- **Learn:** Every length field from the network needs an upper bound before you allocate. Copy the bound from the real server, so the proxy rejects exactly what the server would.

## D-034: Frame messages in both directions

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** After the startup phase, the proxy cuts both byte streams (app to Postgres, and Postgres to app) into whole messages: `[type: 1 byte][length: 4 bytes][body]`. It forwards each message unchanged.
- **Why:** The tracer needs the app's messages to find the SQL. The gate (phase 5) also needs Postgres's messages, for example ReadyForQuery (`Z`), which says a statement is done and whether a transaction is open. The format is the same in both directions, so one function runs twice.
- **Rejected:**
  - Frame only app to Postgres now: less work today, but the gate needs the other side soon, and the two directions would use different code.
- **Learn:** When a protocol has one framing rule for both directions, write one loop and run it twice.

## D-035: Stream message bodies through; do not hold whole messages in memory

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** The frame loop reads only the 5-byte header. It then copies exactly `length - 4` body bytes with `tokio::io::copy_buf` on a `take(length - 4)` view of a buffered reader. It never puts a whole message in a `Vec`.
- **Why:** A message can be up to 1 GB (a big row, a big COPY). Streaming uses a fixed buffer per connection (8 KB, the BufReader default), whatever the message size. `copy_buf` reuses the reader's own buffer, so there is no allocation per message. Test: a 10 MB row (`SELECT repeat('x', 10000000)`) comes through intact.
- **Rejected:**
  - Read each whole message into a `Vec`, then write it: simple, but memory grows with the biggest message, and big rows are delayed until fully read.
  - `tokio::io::copy` instead of `copy_buf`: it allocates its own 8 KB buffer on every call, which means one allocation per message.
- **Side effect we found by testing:** because bytes are forwarded as they arrive, a framing bug does not change the bytes Postgres or the app see. We broke the loop on purpose (body length off by one): all six end-to-end tests still **passed**, and only the proxy's stderr showed an `early eof` error. The unit tests caught it (2 failed). So framing correctness is guarded by the unit tests now, and by the tracer in step 6 (the traced SQL must equal the SQL sent).
- **Learn:** A streaming relay hides boundary bugs: the bytes are right even when the cuts are wrong. Test the cuts directly, not only the bytes.

## D-036: Write each message out at once; no output buffering yet

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** The loop writes each header and body to the other socket right away. It does not collect messages in an output buffer.
- **Why:** Postgres clients often wait for an answer after each message. A message stuck in an output buffer makes both sides wait forever. Writing at once is always correct.
- **Cost:** at least two write system calls per message (header, then body). Phase 9 measures it. If it matters, we add an output buffer that flushes whenever the input side has no more bytes ready.
- **Rejected:**
  - Buffered output with a flush rule now: faster, but a wrong flush rule hangs connections, and it is a second new idea in this step.
- **Learn:** First make it correct and measurable, then make it fast where the numbers say so.

## D-037: Run both directions in one task with tokio::try_join!

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** The connection's task splits each socket into a read half and a write half (`TcpStream::split`), wraps each read half in a `BufReader`, and runs the two frame loops with `tokio::try_join!`. When a side ends cleanly (between messages), its loop shuts down the other socket's write half and the other loop continues until its side ends too. If either loop fails, both stop and the connection closes.
- **Why:** One task per connection keeps one clear owner (AGENTS.md). `try_join!` runs both loops at the same time inside that task, with no extra spawn. The half-close behaviour is the same as `copy_bidirectional` (D-023). `split` borrows the socket, which is fine because both halves live only inside this task.
- **Rejected:**
  - Two spawned tasks, one per direction: then their lifetimes must be tied together by hand.
  - `tokio::select!` (stop at the first loop to finish): would cut off Postgres's last answer when the app closes its sending side first.
- **Learn:** `join` waits for all futures; `select` waits for the first. A relay needs both directions to finish, so it needs join.

## D-038: The frame loop is generic over the reader and writer

- **Date:** 2026-10-28
- **Status:** Accepted
- **Decision:** `forward_frames` takes any `R: AsyncBufRead + Unpin` and `W: AsyncWrite + Unpin`, not only TCP halves.
- **Why:** The unit tests feed bytes from memory through a `BufReader` with a tiny buffer (1, 3, 5 or 7 bytes), so headers and bodies are cut at every odd place. 50 random messages (empty, small and 100 KB bodies) must come out byte for byte. Real Postgres cannot produce these cuts on purpose. As D-035 shows, these unit tests are the only tests that catch a framing bug today. AGENTS.md says no generics for single-use code; here the second user is the test, and it is the strongest check we have. Raghav accepted the tradeoff.
- **Rejected:**
  - A TCP-only function tested only end to end: simpler, but end-to-end tests do not catch framing bugs (D-035).
- **Learn:** A generic parameter is worth it when it lets you test the hard cases. `Unpin` means "this value can be moved in memory while a future uses it", which Tokio's read and write helpers need.

## D-039: Decode protocol messages by hand, not with pgwire

- **Date:** 2026-11-01
- **Status:** Accepted
- **Supersedes:** the `pgwire` part of D-006.
- **Decision:** interLeave decodes Postgres protocol messages with its own small functions in `src/decode.rs`. Every field is length-checked, and a bad message returns an error. We do not use the `pgwire` crate. AGENTS.md and PROJECT.md now say so in their stack lines.
- **Why:** Before choosing, we tested `pgwire` 0.42.1 (default features off) on three inputs. A valid Query decoded fine. A non-UTF-8 byte became `�`, which is acceptable. But a Parse cut short (no parameter count) **panicked**: `advance out of bounds: the len is 0 but advancing by 2`, because its decoder calls `buf.get_u16()` with no length check. Our bytes come from the network, and AGENTS.md forbids panics on network bytes. To use `pgwire` safely we would check every length before each call, which is the same work as decoding by hand. Hand decoding of Query and Parse is about 40 lines, and a unit test cuts each test message at every byte and expects an error, not a panic. Raghav chose this option on 2026-10-29.
- **Rejected:**
  - `pgwire` with our own length checks first: the same work, plus 26 crates, plus a copy into its `BytesMut` buffer type, and we still depend on it never panicking elsewhere.
  - `pgwire` with `catch_unwind` around each call: using panics as error handling is fragile, and a panic in an async task is hard to contain.
- **Cost:** later steps decode more types (Bind, Execute, ReadyForQuery, ErrorResponse, CommandComplete) by hand. Each one is a few fixed fields and C strings, and each gets the same truncation test.
- **Learn:** A settled choice is a hypothesis until you test it on your hardest input. For a parser of untrusted bytes, the hardest input is a short or broken message.

## D-040: Decode only Query and Parse now; prepared statements need Execute later

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:** Step 6 decodes only the two messages that carry SQL text: Query (`Q`) and Parse (`P`), and only in the app-to-Postgres direction. All other messages stream through as before.
- **Why:** These two carry all the SQL. It keeps the step to one new thing.
- **Known problem, checked:** with prepared statements, the app sends Parse once and then only Bind and Execute. `pgbench -M prepared -t 50` through the proxy printed only **7** Parse lines (`P_0` to `P_6`) for 50 transactions (350 statements). With `-M extended`, it printed 7 Parse lines per transaction. The analyzer needs every run, so step 7 must also decode Execute and keep a per-connection map of statement name to SQL.
- **Rejected:**
  - Decode Bind and Execute now: needed soon, but a second new idea in this step.
- **Learn:** In the extended protocol, "the SQL was sent" and "the SQL ran" are different messages. A tracer must follow the one that matches the question it answers.

## D-041: Read Query and Parse bodies whole, up to 16 MiB; forward first, then decode

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:** In the app-to-Postgres loop, a Query or Parse body of at most 16 MiB is read into a buffer, the header and body are written to Postgres, and only then is the buffer decoded. A bigger Query or Parse, and every other message type, streams through as in D-035, with no decoding.
- **Why:** Decoding needs the whole body. Forwarding first means a decode bug cannot change or delay what Postgres gets. The 16 MiB cap stops one message from making the proxy hold up to 1 GB (the Postgres message limit). Very few apps send SQL text over 16 MiB; big `IN (...)` lists reach a few MB. A test sends a 16 MiB + 1 byte Query and checks it comes out byte for byte.
- **Rejected:**
  - No cap: one client could make the proxy hold 1 GB.
  - Decode while streaming (no buffer): needs a decoder that works on pieces, which is much more code for no gain at these sizes.
- **Learn:** Buffer only what you must inspect, cap it, and pass everything else straight through.

## D-042: A decode error is a note, not a closed connection; SQL text is lossy UTF-8

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:** If a Query or Parse cannot be decoded, the proxy prints a note to stderr and keeps going; the message was already forwarded. SQL text becomes a Rust `String` with `from_utf8_lossy`, so an invalid UTF-8 byte becomes `�`.
- **Why:** The proxy is a passthrough first. Postgres decides whether a message is valid and sends the real error to the app. Almost all apps use UTF-8 (`client_encoding` defaults to the database encoding, usually UTF8), and the analyzer needs UTF-8 because `pg_query` parses UTF-8.
- **Rejected:**
  - Close the connection on a decode error: the proxy would break apps that Postgres accepts.
  - Keep raw bytes and convert later: more code paths, and every consumer would convert anyway.
- **Learn:** An observer must never be stricter than the system it observes.

## D-043: Number each connection with a plain counter in the accept loop

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:** `serve` gives each accepted connection the next number (1, 2, 3, ...). Stderr lines, and later trace lines, say `conn N`.
- **Why:** The trace must say which connection sent each statement, so the analyzer can group statements. Only the accept loop touches the counter, so a plain `u64` is enough.
- **Changed from the plan:** the step 6 doc said `AtomicU64` (a number many threads can change safely). That is needed only when several threads change the number. Here one loop does, so the plain integer is simpler and just as correct.
- **Rejected:**
  - The client's address and port as the id: ports are reused, so two connections in one trace could share an id.
  - The Postgres backend pid: the proxy would have to read BackendKeyData first, and a pid is also reused.
- **Learn:** Use the simplest tool for shared state: if only one place writes it, it is not shared.

## D-044: Split the old step 7 into statement tracking (7) and the tracer file (8)

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:** Phase 1 now has 11 steps. Step 7 follows prepared statements (Parse, Bind, Execute). Step 8 writes the runs to `trace.jsonl`. The later steps move down by one.
- **Why:** Step 6 showed that prepared statements send their SQL once (D-040). Tracking runs and writing a file are two new things, and AGENTS.md says one new thing per step.
- **Rejected:**
  - Keep one step: too much to explain and check at once.
  - Write Parse lines to the trace now and fix it later: a trace that shows a statement once when it ran 50 times would mislead the analyzer.
- **Learn:** When a step reveals a new problem, give the problem its own step instead of growing the current one.

## D-045: Track statements and portals per connection; report a run at each Execute

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:** Each app-to-Postgres frame loop owns a `Tracker` with two `HashMap`s: statement name to SQL (filled by Parse), and portal name to (statement name, SQL) (filled by Bind). Execute looks up its portal and reports the run. A simple Query reports itself and removes the unnamed (`""`) statement and portal. A Parse or Bind with an existing name replaces the entry. Parse no longer prints a line, because it is not a run.
- **Why:** The analyzer needs every run, in send order. The order of Execute messages on one connection is the order the statements run. The tracker belongs to one loop in one task, so it needs no lock. The Postgres docs say a simple Query destroys the unnamed statement and portal, and a named statement must be closed before it is redefined (https://www.postgresql.org/docs/16/protocol-flow.html, section 55.2.3); "replace on the same name" matches both.
- **Checked:** through the proxy, `pgbench -M prepared -c 1 -t 50` printed **350** Execute lines (it was 7 Parse lines in step 6), `-M extended -t 2` printed 14, and `-M simple -t 2` printed 0 Execute and 16 Query lines (14 from the transactions, 2 from pgbench's setup). No notes about unknown names.
- **Rejected:**
  - Report at Parse: misses repeated runs (D-040).
  - Report when Postgres answers (CommandComplete): needs the other direction. The gate (phase 5) will need it; the trace needs send order only.
  - One tracker shared by all connections behind a lock: statement names are per connection in Postgres, so a shared table would mix them up.
- **Learn:** Mirror the server's own state model (here, named statements and portals per session) as closely as you need, and no further.

## D-046: Read only Bind's names; ignore Close; forget names after a message we cannot read

- **Date:** 2026-11-01
- **Status:** Accepted
- **Decision:**
  - From Bind, decode only the portal name and the statement name (the first two C strings). Do not decode or check the parameter values that follow.
  - Ignore Close (`C`) messages.
  - If a Parse or Bind cannot be decoded (bad bytes, or over 16 MiB), clear every statement (for Parse) or every portal (for Bind) in that connection's tracker. An unreadable or too-big Query clears the unnamed statement and portal.
  - A Bind of an unknown statement removes that portal name and prints a note.
- **Why:**
  - The trace needs which statement ran, not its values yet. Values come in text or binary formats per parameter, which is a lot of code. The analyzer may ask for values in phase 7.
  - Ignoring Close never reports wrong SQL: Postgres refuses to run a closed portal, and a reused name is replaced on the next Parse or Bind. It only leaves small stale entries.
  - If we cannot read a Parse or Bind, we do not know which name it set. Keeping the old entry under that name could report the **wrong** SQL later. Clearing makes a later Execute print "unknown portal" instead. A visible gap is better than a wrong trace.
- **Rejected:**
  - Decode Bind values now: no consumer yet.
  - Handle Close now: more code for no visible change.
  - Keep old entries after an unreadable Parse or Bind: risk of a wrong SQL in the trace.
- **Learn:** When an observer loses track, it should say "I don't know" rather than guess. Clear the state that might be wrong.

## D-047: Connections send runs to one writer over a bounded channel, and never drop one

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** Every statement run goes from its connection task to one trace writer through a Tokio `mpsc` channel that holds 1,024 events. When the channel is full, the connection waits (`send().await`). If the writer has stopped, the send fails, and that connection closes with "the trace writer has stopped". This needs Tokio's `sync` feature (not a new crate).
- **Why:** One owner of the file means lines never mix and no lock is needed: the channel is the only place where tasks meet, and it is built for many senders. Waiting instead of dropping means the trace is complete; a missing line could hide a race. Closing the connection when the writer is gone makes a broken trace loud instead of silent.
- **Rejected:**
  - Unbounded channel: never waits, but memory grows without limit if the writer falls behind.
  - Drop events when full: fast, but a silent gap in the trace.
  - Every connection writes the file itself behind a mutex: works, but all connections fight over one lock, and the file needs care in every place that writes.
- **Learn:** Shrink the shared part to one well-tested tool (here, the channel). Then the rest of the code has no shared state to get wrong.

## D-048: The writer runs on the blocking pool with a BufWriter and flushes when idle

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** `spawn_writer` creates (truncates) the trace file at once, then runs the writer loop with `tokio::task::spawn_blocking`. The loop takes events with `try_recv`; when none is waiting, it flushes its `BufWriter` and then sleeps in `blocking_recv`. It stops, after a final flush, when every sender is dropped, and returns the number of lines.
- **Why:** File writes can block a thread. On an async thread that would also pause the sockets on it. The blocking pool is Tokio's place for such work. The `BufWriter` writes big pieces under load, and the flush-when-idle rule keeps the file current when traffic stops. Creating the file before the proxy starts means a bad `--trace` path fails at startup, not at the first query. The dropped senders are the writer's stop signal (AGENTS.md task rule).
- **Rejected:**
  - `tokio::fs`: sends every small write to the blocking pool one by one, which is slower for many short lines.
  - Flush after every line: one system call per statement.
  - A plain `std::thread`: works, but then the writer is outside Tokio, and step 10's shutdown would need a second mechanism to wait for it.
- **Learn:** In async Rust, keep blocking work off the async threads. "Flush when the queue is empty" gives batching under load and freshness when idle, with no timer.

## D-049: trace.jsonl is JSON Lines written with serde and serde_json

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** Each line is one JSON object: `seq`, `ts_us`, `conn`, `kind` (`"query"` or `"execute"`), `statement` (only for execute), `sql`. We add two crates, `serde` (with `derive`) and `serde_json`, as planned in D-006. Raghav signed off on 2026-11-15.
- **Why:** SQL text holds quotes, new lines and any Unicode; hand-written JSON escaping is easy to get wrong. A unit test writes SQL with `"`, a new line and `é`, and reads every line back as valid JSON. `serde` derive turns a plain struct into JSON with no extra code.
- **Rejected:**
  - Hand-written JSON: fewer crates, but an escaping bug corrupts the trace.
  - CSV: SQL with commas and new lines makes it fragile.
  - One big JSON array: the file is invalid until the closing `]`, so a crash loses all of it.
- **Learn:** JSON Lines is the right shape for an append-only log: every line stands alone, and a reader can stop at any line.

## D-050: Wall-clock ts_us for humans, seq for order

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** `ts_us` is wall-clock time in microseconds since 1970, read in the connection task just after the message is forwarded. `seq` (1, 2, 3, ...) is set by the writer in the order it receives events. The order of the trace is `seq`.
- **Why:** Wall-clock time can be matched with the app's own logs. But two lines can have the same `ts_us`, and the wall clock can jump when it is corrected, so it cannot be the order. `seq` has no ties and no jumps. Within one connection, `seq` order is send order, because each connection sends its events in order on one channel. Checked: in a run with 8 pgbench clients (5,603 lines), every connection's statements appeared in the right cycle (`P_0` to `P_6`) with no break, and `seq` had no gaps.
- **Rejected:**
  - Time since the proxy started (monotonic): never jumps, but cannot be matched to app logs.
  - Order by `ts_us`: ties and clock jumps.
- **Learn:** Keep "when" (for people) separate from "in what order" (for programs).

## D-051: `--trace` flag, file replaced at start; notes stay on stderr

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** `interleave proxy --trace <path>` sets the file; the default is `trace.jsonl`. The proxy replaces (truncates) the file when it starts. Only statement runs go to the trace. Notes ("unknown portal", "could not decode", "too big to decode") stay on stderr. `serve` now takes the channel's sender, so tests pass their own channel and read events in memory.
- **Why:** One proxy run is one trace; appending would mix runs and restart `seq` in the middle of a file. The trace is data for the analyzer; notes are for the developer. Passing the sender into `serve` lets the end-to-end tests check the exact events without files or flush timing.
- **Rejected:**
  - Append to an existing file: mixes runs.
  - A required flag with no default: `interleave proxy` should work with no flags.
  - Notes as trace lines: possible later if the analyzer needs to know about gaps.
- **Learn:** Separate data from diagnostics. Each gets its own channel and its own reader.

## D-052: tokio-postgres as a dev-dependency for driver tests

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** Add `tokio-postgres` 0.7 as a dev-dependency (tests only). The test `tokio_postgres_runs_are_traced` connects through the proxy and runs: a query with a binary value, a prepared statement 3 times, 3 queries started together with `tokio::join!`, and a simple query with two statements. Raghav signed off on 2026-11-15.
- **Why:** It is the main Rust driver and is already in the stack for phase 5's side connection (D-006). Its style differs from psycopg: it names every statement (`s0`, `s1`, ...), sends values in binary, and pipelines queries that are started together. A probe before the test showed all 8 runs traced correctly.
- **Rejected:**
  - Hand-written protocol messages in the test: tests our idea of the protocol, not a real driver's.
  - A normal dependency now: the proxy does not use it until phase 5.
- **Learn:** Test with clients whose habits differ from each other. Each one exercises a different path through the same code.

## D-053: Test psycopg from cargo test through a small Python script; never skip

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** `crates/interleave/tests/drivers/psycopg_script.py` (about 20 lines) runs a fixed set of queries with psycopg 3. `requirements.txt` next to it pins `psycopg[binary]==3.3.9`. The Rust test `psycopg_runs_are_traced` starts the proxy, runs the script with the Python named by `INTERLEAVE_PYTHON` (default `python3`) and a 20 s limit, then checks the trace. If Python or psycopg is missing, the test fails with the install command.
- **Why:** psycopg is the driver under FastAPI and Django, our first users' stack. It uses the extended protocol with automatic prepare (named after the 5th run) and supports pipeline mode, which `strace` showed sending three `P B D E` groups, then `S H`, before reading any answer. Running it as a child process matches how we run psql and pgbench (D-028). Failing instead of skipping keeps "green means it ran" (D-026). Checked: with `INTERLEAVE_PYTHON=/nonexistent` the test fails with "could not run ... Install Python and pip install -r ...", and with a Python that lacks psycopg it fails with `ModuleNotFoundError` and the same hint.
- **Exception noted:** AGENTS.md says Python only for the example app and a pytest helper later. This test script is a small, deliberate exception, for the reason above.
- **Rejected:**
  - A pytest suite now: more setup; the Rust test already starts the proxy and reads the trace.
  - Wait for the example app (phase 2): the extended protocol would go untested by a Python driver until then.
  - Skip when psycopg is missing: a green run that tested nothing.
- **Learn:** Drive a test from the language that owns the system under test, and call out to other languages as plain child processes.

## D-054: Driver tests check (kind, SQL) in order; names are not compared; concurrent groups are sets

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** Each driver test compares the trace's list of (kind, SQL) runs with the expected list, in order. Statement names are checked only as "unnamed or named" (tokio-postgres: all named; psycopg: 5 unnamed, then named). Runs that the driver starts at the same time (the tokio-postgres `join!` of 3) are compared as a sorted group.
- **Why:** Names like `_pg3_0` or `s4` are each driver's internal choice and can change between versions; comparing them makes tests break for no real reason. In a probe, the 3 joined tokio-postgres queries arrived as 1, 3, 2: the driver sends them when its futures are ready, so their order is not fixed. A count alone cannot catch a wrong SQL or kind, so we compare the pairs.
- **Checked:** break on purpose (the tracker never remembers a Bind's portal): both driver tests and the pgbench prepared test failed; the other 7 passed. 5 full runs in a row passed.
- **Rejected:**
  - Compare exact statement names: brittle.
  - Compare only counts: misses wrong SQL.
  - Compare the joined group in order: flaky.
- **Learn:** Assert on what the system promises, not on details the other party is free to change.

## D-055: pgx and Prisma later

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** Phase 1 tests psql, pgbench, tokio-postgres and psycopg. pgx (Go) and Prisma (Node) come later, when CI runs more toolchains or a real app needs them.
- **Why:** psycopg (libpq-based, automatic prepare, pipeline mode) and tokio-postgres (native, named statements, binary values) already cover the two main driver styles. Each extra driver needs its own toolchain in every test environment.
- **Rejected:**
  - All four now: more setup than phase 1 needs.
- **Learn:** Cover the distinct behaviours first, then add clients when a user needs them.

## D-056: Split "shutdown and failure paths" into two steps

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** Phase 1 step 10 is the failure paths only. Clean shutdown (Ctrl-C and SIGTERM, flush the trace) is step 11. The phase PR moves to step 12.
- **Why:** AGENTS.md section 4 says one new thing per step. Failure paths change how one connection ends. Shutdown changes how the whole proxy ends. Each needs its own tests and its own explanation.
- **Rejected:**
  - One step for both: two new things, too big to hold in the head at once.
- **Learn:** When a step's name has "and" in it, check if it is two steps.

## D-057: A write to an app that has already gone is a normal close

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** The proxy does not report an error when a connection ends because the app went away at a message boundary. In detail:
  - The two frame loops (app to Postgres, Postgres to app) run under `tokio::select!`, not `try_join!`.
  - If the app loop ends first with `Ok`, the proxy waits for the Postgres loop. If that loop then fails with `BrokenPipe`, `ConnectionReset` or `ConnectionAborted` (the app is gone), that is a normal close.
  - If the Postgres loop fails first with one of those errors, the proxy waits for the app loop. The app's socket is dead, so that loop ends at once. Its result decides: `Ok` is a normal close, an error is reported.
  - A frame loop treats a reset that arrives **between** messages like an end of stream (`Ok`). A reset **inside** a message is still an error.
  - Any other ending (the Postgres loop ends `Ok`, any other error) stops the connection at once and closes both sockets.
- **Why:** tokio-postgres, at the end of a program, sends Close, Sync and Terminate and closes its socket without reading the answers. The proxy then forwards Postgres's answers to a closed socket and gets `EPIPE`. Nothing is lost; the proxy only printed a false error. The test `tokio_postgres_close_is_not_an_error` showed three versions of this race, one after another:
  - Without the rule, 2 or 3 of 3 connections reported `Broken pipe`.
  - With only the first rule, 2 of 13 test runs reported `Broken pipe`. The Postgres loop can fail before the app loop has read the app's end of stream.
  - With the second rule too, 1 of 15 runs reported `Connection reset by peer`. The app's kernel sends a reset when data arrives after it closed. If the reset arrives before the proxy reads the end of stream, Linux reports the reset instead of the end.
  - With all three, 30 runs in a row (90 connections) were clean.
- **A change from the design doc:** the doc said `join!` (wait for both loops). While coding I saw that `join!` can hang: if the app resets in the middle of a message while Postgres is idle, the Postgres loop never ends. `select!` stops at once in that case.
- **Rejected:**
  - Hide every `BrokenPipe` and reset: it would also hide an app that dies in the middle of a message, which the gate will need to see.
  - Keep reading Postgres's answers after the app has gone, and drop them: more code for the same result.
  - `join!`: can hang, see above.
- **Learn:** "The peer closed" and "the peer reset" can be the same event at a message boundary. Which one you see depends on timing in two kernels. Judge an ending by where in the protocol it happened, not by the error code alone. And a test must make the program shape that shows the bug: my first test awaited the tokio-postgres connection task, which reads the answers, so it never showed the bug.

## D-058: Startup timeout flag, default 60 seconds

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** `--startup-timeout <seconds>` (fractions allowed, must be above 0, default 60). A client that does not finish the startup phase (TLS question and first real message) in that time is closed. After the startup phase there is no time limit.
- **Why:** Before this, a client that connected and sent nothing kept a task and a socket forever (the gap noted in D-033). 60 seconds is Postgres's own `authentication_timeout` default (checked on the test server: `1min`), so the proxy is never stricter than Postgres. After login, an app's connection pool may keep connections idle for hours, so an idle limit would break real apps.
- **Checked:** `silent_client_is_closed_after_startup_timeout` and `ssl_request_then_silence_is_closed_after_startup_timeout` (300 ms timeout, closed between 250 ms and 1 s). Break on purpose (timeout times 1000): both fail. `idle_after_login_is_not_closed` idles for twice the timeout, then runs `SELECT 1`.
- **Rejected:**
  - No timeout: a slow leak of tasks and sockets.
  - An idle timeout for the whole connection: breaks connection pools.
  - A fixed value in code: AGENTS.md says timeouts are flags.
- **Learn:** Put a time limit on each phase where the other side owes you something, not on the whole session.

## D-059: Connection errors go to a channel

- **Date:** 2026-11-15
- **Status:** Accepted
- **Decision:** `serve` takes an `ErrorSender`. When a connection ends with an error, it sends a `ConnError { conn, peer, error }`. `main` prints each one to stderr as before. Tests collect them and check the list.
- **Why:** The step 10 checks must prove that **no** error was reported. A test cannot read stderr of code that runs in its own process. A channel is the same pattern as the trace (D-047). The channel is unbounded because there is at most one error per connection.
- **Rejected:**
  - Run the `interleave` binary as a child process and read its stderr: real, but slower, and every other test starts the proxy in its own process.
  - Return a count from `serve`: `serve` never returns, so the count would need shared state anyway.
- **Learn:** If a test must check what a component says, give the component a channel to say it on. The human output becomes one listener among others.

## D-060: On shutdown, close open connections at once

- **Date:** 2026-11-16
- **Status:** Accepted
- **Decision:** On Ctrl-C or SIGTERM, `serve` stops accepting, aborts every connection task (they live in a Tokio `JoinSet`), and waits until each one has ended. It does not wait for apps to finish their sessions. An aborted connection is not reported as an error. Then the trace writer, which ends when its last sender is dropped, writes what is queued and flushes, and `main` prints the line count and exits with code 0.
- **Why:** interLeave is a test tool; when you stop it, the test run is over. Apps keep pooled connections open for hours, so "wait for every connection" can wait forever and would need a second time limit and a second path. Postgres's default "fast" shutdown also closes sessions and rolls back open transactions, and apps already handle that. A closed socket in the middle of a transaction makes Postgres roll it back, so nothing half-done stays.
- **Checked:** with `abort_all` removed on purpose, all three shutdown tests fail (serve does not return in 1 s; the binary does not stop in 5 s).
- **Rejected:**
  - Wait for connections to end, with a time limit: more code and a flag for a case where nobody needs the sessions to finish.
  - Exit the process at once: loses trace lines that are still queued.
- **Learn:** A shutdown has two halves: stop the producers, then let the consumer drain. If the consumer already ends when the last producer is gone, shutdown only has to make sure every producer is really gone.

## D-061: Reserve the trace line's place before forwarding a statement

- **Date:** 2026-11-16
- **Status:** Accepted
- **Decision:** For each message we trace, the connection first reserves a place in the trace channel (`Sender::reserve`, which waits when the channel is full), then decodes, then forwards the message, then sends the event with the permit (which never waits). Before, it forwarded first and then sent with a send that could wait.
- **Why:** An abort (D-060) stops a task at its next `.await`. With the old order, an abort while the send waited for room would lose the line of a statement that Postgres did get. With the new order there is no `.await` between "forwarded" and "line queued". So: if the whole message went to Postgres, its line is in the trace. Backpressure (D-047) still works; a full channel makes the connection wait a moment earlier, before the forward.
- **Checked:** unit test `full_trace_channel_holds_the_statement_before_it_is_forwarded` (with a full channel, nothing reaches Postgres; after one place frees, the statement goes out and its line is queued). With the old order put back on purpose, it fails.
- **Rejected:**
  - Keep the old order and accept the gap: small (only with 1024 events queued), but it breaks the promise that the trace is complete.
- **Learn:** When a task can be cancelled at any `.await`, look at what is true between two awaits. Put the waiting first, and the steps that must happen together after it with no await between them.

## D-062: Catch SIGINT and SIGTERM with Tokio's `signal` feature; shutdown is a future argument

- **Date:** 2026-11-16
- **Status:** Accepted
- **Decision:** `main` installs SIGINT and SIGTERM handlers with `tokio::signal::unix::signal` before it binds, and passes a future that finishes on either signal to `serve(..., shutdown)`. On non-Unix systems it uses `tokio::signal::ctrl_c()`. This turns on Tokio's `signal` feature; no new crate.
- **Why:** Ctrl-C sends SIGINT; `docker stop` and `kill` send SIGTERM (then SIGKILL after 10 s). `signal(...)` installs its handler when it is called, while `ctrl_c()` installs its handler only when first awaited, so a very early signal could be missed. A future argument lets tests pass a channel and run the same `serve` code.
- **Rejected:**
  - `tokio-util`'s `CancellationToken`: a good tool, but a new crate, and one future plus a `JoinSet` is enough.
  - A second Ctrl-C to force exit: shutdown takes milliseconds, and SIGKILL still works.
- **Learn:** Pass "when to stop" into a long-running function as a value. Then the program and the tests decide it in their own ways.

## D-063: Signal tests run the real binary as a child process

- **Date:** 2026-11-16
- **Status:** Accepted
- **Decision:** `sigterm_flushes_the_whole_trace` and `sigint_flushes_the_whole_trace` start `interleave proxy --listen 127.0.0.1:0` (from `CARGO_BIN_EXE_interleave`), read the address from its stderr, run 3 statements with psql, keep a tokio-postgres connection open, and send the signal with `kill`. They check exit code 0 within 5 s, the "wrote 3 trace lines" message, exactly 3 valid JSON lines in `trace.jsonl`, and that the open connection was closed. `serve`'s own shutdown is also tested in process with a oneshot channel.
- **Why:** A signal goes to a whole process. Sending SIGTERM to the test process would stop the tests. A child process also tests `main`, which no other test does.
- **Rejected:**
  - Only the in-process test: it would not cover the signal handlers or the final flush in `main`.
- **Learn:** Test process-level behaviour (signals, exit codes, files written at exit) at the process level.

## D-064: Phase 2 builds vulnshop in 9 steps, with four bug pairs

- **Date:** 2026-11-30
- **Status:** Accepted
- **Decision:** Phase 2 follows `docs/phase2-plan.md`: app skeleton, schema and reset, four bug pairs (coupon, stock, transfer, on-call), the ungated baseline, endpoint tests through the proxy, and the phase PR. The corpus has four planted bugs, each with a safe twin that uses a different fix: unique constraint, `FOR UPDATE`, atomic `UPDATE ... WHERE`, SERIALIZABLE. The branch is `phase-2-vulnshop`. Step 1 has no schema; the schema comes in step 2 with the template. Raghav signed off on 2026-11-30 ("build out this phase").
- **Why:** Every later phase needs a target with a known answer. Record mode needs HTTP endpoints, the analyzer needs real traces, the gate needs a bug to force and a `FOR UPDATE` twin that must not hang, and the oracle needs invariants and a reset. The build plan's list had no safe twin for `/transfer` and no write-skew bug, but the test bench rule (AGENTS.md) asks for both. Four different fixes give the gate and oracle every kind of "safe": a lock wait, an error for the 2nd request, and no read at all.
- **Rejected:**
  - The build plan's list as it was: breaks the "each bug has a safe twin" rule.
  - Skip the app and test the gate with two scripted tokio-postgres clients: more Rust practice, but it hides the connection pool, and phase 3 needs an HTTP app anyway.
- **Learn:** Build the test target with known answers before the tool that must find them. Give each "safe" case a different reason to be safe.

## D-065: vulnshop uses plain SQL with psycopg 3, no ORM

- **Date:** 2026-11-30
- **Status:** Accepted
- **Decision:** vulnshop's endpoints write SQL by hand and run it with psycopg 3. Raghav signed off on 2026-11-30.
- **Why:** The SQL in the trace is the SQL in the code, so a planted bug is easy to read in both. psycopg is the driver we already tested through the proxy (D-053), and it is the driver under FastAPI and Django apps.
- **Rejected:**
  - SQLAlchemy ORM: more like a real app, but it hides the SQL and adds a layer to debug. Real ORMs come with the real apps in phase 10.
- **Learn:** In a test target, make the thing under test easy to see.

## D-066: Plain `def` endpoints, one uvicorn worker, a pool of 4 connections, pinned packages

- **Date:** 2026-11-30
- **Status:** Accepted
- **Decision:** Endpoints are plain `def` functions. One uvicorn process runs the app. A `psycopg_pool.ConnectionPool` holds exactly 4 connections and opens them at startup (10 s limit). `examples/vulnshop/requirements.txt` pins fastapi 0.165.0, uvicorn 0.55.0, psycopg[binary] 3.3.9 and psycopg-pool 3.3.3. Tested with Python 3.13.
- **Why:** FastAPI runs a plain `def` in a thread pool, so two requests run at the same time, each on its own connection. A pool of 1 would make the 2nd request wait at the pool, and no race could happen. Opening at startup makes a wrong `DATABASE_URL` fail at once. Checked: two `/health` calls used connections 2 and 1; `pg_stat_activity` showed 4 connections while the app ran and 0 after Ctrl-C.
- **Rejected:**
  - `async def` with psycopg's async API: adds async Python and gains nothing for a test app.
  - Several uvicorn workers: more processes and pools to reason about; one process with threads already runs requests at the same time.
  - A new connection for each request: slower, and not what real apps do.
- **Learn:** A race needs two things running at once. Check every queue in the path (here, the pool) for a size of 1 that would serialize them.

## D-067: The app lives in `examples/vulnshop/` and reads `DATABASE_URL`

- **Date:** 2026-11-30
- **Status:** Accepted
- **Decision:** vulnshop's files are in `examples/vulnshop/` in this repo. The app reads the database address from the `DATABASE_URL` environment variable and fails at startup if it is missing. `.gitignore` now ignores `__pycache__/`.
- **Why:** The tests that use the app live next to the proxy they test, in one repo. `DATABASE_URL` is the usual convention for web apps, and `interleave init` will read it (D-011), so the example works like a real user's app.
- **Rejected:**
  - A separate repo: splits the tests from the code they test.
  - A config file or a command-line flag: not how most apps get their database address.
- **Learn:** Make the example app follow the same conventions as the users' apps, so the tool's setup is tested too.

## D-068: App tests run uvicorn as a child process and speak HTTP by hand

- **Date:** 2026-11-30
- **Status:** Accepted
- **Decision:** `crates/interleave/tests/vulnshop.rs` starts the proxy in-process, picks a free port (bind port 0, read it, close it), and starts `python -m uvicorn --app-dir examples/vulnshop app:app` with the Python in `INTERLEAVE_PYTHON` and `DATABASE_URL` pointed at the proxy. It waits up to 20 s for `GET /health` to answer 200, then checks the trace. HTTP requests are written by hand on a `TcpStream` (`Connection: close`, read to the end). If the app cannot start, the test fails with its stderr and the install command; it never skips.
- **Why:** Same pattern as the psycopg test (D-053): Rust owns the proxy and the trace, and calls Python as a plain child process. The tests need only a status code and a small JSON body, so a hand-written request is about 20 lines and needs no new crate. `hyper` comes in phase 3, where we need a real HTTP proxy. Checked: with the app pointed straight at Postgres the test fails (empty trace); with a Python that lacks the packages it fails with the hint; it passed 5 runs in a row.
- **Rejected:**
  - `curl` as a child process: one more tool on PATH, and its errors are harder to read.
  - Add `hyper` or `reqwest` now: a crate before we need it.
  - Let uvicorn pick port 0 and parse its log line: depends on uvicorn's log text.
  - A pytest suite: the Rust test already owns the proxy and reads the trace.
- **Learn:** For a test client, the smallest protocol subset that the test needs is often a few lines. Add the full library when the product needs it.

## D-069: vulnshop's schema, seed and `reset.py`; resets bypass the proxy

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** `examples/vulnshop/schema.sql` holds the tables and `seed.sql` the starting rows. Each bug pair has its own rows (for example coupon `SAVE10` for `/redeem`, `SAFE10` for `/redeem_safe`). `reset.py --template` builds `<db>_template` from both files; `fresh(db)` drops `<db>` and copies it from the template (D-012). The database name is an argument (`--db`, default `vulnshop`), so tests can use their own databases. Resets connect to Postgres directly, using `ADMIN_DATABASE_URL` (default: libpq env vars with `dbname=postgres`).
- **Why:** Own rows per pair means a racy run and a safe run never change each other's data. A database name argument lets several tests run at the same time. Going around the proxy keeps reset SQL out of the trace, so the trace holds only the app's statements.
- **Rejected:**
  - One shared set of rows for both twins: a run of one twin would change the start state of the other.
  - Reset through the proxy: the trace would mix setup SQL with app SQL.
- **Learn:** Keep test setup out of the thing you measure.

## D-070: Between runs, reset the data in place; the template copy is only for a fresh start

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** While the app runs, `reset_data()` empties every table with `TRUNCATE ... RESTART IDENTITY` and loads `seed.sql` again, in one transaction (about 10 ms). The template copy (`fresh`) runs only before the app starts. The app's pool has no connection check.
- **Why:** Checked: `DROP DATABASE ... WITH (FORCE)` closes the app's pooled connections. Without a pool check, the next 3 requests answered 500. With psycopg_pool's check, the first request after a reset took 7.1 s, because the pool backs off 1 s, 2 s, 4 s on dead connections. Neither works for 200 runs in a row. Truncating in place keeps the connections alive.
- **Rejected:**
  - Template copy between runs with a pool check: 7 s per run.
  - Restart the app for every run: about 2 s per run, and more moving parts.
- **Open for phase 6:** D-012 assumed the template copy between runs. Under a real app with a pool it breaks or slows the app. Phase 6 must choose: reset in place, restart the app, or let the proxy reconnect upstream after a reset. This entry does not change D-012; phase 6 will.
- **Learn:** A reset that is fast for the database can be slow for the app. Measure the whole system, not one part.

## D-071: Prove each planted bug by hand with `by_hand.py`, through the proxy

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** `examples/vulnshop/by_hand.py <pair>` opens two sessions, A and B, through the proxy, and runs the app's SQL one statement at a time in the bad order. A third, direct connection resets the data first, asks `pg_blocking_pids` about any statement that does not finish within 0.5 s, and runs the invariant query at the end. Each statement runs on its own thread, so a waiting statement does not stop the script.
- **Why:** A planted bug must be proved real before we build a tool to find it. Hand-stepping gives the same proof every time, with no luck. It is also exactly what the gate will automate, so it shows where the gate must hold and what it will see. Through the proxy, it also checks that the proxy carries blocked statements and error answers (23505, 40001) correctly. Checked: all 4 racy endpoints broke their invariant; all 4 safe twins kept it.
- **Rejected:**
  - Two interactive `psql` windows: the same proof, but not repeatable from a script, and the output cannot go into the docs.
  - Rely on the ungated baseline only: it may hit the bug 0 times in 200, and then it proves nothing.
- **Learn:** Before you automate a schedule, run it by hand once and write down what each side sees.

## D-072: Lock waits happen in more places than the gate plan assumed

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** Record, for phases 5 and 6, where each pair waits (all seen with `by_hand.py` and `pg_blocking_pids`):

  | Endpoint | Does B wait for A? | When |
  |---|---|---|
  | `/redeem` | no | |
  | `/redeem_safe` (unique) | yes, at B's `INSERT` | after both reads; then 23505 |
  | `/buy` | no | |
  | `/buy_safe` (`FOR UPDATE`) | yes, at B's **read** | while the gate would hold A |
  | `/transfer` (racy) | yes, at B's `UPDATE` | after both reads |
  | `/transfer_safe` (atomic) | yes, at B's `UPDATE` | no read at all; 0 rows after the wait |
  | `/oncall/leave` | no | |
  | `/oncall/leave_safe` (SERIALIZABLE) | no | 40001 at B's `COMMIT` |

  Rule for phase 5: only a wait that starts **while the gate holds A** means "safe, release A now". A wait after the release says nothing. Rule for phase 6: the oracle judges by the data and the answers (a 409 with correct data is safe), not by lock waits.
- **Why:** The proposal assumed the unique-constraint twin fails without waiting. It waits. And the racy `/transfer` waits too. A gate that treated any wait as "safe" would call a real bug safe.
- **Rejected:**
  - "Any lock wait means safe": wrong for `/transfer`.
- **Learn:** "Blocked" and "correct" are different things. A lock can make the second writer wait and still let it write a stale value.

## D-073: The ungated baseline uses a barrier, a start spread flag, and 200 runs x 5

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** `examples/vulnshop/race.py` runs each endpoint 200 times, 5 repeats. Each run resets the data in place, sends the two requests from two threads released by a barrier, and checks the invariant in Postgres. `--jitter-ms N` delays the second request by a random 0 to N ms. It reports failures per repeat, average, range, and the HTTP status pairs. Python, with the standard library's `urllib` and `threading` only.
- **Why:** A barrier gives the worst case (same start). The spread gives cases closer to real users. Measured: with no spread the racy endpoints fail about 199 of 200; with 0 to 20 ms, 21 to 31; with 0 to 100 ms, 6 to 8. Safe twins: 0 of 1,000 at every spread. So one number would mislead; the spread must be part of every reported baseline. Through the proxy versus direct (0 to 20 ms), the ranges overlap for 3 of 4 endpoints, so we cannot claim the proxy changes the rate.
- **Rejected:**
  - A Rust load driver now: phase 6 builds the real Rust driver; a copy now would be thrown away (proposal P2-F).
  - One fixed spread: hides that the rate depends on timing.
  - `aiohttp` or `requests`: new packages for two POSTs.
- **Open:** `PROJECT.md`'s success target says "versus some of 200 ungated runs". That stays true, but phase 9 should report the gated result next to ungated results at named spreads.
- **Learn:** A race rate is a property of the timing you chose, not of the code alone. Always report the timing with the rate.

## D-074: Endpoint tests compare exact (kind, SQL) lists and run each test on its own database

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** `every_endpoint_has_its_sql_in_the_trace` sends 10 requests one at a time and compares each request's trace with the exact expected list of (kind, SQL); for racy endpoints it also checks "SELECT from T, then UPDATE or INSERT on T". `two_requests_at_once_go_through_the_proxy` sends two `/buy_safe` requests at once and checks 200 + 409, no hang, and two different connections. Each test builds its own database with `reset.py --template --db <name>` (`vulnshop_test_trace`, `vulnshop_test_pair`), because tests in one file run at the same time. `start_app` takes the database name as an option, so the step 1 health test is unchanged.
- **Why:** An exact list catches a lost, extra or changed statement, like D-054. The pattern check states, in code, the input phase 4's analyzer needs. The concurrent `FOR UPDATE` test is the first test where Postgres makes one proxied connection wait for another; the gate will depend on that path. Own databases stop one test's reset from changing another test's data. Checked: with `FOR UPDATE` removed from the app, both tests failed.
- **Rejected:**
  - Only the pattern check: would miss a lost `COMMIT` or a changed statement.
  - The concurrent test on the racy `/buy`: its result depends on timing (199 of 200), so the test would be flaky.
  - One shared database with tests run one at a time (`--test-threads=1`): slower, and easy to forget.
- **Learn:** When tests share a real database, give each test its own copy instead of making them take turns.

## D-075: Phase 3 builds record mode in 8 steps, one step at a time

- **Date:** 2026-12-01
- **Status:** Superseded by D-081
- **Decision:** Phase 3 follows `docs/phase3-plan.md`: `record` skeleton, HTTP passthrough, one request at a time, tag SQL with the request id, write `scenario.yaml`, failure paths, record vulnshop end to end, then the phase PR. The branch is `phase-3-record`. Raghav asked (2026-11-30) to go step by step: build one step, commit, stop. Open decisions (P3-B to P3-G in the proposal) are talked through one at a time before the step that needs them, with every option and its pros and cons listed first.
- **Why:** Phase 4 needs to know which SQL came from which request, and phases 5 and 6 need a list of requests to replay. Record mode gives both (D-008). Unlike phase 2, this phase is core Rust (hyper, state shared between two proxies), so each step gets its own review.
- **Rejected:**
  - Skip record mode, write scenarios by hand (D-010), and build the gate first: the gate is the most interesting proxy work, but phase 4 needs the request tag anyway, and the scenario format must exist before phase 5 reads it.
  - Build the whole phase, then review: too much new Rust to review at once.
- **Learn:** Order phases by what the next phase needs as input, not by what is most fun to build.

## D-076: One program runs both proxies; a shared atomic number names the current request

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** `interleave record` runs the HTTP proxy and the SQL proxy in one process. They share one `Arc<AtomicU64>`, where 0 means "no request". For each request, the HTTP side waits its turn, sets the number to the request's id, forwards the request, waits for the whole answer, and sets the number back to 0. The SQL side reads the number when it forwards each statement and writes it on the trace line. Raghav chose this on 2026-11-30 (proposal P3-A, option 1). It is built in steps 3 and 4.
- **Why:** The app can send request 7's SQL only after it receives request 7, and it normally commits before it answers. So every statement between "set 7" and "set 0" belongs to request 7. The tag is exact, needs no app change, and needs no new crate. An atomic is a number the CPU reads and writes in one step, so two threads can share it without a lock; `Arc` gives both halves a handle to the same number.
- **Rejected:**
  - Two programs, matched later by timestamps: a statement at the edge between two requests can get the wrong request, and it needs an extra join step.
  - The app sends the request id to Postgres (for example `SET application_name = 'req-7'`): even late SQL gets the right tag, but it changes app code, which the project forbids (D-003).
- **Known weak spot:** SQL that the app sends after it answers (for example a pool's `ROLLBACK`) sees 0. How to handle it is proposal P3-C, still open.
- **Learn:** If you control the order of events, a single shared "now serving" number can replace a whole matching algorithm.

## D-077: `interleave record` reuses the proxy's flags with clap's flatten

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** `Command::Record(RecordArgs)`, where `RecordArgs` holds `#[command(flatten)] sql: ProxyArgs`. So `record` has `--listen`, `--upstream`, `--trace` and `--startup-timeout` with the same defaults as `proxy`. `main.rs` moves the proxy body into `run_proxy(args)`, and in step 1 `record` calls only that. HTTP flags are added in step 2, where they are first used.
- **Why:** One definition for the SQL flags, so the two commands cannot drift apart. A user who knows `proxy` already knows half of `record`. Adding the HTTP flags now would be flags that do nothing.
- **Rejected:**
  - Copy the four flags into `RecordArgs`: two definitions to keep in step.
  - New names for the SQL side in record mode (for example `--db-listen`): clearer next to `--http-listen`, but then the same flag has two names in two commands.
  - Add the HTTP flags in this step too: unused code for a step.
- **Learn:** When two commands share options, share the struct, not a copy of it.

## D-078: Record mode speaks HTTP with hyper 1.x, hyper-util and http-body-util

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** The HTTP half of `interleave record` uses `hyper` 1.13 (features `http1`, `server`, `client`), `hyper-util` 0.1 (`tokio`, `http1`, `client-legacy`) and `http-body-util` 0.1. Raghav chose this on 2026-11-30 (proposal P3-D, option 1).
- **Why:** hyper is the standard low-level HTTP library for Rust, and D-006 already picked it. Version 1 moved the Tokio glue (`TokioIo`, the executor, the pooled client) to `hyper-util` and the body helpers (`collect`, `Full`, `Limited`) to `http-body-util`, so we need all three. hyper handles keep-alive and chunked bodies, which a proxy must get right. The pooled client keeps connections to the app open between requests. Latency was asked about: measured on localhost with a release build and a tiny Python app, 1,000 keep-alive GETs, 5 repeats: direct p50 104 to 120 us, through record mode p50 164 to 194 us, so about 70 us added at p50. p99 varied too much between repeats to state a number. Record mode runs once to build a scenario, so this is fine.
- **Rejected:**
  - Hand-written HTTP, like the phase 2 tests (D-068): no new crates, but keep-alive and chunked bodies are easy to get wrong, and a naive version opens a new connection per request.
  - `axum` for the server and `reqwest` for the client: shorter code, but two large frameworks, both on top of hyper, that hide the details we want to see.
- **Learn:** Pick the lowest layer that already handles the protocol's hard parts. Above that, you pay for convenience in hidden behavior.

## D-079: Read the whole request body, up to `--max-body` (1 MiB); larger gets 413

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** The HTTP proxy reads each request body completely before it forwards the request, through `http_body_util::Limited`. Over the limit (flag `--max-body`, default 1,048,576 bytes), it answers `413 Payload Too Large` and the request never reaches the app. Scope for v1: HTTP/1.1 only, no HTTPS, no HTTP/2, no WebSockets (the `Upgrade` header is dropped). From the answer, later steps save only the status code. Raghav chose this on 2026-11-30 (proposal P3-F, option 1).
- **Why:** Step 3 must save the body so phase 6 can replay the request. Reading it whole gives a complete copy every time, with capped memory. API bodies are small (vulnshop's are empty; its inputs are in the path), so the wait costs microseconds. A clear 413 is better than a request that is recorded but cannot be replayed.
- **Rejected:**
  - Stream the body through and copy it on the way: no delay and big uploads work, but it needs a custom body wrapper, and a request can end up recorded but not replayable.
  - Save no bodies: simplest, but a JSON API's requests could not be replayed.
- **Learn:** When you must keep a copy of the data, the simple "read it all, with a limit" design is often enough. Make the limit a flag and the failure loud.

## D-080: One request at a time: a tokio Mutex held from forward to the end of the answer

- **Date:** 2026-12-01
- **Status:** Accepted
- **Decision:** Each request first reads its body, then takes a `tokio::sync::Mutex<()>` (the "turn"), forwards the request, reads the app's whole answer, and only then gives back the turn and sends the answer to the driver. The lock guard is a local variable, so it is given back also when the task is cancelled (the driver hung up). The proxy answers 502 when the app cannot be reached or its answer breaks off. It removes hop-by-hop headers (`Connection` and the headers it names, `Keep-Alive`, `Proxy-*`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`; RFC 9110 section 7.6.1) and `Content-Length`, because the body is now one piece and hyper writes a new length. One SIGINT or SIGTERM stops both halves: `main` sends on a `tokio::sync::watch` channel, and the HTTP half waits on it.
- **Why:** D-076 needs every statement of request 7 to arrive while request 7 holds the turn. Reading the whole answer before giving back the turn means the app has finished its work for the request. Taking the turn after the body is read means a slow uploader does not block other requests. tokio's Mutex, not the standard library's, because the guard is held across `.await`; a std guard there would block a runtime thread and makes the future not `Send`. A watch channel lets one sender wake any number of waiters. Checked: with the lock removed, the test app saw 5 requests at once instead of 1.
- **Rejected:**
  - Stream the answer back and give back the turn when the stream ends: answers reach the driver sooner, but it needs a body wrapper that holds the guard. Recorded answers are small; revisit if a real app streams large answers.
  - Take the turn before reading the body: simpler order, but a slow client would block everyone.
  - A `Semaphore` with 1 permit: works the same; a Mutex says "one at a time" more plainly.
- **Learn:** Tie a shared resource's release to a value's lifetime (a guard), not to a line of code. Then every exit path, including cancellation, releases it.

## D-081: Phase 3 goes in 5 larger steps; each step's decisions are talked through just before it

- **Date:** 2026-12-01
- **Status:** Accepted
- **Supersedes:** D-075 (the step list and the way of working; its reasons for doing record mode next still hold).
- **Decision:** Steps: (1) `record` skeleton, done; (2) HTTP proxy, one request at a time; (3) tag SQL with the request id and write `scenario.yaml`; (4) failure paths and recording vulnshop end to end; (5) phase PR. Before each step we talk through only that step's decisions. For each option: how it works, then pros and cons, then which is best. Then the step is built and committed. Raghav set this on 2026-11-30.
- **Why:** Talking through P3-A and then building only a skeleton split the design from the code that used it. Bigger steps keep a decision and its code together and move faster, and a short discussion per decision is easier to follow than one long proposal.
- **Rejected:**
  - D-075's 8 small steps with all decisions up front: slow, and decisions were made far from their code.
- **Learn:** Match the review unit to the decision unit: decide, build, check, then decide the next thing.

## D-082: The AI PR reviewer is Google's run-gemini-cli Action, paid for with an API key

- **Date:** 2026-12-04
- **Status:** Accepted
- **Decision:** A Gemini model reviews each PR through Google's `run-gemini-cli` GitHub Action. It signs in with a Gemini API key from Google AI Studio, stored as the repo secret `GEMINI_API_KEY`. To pay for it, Raghav can claim the monthly Google Cloud credits that come with his Google AI subscription in AI Studio and link them to the key's project.
- **Why:** It is Google's own Action, its whole setup is files in the repo we can read and review, and it posts inline comments on exact lines. A Google AI subscription cannot sign in from CI: Gemini CLI stopped serving AI Pro / Ultra sign-ins on 2026-06-18, and the subscription gives no API quota by itself. Its monthly Cloud credits can pay for API key use, which also moves the key off the free tier (free-tier prompts may be used by Google to improve its products, and the free quota is small).
- **Rejected:**
  - Gemini Code Assist GitHub app: the free version shut down on 2026-07-17. The enterprise version needs a billed Google Cloud project and Developer Connect, and is still in Preview.
  - Our own Action that sends the diff in one API call: we would maintain it, it sees only the diff, and it posts one big comment, not inline comments.
- **Learn:** Check that a free service still exists before you build on it. AI developer tools change their plans every few months.

## D-083: CI runs fmt, clippy and tests against a real Postgres on every PR

- **Date:** 2026-12-04
- **Status:** Accepted
- **Decision:** `.github/workflows/ci.yml` runs on every PR and every push to `main`. One job runs `cargo fmt --check`, then `cargo clippy --all-targets -- -D warnings`, then `cargo test`. Postgres 16 runs as a service container on port 55432 with trust auth, like `docker-compose.test.yml`. The runner is pinned to `ubuntu-24.04`, whose image has `psql` and `pgbench`. `Swatinem/rust-cache` caches the build; `actions/setup-python` installs psycopg and the vulnshop packages.
- **Why:** AGENTS.md asks for these three checks before every commit, but nothing enforced them. An AI reviewer guesses; CI proves. The tests already need a real Postgres and real clients, and a service container gives both with no code change.
- **Rejected:**
  - Separate jobs for lint and tests: they would run at the same time, but each job builds the crates again. One job is simpler and the cache is shared.
  - `ubuntu-latest`: it moves to a new Ubuntu on GitHub's schedule, and `psql` / `pgbench` versions could change under us.
  - testcontainers inside `cargo test`: a new crate and a code change, for the same result.
- **Learn:** Make the machine run the rules you wrote down. A rule that only lives in a document gets skipped.

## D-084: The reviewer runs on ready PRs and on request, and only comments

- **Date:** 2026-12-04
- **Status:** Accepted
- **Decision:** `.github/workflows/gemini-review.yml` runs when a non-draft PR opens, when a draft PR is marked "Ready for review", or when the owner or a collaborator comments `@gemini-cli /review [extra focus]`. It never runs for PRs from forks. It posts a review with event `COMMENT` only, never `APPROVE` or `REQUEST_CHANGES`. It can read repo files (`read_file`, `glob`, `grep_search`, `list_directory`) but cannot run commands or write files. The Action is pinned to the v0.1.22 commit. It is one workflow file.
- **Why:** Phase PRs open as drafts while work goes on; a review of half-done work wastes quota and adds noise, so the review waits for "ready". A comment lets us ask for a second review after big changes, with a focus such as "error paths". Forks cannot get the API key. A bot must not approve. Read-only file access lets it check callers around the diff without the risk of running PR code. Pinning the commit means a changed Action cannot see our key until we update it on purpose.
- **Rejected:**
  - Google's example layout (a `gemini-dispatch.yml` router plus `gemini-review.yml`): built for several commands (triage, invoke); we use one, so one file is easier to read.
  - Review on every push (`synchronize`): many reviews of the same PR, uses quota fast. The comment trigger covers this case.
  - No file tools (Google's default): the reviewer could only see the diff, and many bugs show only with the code around it.
- **Learn:** Give an automated agent the least power that does the job: read, comment, nothing more.

## D-085: Review rules live in GEMINI.md, the review steps in our own command file

- **Date:** 2026-12-04
- **Status:** Accepted (command file renamed by D-086)
- **Decision:** `GEMINI.md` (repo root, loaded by Gemini CLI by itself) lists what to look for in InterLeave: `unwrap` and unchecked lengths on network bytes, split TCP reads, locks across `.await`, tasks with no stop, waits with no timeout, gate rules, swallowed errors, test rules, and project rules. It also says what not to comment on (format, lint, style). `.gemini/commands/gemini-review.toml` holds the review steps and comment format, based on Google's example, and the workflow calls it as `/gemini-review`.
- **Why:** Generic reviewers comment on style and miss the bugs that matter for a protocol proxy. A short, specific list points the model at them. Fewer, surer comments are worth more than many guesses. Keeping the steps in our repo pins them: Google's code-review extension loads from its `main` branch on every run and could change.
- **Rejected:**
  - Import all of `AGENTS.md`: most of it is about how we work (explain, then build), which would confuse a reviewer.
  - Use the code-review extension's prompt as is: generic, and not pinned.
- **Learn:** An AI reviewer is only as good as its instructions. Tell it what a bug looks like in this project, and what to ignore.

## D-086: Make the reviewer run: rename its command, and allow its GitHub tools by name

- **Date:** 2026-12-04
- **Status:** Accepted
- **Decision:** Two changes to the reviewer from D-084 and D-085. (1) Rename `.gemini/commands/gemini-review.toml` to `.gemini/commands/interleave-review.toml`; the workflow calls it with `prompt: /interleave-review`. (2) Add the three GitHub MCP tools to `tools.core` by their full names: `mcp_github_pull_request_read`, `mcp_github_pull_request_review_write`, `mcp_github_add_comment_to_pending_review`. Also, the repository variable `GEMINI_DEBUG=true` now turns on the CLI debug log (off by default). The reviewer still has no shell tool.
- **Why:**
  - Problem 1. The first run failed with `Blocked command: "echo $REPOSITORY". Reason: Blocked by policy.` Our command file has no `echo`. The Action has a step "Install Custom Commands" that copies its own command files into `.gemini/commands/` before the CLI starts. Its `gemini-review.toml` has the same name as ours, so it replaced ours. Google's file reads the PR values with `!{echo $REPOSITORY}`, a shell command, and our settings give no shell, so the CLI stopped. `cp` only replaces files with the same name, so a name the Action does not ship keeps our file.
  - Problem 2. With the rename, the CLI ran our prompt, but the model never called `pull_request_read`. It read random files until it hit the 25-turn limit. A debug run showed it never got the GitHub tools. In Gemini CLI 0.72, `tools.core` is not only a list of built-in tools: the CLI turns it into policy rules "allow these" plus "deny every other tool" (`packages/core/src/policy/config.js`). That deny rule has a higher priority than the rule for a configured MCP server, so it hid the three GitHub tools from the model. Naming them in the list allows them.
- **Rejected:**
  - Allow `echo` (or the shell) in the tool settings: gives the reviewer a shell, which D-084 removed on purpose.
  - Put our prompt inline in the workflow `prompt:` field: works, but a long prompt in YAML is hard to read. One rename is smaller.
  - Remove `tools.core`: then the model gets every built-in tool, shell and file writes too (D-084 again).
  - `trust: true` on the MCP server: its rule priority is below the core-list deny rule, so it would not help.
  - Raise `maxSessionTurns`: the model was lost, not slow. More turns only cost more.
- **Learn:** Two lessons. A tool can write into your repo folder before it runs: when your file "does not run", check if something replaced it. And an "allowlist" can mean more than its name says. Read the code that applies it, and turn on debug logs before you guess.

## D-087: Pin opentelemetry-api, a package fastapi pulls in, to 1.45.3

- **Date:** 2026-12-04
- **Status:** Accepted
- **Decision:** `examples/vulnshop/requirements.txt` pins `opentelemetry-api==1.45.3`. vulnshop does not import it; `fastapi` 0.165.0 needs it.
- **Why:** `opentelemetry-api` 1.46.0 came out on 2026-12-04 and changed `get_logger()`. FastAPI calls it on every request, so every vulnshop request answered 500 with a `TypeError`. D-066 pinned only the packages we name, so pip took the new version. The first CI run (PR 8) hung in `tests/vulnshop.rs`, and a fresh local venv hung the same way. With 1.45.3 the three vulnshop tests pass in 1.3 s.
- **Rejected:**
  - Pin every package with `pip freeze` (a lock file): stops this whole class of break, but it is a bigger change to D-066 and needs Raghav's sign-off. Worth a separate decision.
  - Upgrade fastapi: the newest one (0.165.1, 2026-12-03) came out before 1.46.0, so it has no fix, and a new fastapi can change other things.
- **Learn:** Pinning only your direct packages is not a full pin. A package you never named can change under you on any day.

## D-088: vulnshop tests write the app's stderr to a file, and every HTTP call has a timeout

- **Date:** 2026-12-04
- **Status:** Accepted
- **Decision:** In `tests/vulnshop.rs`, `start_app` sends uvicorn's stderr to a file in the temp folder (`interleave-vulnshop-<port>.stderr`), not to a pipe. `http()` now fails with a `TimedOut` error after `APP_TIMEOUT` (20 s). When the app does not get ready, the panic shows the last `/health` answer and the stderr file.
- **Why:** The CI hang of PR 8 (D-087) had a second cause in the test itself. The test piped the app's stderr but read it only after the app exited. A pipe holds about 64 KB. The broken app printed one traceback per failed request, the readiness loop sent a request every 100 ms, so the pipe filled, and the app's main thread blocked on its next write (checked: `wchan` = `anon_pipe_write`). The test then waited forever in `read_to_end`. A file never fills up, so the app never blocks. The timeout is a second guard: AGENTS.md says a test must never hang, and the comment on `APP_TIMEOUT` already said it bounds one HTTP request, but the code did not do it. Checked: with `opentelemetry-api` 1.46.0, all three vulnshop tests now fail in 20 s and print the `TypeError`; with the pin they pass in 1.5 s.
- **Rejected:**
  - Read the pipe in a background task into a shared buffer: also works, but needs a task with an owner and a buffer passed to every caller. A file is less code.
  - Send stderr to `Stdio::null()`: no block, but we lose the app's error, which is what told us the cause here.
  - Only the timeout: the test would fail, but with "no answer" instead of the real error, because the app would still be frozen.
- **Learn:** A pipe to a child process is a small buffer, not a log. If nobody reads it while the child runs, the child freezes when the buffer is full.

## D-089: Decide once per phase, build without stops, and keep the rule files short

- **Date:** 2026-12-09
- **Status:** Accepted
- **Supersedes:** D-081 (its talk-before-each-step rhythm; its step list for phase 3 still holds) and the "explain, agree, build" per-step loop of the old AGENTS.md (D-014's one PR per phase stays).
- **Decision:** A phase now runs: (1) all real choices for the phase, plus the data shapes and interfaces between parts, are talked through with Raghav once, up front (each option: how it works, pros and cons, a lean); (2) the agent builds the whole phase without stopping, committing often; (3) bugs are fixed test-first; (4) one adversarial pass tries to break the diff before the PR, and only findings proven by a run count; (5) one check at the end, CI plus the Gemini review on the phase PR; (6) a teaching brief explains how the parts work and why, one diagram at a time, with links to D-entries. The rule files were rewritten short: `AGENTS.md` (13.0 KB to 5.5 KB), `GEMINI.md` (3.4 KB to 1.9 KB), `PROJECT.md` (9.6 KB to 5.1 KB). Each kept rule says why. Removed: rules CI or lint already enforce, repeats between files, booster words, the per-step sign-off loop, and the phase 1 schedule risk and pivot signal (the extended protocol is done). Raghav approved on 2026-12-08, from an article on lighter agent harnesses and ideas borrowed from the pstack plugin (not installed).
- **Why:** Stopping after every step made Raghav a gate in the middle of the work, which slowed the build without helping him learn: he still ended up reading code. He learns the design by making the choices up front and reading a brief at the end. Long rule files cost every agent context on every turn, and rules without reasons are hard to apply to new cases.
- **Rejected:**
  - Keep the per-step loop (D-081): slow, and the reviews were of code, not design.
  - Put the workflow in a skill instead of `AGENTS.md` and the project instructions: a skill loads only when invoked, but this rhythm applies to every phase, so it belongs in the always-loaded files.
  - Install pstack: Raghav wanted its ideas, not the plugin.
- **Learn:** Put the human where their judgment changes the outcome (the design choices), not at every checkpoint. A rule with its reason survives cases it did not foresee.

## D-090: Each request's SQL lives only in `trace.jsonl`, tagged with a `request` field

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** Every trace line now has `"request"`: the id of the record-mode request that held the turn when the statement was forwarded, or `null`. Under `interleave proxy` it is always `null`. `scenario.yaml` lists only the requests (id, method, path, headers, body, status) and the invariants. Phase 4 joins the two files by id. Raghav chose this on 2026-12-09 (B1).
- **Why:** One copy of the SQL, so the files cannot disagree, and `record` and `proxy` write the same trace format. The tag is read from the shared number (D-076) just before the statement is forwarded, so a line that reaches the writer late still has the right id.
- **Rejected:**
  - SQL in both files: easy to read, but two copies drift when someone edits the YAML.
  - One combined file with no trace: `record` and `proxy` would write different formats.
- **Learn:** Join on an id instead of copying data. One source of truth per fact.

## D-091: SQL that comes while no request is at the app is kept with `"request": null`, counted, and reported

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** The trace writer counts lines with no request. At the end, `interleave record` prints "N of M statements came while no request was at the app". Nothing is dropped and nothing is guessed. Raghav chose this on 2026-12-09 (C1).
- **Why:** Late SQL (a pool's `ROLLBACK`, a background job) is real, but its owner is unknown. Giving it to the last request could invent a read/write pattern that request never did. A quiet-time wait slows every request and still guesses. Checked: vulnshop's 10 requests produced 0 untagged statements.
- **Rejected:**
  - Give it to the last request: wrong for background jobs.
  - Wait for a quiet time after each answer: slower, and still a guess.
- **Learn:** When you cannot know, record "unknown" and say how often it happened. Do not guess silently.

## D-092: Login headers go in the scenario as sent, with a warning

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** `Authorization` and `Cookie` headers are written to `scenario.yaml` unchanged. If any request has one, `record` prints at the end that the file holds login headers and should not be committed if they are real. Phase 8 (login reuse) revisits this. Raghav chose this on 2026-12-09 (G1).
- **Why:** Replay needs them now, and record mode runs against test logins. Hiding them would break replay of logged-in requests until phase 8.
- **Rejected:**
  - Hide them now: safe to commit, but replay breaks.
  - A `--hide-secrets` flag: nobody needs it yet.
- **Learn:** A loud warning is a fine stopgap when the real fix belongs to a later phase.

## D-093: scenario.yaml uses the `yaml_serde` crate

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** Add `yaml_serde` 0.10 (the YAML organization's fork of `serde_yaml`, repository `github.com/yaml/yaml-serde`). Tokio gains its `fs` feature for the async file write. Raghav chose the crate on 2026-12-09 (E1).
- **Why:** D-010 chose YAML because people read and edit it in PRs. `serde_yaml` is marked deprecated (crates.io `0.9.34+deprecated`). `yaml_serde` has the same API and the most official home. It needs Rust 1.82; we use 1.97. Tokio's `fs` feature runs file writes on its blocking pool, so the HTTP task never blocks a runtime thread.
- **Rejected:**
  - `serde_yaml_ng`: same API, one maintainer.
  - The deprecated `serde_yaml`: no fixes, ever.
  - JSON: no new crate, but no comments, and D-010 chose YAML.
- **Learn:** Check a crate's status before you add it. A famous name can be a dead crate.

## D-094: A body that is not UTF-8 is stored as hex, with `body_hex: true`

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** `body` holds the text of a UTF-8 body. Otherwise it holds lowercase hex and `body_hex` is `true` (the field is left out when false). Found while building; the plan said base64.
- **Why:** YAML text cannot hold arbitrary bytes. Base64 is shorter but needs a new crate or a hand-written codec of about 40 lines. Hex is two short functions, and non-UTF-8 API bodies are rare.
- **Rejected:**
  - Base64: shorter files, but a new crate for a rare case.
  - A list of byte numbers: valid YAML, but long and unreadable.
- **Learn:** For a rare case, pick the format with the least code, and keep a flag so it can change later.

## D-095: Rewrite scenario.yaml after each answered request, through a temp file and a rename

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** `serve_http` writes an empty scenario at start (a bad path fails at once). After each request the app answered, it appends the entry and rewrites the whole file: write `scenario.yaml.tmp`, then rename it over `scenario.yaml`. This runs while the request still holds the turn, so ids and writes stay in order. A failed write prints an error and the request still succeeds. Raghav chose this on 2026-12-09 (H2).
- **Why:** Test runners often kill hard on timeout; this loses at most one request. A rename replaces the file in one step, so a reader never sees half a file. Measured one rewrite: 0.23 ms at 100 requests, 0.35 ms at 1,000, 2.3 ms at 10,000 (2.4 MB). The cost grows with the file, but for suites up to a few thousand requests it is under 1 ms, small next to the app's own time. Only record mode writes the file; the attack phases only read it.
- **Rejected:**
  - Write once at shutdown (H1): simplest, but a hard kill loses everything.
  - A background writer that batches every 200 ms (H4): scales to any size, but adds a task, a channel and a timer. Raghav preferred the simpler design; switch if a real suite passes about 10,000 requests.
  - Append each entry (H3): a YAML list is awkward to append to, and a crash mid-write breaks the file.
- **Learn:** Pick the simple design when the measured cost is small at the sizes you expect, and write down the size where it stops being true.

## D-096: Record-mode details found while building

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:**
  - A small guard, `Serving`, sets the shared number to the request's id and back to 0 when it is dropped. It is dropped before the turn is given back. On cancellation Rust drops locals in reverse order of creation, which is also guard first, then turn.
  - Ids are given when a request takes the turn. A request the app never answered (502, or a driver that hung up) uses an id but is not written to the scenario, so ids can have gaps. Its SQL, if any, still carries its id in the trace.
  - A 413 request never takes the turn, so it uses no id.
  - The scenario's headers are the ones the app got: hop-by-hop headers and `Content-Length` removed (D-080).
  - `serve` and `relay` take the shared number as a parameter (`CurrentRequest`, an `Arc<AtomicU64>`); `proxy` passes one that stays 0.
- **Why:** If the turn were given back first, the next request could set its id and then this guard would reset it to 0, so the next request's SQL would be untagged. A guard covers every exit path, including cancellation, with no line of code to forget. Gaps in ids are harmless and keep the code simple. Checked: with the guard's reset removed, two tests failed; with the tag always `None`, the vulnshop record test failed.
- **Rejected:**
  - Reset the number by hand on each return path: easy to miss one, and cancellation has no return path.
  - Renumber ids so they have no gaps: then trace ids and scenario ids would not match.
- **Learn:** When two guards protect related state, the order they are released in is part of the design. Write it down.

## D-097: Headers are written as `"name: value"` lines; vulnshop gets a recorded example scenario

- **Date:** 2026-12-09
- **Status:** Accepted
- **Decision:** In `scenario.yaml`, each header is one string, `'content-type: application/json'`, in a list (order and repeats kept). Reading splits at the first `:`. `examples/vulnshop/record_demo.py` sends one request per endpoint through `interleave record`, and `examples/vulnshop/scenario.example.yaml` is that real recording with the invariants from `race.py` added by hand. A unit test loads the example, so the format cannot drift from it. Found while building.
- **Why:** The agreed shape was a list of `[name, value]` pairs. `yaml_serde` writes pairs as nested lists (`- - host` then `  - 127.0.0.1:8080`), which is hard to read and edit, and D-010 chose YAML for people. One line per header reads like HTTP itself. Checked end to end with the release binary: 8 requests answered 200, 40 trace lines, every line tagged, 0 untagged, 8 scenario entries.
- **Rejected:**
  - Nested pairs: correct, but hard to read.
  - A map: loses repeated headers (two `Cookie` lines) and order.
  - `{name, value}` objects: readable, but 2 lines per header.
- **Learn:** Look at the file a person will read before you settle a format. The struct can stay the same; only its text form changes.
