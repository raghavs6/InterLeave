//! Message framing after the startup phase.
//!
//! Every message, in both directions, is `[type: u8][length: u32][body]`, big-endian,
//! where the length counts itself and the body but not the type byte. See
//! <https://www.postgresql.org/docs/16/protocol-overview.html#PROTOCOL-MESSAGE-CONCEPTS>.

use std::io;

use std::pin::Pin;
use std::task::Poll;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter,
};

use crate::decode;
use crate::gate::{self, Arrival, BackendPid, Gate};
use crate::locks;
use crate::trace::{self, CurrentRequest, Event, TraceSender};
use crate::track::{Run, Tracker};

/// Which way a frame loop forwards. Only app messages carry SQL (D-040).
pub enum Direction {
    /// App to Postgres, on the connection with this number (D-043).
    /// Each statement run goes to the tracer through `trace`.
    /// `current` names the record-mode request being served now (D-090).
    /// `gate` is set only under `interleave attack` (D-111); `pid` is this
    /// connection's backend pid, for the lock watcher (D-115).
    FromApp {
        conn: u64,
        trace: TraceSender,
        current: CurrentRequest,
        gate: Option<Gate>,
        pid: BackendPid,
    },
    /// Postgres to app. The backend pid from BackendKeyData goes to `pid`.
    FromServer { pid: BackendPid },
}

/// Largest BackendKeyData body we read whole: a 4-byte pid and a key of at
/// most 256 bytes (protocol 3.2). A bigger one is forwarded unread.
const MAX_KEY_DATA_BODY: u64 = 4 + 256;

/// Forward whole messages from `reader` to `writer`, unchanged, until `reader` ends.
///
/// Reads only the 5-byte header of each message and streams the body through in
/// pieces, so a 1 GB row never sits in memory. On a clean end (between messages),
/// shuts down `writer` so the other side sees the close too.
///
/// Output is buffered, and the buffer is flushed whenever the input has no
/// more bytes ready, and before a hold. So the messages of one burst (all the
/// rows of one answer) leave in one write system call, and a message never
/// waits in the buffer while the proxy waits for input (D-134, supersedes D-036).
///
/// From the app, Query, Parse, Bind and Execute bodies up to 16 MiB are read whole,
/// forwarded, and then decoded, so a decode problem never changes what Postgres
/// gets (D-041). A `Tracker` follows prepared statements and reports each run (D-045).
///
/// Generic over the reader and writer so tests can feed bytes from memory (D-038).
pub async fn forward_frames<R, W>(
    reader: &mut R,
    writer: &mut W,
    direction: Direction,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(writer);
    let mut header = [0u8; 5];
    let mut tracker = Tracker::default();
    // The next app message starts a batch: nothing was sent yet, or the last
    // message was a Query or a Sync. The gate holds only here (D-116).
    let mut batch_start = true;
    let result = async {
        loop {
            // Nothing more to read right now: send what is buffered before we
            // wait, or both sides could wait on each other forever.
            match input_ready(reader).await {
                Ok(true) => {}
                Ok(false) => writer.flush().await?,
                // A reset between messages is a clean close (D-057).
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    writer.flush().await?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
            // A stream that ends before a new message starts is a clean close.
            // A reset there is one too: the peer left between messages, and only
            // the timing of unread bytes decides if its kernel sends FIN or reset (D-057).
            match reader.read(&mut header[..1]).await {
                Ok(0) => {
                    writer.shutdown().await?;
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    // What came before the reset still goes out, as it did
                    // before the output buffer.
                    writer.flush().await?;
                    return Ok(());
                }
                Ok(_) => {}
                Err(e) => return Err(e),
            }
            read_exact(reader, &mut writer, &mut header[1..]).await?;
            let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
            if length < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "message type {:?} has length {length}, below 4",
                        header[0] as char
                    ),
                ));
            }
            let body = u64::from(length - 4);
            if let Direction::FromServer { pid } = &direction
                && header[0] == decode::BACKEND_KEY_DATA
                && body <= MAX_KEY_DATA_BODY
            {
                // Capped just above, so this allocation is small.
                let mut buf = vec![0u8; body as usize];
                read_exact(reader, &mut writer, &mut buf).await?;
                if let Some(found) = decode::backend_pid(&buf) {
                    pid.store(found, std::sync::atomic::Ordering::SeqCst);
                }
                writer.write_all(&header).await?;
                writer.write_all(&buf).await?;
                continue;
            }
            if let Direction::FromApp {
                conn,
                trace,
                current,
                gate,
                pid,
            } = &direction
                && decode::is_tracked(header[0])
            {
                let starts_batch = std::mem::replace(&mut batch_start, header[0] == decode::QUERY);
                if body <= decode::MAX_DECODE_BODY {
                    // Capped at 16 MiB just above, so this allocation is bounded.
                    let mut buf = vec![0u8; body as usize];
                    read_exact(reader, &mut writer, &mut buf).await?;
                    let message = decode::decode(header[0], &buf);
                    // Hold here, before anything of this batch is forwarded, if this
                    // connection is the first copy to reach the hold point (D-111).
                    if let (Some(gate), true, Ok(message)) = (gate, starts_batch, &message)
                        && let Some(sql) = tracker.sql_ahead(message)
                        && let Arrival::Wait(waiter) = gate.arrive(*conn, sql)
                    {
                        // Earlier messages of this connection must not wait with it.
                        writer.flush().await?;
                        let lock_wait =
                            locks::someone_waits_on(gate.monitor.clone(), gate::pid_of(pid));
                        gate.wait(waiter, lock_wait).await;
                    }
                    // Reserve the trace line's place before forwarding, so no `.await`
                    // sits between "forwarded" and "line queued". An abort at shutdown
                    // can then never forward a statement without its line (D-061).
                    // Waits when the channel is full, so no run is lost (D-047). If the
                    // writer has stopped, close this connection: a silent gap in the
                    // trace is worse.
                    let permit = trace
                        .reserve()
                        .await
                        .map_err(|_| io::Error::other("the trace writer has stopped"))?;
                    let run = track(&mut tracker, *conn, header[0], message);
                    // Read the tag before forwarding: the request that holds the
                    // turn now is the one that sent this statement (D-076).
                    let request = trace::request_now(current);
                    writer.write_all(&header).await?;
                    writer.write_all(&buf).await?;
                    if let Some(run) = run {
                        if let Some(gate) = gate {
                            gate.ran(*conn, run.sql());
                        }
                        permit.send(Event {
                            ts_us: trace::now_us(),
                            conn: *conn,
                            request,
                            run,
                        });
                    }
                    continue;
                }
                eprintln!(
                    "interleave: conn {conn}: {:?} of {body} bytes is too big to decode",
                    header[0] as char
                );
                tracker.forget(header[0]);
            }
            if let Direction::FromApp { .. } = &direction
                && !decode::is_tracked(header[0])
            {
                batch_start = header[0] == decode::SYNC;
            }
            writer.write_all(&header).await?;
            copy_body(reader, &mut writer, body).await?;
        }
    }
    .await;
    // Whole messages read before the error still go out, as they did
    // before the output buffer. The first error is the one returned.
    if result.is_err() {
        let _ = writer.flush().await;
    }
    result
}

/// Copy `body` bytes from the reader's buffer into `writer`, with no
/// allocation per message. Not `tokio::io::copy_buf`: it flushes at the end,
/// which would undo the output buffer (D-134).
async fn copy_body<R, W>(reader: &mut R, writer: &mut W, body: u64) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut left = body;
    while left > 0 {
        if !input_ready(reader).await? {
            writer.flush().await?;
        }
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "stream ended inside a message: {} of {body} body bytes",
                    body - left
                ),
            ));
        }
        // `left` may be larger than usize on a 32-bit machine; the chunk is not.
        let n = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        writer.write_all(&chunk[..n]).await?;
        reader.consume(n);
        left -= n as u64;
    }
    Ok(())
}

/// `read_exact`, but the output is flushed before any wait for input, so a
/// whole message never sits in the buffer while the rest of the next one is
/// on its way (D-134).
async fn read_exact<R, W>(reader: &mut R, writer: &mut W, buf: &mut [u8]) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut done = 0;
    while done < buf.len() {
        if !input_ready(reader).await? {
            writer.flush().await?;
        }
        let n = reader.read(&mut buf[done..]).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

/// True if the reader has bytes ready now (buffered, or in the socket) or
/// the end to report; an error to report is returned. False if a read would
/// wait. It never waits.
async fn input_ready<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<bool> {
    // An error seen here is returned, not dropped: a buffered reader hands
    // an error out only once, and the next read would report a plain end.
    std::future::poll_fn(|cx| {
        Poll::Ready(match Pin::new(&mut *reader).poll_fill_buf(cx) {
            Poll::Ready(Ok(_)) => Ok(true),
            Poll::Ready(Err(e)) => Err(e),
            Poll::Pending => Ok(false),
        })
    })
    .await
}

/// Decode one app message, update the tracker, and return the statement run
/// it starts, if any. Notes stay on stderr (D-051).
fn track(
    tracker: &mut Tracker,
    conn: u64,
    kind: u8,
    message: Result<decode::AppMessage, String>,
) -> Option<Run> {
    let run = match message {
        Ok(message) => tracker.apply(message),
        Err(e) => {
            // A message we cannot read is still forwarded; Postgres judges it (D-042).
            tracker.forget(kind);
            Some(Err(format!("could not decode {:?}: {e}", kind as char)))
        }
    };
    match run {
        Some(Ok(run)) => Some(run),
        Some(Err(note)) => {
            eprintln!("interleave: conn {conn}: {note}");
            None
        }
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::Run;
    use tokio::io::BufReader;

    fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
        let length = u32::try_from(body.len() + 4).expect("test bodies are small");
        let mut out = vec![kind];
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    /// Forward `input` through a reader that returns at most `chunk` bytes per read,
    /// so headers and bodies are cut at odd places.
    async fn forward(input: &[u8], chunk: usize) -> (io::Result<()>, Vec<u8>) {
        forward_dir(
            input,
            chunk,
            Direction::FromServer {
                pid: BackendPid::default(),
            },
        )
        .await
    }

    /// Forward app messages with decoding on, and return the runs sent to the tracer.
    async fn forward_app(input: &[u8], chunk: usize) -> (io::Result<()>, Vec<u8>, Vec<Event>) {
        let (trace, mut events) = trace::channel();
        let direction = Direction::FromApp {
            conn: 1,
            trace,
            current: CurrentRequest::default(),
            gate: None,
            pid: BackendPid::default(),
        };
        let (result, output) = forward_dir(input, chunk, direction).await;
        // forward_dir dropped the sender, so this drains and then ends.
        let mut runs = Vec::new();
        while let Some(event) = events.recv().await {
            runs.push(event);
        }
        (result, output, runs)
    }

    /// A reader that fails with "connection reset", like a socket whose peer reset it.
    struct Reset;

    impl tokio::io::AsyncRead for Reset {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
        }
    }

    /// Forward `input`, then a reset.
    async fn forward_then_reset(input: &[u8]) -> (io::Result<()>, Vec<u8>) {
        let mut reader = BufReader::new(input.chain(Reset));
        let mut output = Vec::new();
        let result = forward_frames(
            &mut reader,
            &mut output,
            Direction::FromServer {
                pid: BackendPid::default(),
            },
        )
        .await;
        (result, output)
    }

    #[tokio::test]
    async fn full_trace_channel_holds_the_statement_before_it_is_forwarded() {
        // D-061: the connection reserves the trace line's place first. With a full
        // channel it waits *before* forwarding, so nothing reaches Postgres yet.
        let (trace, mut events) = trace::channel();
        let filler = Event {
            ts_us: 0,
            conn: 9,
            request: None,
            run: Run::Query { sql: "x".into() },
        };
        while trace
            .try_send(Event {
                ts_us: 0,
                conn: 9,
                request: None,
                run: filler.run.clone(),
            })
            .is_ok()
        {}
        let query = frame(b'Q', b"SELECT 1\0");
        let input = query.clone();
        let (mut postgres, proxy_side) = tokio::io::duplex(1024);
        let direction = Direction::FromApp {
            conn: 1,
            trace,
            current: CurrentRequest::default(),
            gate: None,
            pid: BackendPid::default(),
        };
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(&input[..]);
            let mut writer = proxy_side;
            forward_frames(&mut reader, &mut writer, direction).await
        });
        let mut got = vec![0u8; query.len()];
        let early = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            postgres.read_exact(&mut got),
        )
        .await;
        assert!(
            early.is_err(),
            "the statement was forwarded before its line had room"
        );
        // Make room for one line: the statement goes out, and its line is queued.
        assert_eq!(events.recv().await, Some(filler));
        postgres
            .read_exact(&mut got)
            .await
            .expect("statement forwarded");
        assert_eq!(got, query);
        task.await.expect("task").expect("forward ok");
        let mut last = None;
        while let Ok(event) = events.try_recv() {
            last = Some(event.run);
        }
        assert_eq!(
            last,
            Some(Run::Query {
                sql: "SELECT 1".into()
            })
        );
    }

    #[tokio::test]
    async fn reset_between_messages_is_a_clean_end() {
        let input = [frame(b'Z', b"I"), frame(b'Z', b"T")].concat();
        let (result, output) = forward_then_reset(&input).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(output, input);
    }

    #[tokio::test]
    async fn reset_inside_a_message_is_an_error() {
        let whole = frame(b'D', b"some row bytes");
        for cut in 1..whole.len() {
            let (result, _) = forward_then_reset(&whole[..cut]).await;
            let error = result.expect_err("a cut message must fail");
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset, "cut at {cut}");
        }
    }

    async fn forward_dir(
        input: &[u8],
        chunk: usize,
        direction: Direction,
    ) -> (io::Result<()>, Vec<u8>) {
        let mut reader = BufReader::with_capacity(chunk, input);
        let mut output = Vec::new();
        let result = forward_frames(&mut reader, &mut output, direction).await;
        (result, output)
    }

    /// Small deterministic random numbers (xorshift), so a failure repeats exactly.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, below: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % below as u64) as usize
        }
    }

    #[tokio::test]
    async fn random_frames_pass_through_byte_for_byte() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut input = Vec::new();
        for i in 0..50 {
            let size = match i % 5 {
                0 => 0,
                1 => 100_000,
                _ => rng.next(300),
            };
            let body: Vec<u8> = (0..size).map(|_| rng.next(256) as u8).collect();
            input.extend(frame(b'A' + rng.next(26) as u8, &body));
        }
        for chunk in [1, 3, 5, 7, 4096] {
            let (result, output) = forward(&input, chunk).await;
            result.expect("valid frames forward cleanly");
            assert!(output == input, "output differs from input (chunk {chunk})");
        }
    }

    #[tokio::test]
    async fn select_1_query_frame() {
        // psql -c 'SELECT 1' sends exactly these bytes (checked with a hex dump).
        let query = frame(b'Q', b"SELECT 1\0");
        assert_eq!(
            query,
            [
                0x51, 0, 0, 0, 0x0d, b'S', b'E', b'L', b'E', b'C', b'T', b' ', b'1', 0
            ]
        );
        let (result, output) = forward(&query, 2).await;
        result.expect("one valid frame");
        assert_eq!(output, query);
    }

    #[tokio::test]
    async fn empty_stream_is_a_clean_close() {
        let (result, output) = forward(&[], 8).await;
        result.expect("nothing to forward is fine");
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn length_below_4_is_an_error() {
        let (result, output) = forward(&[b'Q', 0, 0, 0, 3], 8).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(output.is_empty(), "a bad header is not forwarded");
    }

    #[tokio::test]
    async fn end_inside_header_is_an_error() {
        let (result, _) = forward(&[b'Q', 0, 0], 8).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn end_inside_body_is_an_error() {
        let mut input = frame(b'Q', b"SELECT 1\0");
        input.truncate(input.len() - 3);
        let (result, _) = forward(&input, 8).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn app_messages_with_decoding_pass_through_byte_for_byte() {
        let mut parse = vec![0u8]; // unnamed statement
        parse.extend_from_slice(b"SELECT $1\0");
        parse.extend_from_slice(&0i16.to_be_bytes());
        let mut input = frame(b'Q', b"SELECT 1\0");
        input.extend(frame(b'P', &parse));
        input.extend(frame(b'Q', b"no terminating zero")); // bad: forwarded anyway
        input.extend(frame(b'B', &[0, 0, 0, 0, 0, 0, 0])); // Bind: streamed, not decoded
        for chunk in [1, 3, 4096] {
            let (result, output, events) = forward_app(&input, chunk).await;
            result.expect("valid frames forward cleanly");
            assert!(output == input, "output differs from input (chunk {chunk})");
            // Only the first Query is a run: Parse is not, the bad Query cannot be
            // read, and the Bind has no Execute after it.
            let runs: Vec<_> = events.into_iter().map(|e| e.run).collect();
            assert_eq!(
                runs,
                [Run::Query {
                    sql: "SELECT 1".into()
                }]
            );
        }
    }

    #[tokio::test]
    async fn query_over_the_decode_limit_is_streamed_unchanged() {
        let mut body = vec![b'x'; usize::try_from(decode::MAX_DECODE_BODY).unwrap() + 1];
        body.push(0);
        let input = frame(b'Q', &body);
        let (result, output, events) = forward_app(&input, 4096).await;
        assert!(events.is_empty(), "a Query over the limit is not decoded");
        result.expect("big frame forwards cleanly");
        assert!(output == input, "big frame changed");
    }

    #[tokio::test]
    async fn end_inside_decoded_body_is_an_error() {
        let mut input = frame(b'Q', b"SELECT 1\0");
        input.truncate(input.len() - 3);
        let (result, _, _) = forward_app(&input, 8).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::gate::{HoldPoint, Release};
    use std::time::Duration;
    use tokio::io::BufReader;

    const READ: &str = "SELECT used FROM coupons WHERE code = $1";
    const WRITE: &str = "UPDATE coupons SET used = true WHERE code = $1";

    fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
        let length = u32::try_from(body.len() + 4).expect("small");
        let mut out = vec![kind];
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn cstr(text: &str) -> Vec<u8> {
        let mut b = text.as_bytes().to_vec();
        b.push(0);
        b
    }

    /// One extended-protocol statement: Parse, Bind, Execute (no Sync).
    fn statement(sql: &str) -> Vec<u8> {
        let mut parse = cstr("");
        parse.extend(cstr(sql));
        parse.extend(0i16.to_be_bytes());
        let mut bind = cstr("");
        bind.extend(cstr(""));
        bind.extend([0, 0, 0, 0, 0, 0]); // no formats, no values, no result formats
        let mut execute = cstr("");
        execute.extend(0i32.to_be_bytes());
        let mut out = frame(b'P', &parse);
        out.extend(frame(b'B', &bind));
        out.extend(frame(b'E', &execute));
        out
    }

    fn sync() -> Vec<u8> {
        frame(b'S', &[])
    }

    /// Forward `input` as connection 1 with `gate`; return when it finished.
    async fn run(input: Vec<u8>, gate: &Gate) -> Duration {
        let (trace, mut events) = trace::channel();
        tokio::spawn(async move { while events.recv().await.is_some() {} });
        let direction = Direction::FromApp {
            conn: 1,
            trace,
            current: CurrentRequest::default(),
            gate: Some(gate.clone()),
            pid: BackendPid::default(),
        };
        let start = tokio::time::Instant::now();
        let mut reader = BufReader::new(&input[..]);
        let mut output = Vec::new();
        forward_frames(&mut reader, &mut output, direction)
            .await
            .expect("forwarded");
        assert_eq!(output, input, "every byte forwarded unchanged");
        start.elapsed()
    }

    fn armed() -> Gate {
        let gate = Gate::new(Duration::from_secs(3), None);
        gate.arm(HoldPoint {
            sql: WRITE.into(),
            fingerprint: String::new(),
            occurrence: 1,
        });
        gate
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_at_a_batch_start_is_held_until_the_timeout() {
        let gate = armed();
        let mut input = statement(READ);
        input.extend(sync());
        input.extend(statement(WRITE));
        input.extend(sync());
        // Alone, nobody else arrives and no lock watcher runs: the timeout releases.
        assert_eq!(run(input, &gate).await, Duration::from_secs(3));
        let outcome = gate.disarm();
        assert_eq!(outcome.release, Some(Release::Timeout));
        assert!(!outcome.pipelined);
    }

    #[tokio::test(start_paused = true)]
    async fn a_simple_query_write_is_held_too() {
        let gate = Gate::new(Duration::from_secs(3), None);
        gate.arm(HoldPoint {
            sql: "UPDATE t SET a = 1".into(),
            fingerprint: String::new(),
            occurrence: 1,
        });
        let mut input = frame(b'Q', &cstr("SELECT a FROM t"));
        input.extend(frame(b'Q', &cstr("UPDATE t SET a = 1")));
        assert_eq!(run(input, &gate).await, Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_inside_a_batch_is_never_held() {
        let gate = armed();
        // Read and write pipelined before one Sync: holding between them would
        // hold inside a pipeline (AGENTS.md).
        let mut input = statement(READ);
        input.extend(statement(WRITE));
        input.extend(sync());
        assert_eq!(run(input, &gate).await, Duration::ZERO);
        let outcome = gate.disarm();
        assert!(!outcome.held && outcome.pipelined);
    }

    /// A writer that counts its write calls (each one is a system call on a socket).
    #[derive(Default)]
    struct Counting {
        writes: usize,
        bytes: Vec<u8>,
    }

    impl tokio::io::AsyncWrite for Counting {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_burst_of_messages_leaves_in_one_write() {
        // D-134: 50 rows that are all ready at once go out together, not as
        // 100 writes (a header and a body each).
        let mut input = Vec::new();
        for i in 0..50u8 {
            input.extend(frame(b'D', &[0, 1, 0, 0, 0, 1, b'0' + i % 10]));
        }
        input.extend(frame(b'Z', b"I"));
        let mut reader = BufReader::new(&input[..]);
        let mut out = Counting::default();
        let direction = Direction::FromServer {
            pid: BackendPid::default(),
        };
        forward_frames(&mut reader, &mut out, direction)
            .await
            .expect("forward");
        assert_eq!(out.bytes, input);
        assert_eq!(out.writes, 1, "one write for the whole burst");
    }

    #[tokio::test]
    async fn a_message_is_sent_while_the_input_stays_open() {
        // The buffer must flush when no more input is ready, or a client that
        // waits for its answer would wait forever.
        let (mut app, proxy_in) = tokio::io::duplex(1024);
        let (proxy_out, mut postgres) = tokio::io::duplex(1024);
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(proxy_in);
            let mut writer = proxy_out;
            let direction = Direction::FromServer {
                pid: BackendPid::default(),
            };
            forward_frames(&mut reader, &mut writer, direction).await
        });
        let query = frame(b'Q', b"SELECT 1\0");
        app.write_all(&query).await.expect("send");
        let mut got = vec![0u8; query.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            postgres.read_exact(&mut got),
        )
        .await
        .expect("the message must arrive while the input is still open")
        .expect("read");
        assert_eq!(got, query);
        drop(app);
        task.await.expect("join").expect("clean end");
    }

    #[tokio::test]
    async fn a_message_is_sent_while_the_next_one_is_half_read() {
        // A whole message and the first byte of the next: the proxy must send
        // the whole one before it waits for the rest of the next.
        let (mut app, proxy_in) = tokio::io::duplex(1024);
        let (proxy_out, mut postgres) = tokio::io::duplex(1024);
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(proxy_in);
            let mut writer = proxy_out;
            let direction = Direction::FromServer {
                pid: BackendPid::default(),
            };
            forward_frames(&mut reader, &mut writer, direction).await
        });
        let first = frame(b'Z', b"I");
        let second = frame(b'Z', b"T");
        let mut bytes = first.clone();
        bytes.extend_from_slice(&second[..2]);
        app.write_all(&bytes).await.expect("send");
        let mut got = vec![0u8; first.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            postgres.read_exact(&mut got),
        )
        .await
        .expect("the whole message must arrive while the next is half read")
        .expect("read");
        assert_eq!(got, first);
        app.write_all(&second[2..]).await.expect("send the rest");
        drop(app);
        task.await.expect("join").expect("clean end");
    }

    #[tokio::test]
    async fn whole_messages_go_out_before_a_broken_one_fails() {
        // A whole message, then a stream that ends inside the next header:
        // the whole one is still sent, then the error is returned.
        let first = frame(b'Z', b"I");
        let mut input = first.clone();
        input.extend_from_slice(&[b'N', 0, 0]);
        let mut reader = BufReader::new(&input[..]);
        let mut out = Vec::new();
        let direction = Direction::FromServer {
            pid: BackendPid::default(),
        };
        let err = forward_frames(&mut reader, &mut out, direction)
            .await
            .expect_err("the stream ends inside a header");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(out, first);
    }
}
