//! The startup phase: the first messages on a new connection, before login.
//!
//! These messages have no type byte. Each one is `[length: u32][code: u32][rest]`,
//! big-endian, where the length counts itself. See
//! <https://www.postgresql.org/docs/16/protocol-message-formats.html>.

use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// "Can we switch to TLS?" The server answers one byte, `S` or `N`.
const SSL_REQUEST_CODE: u32 = 80877103;
/// The same question for GSSAPI (Kerberos) encryption.
const GSSENC_REQUEST_CODE: u32 = 80877104;
/// "Stop the query on connection X." Sent on a new connection, for example on Ctrl-C.
const CANCEL_REQUEST_CODE: u32 = 80877102;
/// A CancelRequest is always 16 bytes: length, code, process id, secret key.
const CANCEL_REQUEST_LENGTH: u32 = 16;
/// Postgres rejects bigger startup packets (`MAX_STARTUP_PACKET_LENGTH` in its source).
const MAX_STARTUP_LENGTH: u32 = 10_000;
/// The first byte of a TLS ClientHello. Postgres 17+ clients send it directly
/// when told to (`sslnegotiation=direct`).
const TLS_HANDSHAKE_BYTE: u8 = 0x16;

/// The first real message from the client, with all its bytes, ready to forward unchanged.
pub enum FirstMessage {
    /// A StartupMessage (protocol 3.x): the client wants to log in.
    Startup(Vec<u8>),
    /// A CancelRequest: forward it to Postgres and close.
    Cancel(Vec<u8>),
}

/// Read the client's startup messages. Answer `N` to every encryption request,
/// because the MVP declines TLS. Return the first message Postgres must see.
pub async fn read_first_message(client: &mut TcpStream) -> io::Result<FirstMessage> {
    loop {
        let mut header = [0u8; 8];
        client.read_exact(&mut header).await?;
        if header[0] == TLS_HANDSHAKE_BYTE {
            return Err(invalid(
                "client started TLS directly; the proxy does not support TLS",
            ));
        }
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let code = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        if !(8..=MAX_STARTUP_LENGTH).contains(&length) {
            return Err(invalid(format!(
                "startup message length {length} is out of range"
            )));
        }
        match code {
            SSL_REQUEST_CODE | GSSENC_REQUEST_CODE if length == 8 => {
                // Say no. The client then sends its next startup message in plain text.
                client.write_all(b"N").await?;
            }
            CANCEL_REQUEST_CODE if length == CANCEL_REQUEST_LENGTH => {
                return Ok(FirstMessage::Cancel(
                    read_rest(client, header, length).await?,
                ));
            }
            // The code of a StartupMessage is the protocol version: major << 16 | minor.
            _ if code >> 16 == 3 => {
                return Ok(FirstMessage::Startup(
                    read_rest(client, header, length).await?,
                ));
            }
            _ => {
                return Err(invalid(format!(
                    "unsupported startup message: code {code}, length {length}"
                )));
            }
        }
    }
}

/// Read the rest of a startup message and return the whole message, header included.
async fn read_rest(client: &mut TcpStream, header: [u8; 8], length: u32) -> io::Result<Vec<u8>> {
    // `length` is at most MAX_STARTUP_LENGTH here, so this allocation is small.
    let mut message = vec![0u8; length as usize];
    message[..8].copy_from_slice(&header);
    client.read_exact(&mut message[8..]).await?;
    Ok(message)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}
