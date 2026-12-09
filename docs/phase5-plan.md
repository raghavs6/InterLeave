# Phase 5 plan: the gate

**Phase goal (from `PROJECT.md`, D-111):** `interleave attack` sends two copies of each candidate's recorded request at once. The gate, inside the SQL proxy, holds the first copy just before its write and lets it go when the second copy reaches the same write, so both reads happen before either write, on every run. Every hold has a release: the second copy, a lock wait (`pg_blocking_pids`), or a hard timeout.

The proposal (every option weighed), and the teaching brief, are in the project files (`phase5/`). The proposal was written overnight and built on its leans; Raghav reviews it on the draft PR.

## Words used in this file

| Word | Meaning |
|---|---|
| Copy A, copy B | Two copies of one recorded request, sent at the same time. |
| Hold point | The write's SQL and which run of it (`occurrence`). The gate holds before that batch. |
| Batch | What an app sends before it waits: one simple Query, or Parse/Bind/Execute up to a Sync. |
| Lock watcher | A side connection that asks Postgres who waits on the held copy's locks. |

## Decisions

| Item | Decision |
|---|---|
| A: where to hold | D-111: before the write's batch, on any connection (supersedes D-110's hold point) |
| B: recognize the hold point | D-112: exact SQL text + occurrence per connection; first arrival waits, second releases |
| C: lock wait | D-113: `tokio-postgres` side connection, `pg_blocking_pids`, every 10 ms |
| D: hard timeout | D-114: `--hold-timeout`, 3 s |
| backend pid | D-115: from BackendKeyData, seen during login |
| G: batches | D-116: hold only at a batch start; a pipelined write is reported, not held |
| E, F: program | D-117: `interleave attack` = proxy + gate + HTTP sender; reports only, no verdict |

## The steps

```text
1. Backend pid, batch starts               -> verify: decode tests; frame tests hold at a batch start,
                                                       never inside one                           DONE
2. gate.rs, three releases                 -> verify: paused-time tests for each release           DONE
3. Wire into the proxy; lock watcher       -> verify: all earlier tests unchanged                   DONE
4. `interleave attack`                     -> verify: CLI tests; by hand on vulnshop                DONE
5. End to end on vulnshop                  -> verify: 3 runs (spreads 0, 50, 100 ms): racy bugs
                                                       break, safe twins hold; gate off: test fails DONE
6. Attack the diff, draft PR, teaching brief
```
