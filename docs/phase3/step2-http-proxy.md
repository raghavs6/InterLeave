# Phase 3, step 2: the HTTP proxy, one request at a time

Part of the phase 3 plan: [`../phase3-plan.md`](../phase3-plan.md). Decisions: D-078, D-079, D-080, D-081 in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** `interleave record` now runs two proxies in one program. The HTTP proxy (new, `src/http.rs`) sits in front of the app. It passes every request to the app and every answer back, and it lets only one request be at the app at a time. The SQL proxy behind the app is unchanged. Statements are not tagged with a request yet; that is step 3.

**Why it matters.** Step 3 tags each statement with "the request that holds the turn now". That tag is only right if exactly one request is at the app at a time. This step builds and proves that rule.

## New words

| Word | Meaning |
|---|---|
| Body | The data after the headers of an HTTP request, for example `{"src": 1, "dst": 2, "amount": 50}`. It can be empty. |
| Keep-alive | One TCP connection carries many requests, one after another. |
| Chunked body | A body sent in pieces, each with its own length, when the sender does not know the total length up front. |
| Hop-by-hop header | A header about one connection (for example `Connection: close`), not about the request. A proxy must not pass it on. |
| The turn | The "one at a time" lock. A request holds it while it is at the app. |
| Guard | A value that holds a lock. When the value is dropped, the lock is given back. |

## The path of one request

```text
driver ──> hyper server (one task per driver connection; keep-alive)
             │
             │ 1. read the whole body (Limited, --max-body)     too big ──> 413, app never sees it
             │ 2. take the turn  (tokio Mutex)                   other requests wait here
             │ 3. send to the app (hyper-util pooled client)     unreachable ──> 502
             │    read the app's whole answer
             │ 4. drop the guard: the turn is free
             v
driver <── the answer (hop-by-hop headers removed, new Content-Length)
```

## Design decisions

- **hyper, hyper-util, http-body-util (D-078).** You chose option 1 of P3-D. In hyper 1.x the core crate parses and writes HTTP. `hyper-util` has the parts that tie it to Tokio: `TokioIo` (turns a Tokio socket into something hyper can read), `TokioExecutor` (lets hyper spawn tasks) and the pooled `Client`. `http-body-util` has the body helpers: `collect()` reads a whole body, `Limited` stops at a byte limit, `Full` is a body that is already in memory.
- **Read the whole body, up to 1 MiB (D-079).** You chose option 1 of P3-F. `Limited::new(body, max).collect()` fails with `LengthLimitError` when the body is too big, and the proxy answers 413.
- **The turn is a `tokio::sync::Mutex<()>` (D-080).** The lock holds no data: `()` is "nothing". We use it only for "one at a time". Why tokio's Mutex and not `std::sync::Mutex`? We hold the guard across `.await` (while the app works). A std guard there would block a whole runtime thread, and the compiler refuses it in a spawned task because a std guard is not `Send`.
- **The guard frees the turn on every path (D-080).** The guard is a local variable. If the driver hangs up, hyper drops the request's future, the guard is dropped with it, and the turn is free. No line of code has to "remember" to unlock.
- **Read the whole answer before giving back the turn (D-080).** So the app has finished all its work for this request (including its SQL) before the next request goes in.
- **One signal stops both halves (D-080).** `main` makes a `watch` channel. When SIGINT or SIGTERM comes, the SQL side's shutdown sends on it, and the HTTP side, which waits on `changed()`, stops too.

## The check (written first)

`tests/record_http.rs` uses a tiny test app written with hyper. It echoes what it got and counts how many requests it serves at the same moment. No Python, no Postgres.

1. `requests_and_answers_pass_through_unchanged`: a GET with a query and a custom header; a POST with a JSON body; a POST with a chunked body. The app sees the same method, path, header and body; the driver sees the app's header.
2. `one_connection_carries_many_requests`: two requests on one connection (keep-alive).
3. `a_body_over_the_limit_gets_413_and_never_reaches_the_app`: 11 bytes with a limit of 10 gets 413; exactly 10 bytes works.
4. `an_app_that_is_down_gives_502_and_frees_the_turn`: two requests in a row both get 502 (the 2nd would hang if the 1st kept the turn).
5. `requests_reach_the_app_one_at_a_time`: 5 requests at once to `/slow` (100 ms). Direct to the app: more than 1 at once (this shows the check can see an overlap). Through the proxy: exactly 1.
6. `vulnshop_answers_through_the_record_http_proxy`: vulnshop behind the record proxy: `/health` 200, the 1st `/redeem?code=SAVE10` 200, the 2nd 409, and 11 statements in the SQL trace.
7. `record_runs_the_sql_proxy` (from step 1): the real binary now also starts the HTTP half, and one SIGINT stops both.

## Result

- `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`: clean. `cargo test`: 74 tests pass, against Postgres 16.
- **Broken on purpose:** with the turn removed (`let turn = ();`), test 5 failed: `left: 5, right: 1`. With `Transfer-Encoding` no longer removed, test 1 still passed: hyper's client sets its own framing for a `Full` body. The unit test `hop_by_hop_headers_are_removed_and_others_kept` covers the header list directly.
- **Latency (you asked):** localhost, release build, a tiny Python app, 1,000 keep-alive GETs, 5 repeats. Direct: p50 104 to 120 us. Through record mode: p50 164 to 194 us, so about 70 us added at p50. p99 varied too much between repeats to state a number. A first try with Python's `http.server` showed 44 ms for both, direct and proxied: that server writes headers and body in two packets and hits the 40 ms delayed-ACK wait. Writing the answer in one piece fixed it. The proxy was not the cause.
- **Environment note:** the test Postgres stopped once during the session with nothing in its log; after a restart all tests passed.
