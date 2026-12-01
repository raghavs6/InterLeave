# Phase 2, step 3: coupon pair (check-then-insert)

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decisions: D-071, D-072.

**What it does.** It adds `POST /redeem?code=` (racy) and `POST /redeem_safe?code=` (safe) to vulnshop.

- `/redeem` reads `used` for the coupon. If it is false, it inserts a redemption and sets `used = true`. Two requests can both read false.
- `/redeem_safe` has the same steps, but inserts into `redemptions_safe`, which has `UNIQUE (code)`. The second insert fails with a unique violation (SQLSTATE 23505), and the app answers 409.

**Invariant:** at most 1 redemption of the coupon.

## New words

| Word | Meaning |
|---|---|
| Session | One database connection. A and B are the two requests' connections. |
| Hand-stepping | Running the two sessions' statements one at a time, in an order we choose. The gate will do this automatically in phase 5. |
| `pg_blocking_pids(pid)` | A Postgres function. It lists the sessions that the session `pid` waits for. Empty means "not waiting". |

## Proof by hand

**How it was checked.** `python examples/vulnshop/by_hand.py coupon` (D-071). A and B connect **through the proxy**, run the same SQL as the app, one statement at a time. A third connection goes straight to Postgres: it resets the data first and, when a statement does not finish in 0.5 s, asks `pg_blocking_pids` who blocks it. Then the script runs the invariant query.

```text
=== racy /redeem
  A: BEGIN
  B: BEGIN
  A: SELECT used FROM coupons WHERE code = 'SAVE10'
       -> [(False,)]
  B: SELECT used FROM coupons WHERE code = 'SAVE10'
       -> [(False,)]
  A: INSERT INTO redemptions (code) VALUES ('SAVE10')
       -> INSERT 0 1
  A: UPDATE coupons SET used = true WHERE code = 'SAVE10'
       -> UPDATE 1
  B: INSERT INTO redemptions (code) VALUES ('SAVE10')
       -> INSERT 0 1
  A: COMMIT
       -> COMMIT
  B: UPDATE coupons SET used = true WHERE code = 'SAVE10'
       -> UPDATE 1
  B: COMMIT
       -> COMMIT
  check: SELECT count(*) AS redemptions FROM redemptions WHERE code = 'SAVE10' -> [(2,)]
=== safe /redeem_safe
  A: BEGIN
  B: BEGIN
  A: SELECT used FROM coupons WHERE code = 'SAFE10'
       -> [(False,)]
  B: SELECT used FROM coupons WHERE code = 'SAFE10'
       -> [(False,)]
  A: INSERT INTO redemptions_safe (code) VALUES ('SAFE10')
       -> INSERT 0 1
  A: UPDATE coupons SET used = true WHERE code = 'SAFE10'
       -> UPDATE 1
  B: INSERT INTO redemptions_safe (code) VALUES ('SAFE10')
       -> WAITING; pg_blocking_pids says B waits for ['A']
  A: COMMIT
       -> COMMIT
  B: INSERT INTO redemptions_safe (code) VALUES ('SAFE10')
       -> ERROR 23505: duplicate key value violates unique constraint "redemptions_safe_code_key"
  B: UPDATE coupons SET used = true WHERE code = 'SAFE10'
       -> ERROR 25P02: current transaction is aborted, commands ignored until end of transaction block
  B: COMMIT
       -> ROLLBACK
  check: SELECT count(*) AS redemptions FROM redemptions_safe WHERE code = 'SAFE10' -> [(1,)]
```

**Result.** The racy order gave **2 redemptions** of SAVE10: the bug is real. The safe twin kept **1**.

**A surprise for the gate (D-072).** In the safe twin, B does not fail at once. B's `INSERT` **waits** for A (pg_blocking_pids shows A), because Postgres must know if A's row will commit before it can say "duplicate". The wait comes **after** both reads. So the gate (which releases A at B's read) never sees this wait while it holds A. The oracle must judge this twin by its data, not by a lock wait. My proposal said "B does not wait" for this twin. That was wrong.

**Serial check (curl, through the proxy):** `/redeem?code=SAVE10` 200, then 409. `/redeem_safe?code=SAFE10` 200, then 409.
