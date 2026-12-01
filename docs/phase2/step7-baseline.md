# Phase 2, step 7: the ungated baseline (`race.py`)

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decision: D-073.

**What it does.** `examples/vulnshop/race.py` measures how often each planted bug happens **with no gate**. For each endpoint and each run it:

1. resets the data in place (`reset_data`, D-070),
2. starts two threads that wait at a barrier, then send the two requests,
3. checks the invariant straight in Postgres.

A run "fails" when the invariant is false. It does 200 runs, 5 times (the test bench rule), and prints the failures of each repeat, the average and the range.

**Why it matters.** The success target in `PROJECT.md` compares the gate (1 run) with plain concurrent load. This is the plain-load number.

## New words

| Word | Meaning |
|---|---|
| Barrier | A meeting point for threads. Each thread waits there until all have arrived, then all go at once. |
| Start spread | How far apart the two requests start. `--jitter-ms 20` delays the second request by a random 0 to 20 ms. |
| Range | The lowest and highest result of the 5 repeats. A difference counts only if two ranges do not overlap. |

## Results (2026-12-01, this cloud container, Postgres 16, app through the proxy unless noted)

### Through the proxy
Start spread: 0..0 ms

| endpoint | failed runs per repeat (of 200) | average | range | HTTP status pairs | seconds |
|---|---|---|---|---|---|
| redeem | 200 198 199 200 199 | 199.2 | 198-200 | 200+200: 996, 200+409: 4 | 18 |
| redeem_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 19 |
| buy | 199 200 199 199 198 | 199.0 | 198-200 | 200+200: 995, 200+409: 5 | 20 |
| buy_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 29 |
| transfer | 200 199 200 196 199 | 198.8 | 196-200 | 200+200: 994, 200+409: 6 | 21 |
| transfer_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 21 |
| oncall_leave | 197 199 199 199 198 | 198.4 | 197-199 | 200+200: 992, 200+409: 8 | 20 |
| oncall_leave_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 20 |

### Through the proxy
Start spread: 0..20 ms

| endpoint | failed runs per repeat (of 200) | average | range | HTTP status pairs | seconds |
|---|---|---|---|---|---|
| redeem | 29 31 31 27 39 | 31.4 | 27-39 | 200+200: 157, 200+409: 843 | 30 |
| redeem_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 29 |
| buy | 29 31 39 25 25 | 29.8 | 25-39 | 200+200: 149, 200+409: 851 | 29 |
| buy_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 30 |
| transfer | 22 27 28 30 26 | 26.6 | 22-30 | 200+200: 133, 200+409: 867 | 31 |
| transfer_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 29 |
| oncall_leave | 21 21 24 16 22 | 20.8 | 16-24 | 200+200: 104, 200+409: 896 | 29 |
| oncall_leave_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 32 |

### Through the proxy
Start spread: 0..100 ms

| endpoint | failed runs per repeat (of 200) | average | range | HTTP status pairs | seconds |
|---|---|---|---|---|---|
| redeem | 6 4 6 8 11 | 7.0 | 4-11 | 200+200: 35, 200+409: 965 | 80 |
| redeem_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 77 |
| buy | 6 13 5 7 8 | 7.8 | 5-13 | 200+200: 39, 200+409: 961 | 82 |
| buy_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 78 |
| transfer | 2 5 8 9 9 | 6.6 | 2-9 | 200+200: 33, 200+409: 967 | 77 |
| transfer_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 73 |
| oncall_leave | 8 5 2 8 8 | 6.2 | 2-8 | 200+200: 31, 200+409: 969 | 78 |
| oncall_leave_safe | 0 0 0 0 0 | 0.0 | 0-0 | 200+409: 1000 | 81 |

### Direct to Postgres (no proxy)
Start spread: 0..20 ms

| endpoint | failed runs per repeat (of 200) | average | range | HTTP status pairs | seconds |
|---|---|---|---|---|---|
| redeem | 25 22 21 34 31 | 26.6 | 21-34 | 200+200: 133, 200+409: 867 | 38 |
| buy | 26 19 24 28 24 | 24.2 | 19-28 | 200+200: 121, 200+409: 879 | 38 |
| transfer | 23 28 22 20 21 | 22.8 | 20-28 | 200+200: 114, 200+409: 886 | 32 |
| oncall_leave | 12 18 15 19 13 | 15.4 | 12-19 | 200+200: 77, 200+409: 923 | 31 |

## What the numbers say

- **Every safe twin: 0 failures in 1,000 runs, at every spread.** Every safe run ended 200 + 409. So no twin is broken, and the invariants do not give false alarms.
- **Every failed run was a 200 + 200 run, and every 200 + 200 run failed.** The invariants match the bug exactly.
- **With both requests started at the same moment, the racy endpoints fail about 199 of 200 runs.** In this app each request needs several round trips (BEGIN, read, write, COMMIT), so two requests that start together almost always both read before either writes. That is much more often than the "1 run in 50" in our pitch.
- **The start spread decides the rate.** With a 0 to 20 ms spread: 21 to 31 of 200. With 0 to 100 ms: 6 to 8 of 200. Real users do not click at the same microsecond, so real traffic is closer to the spread cases.
- **The proxy does not change the rate in a way we can claim.** At 0 to 20 ms, through the proxy versus direct: redeem 27-39 versus 21-34, buy 25-39 versus 19-28, transfer 22-30 versus 20-28 (all ranges overlap). Only oncall_leave (16-24 versus 12-19) does not overlap, by 4. One endpoint, close to noise; I do not count it as a finding.

**What this means for the gate's pitch.** The gate's value is not "it finds what load never finds" for this app. It is that the result does not depend on timing: 1 of 1 runs at any spread, and a clear "safe" for the twins. The headline comparison should name the spread, for example "gated: 1 of 1; ungated with a 0 to 100 ms spread: about 7 of 200".

## How to run it

```sh
cd examples/vulnshop
python reset.py --template
DATABASE_URL=postgresql://127.0.0.1:6432/vulnshop uvicorn app:app --port 8000 --log-level warning &
python race.py                    # 200 x 5, every endpoint, no spread
python race.py --jitter-ms 100    # 2nd request starts 0..100 ms later
```
