# Phase 8 plan: easy to use

**Phase goal:** someone who is not Raghav can install InterLeave and run it on their own app with one command and one settings file, and it is faster. Raghav asked for "a usable product", speed, less dead code, and "really easy for other people to use". He asked Claude to choose the design (D-134 to D-140 are marked for his review).

The teaching brief and its diagrams are in the project files (`phase8/`).

## Words used in this file

| Word | Meaning |
|---|---|
| Settings file | `interleave.yaml`: what the user writes once. |
| Record command | A shell command that sends the requests to record (API tests, a script). |
| Start data | The database as it was when the app started. Saved once, restored before every run, put back at the end. |
| Sibling | Another recorded request with the same method and route, with other ids or values. |

## Decisions

| Item | Decision |
|---|---|
| A: speed | D-134: the proxy buffers output and flushes when no input is ready (supersedes D-036) |
| B: settings | D-135: `interleave.yaml` with `database`, `app`, `record`, `invariants` |
| C: one command | D-136: `interleave run` starts the app, records, analyzes, attacks, puts the data back |
| D: processes | D-137: the app and the record command run in their own process group |
| E: first minute | D-138: `interleave init` writes a commented settings file |
| F: pairs | D-139: no hand pair needed when the recording has a sibling |
| G: install | D-140: release binaries for Linux and macOS on a `v*` tag |
| H: verdict | D-141: a race needs good serial answers and a held copy (found on Medusa) |
| I: state | D-142: replay the requests recorded before a candidate (found on Conduit) |
| J: safety | D-143: refuse a database that is remote or big unless `confirm_test_database: true` |
| K: safety | D-144: the saved copy stores its restore SQL; the next run undoes a killed run |
| L: safety | D-145: `${NAME}` in `database`, `.gitignore` in the out folder, test-keys warning, no password in errors |
| M: first minute | D-146: `interleave init` on an existing file checks it; a plain `RESULT:` sentence |

## Data shapes

`interleave.yaml` (version 1):

```yaml
version: 1
database: postgres://postgres@127.0.0.1:5432/vulnshop   # superuser, test database
app:
  command: python -m uvicorn app:app --port 8000          # started with DATABASE_URL = the proxy
  address: 127.0.0.1:8000
  wait_seconds: 60                                       # optional
record: python record_demo.py                            # optional; sends to $INTERLEAVE_URL
invariants: []                                           # optional
proxy: 127.0.0.1:6432                                    # optional
recorder: 127.0.0.1:8080                                 # optional
out: interleave-out                                      # optional
```

Environment the app gets: `DATABASE_URL` and `INTERLEAVE_DATABASE_URL` (the database URL with the proxy's address, plus `sslmode=disable` if none is given), `PGHOST`, `PGPORT`, `PGSSLMODE=disable`. The record command gets `INTERLEAVE_URL`.

Files in `out/`: `trace.jsonl`, `scenario.yaml` (with the invariants copied in), `candidates.json`, `attack-trace.jsonl`, `report.md`, `report.json`, `app-record.log`, `app-attack.log`. The same files work with `interleave analyze` and `interleave attack`.

`report.json` is unchanged (version 2). An automatic pair shows up as `pair_with` and `pair_path`, like a hand pair; the other result is a note.

## Steps

1. Measure the proxy, buffer its output, measure again (D-134).
2. Move the record, attack and proxy sessions from `main.rs` into the library (`session.rs`), so `run` can compose them.
3. `interleave run` and `interleave init` (`run.rs`), vulnshop's `interleave.yaml` (D-135..D-138).
4. Automatic sibling pairs (D-139).
5. README quick start, release workflow (D-140).
6. Real apps as a new user: Medusa (D-141), Conduit (D-142).
7. Safety and the plain flow (D-143..D-146).

## How it was checked

- `run_finds_every_planted_bug_from_the_example_settings`: `interleave run` with vulnshop's own settings file finds all 4 planted bugs (the write skew too, with no hand pair), calls all 4 twins safe, exits 1, puts the data back and stops the app.
- Unit tests: URL handling, settings defaults and typos, `init`, routes and siblings, the output buffer.
- By hand: Ctrl-C during the record command (exit 2, data back, nothing left running); an app that fails to start (exit 2 with the log path); an app that bypasses the proxy (exit 2 with a hint); big values, COPY and pipelines through the buffered proxy.
- Benchmark: 5 runs per configuration (D-134).
- `run_reports_an_app_that_crashes_on_its_second_start_at_once`, `run_replays_the_earlier_requests_a_candidate_depends_on`, `run_refuses_a_database_that_does_not_look_like_a_test_copy`, `recover_puts_back_the_data_a_killed_run_left_changed`: each failed (or could not exist) before its fix.
- Conduit (Prisma, settings written by `init`): 3 candidates, all attacked, all safe, exit 0, about 6 s.
