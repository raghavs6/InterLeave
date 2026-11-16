# Phase 1, step 4: startup phase (answer `N` to SSLRequest)

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** Before the copy starts, the proxy reads the first message the app sends. It handles three cases itself, then starts the plain byte copy from step 2.

```text
app connects
   │
   v
read first message: [length: 4 bytes][code: 4 bytes][rest]
   │
   ├─ code 80877103 SSLRequest    ─> proxy answers "N" (no TLS), read the next message again
   ├─ code 80877104 GSSENCRequest ─> proxy answers "N" (no GSS encryption), read again
   ├─ code 80877102 CancelRequest ─> connect to Postgres, forward it, close
   ├─ code 196608   StartupMessage (protocol 3.0, or 3.x) ─> connect to Postgres, forward it,
   │                                                        then copy both ways (step 2)
   └─ anything else (for example a TLS hello, first byte 0x16) ─> print an error, close
```

## New words

| Word | Meaning |
|---|---|
| TLS | Encryption for a TCP connection (the "S" in HTTPS). With TLS on, the proxy sees only scrambled bytes. |
| SSLRequest | An 8-byte message that asks "can we switch to TLS?". The server answers one byte: `S` (yes) or `N` (no). |
| StartupMessage | The first real message. It says the protocol version and the user and database names. |
| CancelRequest | A message on a *new* connection that says "stop the query on connection X". psql sends it when you press Ctrl-C. |
| BackendKeyData | A message Postgres sends at login: the server's process id and a secret key. The client uses them later in a CancelRequest. |

**Why it matters.** Many clients ask for TLS first. If Postgres says `S`, the rest of the connection is encrypted, and steps 5 to 7 cannot read the SQL. So the proxy must answer the TLS question itself, and say no. (Settled: "MVP declines TLS".)

**What I checked already (hex dump, real psql 16).** I ran a tiny fake server and printed the first bytes psql sends:
`00 00 00 08 04 d2 16 2f`. That is length 8 and code `0x04d2162f` = 80877103, the SSLRequest. After I answered `N`, psql sent `00 00 00 3f 00 03 00 00 user\0postgres\0database\0postgres\0...`: length 63, protocol 3.0, then the settings. This matches the protocol docs: https://www.postgresql.org/docs/16/protocol-message-formats.html

## Decisions in step 4

**A. Answer `N` to SSLRequest *and* to GSSENCRequest.** GSSENCRequest is the same question for Kerberos encryption. libpq sends it first when the machine has Kerberos tickets. If we only handled SSLRequest, those users would fail.

**B. Read these 8-byte headers by hand. Do not add the `pgwire` crate yet.**
- Why: the startup phase is two integers. Named constants and `read_exact` are about 40 lines and easy to read. `pgwire` is built for writing Postgres *servers*; it is a big crate, and we would use 1% of it here.
- We decide about `pgwire` in step 6, where we decode real messages (Query, Parse) and it can save real work.
- Rejected: `pgwire` now. Adds a large dependency before it pays off.

**C. Connect to Postgres only after the first real message.** Today the proxy connects upstream at once. After this step, it first finishes the TLS question. So a client that only asks about TLS and leaves never opens a Postgres connection, and the SSLRequest test needs no Postgres.

**D. Forward the StartupMessage and the CancelRequest byte-for-byte.** We do not rebuild them.
- Cancel works with no extra code. The proxy uses one Postgres connection per app connection (D-022), and it passes BackendKeyData through unchanged. So the app's cancel key is the real server's key, and Postgres accepts it.
- Rejected: parse the user and database now. Nothing uses them yet. The tracer may want them in step 7.

**E. Limit the first message to 10,000 bytes, the same limit as Postgres.** Postgres rejects bigger startup packets (`MAX_STARTUP_PACKET_LENGTH` = 10000). Without a limit, a bad length like 2 GB would make the proxy try to allocate 2 GB.

**F. A TLS hello sent directly (Postgres 17 `sslnegotiation=direct`) is closed with a clear error.** The first byte is `0x16`, not a length. We do not support TLS, so we close. Clients use this mode only when told to.

**G. Known gap (step 9):** a client that connects and never sends anything keeps one task waiting forever. Step 9 adds a startup timeout with the other timeouts.

## Step 4 check
1. New test: a raw TCP client sends SSLRequest and reads back exactly `N`. No Postgres needed.
2. New test: psql with `sslmode=require` through the proxy fails with "server does not support SSL". This proves the proxy, not Postgres, answered.
3. By hand: turn TLS on in the test Postgres (self-signed cert). Without the proxy, `pg_stat_ssl` says `ssl = t`. Through the proxy it says `ssl = f`. This proves the bytes after the proxy are plain.
4. New test: start `SELECT pg_sleep(30)` with psql, send it SIGINT (what Ctrl-C does), and check that psql prints "canceling statement due to user request" within a few seconds.
5. Step 3 tests still pass. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-030 (decline SSL and GSS encryption in the proxy), D-031 (hand-read startup headers; pgwire decision waits for step 6), D-032 (connect upstream after the startup message; forward startup and cancel unchanged), D-033 (10,000-byte startup limit; close on direct TLS). (Renumbered from D-029 to D-032: D-029 is now the one-file-per-step decision.)

## Step 4 result (2026-10-28)
- **No Postgres needed (new `tests/startup.rs`):** SSLRequest gets exactly `N`. GSSENCRequest gets `N`. GSSENC then SSL gets `NN`. A 2 GB length and a direct TLS hello are both closed with no reply.
- **TLS proof by hand.** I turned TLS on in the test Postgres (self-signed cert) and ran `SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid()`:
  - direct to Postgres: `t | TLSv1.3`
  - through the old step 3 proxy: `t | TLSv1.3` (the bytes after the proxy were encrypted)
  - through the new proxy: `f` (plain bytes, readable in steps 5 to 7)
- **psql `sslmode=require`** through the proxy fails with "server does not support SSL", while the same psql direct to Postgres (TLS on) succeeds. So the proxy, not Postgres, answered. Note: this test only proves that when the test Postgres has TLS on; with TLS off, Postgres would also say no.
- **Cancel:** psql runs `SELECT pg_sleep(30)`, gets SIGINT after 1 s, and prints "canceling statement due to user request". The test finishes in about 1 s.
- Step 3 tests still pass (psql `SELECT 1`, pgbench 400/400). fmt, clippy, all 14 tests clean.
