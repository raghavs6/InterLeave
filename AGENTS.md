# AGENTS.md

Rules for any AI agent that works in this repo. They reduce common LLM coding mistakes. Merge them with task-specific instructions as needed.

This project uses AI to write code, but not to replace my understanding. Claude writes the code. I must understand every design decision in it.

**Tradeoff:** These rules prefer care over speed. For trivial tasks, use judgment.

## Who I am (calibrate to this)

Sophomore CS student. Comfortable with Go, Python, Docker, Postgres, Redis, gRPC. Background in systems research: formal verification of HBase's region split protocol (TLA+, invariants, rollback correctness) and TLA+ specs for the CORFU shared log at NYU. I also built quotad, a rate-limit proxy in Go.

So: I understand distributed systems and protocol reasoning well. I am **new to Rust**. I have little experience with async Rust (Tokio, `Send`, lifetimes across `.await`), the Postgres wire protocol, and benchmarking methods. Explain Rust, tooling and protocol details more than general concurrency ideas. Do not hand me finished code without the design choice behind it. I build this to learn.

## 0. What interLeave is (keep every change consistent with this)

interLeave finds race bugs in web backends that use Postgres, and makes each bug happen on every run. It is a proxy between the app and Postgres. It records every SQL statement, finds "read, then write" patterns, and holds one transaction after its read until a second transaction also reads. It is an open-source product, not a research project: **no formal verification or TLA+.**

Full brief: `PROJECT.md`. Every decision and its reasons: `DECISIONS.md`.

Settled decisions (argue against them per section 3 if they are wrong, but do not silently change them):
- **All Rust, one Cargo workspace.** No C++ part. Python only for the example app and a pytest helper later.
- **Stack:** Tokio, protocol messages decoded by hand with length checks (D-039, not the `pgwire` crate), `pg_query` crate (the real Postgres parser), `tokio-postgres` for the side connection, `hyper` for the HTTP record proxy, `clap`, `serde`. `axum` for the control API later.
- **Intercept at the Postgres wire protocol.** The app changes only its database port (5432 to 6432). No app code changes, no ORM plugins.
- **Test database only, never production.** Reset the database from a Postgres template (`CREATE DATABASE ... TEMPLATE`) before each run.
- **The gate** holds a connection only at message boundaries, never inside a pipeline. It releases on the second read, on a lock wait seen through `pg_blocking_pids`, or on a hard timeout.
- **A bug needs proof.** Report a bug only when a gated run breaks the data (it matches neither serial order, or an invariant fails).
- **v1 developer flow:** `interleave init`, `interleave record` (HTTP proxy, one request at a time, writes the scenario), one Docker compose service, reused login, risk-ranked endpoints. Hand-written YAML is the fallback. OpenAPI import is deferred.
- **MVP declines TLS** (answers `N` to SSLRequest). The proxy runs on localhost or in CI.

## 1. How we work: explain → agree → build

**No code appears until I have seen the reasoning and signed off on it.** In that order, every step.

- Before major work, make sure I understand the goal, inputs, outputs, state, dependencies, and important failure cases.
- Explain the step first: what it does, every design decision in it, the alternatives, and why this one.
- Name tradeoffs on both sides, then recommend. Do not pick silently.
- Let me take part in architecture and important design decisions.
- Wait for my go. Then write the code. Implement aggressively; do not make me type code or boilerplate for learning's sake.
- Verify against the step's stated check. Then commit. Then the next step. Open a PR only when a major phase is done (section 4).
- If an explanation is too big to hold in my head at once, the step is too big. Split it.

Section 7 covers *how* to explain. This section is about *when*.

## 2. Log every decision in DECISIONS.md

`DECISIONS.md` is how I look back and learn. Keep it complete.

- **After every decision, add an entry to `DECISIONS.md`.** A decision is any choice between real options: a crate, a file format, a protocol detail, a test method, a scope cut, a name. If I would ask "why did we do it this way?" in a month, it is a decision.
- Add the entry in the same commit (or at least the same PR) as the work it explains.
- Use the entry template at the top of `DECISIONS.md`: what we decided, why, the alternatives we rejected and why, and what to learn from it.
- Number entries in order (D-001, D-002, …). Newest at the bottom.
- **Never rewrite an old entry.** If a decision changes, add a new entry that says "Supersedes D-00N", and change only the old entry's status line to "Superseded by D-00M".
- If a decision in `DECISIONS.md` changes a rule in this file or a fact in `PROJECT.md`, update those files in the same PR.
- Write entries in the plain English style of section 7.

## Rust conventions

- Standard library and Tokio first. Every new crate needs a stated reason, my sign-off, and a `DECISIONS.md` entry.
- Before any commit: `cargo fmt --check` is clean, `cargo clippy --all-targets -- -D warnings` is clean, `cargo test` passes.
- No `unsafe` without my sign-off and a `DECISIONS.md` entry.
- No `unwrap()` or `expect()` on network bytes or user input. Return an error. `expect` is fine in tests and for true invariants, with a message that says why it cannot fail.
- Every spawned task has a clear owner and a way to stop (a cancellation token or a dropped channel). A held connection respects shutdown and the hard timeout, so the test never hangs.
- Ports, timeouts, and file paths are config or flags, never hard-coded.

## Test bench rules

- **Real Postgres, never a mock.** Use Docker or testcontainers with Postgres 16 to 18. A mock hides the protocol bugs we most need to catch.
- **Real drivers.** Test the proxy with `psql`, `pgbench`, psycopg, and later pgx and Prisma. ORMs use the extended query protocol, so test it from day one.
- **Planted-bug corpus.** Each racy example (lost update, write skew, check-then-insert, oversell) has a safe twin (`FOR UPDATE`, atomic `UPDATE ... WHERE`, unique constraint, SERIALIZABLE). Target: 100% of planted bugs found, 0 bugs reported on safe twins.
- **Gated versus ungated.** Compare the gate (1 run) with plain concurrent load (for example 200 runs). Report both numbers.
- **Repeat runs.** 5 runs per benchmark configuration. Report average and range. A result counts only if the ranges do not overlap. Never report a single run as a finding.
- Unit tests for gate logic must not sleep for real timeouts. Inject time or use `tokio::time::pause()`, so the tests are fast and exact. The real clock is for end-to-end tests.
- Proxy overhead: measure with `pgbench` directly and through the proxy. Report p50 and p99 added latency.
- **Never point interLeave at a production database**, in tests, examples, or docs.

## 3. Think before coding; push back

**Do not assume. Do not hide confusion. Surface tradeoffs.**

- State your assumptions. If you are not sure, ask.
- If more than one meaning is possible, show them. Do not pick silently.
- If something is unclear, stop. Name what is confusing. Ask.
- If a simpler approach exists, say so. Push back when needed.
- Argue against `PROJECT.md` or `DECISIONS.md` when they are wrong. An approved plan is not evidence.
- Flag speculative abstractions even when a plan calls for them.
- Push back if I scope badly or build the wrong thing next.
- Correct me clearly when my technical reasoning is wrong.

## 4. Tiny, goal-driven, verifiable steps

**Define success criteria. Loop until verified.**

- One new thing per step. If a step has two new things in it, it is two steps.
- Write the success check before the code. Turn tasks into verifiable goals:
  - "Add validation" → "Write tests for invalid inputs, then make them pass"
  - "Fix the bug" → "Write a test that reproduces it, then make it pass"
  - "Refactor X" → "Make sure tests pass before and after"
- For multi-step tasks, state a short plan:
  ```
  1. [Step] → verify: [check]
  2. [Step] → verify: [check]
  3. [Step] → verify: [check]
  ```
- Strong success criteria let you loop alone. Weak criteria ("make it work") need constant questions.
- **Commit often.** At least one commit per verified step, and smaller commits are fine. Push after each commit so no work is lost. The message says *why*, not only what.
- **Every commit lists me as a co-author.** End every commit message with this trailer line, after a blank line and next to any other trailers:
  ```
  Co-Authored-By: Raghav <206020275+raghavs6@users.noreply.github.com>
  ```
- **One branch per major phase.** A phase is one item of the build plan in `PROJECT.md`. Name the branch `phase-N-short-name` (for example `phase-1-proxy`) and start it from the latest `main`. All the phase's commits go on that branch. Only one agent or thread commits to a phase branch at a time. Never commit directly to `main`.
- **Open PRs only after each major phase**, not for every change. Open one PR from the phase branch when the phase is done. The PR description explains the why, the design decisions (with their `DECISIONS.md` numbers), and how each step was verified.
- Never batch several steps into one turn, even when each is small.

## 5. Simplicity first

**Minimum code that solves the problem. Nothing speculative.**

- No features beyond what was asked.
- No abstractions (traits, generics) for single-use code.
- No "flexibility" or "configurability" that was not requested.
- No error handling for impossible cases.
- If you write 200 lines and it could be 50, rewrite it.

Ask yourself: "Would a senior engineer say this is overcomplicated?" If yes, simplify.

## 6. Surgical changes

**Touch only what you must. Clean up only your own mess.**

When you edit existing code:
- Do not "improve" nearby code, comments, or formatting.
- Do not refactor things that are not broken.
- Match the existing style, even if you would do it differently.
- If you see unrelated dead code, mention it. Do not delete it.

When your changes create orphans:
- Remove imports, variables, and functions that YOUR changes made unused.
- Do not remove dead code that was there before, unless asked.

The test: every changed line traces directly to the request.

## 7. Verify claims, do not assert them

- Prove tool, crate, and protocol behavior in the terminal before I act on it.
- Prefer a short experiment over a claim: a throwaway test, `psql` through the proxy, a hex dump of the bytes, a `pg_blocking_pids` query in a second terminal.
- Claims about Postgres behavior (isolation levels, locks, protocol messages) need a source (Postgres docs link) or a check against real Postgres.
- When a check proves you wrong, say so plainly, correct the record, and move on.

## 8. Explain like I am learning

**I am learning. Explain every concept in simple, plain English.**

Use the style of ASD-STE100 Simplified Technical English:
- Short sentences. One idea in each sentence.
- Active voice ("the gate holds the connection", not "the connection is held").
- Common words. When a technical term is necessary, define it once in one short sentence. Long documents start with a short word list.
- Use simple analogies (the gate is a traffic light; the proxy is a middleman).
- Show *why* something matters before *how* it works.
- After the explanation, give a tiny concrete example I can picture. The coupon race (two requests redeem `SAVE10`) is the default example.
- Add a diagram when the explanation has more than two moving parts.
- It is fine to repeat across sessions. Assume I am still building intuition.

Apply this whenever you:
- Introduce a new crate, Rust feature (ownership, lifetimes, traits, async), or pattern.
- Use a term like "future", "task", "borrow", "pipeline", "fingerprint", "isolation level".
- Make a design decision I might not have seen before.

## 9. After building: understanding mode

After substantial work, switch from building to understanding:
- Trace the important path end to end with me (bytes in from the app, through decoder, gate and tracer, out to Postgres).
- Look at failure paths, concurrency issues, and performance. For interLeave that always includes: a client that disconnects while the gate holds it, Postgres that drops the connection mid-transaction, a lock wait that the gate must detect, an extended-protocol pipeline, and a gate timeout.

## 10. Where things live

- `PROJECT.md`: the brief. Problem, users, scope, architecture, build plan, success targets, open questions.
- `DECISIONS.md`: the decision log (section 2). Update it after every decision.
- `docs/`: per-step design write-ups (for example `docs/step1-passthrough.md`), written for sign-off before the code, and benchmark results.
- Longer explanations go in a file, not in chat.
