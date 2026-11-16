# Phase 1, step 7: follow prepared statements (Bind and Execute)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** The proxy reports a statement each time it **runs**, not only when its SQL is sent. For the extended protocol, it follows the chain Parse, then Bind, then Execute, and prints the SQL at each Execute.

```text
before (step 6), pgbench -M prepared -t 50:    7 lines   (one per Parse)
after  (step 7), same run:                   350 lines   (one per Execute: 50 x 7)
```

**Why it matters.** Step 6 showed the problem (D-040). With prepared statements, the app sends the SQL once and then runs it many times. The analyzer must see every run. A race needs two runs of the same SELECT, so a trace that shows it once hides the race.

**Change to the plan.** The old plan had the tracer (`trace.jsonl`) as step 7. That step would now hold two new things: this statement tracking, and the file writer. So I split it. This is step 7, and the tracer becomes step 8. The later steps move down by one, so phase 1 has 11 steps.

## How the chain works

```text
Parse   'P'  statement "P_1" = "SELECT abalance FROM pgbench_accounts WHERE aid = $1"
Bind    'B'  portal "" = statement "P_1" + values (aid = 42)
Execute 'E'  portal ""                        <- the statement runs here
Sync    'S'  end of this batch
```

## New words

| Word | Meaning |
|---|---|
| Portal | A statement plus its values, ready to run. Bind makes it, Execute runs it. The name `""` is the "unnamed" portal. |
| Unnamed statement / portal | The name `""`. Each new Parse (or Bind) with `""` replaces the old one. Most drivers use it for one-off queries. |
| `HashMap` | Rust's standard key-to-value table, like a Go `map`. |

## Decisions in step 7

**A. Each connection keeps two tables: statement name to SQL, and portal name to SQL.**
- Parse adds `statement name -> SQL`. Bind looks up its statement and adds `portal name -> SQL`. Execute looks up its portal and reports the SQL.
- The tables belong to the app-to-Postgres frame loop of that connection. No other task sees them, so no lock is needed.
- A new Parse or Bind with the same name replaces the old entry. This matches Postgres for the unnamed `""` names. (Postgres rejects a duplicate *named* statement, and then the app gets an error; replacing is still fine for us.)

**B. Record at Execute, not when Postgres answers.** The analyzer needs order ("A read, then B read, then A wrote"). The order in which the app sends Execute is that order on one connection. Answers (CommandComplete) matter for the gate in phase 5, not now.

**C. Decode only the two names in Bind, and skip its values.** Bind also carries the parameter values. The tracer does not need them yet, and decoding values (with text and binary formats) is a lot of code. The two names are C strings at the start, length-checked like everything else (D-039). The rest of the body is not checked; Postgres checks it.
- Rejected for now: decode the values too. Useful later to know *which row* (for example `aid = 42`) two requests touch. The analyzer can ask for it in phase 7.

**D. Ignore Close (`C`) messages for now.** Close removes a statement or portal. If we ignore it, an old entry stays in the table until it is replaced. That costs a little memory and never gives a wrong SQL: Postgres refuses to run a closed portal, and a new Bind with the same name replaces the entry.
- Rejected: handle Close now. Correct but more code for no visible change. Revisit if memory grows in long runs.

**E. A simple Query also clears the unnamed statement and portal.** Postgres does this. The docs say: "a simple Query message also destroys the unnamed statement" and "a simple Query message also destroys the unnamed portal" (https://www.postgresql.org/docs/16/protocol-flow.html, section 55.2.3). If we kept them, a later Execute of `""` without a new Bind would report old SQL. Postgres would reject that Execute anyway, so this only keeps us exact.
- The same section says "Named prepared statements must be explicitly closed before they can be redefined by another Parse message". So an app that reuses a name sends Close, then Parse, and our "replace on Parse" rule (A) gives the right SQL even though we ignore Close (D).
- It also says an unnamed portal "is destroyed at the end of the transaction". We do not track transactions yet, and Postgres rejects an Execute of a destroyed portal, so a stale entry can never be reported.

**F. A missing name (Execute of a portal we never saw) prints a note, not an error.** The proxy sees every message from the start of the connection, so a correct app never causes this. It means a bug in our tracking, or a bad app message that Postgres will reject. A note makes it visible without closing the connection (D-042).

**G. Output stays on stderr in this step.** `conn 5: Execute "P_1": SELECT abalance ...`. Parse lines stop printing (they are not runs). Query lines stay. Step 8 sends these same events to `trace.jsonl`.

## Step 7 check
1. Unit tests for Bind and Execute decoding, with the same "cut at every byte" test as step 6.
2. Unit tests for the tables: Parse+Bind+Execute reports the SQL; unnamed names are replaced; a Query clears the unnamed ones; Execute of an unknown portal gives a note.
3. By hand: `pgbench -M prepared -c 1 -t 50` prints 350 Execute lines; `-M extended -t 2` prints 14 Execute lines; `-M simple` prints Query lines only.
4. All earlier tests pass. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-044 (split the old step 7: tracking now, tracer next), D-045 (per-connection statement and portal tables, report at Execute), D-046 (decode only Bind's names; ignore Close; Query clears unnamed).

## Step 7 result (2026-11-01)
- **New module `src/track.rs`** (the tables) and Bind and Execute decoding in `src/decode.rs`.
- **Unit tests (30 in the library, 9 new):** Bind reads only the two names (a cut inside the names is an error, a cut after them is fine); Execute, and every cut of it, is checked; Parse+Bind+Execute reports each of 3 runs; unnamed entries are replaced; a Query clears the unnamed ones and keeps named ones; unknown names give notes and never an older SQL; `forget` clears names of its kind.
- **By hand, through the proxy:**

  | pgbench mode | transactions | Execute lines | Query lines | notes |
  |---|---|---|---|---|
  | `-M prepared` | 50 | 350 | 2 (setup) | 0 |
  | `-M extended` | 2 | 14 | 2 (setup) | 0 |
  | `-M simple` | 2 | 0 | 16 | 0 |

  `-M prepared` was 7 lines in step 6. Now every run shows, for example `conn 2: Execute "P_1": UPDATE pgbench_accounts SET abalance = abalance + $1 WHERE aid = $2;`.
- All earlier tests pass (41 in total). fmt and clippy clean.
- One addition to the design: an unreadable or too-big **Query** also clears the unnamed statement and portal, because Postgres destroys them on any Query (D-046).
