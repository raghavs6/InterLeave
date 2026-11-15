//! Startup-phase tests that need no Postgres: the proxy answers these itself,
//! before it connects upstream.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// SSLRequest: length 8, code 80877103 (0x04d2162f). Same bytes psql 16 sends.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
/// GSSENCRequest: length 8, code 80877104 (0x04d21630).
const GSSENC_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x30];

/// Start a proxy whose upstream refuses connections, to prove no Postgres is involved.
async fn start_proxy() -> SocketAddr {
    let listener = interleave::bind("127.0.0.1:0".parse().expect("valid literal address"))
        .await
        .expect("bind to a free port");
    let addr = listener
        .local_addr()
        .expect("bound listener has an address");
    let nowhere = "127.0.0.1:1".parse().expect("valid literal address");
    // No statement ever runs here, so nothing is sent and the receiver can go.
    let (trace, _) = interleave::trace_channel();
    tokio::spawn(interleave::serve(listener, nowhere, trace));
    addr
}

/// Send `bytes`, then read until the proxy closes or 1 s passes. Returns what came back.
async fn exchange(bytes: &[u8]) -> Vec<u8> {
    let mut conn = TcpStream::connect(start_proxy().await)
        .await
        .expect("proxy accepts");
    conn.write_all(bytes).await.expect("write to proxy");
    let mut reply = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        match tokio::time::timeout(Duration::from_secs(1), conn.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break, // closed
            Ok(Ok(n)) => reply.extend_from_slice(&buf[..n]),
            Err(_) => break, // still open: the proxy is waiting for more
        }
    }
    reply
}

#[tokio::test]
async fn ssl_request_gets_n() {
    assert_eq!(exchange(&SSL_REQUEST).await, b"N");
}

#[tokio::test]
async fn gssenc_request_gets_n() {
    assert_eq!(exchange(&GSSENC_REQUEST).await, b"N");
}

#[tokio::test]
async fn gssenc_then_ssl_both_get_n() {
    // libpq asks for GSS first, then SSL, when the machine has Kerberos tickets.
    let both = [GSSENC_REQUEST, SSL_REQUEST].concat();
    assert_eq!(exchange(&both).await, b"NN");
}

#[tokio::test]
async fn oversized_length_is_closed_without_reply() {
    // Length 2 GB: the proxy must close, not try to allocate it.
    let huge = [0x7f, 0xff, 0xff, 0xff, 0, 3, 0, 0];
    assert_eq!(exchange(&huge).await, b"");
}

#[tokio::test]
async fn direct_tls_hello_is_closed_without_reply() {
    // A TLS ClientHello starts with 0x16 0x03.
    let hello = [0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xfc];
    assert_eq!(exchange(&hello).await, b"");
}
