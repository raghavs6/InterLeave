//! The test-database guard (D-143). InterLeave empties and refills every
//! table of the database it is given, many times. So before it changes
//! anything, it checks that the database looks like a throwaway test copy:
//! on this computer or a private network, and small. A person can confirm a
//! database that fails a check; nothing is changed until then.

use std::net::{IpAddr, SocketAddr};

use crate::snapshot::Db;

/// Larger than this does not look like a test database.
const MAX_BYTES: i64 = 1 << 30;
/// A table with more rows than this does not look like test data.
const MAX_ROWS: f64 = 100_000.0;

/// This computer, a private network (10/8, 172.16/12, 192.168/16, IPv6
/// unique local), or a link-local address. Docker networks are private.
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Why `upstream` and the database's size do not look like a test
/// database. Empty: it looks like one.
fn reasons(upstream: SocketAddr, bytes: i64, rows: f64, table: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !is_local(upstream.ip()) {
        out.push(format!(
            "it is at {}, which is not this computer or a private network",
            upstream.ip()
        ));
    }
    if bytes > MAX_BYTES {
        out.push(format!(
            "it holds {:.1} GB",
            bytes as f64 / (1u64 << 30) as f64
        ));
    }
    if rows > MAX_ROWS {
        out.push(format!("table {table} has about {rows:.0} rows"));
    }
    out
}

/// Refuse a database that does not look like a test database, unless the
/// person confirmed it is one.
pub async fn check(db: &Db, upstream: SocketAddr, confirmed: bool) -> Result<(), String> {
    if confirmed {
        eprintln!("interleave: test-database checks skipped (you confirmed it is a test database)");
        return Ok(());
    }
    let (bytes, rows, table) = db.size().await?;
    let why = reasons(upstream, bytes, rows, &table);
    if why.is_empty() {
        return Ok(());
    }
    Err(format!(
        "stopped before changing anything. InterLeave changes the data in this database on \
         purpose, so it runs only on a test copy, and this database does not look like one: \
         {}. If it really is a throwaway test database, add `confirm_test_database: true` to \
         interleave.yaml (or pass --confirm-test-database to attack). Never use production.",
        why.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_and_private_addresses_pass_and_others_do_not() {
        for ok in [
            "127.0.0.1",
            "10.1.2.3",
            "172.18.0.2",
            "192.168.1.5",
            "::1",
            "fd00::5",
        ] {
            assert!(is_local(ok.parse().unwrap()), "{ok}");
        }
        for bad in ["52.1.2.3", "8.8.8.8", "172.32.0.1", "2600::1"] {
            assert!(!is_local(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn a_big_or_remote_database_gets_reasons() {
        let local: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        assert!(reasons(local, 50 << 20, 1_000.0, "orders").is_empty());
        let remote: SocketAddr = "52.1.2.3:5432".parse().unwrap();
        let why = reasons(remote, 3 << 30, 2_000_000.0, "orders");
        assert_eq!(why.len(), 3, "{why:?}");
        assert!(why[0].contains("52.1.2.3"));
        assert!(why[1].contains("3.0 GB"));
        assert!(why[2].contains("orders") && why[2].contains("2000000"));
    }
}
