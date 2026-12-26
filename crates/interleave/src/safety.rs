//! The test-database guard (D-143). InterLeave empties and refills every
//! table of the database it is given, many times. So before it changes
//! anything, it checks that the database looks like a throwaway test copy:
//! on this computer or a private network, and small. A person can confirm a
//! database that fails a check; nothing is changed until then.

use std::net::{IpAddr, ToSocketAddrs};

use tokio_postgres::config::Host;

use crate::snapshot::{Db, hide_password};

/// Larger than this does not look like a test database.
const MAX_BYTES: i64 = 1 << 30;
/// A table with more rows than this does not look like test data.
const MAX_ROWS: f64 = 100_000.0;

/// This computer, a private network (10/8, 172.16/12, 192.168/16, IPv6
/// unique local), or a link-local address. Docker networks are private.
fn is_local(ip: IpAddr) -> bool {
    // `::ffff:127.0.0.1` is 127.0.0.1.
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Every address that InterLeave's own login `dsn` may connect to. A
/// `hostaddr` wins over the host name, as in the driver. A Unix socket is
/// on this computer, so it adds nothing.
fn addresses(dsn: &str) -> Result<Vec<IpAddr>, String> {
    let config: tokio_postgres::Config = dsn
        .parse()
        .map_err(|e| format!("cannot read the database login {}: {e}", hide_password(dsn)))?;
    if !config.get_hostaddrs().is_empty() {
        return Ok(config.get_hostaddrs().to_vec());
    }
    let ports = config.get_ports();
    let mut out = Vec::new();
    for (i, host) in config.get_hosts().iter().enumerate() {
        let port = ports.get(i).or(ports.first()).copied().unwrap_or(5432);
        if let Host::Tcp(name) = host {
            let found = (name.as_str(), port)
                .to_socket_addrs()
                .map_err(|e| format!("cannot resolve {name}: {e}"))?;
            out.extend(found.map(|a| a.ip()));
        }
    }
    Ok(out)
}

/// Why the addresses and the database's size do not look like a test
/// database. Empty: it looks like one.
fn reasons(ips: &[IpAddr], bytes: i64, rows: f64, table: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut far: Vec<String> = ips
        .iter()
        .filter(|ip| !is_local(**ip))
        .map(|ip| ip.to_string())
        .collect();
    far.dedup();
    if !far.is_empty() {
        out.push(format!(
            "it is at {}, which is not this computer or a private network",
            far.join(", ")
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
/// person confirmed it is one. `dsn` is InterLeave's own login (where the
/// resets go); `upstream` is where the proxy sends the app. Both must be
/// local.
pub async fn check(
    db: &Db,
    dsn: &str,
    upstream: std::net::SocketAddr,
    confirmed: bool,
) -> Result<(), String> {
    if confirmed {
        eprintln!("interleave: test-database checks skipped (you confirmed it is a test database)");
        return Ok(());
    }
    let mut ips = addresses(dsn)?;
    ips.push(upstream.ip());
    let (bytes, rows, table) = db.size().await?;
    let why = reasons(&ips, bytes, rows, &table);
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
            "::ffff:127.0.0.1",
            "fd00::5",
        ] {
            assert!(is_local(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "52.1.2.3",
            "8.8.8.8",
            "172.32.0.1",
            "2600::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_local(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn a_big_or_remote_database_gets_reasons() {
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(reasons(&[local], 50 << 20, 1_000.0, "orders").is_empty());
        let remote: IpAddr = "52.1.2.3".parse().unwrap();
        let why = reasons(&[local, remote], 3 << 30, 2_000_000.0, "orders");
        assert_eq!(why.len(), 3, "{why:?}");
        assert!(why[0].contains("52.1.2.3"));
        assert!(why[1].contains("3.0 GB"));
        assert!(why[2].contains("orders") && why[2].contains("2000000"));
    }

    #[test]
    fn the_login_address_is_read_like_the_driver_reads_it() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // hostaddr wins over the host name.
        assert_eq!(
            addresses("postgresql://u@127.0.0.1/db?hostaddr=52.1.2.3").unwrap(),
            [ip("52.1.2.3")]
        );
        assert_eq!(
            addresses("host=10.0.0.5 port=5433 user=u").unwrap(),
            [ip("10.0.0.5")]
        );
        assert!(
            addresses("host=/var/run/postgresql user=u")
                .unwrap()
                .is_empty()
        );
    }
}
