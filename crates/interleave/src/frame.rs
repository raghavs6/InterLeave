//! Message framing after the startup phase.
//!
//! Every message, in both directions, is `[type: u8][length: u32][body]`, big-endian,
//! where the length counts itself and the body but not the type byte. See
//! <https://www.postgresql.org/docs/16/protocol-overview.html#PROTOCOL-MESSAGE-CONCEPTS>.

use std::io;

use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::decode;
use crate::trace::{self, CurrentRequest, Event, TraceSender};
use crate::track::{Run, Tracker};

/// Which way a frame loop forwards. Only app messages carry SQL (D-040).
pub enum Direction {
    /// App to Postgres, on the connection with this number (D-043).
    /// Each statement run goes to the tracer through `trace`.
    /// `current` names the record-mode request being served now (D-090).
    FromApp {
        conn: u64,
        trace: TraceSender,
        current: CurrentRequest,
    },
    /// Postgres to app.
    FromServer,
}

/// Forward whole messages from `reader` to `writer`, unchanged, until `reader` ends.
///
/// Reads only the 5-byte header of each message and streams the body through in
/// pieces, so a 1 GB row never sits in memory. On a clean end (between messages),
/// shuts down `writer` so the other side sees the close too.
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
    let mut header = [0u8; 5];
    let mut tracker = Tracker::default();
    loop {
        // A stream that ends before a new message starts is a clean close.
        // A reset there is one too: the peer left between messages, and only
        // the timing of unread bytes decides if its kernel sends FIN or reset (D-057).
        match reader.read(&mut header[..1]).await {
            Ok(0) => {
                writer.shutdown().await?;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(e),
        }
        reader.read_exact(&mut header[1..]).await?;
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
        if let Direction::FromApp {
            conn,
            trace,
            current,
        } = &direction
            && decode::is_tracked(header[0])
        {
            if body <= decode::MAX_DECODE_BODY {
                // Capped at 16 MiB just above, so this allocation is bounded.
                let mut buf = vec![0u8; body as usize];
                reader.read_exact(&mut buf).await?;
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
                let run = track(&mut tracker, *conn, header[0], &buf);
                // Read the tag before forwarding: the request that holds the
                // turn now is the one that sent this statement (D-076).
                let request = trace::request_now(current);
                writer.write_all(&header).await?;
                writer.write_all(&buf).await?;
                if let Some(run) = run {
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
        // Each message goes out at once, without an output buffer (D-036).
        writer.write_all(&header).await?;
        // copy_buf reuses the reader's buffer, so there is no allocation per message.
        let copied = tokio::io::copy_buf(&mut (&mut *reader).take(body), writer).await?;
        if copied != body {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("stream ended inside a message: {copied} of {body} body bytes"),
            ));
        }
    }
}

/// Decode one app message, update the tracker, and return the statement run
/// it starts, if any. Notes stay on stderr (D-051).
fn track(tracker: &mut Tracker, conn: u64, kind: u8, body: &[u8]) -> Option<Run> {
    let run = match decode::decode(kind, body) {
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
        forward_dir(input, chunk, Direction::FromServer).await
    }

    /// Forward app messages with decoding on, and return the runs sent to the tracer.
    async fn forward_app(input: &[u8], chunk: usize) -> (io::Result<()>, Vec<u8>, Vec<Event>) {
        let (trace, mut events) = trace::channel();
        let direction = Direction::FromApp {
            conn: 1,
            trace,
            current: CurrentRequest::default(),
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
        let result = forward_frames(&mut reader, &mut output, Direction::FromServer).await;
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
