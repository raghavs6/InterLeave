# Phase 2, step 6: on-call pair (write skew)

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decisions: D-071, D-072.

**What it does.** It adds `POST /oncall/leave?doctor=` (racy) and `POST /oncall/leave_safe?doctor=` (safe).

- `/oncall/leave` reads the doctor's shift, counts the doctors on call in that shift, and if there are at least 2, takes this doctor off call. Two doctors who leave at the same time can both count 2.
- `/oncall/leave_safe` runs the same steps after `SET TRANSACTION ISOLATION LEVEL SERIALIZABLE`. Postgres then checks that the result equals *some* serial order. If not, it fails one transaction with SQLSTATE 40001, and the app answers 409.

**Why this bug is different.** A and B write **different rows** (doctor 1 and doctor 2). No row lock is ever shared, so no lock wait can happen, at any isolation level below SERIALIZABLE. This is "write skew".

**Invariant:** at least 1 doctor on call in each shift.

## New words

| Word | Meaning |
|---|---|
| Session | One database connection. A and B are the two requests' connections. |
| Hand-stepping | Running the two sessions' statements one at a time, in an order we choose. The gate will do this automatically in phase 5. |
| `pg_blocking_pids(pid)` | A Postgres function. It lists the sessions that the session `pid` waits for. Empty means "not waiting". |

## Proof by hand

**How it was checked.** `python examples/vulnshop/by_hand.py oncall` (D-071). A and B connect **through the proxy**, run the same SQL as the app, one statement at a time. A third connection goes straight to Postgres: it resets the data first and, when a statement does not finish in 0.5 s, asks `pg_blocking_pids` who blocks it. Then the script runs the invariant query.

```text
=== racy /oncall/leave
  A: BEGIN
  B: BEGIN
  A: SELECT count(*) FROM doctors WHERE shift = 'racy' AND on_call
       -> [(2,)]
  B: SELECT count(*) FROM doctors WHERE shift = 'racy' AND on_call
       -> [(2,)]
  A: UPDATE doctors SET on_call = false WHERE id = 1
       -> UPDATE 1
  B: UPDATE doctors SET on_call = false WHERE id = 2
       -> UPDATE 1
  A: COMMIT
       -> COMMIT
  B: COMMIT
       -> COMMIT
  check: SELECT count(*) FROM doctors WHERE shift = 'racy' AND on_call -> [(0,)]
=== safe /oncall/leave_safe
  A: BEGIN
  B: BEGIN
  A: SET TRANSACTION ISOLATION LEVEL SERIALIZABLE
       -> SET
  B: SET TRANSACTION ISOLATION LEVEL SERIALIZABLE
       -> SET
  A: SELECT count(*) FROM doctors WHERE shift = 'safe' AND on_call
       -> [(2,)]
  B: SELECT count(*) FROM doctors WHERE shift = 'safe' AND on_call
       -> [(2,)]
  A: UPDATE doctors SET on_call = false WHERE id = 3
       -> UPDATE 1
  B: UPDATE doctors SET on_call = false WHERE id = 4
       -> UPDATE 1
  A: COMMIT
       -> COMMIT
  B: COMMIT
       -> ERROR 40001: could not serialize access due to read/write dependencies among transactions
  check: SELECT count(*) FROM doctors WHERE shift = 'safe' AND on_call -> [(1,)]
```

**Result.** The racy order left **0 doctors** on call. The safe twin left 1: B's `COMMIT` failed with **40001** ("could not serialize access due to read/write dependencies").

**For the gate and oracle (D-072).** Neither twin shows a lock wait. In the safe twin, the error comes at B's **COMMIT**, after the gate has let both go. So the oracle must count "one request got 409 and the data is right" as safe. Also: a gate that holds A must forward B's error back to the app unchanged; the proxy already does (the 40001 error above came through the proxy).

**Serial check:** `/oncall/leave?doctor=1` 200, then `?doctor=2` 409 (last one on call). Same for doctors 3 and 4 on `/oncall/leave_safe`.
