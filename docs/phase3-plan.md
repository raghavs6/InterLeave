# Phase 3 plan: record mode

**Phase goal (from `PROJECT.md`, D-008, D-075):** `interleave record` runs an HTTP proxy in front of the app and the SQL proxy behind it, in one program. It lets one request through at a time. Every statement in `trace.jsonl` carries the id of the request that sent it, and `scenario.yaml` lists the requests so later phases can replay them.

Each step has its own file in [`docs/phase3/`](phase3/): the design before the code, and the result after it (D-029). The full proposal, with every option we weighed, is in the project files (`phase3/phase3-proposal.md`).

## Words used in this file

| Word | Meaning |
|---|---|
| Record mode | `interleave record`. It watches the app while someone uses it, and writes down every request and every SQL statement. |
| HTTP proxy | A middleman for web requests. The client talks to it, and it passes each request on to the app. |
| SQL proxy | The phase 1 proxy. It sits between the app and Postgres. |
| Request id | A number that record mode gives each HTTP request: 1, 2, 3, ... |
| Tag | The request id written on a trace line. It says "this SQL came from request 7". |
| Scenario | A file that lists the requests to replay, and later the invariants to check. |
| Driver | Whatever sends requests during recording: the app's own tests, a script, or a person with a browser. |

## The picture

```text
   driver ──HTTP──> [HTTP proxy] ──HTTP──> your app ──SQL──> [SQL proxy] ──> Postgres (test copy)
                          │                                       ^   │
                          └── writes "now serving 7" ──> shared ──┘   v
                          v                              number    trace.jsonl ("request": 7)
                    scenario.yaml
   [ ] = the two halves of `interleave record`, one program (D-076)
```

## Decisions so far

| Proposal item | Status |
|---|---|
| P3-A: one program, shared request number | Agreed: D-076 |
| P3-B: where each request's SQL lives | Open (needed by step 4) |
| P3-C: SQL outside any request | Open (step 4) |
| P3-D: HTTP crates (hyper, hyper-util, http-body-util) | Open (step 2) |
| P3-E: YAML crate | Open (step 5) |
| P3-F: scope cuts (HTTP/1.1, 1 MiB bodies, status only) | Open (step 2) |
| P3-G: secret headers written as they are | Open (step 5) |

## The steps

```text
1. CLI skeleton: `interleave record`  -> verify: clap tests; the real binary's `record` runs the SQL proxy,
                                                 traces 3 statements, and stops cleanly on SIGINT
2. HTTP passthrough with hyper        -> verify: GET /health and POST /redeem through the record port give
                                                 the same answers as direct
3. One request at a time              -> verify: two requests at once to a slow test endpoint: the 2nd
                                                 starts only after the 1st ends (time paused)
4. Tag SQL with the request id        -> verify: record vulnshop's 10 requests; each request's lines equal
                                                 the D-074 (kind, SQL) list
5. Write scenario.yaml                -> verify: write, read back, equal; vulnshop gives 10 entries
6. Failure paths                      -> verify: app down, client hangs up, body too big, SQL outside a
                                                 request, Ctrl-C still writes the scenario
7. Record vulnshop end to end         -> verify: driver script + checked-in example scenario + README
8. Phase PR                           -> verify: fmt, clippy, all tests clean; PR lists every D-number
```

## Step files

- Step 1: [`interleave record` skeleton](phase3/step1-skeleton.md)
