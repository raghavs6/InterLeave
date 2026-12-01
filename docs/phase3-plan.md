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

## How we work (D-081)

Five steps. Before each step we talk through only that step's decisions: for each option, how it works, its pros and cons, and which is best. Then the step is built, checked and committed.

## Decisions

| Proposal item | Step | Status |
|---|---|---|
| P3-A: one program, shared request number | 3 | D-076 |
| P3-D: HTTP crates | 2 | D-078: hyper, hyper-util, http-body-util |
| P3-F: request bodies and scope | 2 | D-079: whole body, 1 MiB, 413; HTTP/1.1 only |
| (found while building) the turn | 2 | D-080: tokio Mutex, held until the whole answer is read |
| P3-B: where each request's SQL lives | 3 | Open |
| P3-C: SQL outside any request | 3 | Open |
| P3-E: YAML crate | 3 | Open |
| P3-G: secret headers | 3 | Open |

## The steps

```text
1. `interleave record` skeleton        -> verify: clap tests; the real binary's `record` runs the SQL proxy,
                                                  traces 3 statements, and stops cleanly on SIGINT      DONE
2. HTTP proxy, one request at a time   -> verify: answers pass through unchanged (query, JSON body, chunked
                                                  body, keep-alive); 413 over the limit; 502 with the app
                                                  down; 5 requests at once reach the app 1 at a time;
                                                  vulnshop answers the same through record mode         DONE
3. Tag SQL + write scenario.yaml       -> verify: record vulnshop's 10 requests; each request's lines equal
                                                  the D-074 list; scenario has 10 entries, read back equal
4. Failure paths + vulnshop end to end -> verify: client hangs up, SQL outside a request, Ctrl-C still
                                                  writes the scenario; driver script, example scenario, README
5. Phase PR                            -> verify: fmt, clippy, all tests clean; PR lists every D-number
```

## Step files

- Step 1: [`interleave record` skeleton](phase3/step1-skeleton.md)
- Step 2: [HTTP proxy, one request at a time](phase3/step2-http-proxy.md)
