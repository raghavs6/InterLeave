# Phase 2, step 8: every endpoint through the proxy, in `cargo test`

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decision: D-074.

**What it does.** It adds two end-to-end tests to `crates/interleave/tests/vulnshop.rs`. Both start the proxy in the test, build a fresh database with `reset.py`, and start vulnshop on the proxy.

1. `every_endpoint_has_its_sql_in_the_trace` calls 10 requests, one at a time: each racy endpoint, each safe twin, and two refused requests (409). For each one it compares the trace with the exact list of (kind, SQL) we expect. For the 4 racy endpoints it also checks the pattern the analyzer will look for: a `SELECT` that reads table T, then an `UPDATE` or `INSERT` on T.
2. `two_requests_at_once_go_through_the_proxy` sends two `/buy_safe` requests at the same time. The second one waits for the first one's row lock **inside Postgres, through the proxy**. The test checks that both finish (no hang), that exactly one buys the item (200 + 409), and that the two reads ran on two different proxied connections.

**Why it matters.** This trace is the analyzer's input in phase 4. These tests fix what that input looks like for real app traffic, and they fail if the proxy loses or changes a statement.

## New words

| Word | Meaning |
|---|---|
| Fingerprint (later) | The SQL with its values replaced by `$1`, `$2`. psycopg already sends SQL in this shape, so the trace shows it. |
| `DEALLOCATE ALL` | "Forget every prepared statement on this connection." |

## What the trace looks like (from the test)

```text
POST /redeem?code=SAVE10           -> 200
  query    BEGIN
  execute  SELECT used FROM coupons WHERE code = $1          <- read coupons
  execute  INSERT INTO redemptions (code) VALUES ($1)
  execute  UPDATE coupons SET used = true WHERE code = $1    <- write coupons
  query    COMMIT
POST /redeem?code=SAVE10           -> 409
  query    BEGIN
  execute  SELECT used FROM coupons WHERE code = $1
  query    ROLLBACK
```

## Things the analyzer must know (seen in about 17,700 trace lines from steps 3 to 7)

- **The same SQL can be a `query` or an `execute`.** psycopg sends a statement with no values (like `SET TRANSACTION ISOLATION LEVEL SERIALIZABLE`) as a simple Query the first 5 times on a connection, then prepares it and sends Execute. The analyzer must match on the SQL text, not on the kind.
- **`DEALLOCATE ALL` after an error.** After a transaction fails with an error (for example the unique violation in `/redeem_safe`), psycopg rolls back and then sends `DEALLOCATE ALL` (62 times in the baseline trace). It is not part of any request's logic.
- **Statement names change.** The same SQL ran as the unnamed statement and as `_pg3_0`, `_pg3_2`, and so on, on different connections. The tracker followed all of them (phase 1, D-045).

## Result

- All 3 vulnshop tests pass, 5 runs in a row, about 1.6 s each. The full suite passes: 63 tests.
- **Broken on purpose:** I removed `FOR UPDATE` from `/buy_safe`. Both new tests failed: the concurrent test got `[200, 200]` (oversold), and the trace test showed the read without `FOR UPDATE`. Then I put it back.
