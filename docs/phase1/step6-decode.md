# Phase 1, step 6: decode statements (Query and Parse)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** For two message types from the app, the proxy reads the SQL text out of the message body: **Query** (`Q`) and **Parse** (`P`). It prints each one to stderr with a connection number. It still forwards every message unchanged. All other messages are streamed through as in step 5.

```text
$ interleave proxy --upstream 127.0.0.1:5432
interleave: conn 1: Query: SELECT 1
interleave: conn 2: Parse "": SELECT abalance FROM pgbench_accounts WHERE aid = $1
```

**Why it matters.** This is the first time the proxy *understands* something. The tracer (step 7) writes these statements to `trace.jsonl`, and the analyzer (phase 4) reads that file. The printout is temporary; step 7 replaces it.

## New words

| Word | Meaning |
|---|---|
| Simple query protocol | The app sends the whole SQL text in one Query (`Q`) message. psql uses it. |
| Extended query protocol | The app sends the SQL in a Parse (`P`) message with `$1, $2` placeholders, then the values in a separate Bind (`B`) message, then Execute (`E`). ORMs and most drivers use it. |
| Prepared statement | A Parse with a name, for example `"s1"`. The app can execute it many times with only Bind and Execute. |
| C string | Text followed by one zero byte (`\0`) that marks the end. Postgres uses it for SQL and names. |

## The two formats (from the protocol docs)

```text
Query  'Q' [len] [SQL text]\0
Parse  'P' [len] [statement name]\0 [SQL text]\0 [count: i16] [count x type id: i32]
```

Source: https://www.postgresql.org/docs/16/protocol-message-formats.html

## Decisions in step 6

**A. Decode the SQL by hand (about 40 lines), not with the `pgwire` crate. This argues against a settled decision (D-006), so I need your call.**

I tested `pgwire` 0.42.1 (with default features off) on three inputs before I recommend anything:

| Input | pgwire result |
|---|---|
| Valid `Query "SELECT 1"` | `Ok(Query { query: "SELECT 1" })`. Fine. |
| Query with a non-UTF-8 byte (LATIN1 `é` = `0xe9`) | `"'�'"`: it replaces the byte. Acceptable. |
| A Parse cut short (no parameter count at the end) | **It panics:** `advance out of bounds: the len is 0 but advancing by 2`. |

Why the panic matters: the bytes come from the network. AGENTS.md says no panics on network bytes. A panic would kill the connection's task and its client. Its Parse decoder calls `buf.get_u16()` with no length check. We would have to check every length ourselves *before* calling it, which is the same work as decoding by hand.

Other costs of `pgwire`: 26 crates (with default features off), and it decodes from a `BytesMut` buffer with the header in it, so we copy the frame into its buffer type first.

What we lose by hand decoding: later we decode more types (Bind, Execute, ReadyForQuery, ErrorResponse, CommandComplete). Each one is small (a few fixed fields and C strings), and each one gets unit tests for short and bad input.

- **Recommended:** hand decoding, with a length check on every field. Add a new entry that supersedes the `pgwire` part of D-006, and update the stack line in AGENTS.md and PROJECT.md.
- **Option 2:** use `pgwire`, and check lengths ourselves before each call. Follows the settled stack, but we write the checks anyway and depend on its internals not to panic.
- **Option 3:** use `pgwire` and catch panics with `catch_unwind`. Rejected: panics as error handling are fragile, and a panic in an async task is hard to contain cleanly.

**B. Decode only Query and Parse in this step.** These two carry all SQL text. Bind and Execute come later, when the tracer needs "which prepared statement ran, and when".

- A problem to flag now, for step 7: with prepared statements (`pgbench -M prepared`, and many ORMs), the app sends Parse **once** and then only Bind and Execute. If the trace records only Parse, a statement that runs 1,000 times appears once. The analyzer needs every run. So step 7 must also decode Execute and keep a map per connection: statement name to SQL. I list it here so it is not a surprise.

**C. Buffer the body only for Query and Parse, up to 16 MiB. Forward first, then decode the copy.**
- To read the SQL, the proxy needs the whole body. It reads the body into a buffer, writes the header and body to Postgres, then decodes the buffer. All other types still stream (D-035).
- Forward first: a decode bug cannot change or delay what Postgres gets. Postgres, not the proxy, judges whether the message is valid.
- The 16 MiB limit stops one huge message from using huge memory. A bigger Query or Parse is streamed through and not decoded, with a stderr note. Very few apps send SQL text over 16 MiB (big `IN (...)` lists can reach a few MB).
- Rejected: no limit. Postgres accepts messages up to 1 GB, so one client could make the proxy hold 1 GB.

**D. A decode error prints a note and the connection goes on.** The proxy is a passthrough first. If it cannot understand a message, it still forwards it. Postgres sends the client a real error if the message is bad.

**E. SQL text is converted to a Rust `String` with `from_utf8_lossy`.** A byte that is not valid UTF-8 becomes `�`. Postgres apps almost always use UTF-8 (`client_encoding` defaults to the database encoding, usually UTF8). The analyzer (phase 4) needs UTF-8 anyway, because `pg_query` parses UTF-8.

**F. Each connection gets a number (1, 2, 3, ...) from a counter at accept time.** Stderr lines and, later, trace lines say which connection a statement came from. The counter is an `AtomicU64` (a number that many threads can add to safely, without a lock).

**G. Decoding happens only in the app-to-Postgres direction.** The frame loop gets a flag for its direction. Postgres-to-app stays streaming only until the gate needs ReadyForQuery (phase 5).

## Step 6 check
1. Unit tests for the decoder: valid Query, valid Parse (named and unnamed, with and without parameter types), and **every truncated version** of both (cut at each byte). No panic; each short input returns an error.
2. Unit test: a body over 16 MiB is forwarded unchanged and not decoded.
3. By hand: psql `SELECT 1` prints a Query line; `pgbench -M extended -t 5` prints Parse lines with `$1`; `pgbench -M prepared` prints each Parse once (this shows the problem in B).
4. All earlier tests pass. fmt, clippy, test clean.
5. Not in this step: the automatic end-to-end check "decoded SQL equals sent SQL" (from D-035). It needs the statements to leave the proxy somewhere a test can read them, which is step 7's tracer.

## DECISIONS.md entries this step adds
D-039 (hand decoding; supersedes the `pgwire` part of D-006, if you agree), D-040 (decode only Query and Parse; Execute in step 7), D-041 (buffer Q/P up to 16 MiB, forward first, then decode), D-042 (decode errors do not close the connection; lossy UTF-8), D-043 (connection numbers).

## Step 6 result (2026-11-01)
- **Decision A:** Raghav chose hand decoding (D-039). AGENTS.md and PROJECT.md stack lines are updated, and D-006's status line notes the change.
- **Decoder unit tests (8, in `src/decode.rs`):** valid Query; Parse unnamed and named with 2 parameter types; every truncation of 3 test messages (each cut at every byte) is an error with no panic; extra bytes and a negative type count are errors; a LATIN1 byte becomes `�`; only Q and P up to 16 MiB are decoded.
- **Frame tests (3 new):** Query, Parse, a bad Query and a Bind pass through byte for byte with decoding on (reads of 1, 3 and 4096 bytes). A 16 MiB + 1 byte Query streams through unchanged. A stream that ends inside a decoded body is an error.
- **By hand, through the proxy:**
  - psql `SELECT 1` printed `conn 1: Query: SELECT 1`.
  - `pgbench -M extended -t 2` printed 7 Parse lines per transaction, for example `Parse "": UPDATE pgbench_accounts SET abalance = abalance + $1 WHERE aid = $2;`.
  - `pgbench -M prepared -t 50` printed only 7 Parse lines (`P_0` to `P_6`) for 50 transactions. This confirms problem B: step 7 must follow Execute.
- All 33 tests pass. fmt and clippy clean.
- Change from the plan: the connection counter is a plain `u64`, not an `AtomicU64`, because only the accept loop changes it (D-043).
