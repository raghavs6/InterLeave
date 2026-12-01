# Phase 2, step 4: stock pair (oversell)

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decisions: D-071, D-072.

**What it does.** It adds `POST /buy?product=` (racy) and `POST /buy_safe?product=` (safe).

- `/buy` reads the stock. If it is at least 1, it writes `stock - 1` (computed in Python) and inserts an order. Two requests can both read 1.
- `/buy_safe` reads with `SELECT ... FOR UPDATE`. That locks the row until the transaction ends. The second request waits at its read, then reads 0 and answers 409.

**Invariant:** stock >= 0 and orders + stock = 1 (the start stock).

## New words

| Word | Meaning |
|---|---|
| Session | One database connection. A and B are the two requests' connections. |
| Hand-stepping | Running the two sessions' statements one at a time, in an order we choose. The gate will do this automatically in phase 5. |
| `pg_blocking_pids(pid)` | A Postgres function. It lists the sessions that the session `pid` waits for. Empty means "not waiting". |

## Proof by hand

**How it was checked.** `python examples/vulnshop/by_hand.py stock` (D-071). A and B connect **through the proxy**, run the same SQL as the app, one statement at a time. A third connection goes straight to Postgres: it resets the data first and, when a statement does not finish in 0.5 s, asks `pg_blocking_pids` who blocks it. Then the script runs the invariant query.

```text
=== racy /buy
  A: BEGIN
  B: BEGIN
  A: SELECT stock FROM products WHERE id = 1
       -> [(1,)]
  B: SELECT stock FROM products WHERE id = 1
       -> [(1,)]
  A: UPDATE products SET stock = 0 WHERE id = 1
       -> UPDATE 1
  A: INSERT INTO orders (product_id) VALUES (1)
       -> INSERT 0 1
  A: COMMIT
       -> COMMIT
  B: UPDATE products SET stock = 0 WHERE id = 1
       -> UPDATE 1
  B: INSERT INTO orders (product_id) VALUES (1)
       -> INSERT 0 1
  B: COMMIT
       -> COMMIT
  check: SELECT stock, (SELECT count(*) FROM orders WHERE product_id = 1) AS orders FROM products WHERE id = 1 -> [(0, 2)]
=== safe /buy_safe
  A: BEGIN
  B: BEGIN
  A: SELECT stock FROM products WHERE id = 2 FOR UPDATE
       -> [(1,)]
  B: SELECT stock FROM products WHERE id = 2 FOR UPDATE
       -> WAITING; pg_blocking_pids says B waits for ['A']
  A: UPDATE products SET stock = 0 WHERE id = 2
       -> UPDATE 1
  A: INSERT INTO orders (product_id) VALUES (2)
       -> INSERT 0 1
  A: COMMIT
       -> COMMIT
  B: SELECT stock FROM products WHERE id = 2 FOR UPDATE
       -> [(0,)]
  B: ROLLBACK
       -> ROLLBACK
  check: SELECT stock, (SELECT count(*) FROM orders WHERE product_id = 2) AS orders FROM products WHERE id = 2 -> [(0, 1)]
```

**Result.** The racy order gave **stock 0 and 2 orders** for 1 item: oversold. The safe twin gave stock 0 and 1 order.

**This is the gate's "safe" signal (D-007).** With `FOR UPDATE`, B waits **at its read**, and pg_blocking_pids names A. In phase 5, the gate holds A after its read and waits for B's read. B's read never comes, because B waits for A. The gate must see this wait and release A, or the test hangs. This twin is the case that proves that path.

**Serial check:** `/buy?product=1` 200, then 409 (out of stock). Same for `/buy_safe?product=2`.
