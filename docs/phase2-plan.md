# Phase 2 plan: vulnshop, the racy example app

**Phase goal (from `PROJECT.md`, D-064):** a small FastAPI app with four planted race bugs and a safe twin for each. We can reset its database in under a second, prove each bug by hand, measure how often it happens with no gate, and see each bug's "read, then write" pattern in `trace.jsonl`.

Each step has its own file in [`docs/phase2/`](phase2/): the design before the code, and the result after it (D-029).

## Words used in this file

| Word | Meaning |
|---|---|
| vulnshop | A tiny shop web app that we write. It has race bugs on purpose. |
| Endpoint | One URL the app answers, for example `POST /redeem`. |
| Planted bug | A race bug we put in the app on purpose, so we know the right answer. |
| Safe twin | The same endpoint with the bug fixed. InterLeave must report it as safe. |
| Invariant | A SQL query that must be true after any run, for example "the coupon has at most 1 redemption". |
| Ungated run | Two requests sent at the same time with no gate. The bug happens only by luck. |
| Write skew | Two requests read the same rows, then each writes a *different* row. Each write is fine alone; together they break a rule. |

## The picture

```text
   race.py (step 7) ─┐                                   psql x2 (steps 3-6: prove by hand)
   cargo test ───────┼─HTTP─> vulnshop (FastAPI)                     │
                     │          │ psycopg pool, 4 connections        │
                     │          v                                    v
                     │   InterLeave proxy ───────────────────> Postgres (test copy)
                     │          │                              ├─ vulnshop
                     │          v                              └─ vulnshop_template (reset source)
                     │     trace.jsonl
                     └─ invariant SQL, read straight from Postgres
```

## The planted-bug corpus

| Bug kind | Racy endpoint | Safe twin (the fix) | Invariant |
|---|---|---|---|
| Check-then-insert | `/redeem` | `/redeem_safe`: unique constraint, the 2nd insert gets 409 | at most 1 redemption of SAVE10 |
| Oversell | `/buy` | `/buy_safe`: `SELECT ... FOR UPDATE` | stock >= 0, orders + stock = start stock |
| Lost update | `/transfer` | `/transfer_safe`: `UPDATE ... SET balance = balance - x WHERE balance >= x` | total money unchanged, no balance below 0 |
| Write skew | `/oncall/leave` | `/oncall/leave_safe`: SERIALIZABLE, the loser gets 409 | at least 1 doctor on call |

## The steps

```text
1. App skeleton through the proxy -> verify: GET /health works with the app on the proxy; a cargo test
                                             sees BEGIN, SELECT 1, COMMIT on one connection in the trace
2. Schema and fast reset          -> verify: fresh copy from vulnshop_template in under 1 s; data reset while the app runs
3. Coupon pair                    -> verify: two psql sessions stepped by hand redeem SAVE10 2 times; twin: 409
4. Stock pair (FOR UPDATE)        -> verify: hand-stepped psql oversells; with the twin, pg_blocking_pids shows the wait
5. Transfer pair                  -> verify: hand-stepped psql loses one update; the atomic UPDATE does not
6. On-call pair (write skew)      -> verify: hand-stepped psql leaves 0 on call; the twin's 2nd COMMIT fails with 40001
7. Ungated baseline (race.py)     -> verify: 5 repeats of 200 runs per endpoint, average and range; twins fail 0 times
8. Endpoints through the proxy    -> verify: cargo test finds "read, then write on the same table" for each racy endpoint
9. Phase PR                       -> verify: fmt, clippy, all tests clean; PR lists every D-number
```

## Step files

- Step 1: [app skeleton through the proxy](phase2/step1-skeleton.md)
- Step 2: [schema and fast reset](phase2/step2-reset.md)
- Step 3: [coupon pair](phase2/step3-coupon.md)
- Step 4: [stock pair](phase2/step4-stock.md)
- Step 5: [transfer pair](phase2/step5-transfer.md)
- Step 6: [on-call pair](phase2/step6-oncall.md)
- Step 7: [ungated baseline](phase2/step7-baseline.md)
- Step 8: [every endpoint through the proxy](phase2/step8-endpoints.md)
