# Phase 2, step 5: transfer pair (lost update)

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decisions: D-071, D-072.

**What it does.** It adds `POST /transfer?src=&dst=&amount=` (racy) and `POST /transfer_safe?src=&dst=&amount=` (safe).

- `/transfer` reads the source balance, then writes `balance - amount` (computed in Python), then adds `amount` to the destination. Two transfers of 60 from 100 can both read 100.
- `/transfer_safe` has no read first. One `UPDATE ... SET balance = balance - 60 WHERE id = 3 AND balance >= 60` checks and writes. If it changes 0 rows, the app answers 409.

**Invariant:** the total money in the two accounts stays 100, and no balance is below 0.

## New words

| Word | Meaning |
|---|---|
| Session | One database connection. A and B are the two requests' connections. |
| Hand-stepping | Running the two sessions' statements one at a time, in an order we choose. The gate will do this automatically in phase 5. |
| `pg_blocking_pids(pid)` | A Postgres function. It lists the sessions that the session `pid` waits for. Empty means "not waiting". |

## Proof by hand

**How it was checked.** `python examples/vulnshop/by_hand.py transfer` (D-071). A and B connect **through the proxy**, run the same SQL as the app, one statement at a time. A third connection goes straight to Postgres: it resets the data first and, when a statement does not finish in 0.5 s, asks `pg_blocking_pids` who blocks it. Then the script runs the invariant query.

```text
=== racy /transfer
  A: BEGIN
  B: BEGIN
  A: SELECT balance FROM accounts WHERE id = 1
       -> [(100,)]
  B: SELECT balance FROM accounts WHERE id = 1
       -> [(100,)]
  A: UPDATE accounts SET balance = 40 WHERE id = 1
       -> UPDATE 1
  A: UPDATE accounts SET balance = balance + 60 WHERE id = 2
       -> UPDATE 1
  B: UPDATE accounts SET balance = 40 WHERE id = 1
       -> WAITING; pg_blocking_pids says B waits for ['A']
  A: COMMIT
       -> COMMIT
  B: UPDATE accounts SET balance = 40 WHERE id = 1
       -> UPDATE 1
  B: UPDATE accounts SET balance = balance + 60 WHERE id = 2
       -> UPDATE 1
  B: COMMIT
       -> COMMIT
  check: SELECT sum(balance) AS total FROM accounts WHERE id IN (1, 2) -> [(160,)]
=== safe /transfer_safe
  A: BEGIN
  B: BEGIN
  A: UPDATE accounts SET balance = balance - 60 WHERE id = 3 AND balance >= 60
       -> UPDATE 1
  B: UPDATE accounts SET balance = balance - 60 WHERE id = 3 AND balance >= 60
       -> WAITING; pg_blocking_pids says B waits for ['A']
  A: UPDATE accounts SET balance = balance + 60 WHERE id = 4
       -> UPDATE 1
  A: COMMIT
       -> COMMIT
  B: UPDATE accounts SET balance = balance - 60 WHERE id = 3 AND balance >= 60
       -> UPDATE 0
  B: ROLLBACK
       -> ROLLBACK
  check: SELECT sum(balance) AS total FROM accounts WHERE id IN (3, 4) -> [(100,)]
```

**Result.** The racy order made the total **160**: 60 was paid out twice, but taken out only once (A's write was lost). The safe twin kept the total at 100.

**Two more lessons for the gate (D-072):**
- **The racy endpoint waits too.** B's `UPDATE` of account 1 waits for A's row lock (pg_blocking_pids names A). But that wait comes **after** both reads, when the gate has already let A go. So "a lock wait means safe" is true only for a wait that happens **while the gate holds A**. A wait later says nothing.
- **The safe twin waits, then re-checks.** B's `UPDATE` waits for A, then Postgres checks the `WHERE` again against A's new row (balance 40), finds no match, and changes 0 rows. The analyzer should not flag this endpoint at all, because there is no read before the write.

**Serial check:** `/transfer?src=1&dst=2&amount=60` 200, then 409 (not enough money). Same for `/transfer_safe?src=3&dst=4&amount=60`.
