//! Decode the SQL text out of Query and Parse messages, by hand (D-039).
//!
//! The bytes come from the network, so every field is length-checked and a bad
//! message returns an error, never a panic. Formats, from
//! <https://www.postgresql.org/docs/16/protocol-message-formats.html>:
//!
//! ```text
//! Query  'Q' [len] [SQL]\0
//! Parse  'P' [len] [statement name]\0 [SQL]\0 [count: i16] [count x type oid: i32]
//! ```

/// Message type byte of a simple Query.
pub const QUERY: u8 = b'Q';
/// Message type byte of a Parse (extended query protocol).
pub const PARSE: u8 = b'P';
/// Bigger Query or Parse bodies are forwarded but not decoded, so one message
/// cannot make the proxy hold up to 1 GB (D-041).
pub const MAX_DECODE_BODY: u64 = 16 * 1024 * 1024;

/// A statement the app sent, as decoded from one message.
#[derive(Debug, PartialEq, Eq)]
pub enum Statement {
    /// A simple Query: the SQL runs now.
    Query { sql: String },
    /// A Parse: the SQL is prepared under `name` ("" is the unnamed statement).
    Parse { name: String, sql: String },
}

/// Should the frame loop buffer and decode this app message?
pub fn wanted(kind: u8, body_len: u64) -> bool {
    (kind == QUERY || kind == PARSE) && body_len <= MAX_DECODE_BODY
}

/// Decode a Query or Parse body (the bytes after the 5-byte header).
pub fn decode(kind: u8, body: &[u8]) -> Result<Statement, String> {
    let mut rest = body;
    let statement = match kind {
        QUERY => Statement::Query {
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
            Statement::Parse { name, sql }
        }
        other => return Err(format!("not a Query or Parse: {:?}", other as char)),
    };
    // Postgres rejects extra bytes after the last field, so we do too.
    if !rest.is_empty() {
        return Err(format!("{} extra bytes after the message", rest.len()));
    }
    Ok(statement)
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
            Ok(Statement::Query {
                sql: "SELECT 1".into()
            })
        );
    }

    #[test]
    fn parse_unnamed_without_types() {
        let body = parse_body("", "SELECT $1", &[]);
        assert_eq!(
            decode(PARSE, &body),
            Ok(Statement::Parse {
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
            Ok(Statement::Parse {
                name: "s1".into(),
                sql: "UPDATE t SET a = $1 WHERE b = $2".into()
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
            Ok(Statement::Query {
                sql: "SELECT '\u{fffd}'".into()
            })
        );
    }

    #[test]
    fn only_query_and_parse_up_to_the_limit_are_wanted() {
        assert!(wanted(QUERY, 9));
        assert!(wanted(PARSE, MAX_DECODE_BODY));
        assert!(!wanted(PARSE, MAX_DECODE_BODY + 1));
        assert!(!wanted(b'B', 10)); // Bind
        assert!(!wanted(b'D', 10)); // DataRow
    }
}
