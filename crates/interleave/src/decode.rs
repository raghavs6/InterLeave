//! Decode the app messages that carry or run SQL, by hand (D-039).
//!
//! The bytes come from the network, so every field is length-checked and a bad
//! message returns an error, never a panic. Formats, from
//! <https://www.postgresql.org/docs/16/protocol-message-formats.html>:
//!
//! ```text
//! Query  'Q' [len] [SQL]\0
//! Parse  'P' [len] [statement name]\0 [SQL]\0 [count: i16] [count x type oid: i32]
//! Bind   'B' [len] [portal name]\0 [statement name]\0 [parameter formats and values ...]
//! Execute 'E' [len] [portal name]\0 [max rows: i32]
//! ```

/// Message type byte of a simple Query.
pub const QUERY: u8 = b'Q';
/// Message type byte of a Parse (extended query protocol).
pub const PARSE: u8 = b'P';
/// Message type byte of a Bind: a portal = a prepared statement plus its values.
pub const BIND: u8 = b'B';
/// Message type byte of an Execute: run a portal.
pub const EXECUTE: u8 = b'E';
/// Message type byte of a Sync: the end of an extended-protocol batch.
pub const SYNC: u8 = b'S';
/// Server message type byte of BackendKeyData: `[pid: i32][secret key]`, sent
/// once during login. The key is 4 bytes before protocol 3.2 and up to 256 after.
pub const BACKEND_KEY_DATA: u8 = b'K';
/// Bigger bodies are forwarded but not decoded, so one message cannot make the
/// proxy hold up to 1 GB (D-041).
pub const MAX_DECODE_BODY: u64 = 16 * 1024 * 1024;

/// One app message that carries or runs SQL, as decoded.
#[derive(Debug, PartialEq, Eq)]
pub enum AppMessage {
    /// A simple Query: the SQL runs now.
    Query { sql: String },
    /// A Parse: the SQL is prepared under `name` ("" is the unnamed statement).
    Parse { name: String, sql: String },
    /// A Bind: portal `portal` is made from prepared statement `statement`.
    Bind { portal: String, statement: String },
    /// An Execute: portal `portal` runs.
    Execute { portal: String },
}

/// Is this an app message type that the proxy decodes (of any size)?
pub fn is_tracked(kind: u8) -> bool {
    matches!(kind, QUERY | PARSE | BIND | EXECUTE)
}

/// Decode a Query, Parse, Bind or Execute body (the bytes after the 5-byte header).
pub fn decode(kind: u8, body: &[u8]) -> Result<AppMessage, String> {
    let mut rest = body;
    let message = match kind {
        QUERY => AppMessage::Query {
            sql: cstring(&mut rest)?,
        },
        PARSE => {
            let name = cstring(&mut rest)?;
            let sql = cstring(&mut rest)?;
            let count = i16::from_be_bytes(take::<2>(&mut rest)?);
            // Each parameter type is a 4-byte oid. We do not need them, only the right length.
            let count = usize::try_from(count).map_err(|_| format!("negative count {count}"))?;
            if rest.len() != count * 4 {
                return Err(format!(
                    "{count} parameter types need {} bytes, found {}",
                    count * 4,
                    rest.len()
                ));
            }
            rest = &[];
            AppMessage::Parse { name, sql }
        }
        BIND => {
            let portal = cstring(&mut rest)?;
            let statement = cstring(&mut rest)?;
            // The values follow. We do not need them yet, and Postgres checks them (D-046).
            rest = &[];
            AppMessage::Bind { portal, statement }
        }
        EXECUTE => {
            let portal = cstring(&mut rest)?;
            take::<4>(&mut rest)?; // max rows; 0 means "all"
            AppMessage::Execute { portal }
        }
        other => return Err(format!("not a tracked message: {:?}", other as char)),
    };
    // Postgres rejects extra bytes after the last field, so we do too.
    if !rest.is_empty() {
        return Err(format!("{} extra bytes after the message", rest.len()));
    }
    Ok(message)
}

/// The backend pid from a BackendKeyData body. `None` if the body is too
/// short to hold a pid and a key, or the pid is not positive.
pub fn backend_pid(body: &[u8]) -> Option<u32> {
    if body.len() < 8 {
        return None;
    }
    let pid = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    u32::try_from(pid).ok().filter(|&pid| pid > 0)
}

/// Read one zero-terminated string and move `rest` past it. Bytes that are not
/// valid UTF-8 become U+FFFD (D-042).
fn cstring(rest: &mut &[u8]) -> Result<String, String> {
    let end = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or("string has no terminating zero byte")?;
    let text = String::from_utf8_lossy(&rest[..end]).into_owned();
    *rest = &rest[end + 1..];
    Ok(text)
}

/// Read exactly N bytes and move `rest` past them.
fn take<const N: usize>(rest: &mut &[u8]) -> Result<[u8; N], String> {
    if rest.len() < N {
        return Err(format!("need {N} bytes, found {}", rest.len()));
    }
    let (head, tail) = rest.split_at(N);
    *rest = tail;
    Ok(head.try_into().expect("split_at(N) gives exactly N bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_pid_reads_the_first_four_bytes() {
        let mut body = 4242i32.to_be_bytes().to_vec();
        body.extend_from_slice(&[9; 4]); // a 4-byte key (protocol 3.0)
        assert_eq!(backend_pid(&body), Some(4242));
        body.extend_from_slice(&[9; 28]); // a 32-byte key (protocol 3.2)
        assert_eq!(backend_pid(&body), Some(4242));
        assert_eq!(backend_pid(&body[..7]), None, "too short");
        assert_eq!(
            backend_pid(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]),
            None,
            "negative"
        );
    }

    fn parse_body(name: &str, sql: &str, oids: &[i32]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(sql.as_bytes());
        b.push(0);
        b.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for oid in oids {
            b.extend_from_slice(&oid.to_be_bytes());
        }
        b
    }

    #[test]
    fn query() {
        assert_eq!(
            decode(QUERY, b"SELECT 1\0"),
            Ok(AppMessage::Query {
                sql: "SELECT 1".into()
            })
        );
    }

    #[test]
    fn parse_unnamed_without_types() {
        let body = parse_body("", "SELECT $1", &[]);
        assert_eq!(
            decode(PARSE, &body),
            Ok(AppMessage::Parse {
                name: "".into(),
                sql: "SELECT $1".into()
            })
        );
    }

    #[test]
    fn parse_named_with_types() {
        // 23 = int4, 25 = text
        let body = parse_body("s1", "UPDATE t SET a = $1 WHERE b = $2", &[23, 25]);
        assert_eq!(
            decode(PARSE, &body),
            Ok(AppMessage::Parse {
                name: "s1".into(),
                sql: "UPDATE t SET a = $1 WHERE b = $2".into()
            })
        );
    }

    /// A Bind for `statement` into `portal` with one text value "42".
    fn bind_body(portal: &str, statement: &str) -> Vec<u8> {
        let mut b = Vec::new();
        for name in [portal, statement] {
            b.extend_from_slice(name.as_bytes());
            b.push(0);
        }
        b.extend_from_slice(&0i16.to_be_bytes()); // parameter formats: all text
        b.extend_from_slice(&1i16.to_be_bytes()); // one value
        b.extend_from_slice(&2i32.to_be_bytes()); // of 2 bytes
        b.extend_from_slice(b"42");
        b.extend_from_slice(&0i16.to_be_bytes()); // result formats: all text
        b
    }

    fn execute_body(portal: &str) -> Vec<u8> {
        let mut b = portal.as_bytes().to_vec();
        b.push(0);
        b.extend_from_slice(&0i32.to_be_bytes());
        b
    }

    #[test]
    fn bind_reads_only_the_two_names() {
        assert_eq!(
            decode(BIND, &bind_body("", "P_1")),
            Ok(AppMessage::Bind {
                portal: "".into(),
                statement: "P_1".into()
            })
        );
    }

    #[test]
    fn execute() {
        assert_eq!(
            decode(EXECUTE, &execute_body("c1")),
            Ok(AppMessage::Execute {
                portal: "c1".into()
            })
        );
    }

    /// Every cut-short version of a valid message is an error, never a panic.
    #[test]
    fn every_truncation_is_an_error() {
        let cases = [
            (QUERY, b"SELECT 1\0".to_vec()),
            (PARSE, parse_body("", "SELECT $1", &[])),
            (PARSE, parse_body("s1", "SELECT $1, $2", &[23, 25])),
            (EXECUTE, execute_body("")),
            (EXECUTE, execute_body("c1")),
        ];
        for (kind, body) in cases {
            for cut in 0..body.len() {
                assert!(
                    decode(kind, &body[..cut]).is_err(),
                    "{:?} cut to {cut} bytes should be an error",
                    kind as char
                );
            }
        }
    }

    /// For Bind we read only the two names, so a cut inside the names is an error
    /// and a cut after them is fine (Postgres checks the values).
    #[test]
    fn bind_truncation_inside_names_is_an_error() {
        let body = bind_body("p", "s1");
        let names_end = "p\0s1\0".len();
        for cut in 0..names_end {
            assert!(decode(BIND, &body[..cut]).is_err(), "cut to {cut} bytes");
        }
        for cut in names_end..=body.len() {
            assert!(decode(BIND, &body[..cut]).is_ok(), "cut to {cut} bytes");
        }
    }

    #[test]
    fn extra_bytes_are_an_error() {
        assert!(decode(QUERY, b"SELECT 1\0x").is_err());
        let mut body = parse_body("", "SELECT 1", &[]);
        body.push(7);
        assert!(decode(PARSE, &body).is_err());
    }

    #[test]
    fn negative_type_count_is_an_error() {
        let mut body = b"\0SELECT 1\0".to_vec();
        body.extend_from_slice(&(-1i16).to_be_bytes());
        assert!(decode(PARSE, &body).is_err());
    }

    #[test]
    fn non_utf8_becomes_replacement_char() {
        // LATIN1 'é' is 0xe9, not valid UTF-8 on its own.
        assert_eq!(
            decode(QUERY, b"SELECT '\xe9'\0"),
            Ok(AppMessage::Query {
                sql: "SELECT '\u{fffd}'".into()
            })
        );
    }

    #[test]
    fn tracked_types() {
        for kind in [QUERY, PARSE, BIND, EXECUTE] {
            assert!(is_tracked(kind));
        }
        assert!(!is_tracked(b'S')); // Sync
        assert!(!is_tracked(b'D')); // Describe
        assert!(!is_tracked(b'C')); // Close (D-046)
    }
}
