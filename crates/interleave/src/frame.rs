//! Message framing after the startup phase.
//!
//! Every message, in both directions, is `[type: u8][length: u32][body]`, big-endian,
//! where the length counts itself and the body but not the type byte. See
//! <https://www.postgresql.org/docs/16/protocol-overview.html#PROTOCOL-MESSAGE-CONCEPTS>.

use std::io;

use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Forward whole messages from `reader` to `writer`, unchanged, until `reader` ends.
///
/// Reads only the 5-byte header of each message and streams the body through in
/// pieces, so a 1 GB row never sits in memory. On a clean end (between messages),
/// shuts down `writer` so the other side sees the close too.
///
/// Generic over the reader and writer so tests can feed bytes from memory (D-038).
pub async fn forward_frames<R, W>(reader: &mut R, writer: &mut W) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut header = [0u8; 5];
    loop {
        // A stream that ends before a new message starts is a clean close.
        if reader.read(&mut header[..1]).await? == 0 {
            writer.shutdown().await?;
            return Ok(());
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
        // Each message goes out at once, without an output buffer (D-036).
        writer.write_all(&header).await?;
        let body = u64::from(length - 4);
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

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut reader = BufReader::with_capacity(chunk, input);
        let mut output = Vec::new();
        let result = forward_frames(&mut reader, &mut output).await;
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
}
