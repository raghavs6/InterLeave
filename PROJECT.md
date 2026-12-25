# InterLeave

**One sentence:** a proxy between a web backend and Postgres that finds race bugs and makes each one happen on every run, with no change to the app's code.

Agent rules are in `AGENTS.md`. D-numbers in code and docs refer to the decision log, kept outside the repo.

## Problem

Many backends check a rule in app code, then write. Two requests at once can both pass the check, and the rule breaks.

Example: coupon `SAVE10` may be used once. The redeem request reads `SELECT used FROM coupons WHERE code = 'SAVE10'`; if false, it inserts a redemption and sets `used = true`. If both requests read before either writes, the coupon is used twice. Postgres allows this order under its default isolation level (READ COMMITTED). The same pattern oversells stock, makes balances negative and pays sign-up bonuses twice. The fix is small (`FOR UPDATE`, an atomic `UPDATE ... WHERE`, a unique constraint); finding the bug is the hard part.

Unit tests never hit the bad order, load tests hit it sometimes (and get ignored as flaky), lint gives a warning but no proof, and research tools (ACIDRain, IsoDiff) are prototypes. **InterLeave makes the bad timing on purpose, every run, and proves the bug with a broken invariant and a timeline.**

## Users

Backend developers whose apps handle money, stock, credits or quotas (Django, Rails, Node with Prisma or TypeORM, FastAPI, Go); teams that want a CI step that fails on a race; maintainers of open-source shop and billing apps (Medusa, Saleor, Lago, Solidus). First users: run InterLeave on local copies of those apps and report real bugs with reproductions.

## Scope of v1

**In:** Postgres only, through the wire protocol (simple and extended query). Bugs between two requests that read, then write, the same data. Test databases only, reset before each run. `interleave init`, `run`, `record`, `analyze`, `attack`; Markdown and JSON reports; exit code 1 on a bug. Release binaries for Linux and macOS. One login reused across requests. Endpoints ranked by risk. Hand-written YAML scenarios as the fallback.

**Out:** production databases (never), TLS between app and proxy, OpenAPI import, other databases, bugs in caches or queues or across three or more requests, a control API, an HTML dashboard, changes to app code or ORM plugins.

## Architecture

```text
driver ──HTTP──> [record: HTTP proxy] ──> your app ──SQL, :6432──> InterLeave proxy ──> Postgres (test copy)
                                                                   ├─ protocol decoder
                                                                   ├─ gate (hold / release)
                                                                   └─ tracer ──> trace.jsonl
trace.jsonl ──> analyzer ──> candidates.json ──> gate rules ──> verdict (reset, A;B twice, gated run) ──> report, exit code
```

One run: **capture** each request alone and tag its SQL; **analyze** each request for a read of a table and a later write of the same table (row locks and isolation levels are labels; only the attack decides); **attack** with two copies of a request, holding the first copy before its write until the second copy reaches the same write (both reads are then done); **release** A (at once if B waits on A's lock, seen through `pg_blocking_pids`); **check** by comparing the gated result with the serial result and the invariants. A and B are copies of one request, so A;B and B;A are the same run; a second serial run finds the columns that change on their own, like timestamps, so the compare ignores them (D-121, D-122). If two copies are not a race, the attack also pairs A with a recorded request of the same route and other values (D-139), and the scenario can name B by hand (`pair_with`), for apps that lock one request and for write skew; then A;B and B;A each run twice, and the gated run must match neither (D-131, D-132). The gate finds the write by its pg_query fingerprint, because ORMs put values in the SQL text (D-130). Race candidates of one request pair are one finding (D-133). `interleave run` does every step from one settings file, `interleave.yaml`, and starts the app itself (D-135, D-136).

Stack: Rust (Tokio, hand-written protocol decoding, `pg_query`, `tokio-postgres`, `hyper`, `clap`, `serde`). Python FastAPI only for the example app.

## Build plan

1. Passthrough proxy and `trace.jsonl`. **Done.**
2. vulnshop: four planted bugs, each with a safe twin (D-064). **Done.**
3. `interleave record`: HTTP proxy, one request at a time, SQL tagged by request, `scenario.yaml`. **Done.**
4. Analyzer: `interleave analyze` parses each statement with `pg_query` and lists each request that reads a table and later writes it, with the hold point, in `candidates.json` (D-102). **Done.**
5. Gate: `interleave attack` sends two copies of each candidate; the gate holds the first before its write; release when the second copy reaches the write, on a lock wait, or on a timeout (D-111). **Done.**
6. Verdict and report: InterLeave saves the start data and resets it in place (D-120), runs two serial runs and one gated run, compares, writes `report.md` and `report.json`, and exits 1 on a race bug (D-121..D-125). **Done.**
7. Real-app fixes, from the Medusa trial (D-128): the gate matches by fingerprint, the scenario names pairs, pairs run both serial orders, one finding per pair (D-130..D-133). **Done.**
8. Easy to use (D-134..D-140): `interleave init` and `interleave run` (one settings file, `interleave.yaml`; InterLeave starts the app, records, analyzes, attacks, and puts the data back), automatic pairing of two requests of one route, buffered proxy output, release binaries. **Done.**
9. Next helpers: login reuse, risk ranking; finer analyzer (columns and keys, D-102), only if false candidates show up on real apps.
10. Benchmarks and corpus: proxy overhead with pgbench; gated versus 200 ungated runs.
11. Real apps: Medusa (the known promo code race, CVE-2025-69871, is proved), then Saleor or Lago; report confirmed bugs.

## Success targets

Every planted bug found, nothing reported on a safe twin. The racy example fails on 1 of 1 gated runs versus some of 200 ungated runs at a named start spread. The safe example finishes without a hang. Proxy overhead reported as p50 and p99 at a stated load. At least one confirmed bug in a real open-source app.

## Open questions

1. What p99 added latency is acceptable? Measure first.
2. During an attack, is the statement order enough to know which request a pooled connection serves?
3. Which real app next, after Medusa: Saleor or Lago?

## Research

Todd Warszawski and Peter Bailis. "ACIDRain: Concurrency-Related Attacks on Database-Backed Web Applications." SIGMOD 2017. https://doi.org/10.1145/3035918.3064037. The paper found these bugs in real shop apps from SQL logs. InterLeave forces each one at the wire protocol, proves it, and runs in CI.
