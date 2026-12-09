# Phase 3 brief: how record mode works

This brief teaches the design of `interleave record`, one picture at a time. Read it top to bottom. Each section adds one part to the picture before. D-numbers point to the decision log (kept in the project files, not in git).

## Words

| Word | Meaning |
|---|---|
| Driver | What sends HTTP requests while you record: your tests, a script, a browser. |
| The turn | A lock. Only the request that holds it is at the app. |
| Current request | One shared number: the id of the request that holds the turn, or 0. |
| Tag | The `"request"` field on a trace line. |
| Scenario | `scenario.yaml`: the recorded requests, plus invariants you add by hand. |

## 1. The problem: SQL without an owner

After phase 1, the trace shows every statement, but not who sent it.

```text
app ──SQL──> SQL proxy ──> Postgres
                │
                └─> trace.jsonl:  BEGIN, SELECT used FROM coupons ..., INSERT ..., COMMIT
                                  (which web request was that?)
```

Phase 4 must say "`POST /redeem` reads `coupons`, then writes it". Phases 5 and 6 must send that same request twice. So we need two things: an owner on each statement, and a copy of each request.

## 2. Add a front door: the HTTP proxy

`interleave record` puts a second proxy in front of the app, inside the same program (D-076).

```text
driver ──HTTP :8080──> HTTP proxy ──HTTP :8000──> app ──SQL :6432──> SQL proxy ──> Postgres
                       └──────────── one program: interleave record ────────────┘
```

The HTTP proxy uses hyper (D-078). For each request it:

1. reads the whole body, up to `--max-body` (1 MiB); bigger gets 413 (D-079),
2. waits for **the turn**,
3. forwards the request and reads the app's **whole** answer,
4. gives back the turn, then sends the answer to the driver.

**Why one at a time?** If two requests are at the app together, their SQL mixes, and nobody can say which statement is whose. With one at a time, the answer is exact. The race comes later, on purpose, in the attack.

**Why read the whole answer before giving back the turn?** The app finishes its SQL (normally including `COMMIT`) before it answers. So once the answer is in, this request's SQL is done.

**If we chose otherwise:** with the turn given back as soon as the answer *starts*, a streamed answer could overlap the next request's SQL.

## 3. Name the owner: the shared number

Now connect the two halves with one number, `current` (an `Arc<AtomicU64>`; D-076).

```text
            HTTP proxy                         SQL proxy
take turn ─> id = 7 ─> current = 7 ───────> each statement reads current ─> "request": 7
answer read ─────────> current = 0
give back turn
```

- An **atomic** is a number the CPU reads and writes in one step, so two threads can share it with no lock.
- An **`Arc`** is a shared pointer: both halves hold a handle to the same number.
- The SQL side reads the number **just before it forwards** a statement, so the tag is right even if the trace line reaches the writer later (D-090).

**The guard and the order (D-096).** A small value, `Serving`, sets `current = 7`, and sets it back to 0 when it is dropped. Rust drops it on every exit path, also when the driver hangs up and hyper cancels the request. It is dropped *before* the turn is given back:

```text
right:  current = 0  ─> give back turn ─> next request sets current = 8
wrong:  give back turn ─> next request sets current = 8 ─> old guard sets current = 0  (request 8's SQL loses its tag)
```

**If we chose otherwise:** two programs matched by timestamps get statements at the edges wrong. Asking the app to send its request id to Postgres needs app code changes, which the project forbids.

## 4. SQL with no owner: tag it null, count it

Some SQL comes when no request holds the turn: a pool's late `ROLLBACK`, a background job. It gets `"request": null`, and `record` prints how many at the end (D-091). Under `interleave proxy`, every line is null.

**If we chose otherwise:** giving it to the last request would invent read/write patterns for that request, and phase 4 would report them.

**Known limit:** if the app runs a background job *while* a request holds the turn, that job's SQL gets the request's tag. One-at-a-time cannot tell the two apart.

## 5. Keep each request: scenario.yaml

After each answered request, the HTTP proxy adds an entry and rewrites the file (D-095):

```text
answer read ─> push {id, method, path, headers, body, status} ─> write scenario.yaml.tmp ─> rename over scenario.yaml
```

- The **rename** swaps the file in one step, so a reader never sees half a file.
- A hard kill (a test runner's timeout) loses at most one request.
- Cost, measured: 0.35 ms per rewrite at 1,000 requests, 2.3 ms at 10,000. Past about 10,000, switch to a background writer (rejected for now as more moving parts).

The SQL is **not** copied into the scenario. Phase 4 joins the two files by id (D-090):

```text
scenario.yaml                              trace.jsonl
- id: 1                                    {"request":1,"sql":"BEGIN"}
  method: POST                     <─id─>  {"request":1,"sql":"SELECT used FROM coupons WHERE code = $1"}
  path: /redeem?code=SAVE10                {"request":1,"sql":"INSERT INTO redemptions (code) VALUES ($1)"}
  headers:                                 ...
  - 'host: 127.0.0.1:8080'
  body: ''
  status: 200
```

Format details: YAML through `yaml_serde`, the maintained fork of the deprecated `serde_yaml` (D-093). Each header is one `"name: value"` line, so order and repeated headers survive and a person can read it (D-097). A body that is not UTF-8 is stored as hex with `body_hex: true` (D-094). Login headers are kept as sent, with a warning (D-092). You add `invariants` by hand; see `examples/vulnshop/scenario.example.yaml`.

## 6. The whole picture

![Record mode](phase3/record-mode.png)

```text
driver ─> HTTP proxy ─(turn)─> app ─> SQL proxy ─> Postgres
             │  sets current=id   ▲        │ reads current
             │                    └────────┘
             ├─> scenario.yaml (after each answer)        trace.jsonl ("request": id or null)
             └─ 413 too big / 502 app down / hang-up frees the turn
```

## 7. How it was checked

- **One at a time:** a test app counts requests in progress. 5 at once: 5 direct, 1 through the proxy. With the turn removed, the test fails.
- **Tags:** vulnshop's 10 requests through record mode. Each request's statements equal its exact expected list (from phase 2), and 0 statements are untagged. With the tag forced to null, the test fails.
- **Guard:** with the guard's reset removed, two tests fail (a stale id stays set).
- **Scenario:** written after every request (checked after each of 3 requests), read back equal, hex bodies, chunked bodies, 413 not recorded, a bad path fails at start.
- **Failure paths:** app down gives 502 and frees the turn; a driver that hangs up on an app that never answers does not block the next request (hyper cancels the handler, the guard frees everything); SIGINT stops both halves and prints the summary.
- **By hand:** the release binary recorded vulnshop through `record_demo.py`: 8 requests, 40 trace lines, all tagged. `curl` with a 4 KB body (`Expect: 100-continue`) and two pipelined requests on one connection worked.
- **Latency:** about 70 µs added per request at p50 on localhost (step 2).

## 8. Known limits (for later phases)

- The app's answer is read whole into memory, with no limit. A huge download would use that much memory while recording.
- Header values that are not UTF-8 are stored with replacement characters, so a replay would send different bytes.
- Ids can have gaps: a request the app never answered uses an id but is not in the scenario.
- `record` does not reset the database. Reset first (vulnshop: `python reset.py --template`). Resetting is phase 6's job (D-070).

## Decisions in this phase

D-075 (plan, superseded), D-076 (one program, shared number), D-077 (shared flags), D-078 (hyper), D-079 (whole body, 1 MiB), D-080 (the turn), D-081 (5 steps, superseded), D-089 (decide once per phase; short rule files), D-090 (SQL only in the trace), D-091 (null tag, counted), D-092 (login headers kept), D-093 (yaml_serde), D-094 (hex bodies), D-095 (rewrite after each request), D-096 (guard order, ids), D-097 (header lines, example scenario), D-098 (decision log out of git).
