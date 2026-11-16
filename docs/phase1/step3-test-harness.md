# Phase 1, step 3: test harness with real Postgres

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** `cargo test` starts the proxy inside the test, points it at a real Postgres, and runs step 2's checks automatically: `psql -c 'SELECT 1'` and `pgbench -c 8` through the proxy.

**Why it matters.** In step 2, I ran the checks by hand. From step 4 on, every change touches the bytes, and a hand check is easy to forget. With this step, every later step gets the same check for free.

## Decisions in step 3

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

## Step 3 check
1. With `INTERLEAVE_TEST_PG` set, `cargo test` runs the two end-to-end tests and they pass.
2. Without it, the test fails with a message that says how to set it.
3. I break the relay on purpose (drop the server-to-client copy) and confirm that the test fails. Then I undo it. This proves the test can catch a broken proxy.
4. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-026 (test Postgres from an env var, not testcontainers), D-027 (bind/serve split and port 0), D-028 (real psql and pgbench as child processes, fixed transaction count).

## Step 3 result (2026-10-22)
- With `INTERLEAVE_TEST_PG=127.0.0.1:55432 PGUSER=postgres`, `cargo test` runs `psql_select_1` and `pgbench_8_clients` (400/400 transactions, 0 failed) in about 0.5 s.
- Without the var, the tests fail with the setup message.
- Broken on purpose (only app to Postgres copied): the first version **hung**, because psql waited forever for a reply. So the tests now run the clients with a 20 s time limit (D-028). Broken again: both tests fail in 20 s, no leftover processes. Then the relay was restored.
- Two changes from the design above: the env var is `host:port` plus the standard `PGUSER`/`PGPASSWORD` vars, not a URL (D-026); and the clients run as async child processes, so the multi-thread test runtime (decision E) is no longer needed (D-028).
- Not verified here: `docker-compose.test.yml`, because this machine has no Docker.
