# Phase 4 plan: the simple analyzer

**Phase goal (from `PROJECT.md`, D-102):** `interleave analyze` reads `trace.jsonl` and `scenario.yaml` from record mode and writes `candidates.json`: each recorded request that reads a table and later writes the same table, with the statement after which the gate (phase 5) should hold it. Files in, file out; no database.

The full proposal, with every option we weighed, and the teaching brief are in the project files (`phase4/`).

## Words used in this file

| Word | Meaning |
|---|---|
| Candidate | A request that reads table T and later writes T. A suspect, not a proven bug. |
| Hold point | The statement after which the gate holds copy A: the last read of T before the first write of T. |
| Fingerprint | A hash of a statement's shape from `pg_query`: the same for `code = 'SAVE10'` and `code = $1`. |
| SQL shape | The method plus the fingerprints of a request's statements. Same shape, same code path. |

## Decisions

| Item | Decision |
|---|---|
| A: how to read SQL | D-103: `pg_query`, the real Postgres parser |
| B: what groups statements | D-104: the request, across transactions and connections |
| C: the match rule | D-105: read T, then a later write of T |
| D: FOR UPDATE, SERIALIZABLE | D-106: kept, with a `protection` label |
| E: the same request many times | D-107: merged by SQL shape |
| F: output | D-108: `candidates.json` plus a summary on screen |
| G: where the code lives | D-109: `src/analyze.rs` in the existing crate |
| H: hold point | D-110: after the last read of T before the first write of T |

## The steps

```text
1. pg_query in; parse one statement      -> verify: unit tests on vulnshop SQL, CTEs, schemas, quotes,
                                                     locks, every isolation spelling, bad SQL      DONE
2. group, match, hold point, merge       -> verify: unit tests on hand-written traces                DONE
3. `interleave analyze`, candidates.json -> verify: CLI tests; a bad trace line names its line number  DONE
4. End to end on vulnshop                -> verify: record vulnshop, analyze, compare with the
                                                     expected table (4 bugs found, transfer_safe not)  DONE
5. Attack the diff, PR, teaching brief
```
