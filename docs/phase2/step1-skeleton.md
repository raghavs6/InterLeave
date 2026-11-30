# Phase 2, step 1: the vulnshop skeleton, through the proxy

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md) (D-064 to D-068).

**What it does.** It adds a FastAPI app with one endpoint, `GET /health`. The endpoint runs `SELECT 1` on a pooled Postgres connection. The app connects to the InterLeave proxy, not to Postgres. A new `cargo test` starts the proxy and the app, calls `/health`, and checks the trace.

**Why it matters.** Every later step adds an endpoint to this app. This step proves the whole path first: HTTP in, SQL out through the proxy, a trace line for each statement. If the path is broken, we see it before any bug code exists. (Same idea as phase 1, D-020: build the test path before the clever part.)

**Change from the proposal:** the proposal put the schema in step 1. `/health` needs no table, so the schema moves to step 2, with the template that it fills. One new thing per step.

## New words

| Word | Meaning |
|---|---|
| FastAPI | A Python web framework. You write a function per URL, and FastAPI calls it for each request. |
| uvicorn | The server program that runs a FastAPI app and listens on a port. |
| Connection pool | A set of open database connections that requests borrow and give back. Opening a new connection for each request is slow. |
| `DATABASE_URL` | An environment variable that holds the database address, for example `postgresql://127.0.0.1:6432`. Most web frameworks read it. |

## Design decisions

- **Plain SQL with psycopg 3, no ORM (D-065).** The SQL in the trace is the SQL in `app.py`, word for word.
- **Plain `def` endpoints and a pool of 4 connections (D-066).** FastAPI runs a plain `def` in a thread pool. So two requests run at the same time, each on its own connection. With 1 connection, the 2nd request waits at the pool, and no race can happen. The pool opens all 4 connections at startup, so a wrong `DATABASE_URL` fails at once, not at the first request.
- **The app lives in `examples/vulnshop/` and reads `DATABASE_URL` (D-067).**
- **The test runs uvicorn as a child process and speaks HTTP by hand (D-068).** No new crate.

## How the test works

```text
cargo test (tests/vulnshop.rs)
  1. start the proxy in-process on a free port ──────────────────────> Postgres (INTERLEAVE_TEST_PG)
  2. pick a free port; start `python -m uvicorn app:app`
     with DATABASE_URL=postgresql://<proxy address>
  3. GET /health every 100 ms until it answers 200 (limit: 20 s)
  4. forget the trace lines so far; GET /health one more time
  5. check: status 200, body {"ok":true}
            trace = BEGIN, SELECT 1, COMMIT, all on one connection
            no connection errors
```

Why `BEGIN` and `COMMIT`? psycopg's default mode starts a transaction before the first statement. The pool commits when the `with pool.connection()` block ends (seen in phase 1, step 9).

## Result

**By hand.** Proxy on 6432, app on 8000. Two `curl localhost:8000/health` calls gave `{"ok":true}`. `trace.jsonl` had 6 lines: `BEGIN`, `SELECT 1`, `COMMIT` on connection 2, then the same on connection 1. So the pool gave the two requests different connections. That is a first data point for open question 2 (connection pools). `pg_stat_activity` showed 4 client connections while the app ran, and 0 after Ctrl-C. The proxy logged no errors.

**The test.** `health_goes_through_the_proxy_and_is_traced` passes, 5 runs in a row, 0.6 s each.

**Broken on purpose:**
- The app's `DATABASE_URL` pointed at Postgres directly (not the proxy): the test failed with `left: [] right: ["BEGIN", "SELECT 1", "COMMIT"]`.
- `INTERLEAVE_PYTHON=python3` (a Python without the packages): the test failed with "vulnshop did not start ... pip install -r examples/vulnshop/requirements.txt" and the Python traceback.
