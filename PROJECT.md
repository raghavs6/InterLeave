# interLeave

**One sentence:** interLeave is a proxy between a web backend and Postgres that finds race bugs and makes each one happen on every run, with no change to the app's code.

Every decision below has its reasons in `DECISIONS.md`. Rules for agents are in `AGENTS.md`.

## Words used in this file

| Word | Meaning |
|---|---|
| Request | One HTTP call to the backend, for example `POST /coupons/SAVE10/redeem`. |
| Transaction | A group of SQL statements that Postgres runs as one unit. |
| Race bug | A bug that occurs only when two requests run at the same time and their steps mix in a bad order. |
| Interleaving | The order in which the steps of two requests mix. |
| Proxy | A program between the backend and Postgres. It passes all messages through, and it can hold one. |
| Gate | The part of interLeave that holds a message to force one interleaving. |
| Invariant | A rule that must always be true for the data, for example "a coupon is used one time only". |
| Scenario | A YAML file that lists the requests to send and the invariants to check. |

## Problem

Many backends check a rule in app code and then write. Two requests at the same time can both pass the check. Then the rule breaks.

Example: a coupon that a customer can use one time only. The redeem request reads `SELECT used FROM coupons WHERE code = 'SAVE10'`. If `used` is false, it inserts a redemption and sets `used = true`. If two requests both read before either writes, the coupon is used two times. Postgres permits this order under its default isolation level (READ COMMITTED).

The same pattern causes oversold stock, negative balances, and duplicate sign-up bonuses. The fix is usually small (`SELECT ... FOR UPDATE`, an atomic `UPDATE ... WHERE used = false`, or a unique constraint). The hard part is to find the bug.

Usual methods fail:
- Unit tests send one request at a time. The bad order never occurs.
- Load tests hit the bad order only sometimes (for example 1 run in 50). Teams ignore flaky tests.
- Lint rules and code review give a warning, not proof.
- Research tools (ACIDRain, IsoDiff) found real bugs, but they are prototypes, not products a team can install.

**interLeave's edge:** it does not wait for the bad timing. It makes the bad timing, every run, and it proves the bug with a broken invariant and a timeline.

## Users

| User | Why they need it | What they get |
|---|---|---|
| Backend developers at startups (Django, Rails, Node with Prisma or TypeORM, FastAPI, Go) | Their apps handle money, stock, credits, or quotas. One race bug can cost real money. | A test that fails every time, and the fix that makes it pass. |
| Teams that review pull requests | A warning is easy to ignore. A failing test is proof. | A CI step that stops a race bug before it ships. |
| Maintainers of open-source shop and billing apps (Medusa, Saleor, Lago, Solidus) | They get bug reports they cannot reproduce. | A reproduction script and a SQL trace for each bug. |

First users come from these open-source apps. The plan: run interLeave on local copies, find real bugs, and report each one to the maintainers with its reproduction.

## Scope

**In scope for v1**
- Postgres only, through the wire protocol (simple and extended query protocol).
- Bugs between **two** requests that read and then write the same data.
- A test database only. interLeave resets it from a template before each run.
- `interleave init`, `interleave record`, `capture`, `analyze`, `attack`; Markdown and JSON reports; exit code 1 on a bug for CI.
- One Docker image that runs as a service in the app's `docker-compose.yml`.
- Login once: one named login request runs once, and its token or cookie is reused.
- Endpoints ranked by risk, so the likely bugs run first.
- Hand-written YAML scenarios as the fallback and for CI.

**Out of scope for v1**
- Production databases. Never.
- TLS between app and proxy (the MVP answers `N` to SSLRequest; it runs on localhost or in CI).
- Scenario generation from OpenAPI files (deferred).
- MySQL and other databases. Bugs in caches, queues, or across three or more requests.
- A control API for test frameworks, an HTML dashboard, SQLite trace storage (later, if users ask).
- Changes to the app's code or ORM plugins.

## Architecture

```text
scenario driver ──HTTP──> your app ──SQL, port 6432──> interLeave proxy ──port 5432──> Postgres
  (or record mode:                                     ├─ protocol decoder         (test copy only)
   HTTP proxy in front                                 ├─ gate (hold / release)
   of the app)                                         └─ tracer ──> trace.jsonl
                                                                         │
                                       analyzer <────────────────────────┘
                                          │ candidates.json (risky reads)
                                          v
                                  gate rules ──> oracle (template reset, A;B, B;A, gated run)
                                                    │
                                                    v
                                         report.md, report.json, exit code
```

One test run has five steps:
1. **Capture.** Send each request one at a time. The tracer writes each SQL statement to `trace.jsonl`, tagged with the request.
2. **Analyze.** Parse each statement with the real Postgres parser. Find a read and a later write on the same table and key with no lock. Write `candidates.json`.
3. **Attack.** Send two requests at once. When request A finishes the risky read, the gate holds A until request B also reads.
4. **Release.** Release A. If B waits on a lock that A holds (seen through `pg_blocking_pids`), release A at once and record "safe".
5. **Check and report.** Reset the database, run A then B, and B then A. If the gated result matches neither, or an invariant fails, it is a bug. Write the timeline, the SQL, and a fix.

Stack: Rust (Tokio, hand-written protocol decoding, `pg_query`, `tokio-postgres`, `hyper`, `clap`, `serde`), one Cargo workspace. Python FastAPI only for the example app. Packaging: cargo-dist binaries, a Docker image, a GitHub Action.

## Build plan

Build the thinnest path from end to end first. Then make each part smarter.

0. **Learn async Rust** for a few days, for example a plain TCP echo proxy in Tokio.
1. **Passthrough proxy.** `psql` and `pgbench -c 8` work through it. Every statement goes to `trace.jsonl`.
2. **Example app (vulnshop).** FastAPI shop with four planted bugs and a safe twin for each: `/redeem` (check-then-insert; twin: unique constraint), `/buy` (oversell; twin: `FOR UPDATE`), `/transfer` (lost update; twin: atomic `UPDATE ... WHERE`), `/oncall/leave` (write skew; twin: SERIALIZABLE). See D-064.
3. **Capture and record.** `interleave record`: an HTTP proxy that lets one request through at a time while the app's own tests run. Group statements by request. Write the scenario file.
4. **Simple analyzer.** "Any SELECT followed by a write on the same table."
5. **Gate.** Hold after fingerprint F. Release on the second read, a lock wait, or a timeout.
6. **Oracle and report.** Template reset, two serial runs, one gated run, compare, report.
7. **Real analyzer.** Read and write sets by table, column and key from `pg_query` parse trees.
8. **Setup helpers.** `interleave init`, Docker compose service, login reuse, risk ranking.
9. **Benchmarks and corpus.** Proxy overhead with pgbench. Detection rate versus 200 ungated runs.
10. **Real apps.** Run on local Medusa, Saleor or Lago. Report confirmed bugs to maintainers.

**Main schedule risk:** relaying the extended query protocol correctly in the first weeks.

## Success targets

- 100% of planted bugs found. 0 bugs reported on the safe twins.
- The racy example fails on 1 of 1 gated runs, versus some of 200 ungated runs.
- The safe example finishes without a hang (the gate sees the lock wait).
- Proxy overhead: report p50 and p99 added latency at a stated queries/sec (no target number yet).
- At least one confirmed bug in a real open-source app.

**Pivot signal:** if after week two the extended query protocol takes all the time, Lockstep (Postgres migration rehearsal) reuses most of the Postgres tooling and is the backup plan.

## Research this builds on

interLeave turns the ideas of one research paper into a product a team can install.

- Todd Warszawski and Peter Bailis. **"ACIDRain: Concurrency-Related Attacks on Database-Backed Web Applications."** In *Proceedings of the 2017 ACM International Conference on Management of Data (SIGMOD '17)*. ACM, 2017. https://doi.org/10.1145/3035918.3064037

What the paper did: it showed that many web apps break their own rules when two requests run at the same time, because they check in app code and then write. It looked at SQL logs to find these risky spots, and found real bugs in popular open-source shop apps.

What interLeave adds: the paper finds risky spots, but it does not force the bad order on every run, and it is a research prototype. interLeave holds one transaction at the wire protocol (the gate), proves each bug with a broken invariant, and runs in CI.

## Open questions

1. Proxy overhead target: what p99 added latency is acceptable? Measure first, then set a number.
2. Connection pools: during attack, is matching by statement fingerprint and order enough to know which request a connection serves? Test on the example app.
3. Which real app first: Medusa, Saleor, or Lago?
