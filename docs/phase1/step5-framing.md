# Phase 1, step 5: message framing

Part of the phase 1 plan: [`../phase1-plan.md`](../phase1-plan.md). Decisions are logged in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** After login starts, the proxy stops copying bytes blindly. It cuts the byte stream into whole Postgres messages ("frames") and forwards each frame unchanged. The bytes that reach Postgres stay exactly the same. But now the proxy knows where each message starts and ends.

**Why it matters.** Two later parts need message boundaries:
- **The tracer (steps 6 and 7)** must find the Query and Parse messages to read their SQL.
- **The gate (phase 5)** may hold a connection only *between* messages, never in the middle of one (settled rule). So the proxy must know where the boundaries are.

Today, `copy_bidirectional` moves chunks of bytes. A chunk can hold half a message, or three messages. The proxy cannot tell.

## New words

| Word | Meaning |
|---|---|
| Frame | One whole message: `[type: 1 byte][length: 4 bytes][body]`. The length counts itself and the body, not the type byte. |
| Type byte | One letter that says what the message is. For example `Q` = simple Query, `P` = Parse, `Z` = ReadyForQuery. |
| Stream | Bytes that arrive in pieces of any size. TCP does not keep message edges, so the reader must find them. |
| Buffered reader | A wrapper that reads a big piece from the socket once and hands out small parts. It avoids one system call per tiny read. |

## The format (example)

`psql -c 'SELECT 1'` sends this simple Query message (from the protocol docs, and we confirm it with a hex dump in this step):

```text
51             'Q'  type byte
00 00 00 0d    13   length = 4 (itself) + 9 (body)
53 45 4c 45 43 54 20 31 00    "SELECT 1\0"  body
```

The frame loop, for each direction:

```text
loop:
  read 5 bytes: type + length          (if the stream ends here: clean close)
  check: length >= 4
  write the 5 header bytes to the other side
  copy exactly (length - 4) body bytes to the other side, in chunks
```

## Decisions in step 5

**A. Frame both directions, not only app to Postgres.**
- The tracer mostly needs app-to-Postgres (the SQL). But the gate needs to see Postgres's answers too, for example ReadyForQuery (`Z`), which says "the statement is done, and here is the transaction state". Framing both now keeps the two directions the same code.
- Rejected: frame only app-to-Postgres now. Less work today, but the gate needs the other side soon.

**B. Stream each body through in chunks. Do not load whole messages into memory.**
- A message can be up to 1 GB (a big row or a big COPY). If the proxy read each whole body into memory first, one big row would cost 1 GB of memory and add delay.
- So the loop reads only the 5-byte header, and then copies exactly `length - 4` bytes through, piece by piece (`AsyncReadExt::take` plus `tokio::io::copy`). No allocation per message, and no size limit is needed.
- Step 6 reads full bodies only for the few message types it needs (Query, Parse), with a size limit at that point.
- Rejected: read the whole frame into a `Vec`, then write it. Simple, but memory grows with the biggest message.

**C. Write each frame out immediately. No output buffering yet.**
- Postgres clients often wait for an answer after each message. If the proxy kept messages in an output buffer "to send later", the client and Postgres could both wait forever.
- Cost: about one write system call per message. For small messages this is slower than the old byte copy. Phase 9 measures it. If it matters, we buffer output and flush whenever the input side has nothing more ready.
- Rejected: buffered output with a flush rule now. Faster, but it is a second new idea in this step, and a wrong flush rule causes hangs.

**D. One task per connection runs the two directions at the same time with `tokio::try_join!`.**
- `TcpStream::split()` gives a read half and a write half of each socket. The task runs two loops: app-read to Postgres-write, and Postgres-read to app-write. `try_join!` runs both in the same task and waits for both. If one fails, both stop.
- When one side closes cleanly, its loop tells the other socket "no more data from me" (`shutdown` of the write half), and the other loop keeps going until its side closes too. This is the same behaviour as `copy_bidirectional` (D-023).
- Rejected: two spawned tasks per connection. Then we must connect their lifetimes by hand, and the AGENTS.md rule asks for a clear owner for each task.

**E. The frame loop is a function over any reader and writer (generic), not only TCP sockets.**
- This allows a unit test with bytes in memory: feed it many frames, cut at odd places, and check that the output equals the input exactly. Real Postgres cannot easily produce "a message split across 3 TCP reads" on purpose.
- AGENTS.md says "no generics for single-use code". Here the second user is the test, and it is the strongest byte-for-byte check we can get, so I think the generic is worth it.
- Rejected: TCP-only function, tested only end to end. Simpler, but it cannot test odd cuts.

**F. A length below 4 is an error, and the connection closes.** The length counts itself (4 bytes), so less than 4 is impossible for a correct peer. Without this check, `length - 4` would underflow.

**G. Everything after the startup phase is framed, in both directions, with no exceptions.** This includes login (authentication messages are normal frames), COPY data, notices and notifications. I will confirm this in the protocol docs (https://www.postgresql.org/docs/16/protocol-overview.html) and with tests, not assume it.

## Step 5 check
1. New unit test: 50 random frames (random types and body sizes, including empty and 100 KB bodies), fed in random small pieces. The output equals the input byte for byte.
2. New unit tests: length 3 is an error; a stream that ends in the middle of a frame is an error; a stream that ends between frames is a clean close.
3. New end-to-end tests: a 10 MB row (`SELECT repeat('x', 10000000)`) and a `COPY ... FROM STDIN` / `COPY ... TO STDOUT` round trip through the proxy.
4. Hex dump of the `SELECT 1` frame matches the example above.
5. Break it on purpose (off by one in the body length): the tests fail. Then undo.
6. All earlier tests pass. fmt, clippy, test clean.

## DECISIONS.md entries this step adds
D-034 (frame both directions), D-035 (stream bodies, no whole-message buffers), D-036 (write each frame at once, measure later), D-037 (`try_join!` of two loops in one task), D-038 (generic frame loop for in-memory tests).

## Step 5 result (2026-10-28)
- **Hex dump.** `strace` on psql showed the Query it sends: `51 00 00 00 0d 53 45 4c 45 43 54 20 31 00`, the same as the example above. A unit test checks those exact bytes.
- **Unit tests (6, in `src/frame.rs`):** 50 random messages pass through byte for byte with reads of 1, 3, 5, 7 and 4096 bytes. Length 3 is an error and is not forwarded. A stream that ends inside a header or a body is an error. An empty stream is a clean close.
- **End-to-end tests:** a 10 MB row and a COPY in/out round trip pass through the proxy. All earlier tests pass. With psql, pgbench (1,600/1,600) and the 10 MB row, the proxy printed no errors.
- **Break on purpose (body length off by one): a surprise.** The 2 byte-for-byte unit tests failed, as expected. But all 6 end-to-end tests **passed**. Why: the proxy forwards bytes as they arrive, so a wrong cut does not change the bytes. Postgres still got the full query and answered. The bug showed only as an `early eof` error in the proxy's stderr, when psql closed. Lesson (D-035): framing bugs are invisible end to end. The unit tests guard them now. Step 6 adds an end-to-end guard: the SQL the proxy decodes must equal the SQL psql sent.
- One deviation from the plan: I used `tokio::io::copy_buf`, not `tokio::io::copy`, because `copy` allocates an 8 KB buffer on every call (D-035).
