# Phase 6 plan: the verdict

**Phase goal (from `PROJECT.md`, D-121):** `interleave attack` decides by itself. For each candidate it resets the data, runs two copies of the request one after the other (twice), resets, runs them together through the gate, and compares. It reports `race` only with proof, writes `report.md` and `report.json`, and exits 1 on a race bug.

The proposal (every option weighed) and the teaching brief are in the project files (`phase6/`).

## Words used in this file

| Word | Meaning |
|---|---|
| Serial run | Copy A runs to its answer, then copy B starts. |
| Gated run | A and B together; the gate holds A before its write (phase 5). |
| Snapshot | The start data, copied once into the schema `interleave_snapshot`. |
| State | Every table's rows after a run. |
| Noise | Columns whose values differ between the two serial runs (timestamps). |

## Decisions

| Item | Decision |
|---|---|
| A: reset | D-120: InterLeave snapshots every user table and sequence, and restores in place in one transaction with `session_replication_role = replica` |
| B: runs | D-121: two serial runs and one gated run per candidate; one order is enough for two copies of one request |
| C: proof | D-122: an invariant breaks, or the gated rows differ (sequence columns and noise ignored) |
| D: verdict | D-123: `race`, `safe`, `inconclusive`; exit 1 on a race, 2 on a tool error |
| F: fix hint | D-124: one fixed sentence per case, from the analyzer's labels |
| E, G: program | D-125: `attack` gains `--db` (replaces `--monitor`), `--reset-timeout`, `--report-md`, `--report-json` |
| H: write skew | D-126: same-request pairs only for now (D-118 stays open for a later phase) |
| Found by the attack on the diff | D-127: timestamp and time columns are unstable (ignored); a signal exits 2; a used-up start state gets a note |

## The steps

```text
1. snapshot.rs: take, restore, state, invariants -> verify: 6 tests on real Postgres (FK, identity,
                                                      generated column, trigger, inheritance,
                                                      partitions, lock timeout, no superuser)  DONE
2. verdict.rs: compare and judge                -> verify: 9 unit tests on hand-made states      DONE
3. Wire into attack; reports; exit codes        -> verify: CLI tests                             DONE
4. End to end on vulnshop                       -> verify: 3 spreads; /redeem, /buy, /transfer race;
                                                      safe twins and /oncall/leave safe; exit 1;
                                                      data back at the start afterwards          DONE
5. Attack the diff                              -> verify: a test or a run for each finding    DONE
6. PR, teaching brief
```

## Measured time per candidate (vulnshop, debug build, 5 runs of 7 candidates)

| Start spread | Per candidate, average (range) | All 7, average (range) |
|---|---|---|
| 0 ms | 82 ms (57 to 119) | 572 ms (523 to 671) |
| 50 ms | 143 ms (103 to 190) | 999 ms (778 to 1115) |
| 100 ms | 193 ms (151 to 270) | 1353 ms (1166 to 1441) |

Each candidate costs 3 resets, 4 serial requests, 1 gated pair and 3 reads of every table. The spread adds its own wait to the gated run.
