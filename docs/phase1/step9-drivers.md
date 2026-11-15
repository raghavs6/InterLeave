# Phase 1, step 9: tests with real drivers (tokio-postgres and psycopg)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** It adds end-to-end tests that run two real database drivers through the proxy: **tokio-postgres** (Rust) and **psycopg 3** (Python, the driver that FastAPI and Django apps use). Each test runs a fixed script of queries and checks the trace: every statement, in order, with the right kind.

**Why it matters.** psql and pgbench are Postgres's own tools. Real apps talk through drivers and ORMs, and those use the extended protocol in ways psql never does: automatic prepared statements, binary values, and **pipelines**. AGENTS.md says to test real drivers and the extended protocol from day one. The gate (phase 5) must never stop inside a pipeline, so we need tests that send one now.

## New words

| Word | Meaning |
|---|---|
| Driver | The library an app uses to talk to Postgres, for example psycopg for Python. ORMs sit on top of drivers. |
| Pipeline | The driver sends several statements before it waits for any answer. Faster, because it saves round trips. |
| Sync (`S`) | The message that ends one batch of extended-protocol messages. Postgres answers ReadyForQuery (`Z`) after it. |
| Describe (`D`) | "Tell me the result columns of this statement or portal." Drivers send it to learn the column types. |
| Binary format | Values sent as raw bytes (for example a 4-byte integer) instead of text like `"41"`. tokio-postgres uses it. |
| Dev-dependency | A crate used only by tests. It is not in the `interleave` program that users install. |

## What I checked before writing this (probes, not tests yet)

I ran both drivers through the current proxy by hand, with a throwaway script each, and read the trace.

**psycopg 3.3.9** (libpq 18): a script with a plain query, a query with a value, the same query 6 times, a pipeline of 3, and `executemany` of 3. The trace had **16 runs, all correct, and no notes**. Two things I learned:
- psycopg starts a transaction for you: the trace begins with `query: BEGIN` and ends with `query: COMMIT`. Apps that use psycopg's default mode look like this.
- psycopg prepares a statement automatically after the **5th** run of the same SQL. Runs 1 to 5 use the unnamed statement `""`; run 6 uses `_pg3_0`. Our step 7 tracker followed both.

**The pipeline, seen with `strace` on psycopg** (each line is one network write or read; letters are message types):

```text
psycopg ──> proxy:  P B D E                  (statement 1: Parse, Bind, Describe, Execute)
psycopg ──> proxy:  P B D E                  (statement 2, sent before any answer)
psycopg ──> proxy:  P B D E                  (statement 3, still no answer)
psycopg ──> proxy:  S                        (Sync: end of the batch)
psycopg ──> proxy:  H                        (Flush: "send me what you have")
psycopg <── proxy:  1 2 T D C  1 2 T D C  1 2 T D C  Z      (all answers, in one read)
```

`1` ParseComplete, `2` BindComplete, `T` RowDescription, `D` DataRow, `C` CommandComplete, `Z` ReadyForQuery. So a real pipeline goes through the proxy today, and the trace had the 3 runs in order.

**tokio-postgres 0.7.18**: a query with a value, a prepared statement run 3 times, 3 queries started at the same time with `tokio::join!`, and a simple query with two statements. Everything worked. Three things I learned:
- tokio-postgres **names every statement** (`s0`, `s1`, ...). It never uses the unnamed one.
- The 3 queries started together arrived as `SELECT 1`, `SELECT 3`, `SELECT 2`. The driver sends them in whatever order its futures get ready. That is the driver's real send order, so the trace is right, but **a test must not expect a fixed order** for them.
- `batch_execute("SELECT 'simple'; SELECT 'two'")` is **one** Query message with two statements in it. The trace has one line with both. Splitting it is the analyzer's job (phase 4, with `pg_query`).

**A bug the probe found:** when tokio-postgres closed its connection, the proxy printed `conn 1 ...: Broken pipe (os error 32)`. Nothing was lost (all 8 runs were in the trace), but a clean close must not look like an error. "Broken pipe" means the proxy wrote to a socket whose other end had already closed. This belongs to step 10 (close and failure paths), so I will find the exact cause and fix it there, with a test.

## Decisions in step 9

**A. Add `tokio-postgres` as a dev-dependency (a new crate; it needs your sign-off).**
- It is already in the stack (D-006) for the gate's side connection in phase 5. As a dev-dependency now, it is only in tests.
- Why this driver: it is the main Rust driver, it speaks the extended protocol only (named statements, binary values), and it pipelines on its own. That is a different style from psycopg.
- Rejected: write raw protocol messages by hand in the test. Full control, but it tests our idea of the protocol, not a real driver's.

**B. Test psycopg from `cargo test` by running a small Python script as a child process.** The script is `crates/interleave/tests/drivers/psycopg_script.py`, with `requirements.txt` pinning `psycopg[binary]==3.3.9`. The Python program comes from the env var `INTERLEAVE_PYTHON` (default `python3`).
- This matches how we already run psql and pgbench (D-028): a real program, a time limit, and the proxy started in the test.
- If Python or psycopg is missing, the test **fails** with a message that says how to install it. It does not skip (same reason as D-026).
- Cost: anyone who runs `cargo test` needs Python and psycopg. On a laptop: `pip install -r crates/interleave/tests/drivers/requirements.txt`.
- AGENTS.md allows Python "only for the example app and a pytest helper later". A 20-line test script is in that spirit, but it is an exception, so I list it here.
- Rejected: a pytest suite now. More setup, and the Rust test already starts the proxy and reads the trace.
- Rejected: wait for psycopg until the example app (phase 2). Then the extended protocol would go untested by a Python driver until then.

**C. Each test checks the trace exactly: the list of (kind, SQL) runs, in order.**
- Statement names are **not** compared. They are each driver's internal choice (`_pg3_0`, `s1`), and they change between driver versions. The test checks "unnamed or named", not the exact name.
- Where the driver starts statements at the same time (tokio-postgres `join!`), the test compares that group as a set, not a list. The order inside it is the driver's choice and can change from run to run.
- Rejected: only count runs. A count cannot catch a wrong SQL or a wrong kind.

**D. The psycopg script includes a pipeline, and the test checks its 3 runs.** This is the first automatic test where several statements are in flight before any answer. It protects the rule that the gate stops only between messages.

**E. Not in this step:** pgx (Go) and Prisma (Node). AGENTS.md lists them as "later". They need their own toolchains in CI. psycopg and tokio-postgres already cover the two main styles: libpq-based with automatic prepare, and native with named statements and binary values.

## Step 9 check
1. `tokio_postgres_runs_are_traced`: the runs equal the expected list (with the `join!` group as a set). Every Execute is named. The two-statement batch is one Query run.
2. `psycopg_runs_are_traced`: 16 runs in order: `BEGIN`, the plain query, 1 + 6 runs with values (5 unnamed, then named), 3 pipeline runs, 3 `executemany` runs, `COMMIT`.
3. With Python missing (`INTERLEAVE_PYTHON=/nonexistent`), the psycopg test fails with the install message.
4. Break on purpose: make the tracker forget every Bind (so Execute finds no portal). Both driver tests must fail. Then undo.
5. All earlier tests pass. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-052 (tokio-postgres as a dev-dependency), D-053 (psycopg through a Python script run by `cargo test`, never skipped), D-054 (check (kind, SQL) in order; names not compared; concurrent groups as sets), D-055 (pgx and Prisma later).

## Step 9 result (2026-11-15)
- **New tests** in `crates/interleave/tests/passthrough.rs`: `tokio_postgres_runs_are_traced` and `psycopg_runs_are_traced`, plus `tests/drivers/psycopg_script.py` and `tests/drivers/requirements.txt`. `tokio-postgres` is a dev-dependency (D-052).
- **tokio-postgres:** 8 runs. The first 4 in order (`SELECT $1::int + 1`, then 3 × `SELECT $1::text`), the 3 joined queries as a set, then one Query run with both batch statements. All 7 Execute runs use named statements.
- **psycopg:** exactly the 16 expected runs in order: `BEGIN`, `SELECT 1`, `SELECT $1::int + 1`, 6 × `SELECT $1::text` (5 unnamed, then named), 3 pipeline runs, 3 `executemany` runs, `COMMIT`.
- **Missing Python** (`INTERLEAVE_PYTHON=/nonexistent`): the test fails with the install message. **Python without psycopg:** it fails with `ModuleNotFoundError` and the same hint.
- **Break on purpose** (the tracker never remembers a portal): both driver tests and `trace_has_every_prepared_run` fail; the 7 others pass. Then undone.
- **Stable:** 5 full `cargo test` runs in a row: 32 unit tests, 10 end-to-end tests, 5 startup tests, all passing. fmt and clippy clean.
- **Where the helpers live:** I added the driver tests to `passthrough.rs` instead of a new test file, so they reuse its helpers (`start_proxy`, `Events`) without a shared module. A shared `tests/common` module would need `#[allow(dead_code)]` in every file that uses only part of it.
- Still open for step 10: the `Broken pipe` message when tokio-postgres closes its connection.
