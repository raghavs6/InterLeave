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

## Status

Done. The teaching brief is in the project files, not the repo (D-101). From D-089 on, the phase's remaining choices were made together once, then built without per-step stops; the step notes below cover steps 1 and 2 only.

| Choice | Decision |
|---|---|
| One program, shared request number | D-076 |
| HTTP crates | D-078: hyper, hyper-util, http-body-util |
| Request bodies | D-079: whole body, 1 MiB, 413 |
| The turn | D-080: tokio Mutex, held until the whole answer is read |
| Where each request's SQL lives | D-090: only in the trace, `request` field |
| SQL outside a request | D-091: `null`, counted |
| Login headers | D-092: kept, with a warning |
| YAML crate | D-093: `yaml_serde` |
| When the scenario is written | D-095: after each request, temp file + rename |

## Step files

- Step 1: [`interleave record` skeleton](phase3/step1-skeleton.md)
- Step 2: [HTTP proxy, one request at a time](phase3/step2-http-proxy.md)
