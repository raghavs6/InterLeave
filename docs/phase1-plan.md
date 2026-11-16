# Phase 1 plan: passthrough proxy and trace

**Phase goal (from `PROJECT.md`):** `psql` and `pgbench -c 8` work through the proxy. Every SQL statement goes to `trace.jsonl`.

We build it in small steps. Each step adds one new thing. After each step, I stop, explain it, and wait for your go.

Each step has its own file in [`docs/phase1/`](phase1/). The file holds the step's design (written before the code, for sign-off) and, after the build, its result. This file is only the index (D-029).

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
 7. Follow prepared statements     -> verify: `pgbench -M prepared -t 50` reports 350 runs, not 7
 8. Tracer writes trace.jsonl       -> verify: one JSON line per statement, for psql and pgbench
 9. Extended protocol tests         -> verify: `pgbench -M extended` and `-M prepared`, tokio-postgres
10. Failure paths                  -> verify: client drops, Postgres drops, silent clients; no hung tasks, no false errors
11. Clean shutdown                 -> verify: Ctrl-C and SIGTERM stop the proxy and flush the whole trace
12. Phase PR                        -> verify: fmt, clippy, tests clean; PR explains D-numbers

(Steps 7 and 8 were one step until step 6 showed that prepared statements need their own step. See D-044. Steps 10 and 11 were one step; see D-056.)
```

Why this order:
- Steps 1 to 3 give a working path end to end before any parsing. If the relay is wrong, we see it early.
- Step 3 comes before parsing so that every later step has an automatic check.
- Steps 4 and 5 change how bytes move. Step 6 only reads a copy of them. So a decode bug cannot break the relay.

## Step files

- Step 1: [workspace + CLI skeleton](phase1/step1-skeleton.md)
- Step 2: [raw byte relay (Tokio)](phase1/step2-raw-relay.md)
- Step 3: [test harness with real Postgres](phase1/step3-test-harness.md)
- Step 4: [startup phase (answer `N` to SSLRequest)](phase1/step4-startup.md)
- Step 5: [message framing](phase1/step5-framing.md)
- Step 6: [decode statements (Query and Parse)](phase1/step6-decode.md)
- Step 7: [follow prepared statements (Bind and Execute)](phase1/step7-prepared.md)
- Step 8: [the tracer writes trace.jsonl](phase1/step8-tracer.md)
- Step 9: [tests with real drivers (tokio-postgres and psycopg)](phase1/step9-drivers.md)
- Step 10: [failure paths](phase1/step10-failure-paths.md)
- Step 11: [clean shutdown (Ctrl-C and SIGTERM)](phase1/step11-shutdown.md)
- Step 12: the phase PR. Its description lists every step, its decisions and how it was verified.
