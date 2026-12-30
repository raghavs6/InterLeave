# AGENTS.md

Rules for AI agents in this repo. Each rule says why it exists. If a rule is wrong for the task, say so instead of quietly breaking it.

## The project

InterLeave is a Rust proxy between a web app and Postgres. It records each SQL statement, finds "read, then write" patterns, and holds one transaction after its read until a second one also reads, so a race bug happens on every run. It is an open-source tool, not a research project. The brief is `PROJECT.md`; every decision and its reasons are in the decision log (below).

## Who you work with

Raghav, a CS student. He knows distributed systems, Go, Postgres and protocol reasoning well (TLA+ work on HBase and CORFU). He is new to Rust, async Rust (Tokio, `Send`, lifetimes across `.await`), the Postgres wire protocol, and benchmarking. He builds this to learn, so explain Rust, tooling and protocol details more than general concurrency.

Write for him in plain English: short sentences, active voice, a term defined once when it first appears, a small example (the default is two requests redeeming coupon `SAVE10`), and a diagram when more than two parts move. Diagrams are real images (PNG or SVG, rendered and checked by eye), saved next to the doc and linked from it, never ASCII art. *Why:* ASCII diagrams are hard to read (D-100).

## How a phase runs

1. **Decide up front, together.** Before code, bring every real choice for the phase. For each option, say how it works, then its pros and cons, then your lean. Also show the data shapes and interfaces between parts (file formats, structs that cross modules), because those are the costliest to change later. Raghav picks. *Why:* he learns the design by choosing it, and the build then needs no stops.
2. **Build the whole phase on its branch** (`phase-N-name`, from the latest `main`, one writer at a time). Commit often and push. *Why:* small commits are easy to read back, and pushed work is not lost.
3. **Fix bugs test-first.** Write a test that fails because of the bug, then fix the cause, not the symptom.
4. **Attack the diff once before the PR.** Look for ways to break it (hangs, wrong bytes, error paths, cancellation). Keep only findings that a test or a run proves.
5. **One PR per phase,** checked by CI and the Gemini review. The PR says why, lists the D-numbers, and says how each part was verified.
6. **Write a teaching brief** at the end: how the parts work and why, one diagram at a time, what would break with another choice, with links to the D-entries. *Why:* Raghav learns the design from the brief, not by reading every line. The brief and its images go only in the project files (`/mnt/project-files/phaseN/`), never in the repo. *Why:* it is Raghav's learning material, not part of the product (D-101).

A new choice found while building: make it, log it, and point it out in the brief.

## Records

- **Log every decision in the decision log**, `DECISIONS.md` in the project files (`/mnt/project-files/DECISIONS.md`), not in the repo (D-098). Use the template at its top, and write the entry when the work is done. A decision is any choice between real options (crate, format, protocol detail, test method, scope cut). Never rewrite an entry; add one that says "Supersedes D-NNN" and change only the old one's status line. *Why:* it is how Raghav looks back and learns.
- **Every commit ends with** `Co-Authored-By: Raghav <206020275+raghavs6@users.noreply.github.com>` (D-015).
- If a decision changes a fact in `PROJECT.md` or a rule here, update that file in the same PR.

## Settled design (argue in a new D-entry if one is wrong)

- All Rust, one Cargo workspace. Python only for the example app.
- Intercept at the Postgres wire protocol, so the app changes only its database port. No app code changes, no ORM plugins.
- Protocol messages are decoded by hand with length checks (D-039).
- Test databases only, never production, in code, tests, examples or docs. *Why:* the gate breaks data on purpose.
- The gate holds a connection only at the start of a batch (after a Query or a Sync), never inside a pipeline, and always has a release: the second copy reaching the same write, a lock wait seen through `pg_blocking_pids`, or a hard timeout. *Why:* otherwise a test hangs.
- A bug is reported only with proof: the gated result matches neither serial order, or an invariant fails.
- No TLS in the MVP: the proxy answers `N` to SSLRequest.

## Code rules

- New crates need a reason, Raghav's OK in the up-front talk, and a D-entry. *Why:* each crate is code he has to understand.
- No `unwrap()`/`expect()` on network bytes or user input; return an error. *Why:* a panic drops every connection.
- No `unsafe` without his OK and a D-entry.
- Every spawned task has an owner and a way to stop; a held connection obeys shutdown and the hard timeout. *Why:* a hung proxy hangs the user's test suite.
- Ports, timeouts and paths are flags or config.
- Simplest code that works. No traits or generics for one use, no options nobody asked for. Touch only what the task needs.

## Tests

- Real Postgres (14 to 18; CI runs 15 and 18, D-158) and real drivers (psql, pgbench, psycopg, later pgx and Prisma), never mocks. *Why:* a mock hides exactly the protocol bugs we need to catch. ORMs use the extended protocol, so test it.
- Gate timing tests use `tokio::time::pause()` or injected time, not real sleeps.
- Each planted bug in `examples/vulnshop` has a safe twin. Target: every planted bug found, nothing reported on a twin.
- Benchmarks: 5 runs per configuration, report average and range; a difference counts only if the ranges do not overlap. Gated results are reported next to ungated ones at a named start spread (D-073).
- Prove claims about crates, tools and Postgres with a short experiment or a Postgres docs link.

## Where things live

`PROJECT.md` (brief), the decision log (project files, not git), `docs/` (per-phase plans, step notes, benchmarks), `examples/vulnshop/` (the racy test app), `GEMINI.md` (what the PR reviewer checks).
