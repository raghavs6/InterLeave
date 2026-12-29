//! Save the start data once, put it back before each run, and read the data
//! after a run (phase 6, D-120, D-122).
//!
//! All of it goes over one side connection, straight to Postgres, never
//! through the proxy: setup SQL stays out of the trace (D-069). The app's
//! pooled connections stay open, because the data is reset in place (D-070).

use std::collections::BTreeMap;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

/// The schema that holds the copy of the start data.
const SCHEMA: &str = "interleave_snapshot";
/// The schema that holds the data a candidate saw when it was recorded: the
/// start data plus the requests recorded before it (D-142).
const PREFIX_SCHEMA: &str = "interleave_snapshot_prefix";

/// Every table InterLeave saves and compares: ordinary and partitioned
/// tables in user schemas (a partition is saved through its parent). For each
/// column: its name, its quoted name, whether it is generated (it cannot be
/// inserted), and whether it is unstable: its value comes from a sequence or
/// is a time, so it can differ from run to run with no race (D-122).
const TABLES: &str = "
SELECT format('%I.%I', n.nspname, c.relname),
       CASE WHEN c.relkind = 'p' THEN '' ELSE 'ONLY ' END || format('%I.%I', n.nspname, c.relname),
       CASE WHEN n.nspname = 'public' THEN c.relname::text
            ELSE n.nspname || '.' || c.relname END,
       coalesce(array_agg(a.attname::text ORDER BY a.attnum)
                FILTER (WHERE a.attnum IS NOT NULL), '{}'),
       coalesce(array_agg(quote_ident(a.attname) ORDER BY a.attnum)
                FILTER (WHERE a.attnum IS NOT NULL), '{}'),
       coalesce(array_agg(a.attgenerated <> '' ORDER BY a.attnum)
                FILTER (WHERE a.attnum IS NOT NULL), '{}'),
       coalesce(array_agg(a.attidentity <> ''
                          OR coalesce(pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%', false)
                          OR a.atttypid IN ('timestamp'::regtype, 'timestamptz'::regtype,
                                            'time'::regtype, 'timetz'::regtype)
                          ORDER BY a.attnum)
                FILTER (WHERE a.attnum IS NOT NULL), '{}')
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition
  AND n.nspname NOT IN ('information_schema', 'interleave_snapshot', 'interleave_snapshot_prefix')
  AND n.nspname NOT LIKE 'pg\\_%'
GROUP BY n.nspname, c.relname, c.relkind
ORDER BY 1";

/// One `setval` per sequence in user schemas, so a reset also resets the
/// numbers that `serial` and identity columns hand out. `last_value` is NULL
/// for a sequence that was never used: it then starts again at its start.
const SEQUENCES: &str = "
SELECT format('SELECT setval(%L, %s, %s);',
              format('%I.%I', schemaname, sequencename),
              coalesce(last_value, start_value),
              CASE WHEN last_value IS NULL THEN 'false' ELSE 'true' END)
FROM pg_sequences
WHERE schemaname NOT IN ('information_schema', 'interleave_snapshot', 'interleave_snapshot_prefix')
  AND schemaname NOT LIKE 'pg\\_%'
ORDER BY schemaname, sequencename";

/// A URL query key with `%XX` escapes decoded, as the driver reads it, so
/// `%70assword` is `password`. A bad escape is kept as it is.
pub(crate) fn query_key(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `dsn` with its password replaced by `***`, for error messages that may
/// end up in a CI log. Handles `scheme://user:pw@host`, `?password=pw` and
/// `password=pw`.
pub(crate) fn hide_password(dsn: &str) -> String {
    // A URL starts with `postgres` or `postgresql`, maybe with a driver
    // (`postgresql+psycopg`). Anything else is key=value, even if a value
    // holds "://".
    let url = dsn.split_once("://").filter(|(scheme, _)| {
        let base = scheme.split_once('+').map_or(*scheme, |(b, _)| b);
        matches!(base, "postgres" | "postgresql")
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'_')
    });
    let Some((scheme, rest)) = url else {
        // key=value settings allow spaces and quotes around a value; rather
        // than parse that grammar, show none of it when a password is in it.
        // A URL with another scheme is not parsed at all, so none of it is
        // shown: it could hold a password in many ways.
        return if dsn.contains("password") || dsn.contains("://") {
            "(connection settings not shown; they may hold a password)".to_string()
        } else {
            dsn.to_string()
        };
    };
    // The login ends at the last `@`, so a raw `/` or `?` in the password
    // stays inside it. An `@` later in the URL hides a little too much,
    // which is the safe side.
    let (login, rest) = match rest.rsplit_once('@') {
        Some((login, rest)) => match login.split_once(':') {
            Some((user, _)) => (format!("{user}:***@"), rest),
            None => (format!("{login}@"), rest),
        },
        None => (String::new(), rest),
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(end);
    let authority = format!("{login}{host}");
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let query: Vec<String> = query
                .split('&')
                .map(|kv| match kv.split_once('=') {
                    Some((k, _)) if query_key(k) == "password" => format!("{k}=***"),
                    _ => kv.to_string(),
                })
                .collect();
            format!("{path}?{}", query.join("&"))
        }
        None => tail.to_string(),
    };
    format!("{scheme}://{authority}{tail}")
}

/// Drops the start copy and any prefix copy.
fn drop_both() -> String {
    format!("DROP SCHEMA IF EXISTS {SCHEMA}, {PREFIX_SCHEMA} CASCADE;")
}

/// The advisory lock key that marks a database as in use by a run
/// ("ILEAVE" in ASCII).
const RUN_LOCK: i64 = 0x494c_4541_5645;

/// A side connection to the app's database, as a superuser (D-120). The task
/// that drives the socket belongs to this value and stops when it is dropped.
pub struct Db {
    client: Client,
    driver: JoinHandle<()>,
}

impl Drop for Db {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

impl Db {
    pub async fn connect(dsn: &str) -> Result<Db, String> {
        let (client, connection) = tokio_postgres::connect(dsn, NoTls).await.map_err(|e| {
            format!(
                "cannot connect to the database ({}): {e}",
                hide_password(dsn)
            )
        })?;
        let driver = tokio::spawn(async move {
            // It ends on its own when the client is gone or the socket fails;
            // a failed socket shows up as an error on the next query.
            let _ = connection.await;
        });
        Ok(Db { client, driver })
    }

    /// Claim the database for this run, for as long as this connection
    /// lives: a session advisory lock (per database). A second run on the
    /// same database stops here, before its recovery could undo the first
    /// run's work or remove the copy it still needs.
    pub async fn claim(&self) -> Result<(), String> {
        let got: bool = self
            .client
            .query_one("SELECT pg_try_advisory_lock($1)", &[&RUN_LOCK])
            .await
            .map_err(|e| format!("cannot claim the database: {}", db_error(&e)))?
            .get(0);
        if got {
            Ok(())
        } else {
            Err("another InterLeave run is using this database; wait for it to end".into())
        }
    }

    /// Whether the login is a superuser, which the reset needs (D-120).
    pub async fn is_superuser(&self) -> Result<bool, String> {
        let row = self
            .client
            .query_one(
                "SELECT rolsuper FROM pg_roles WHERE rolname = current_user",
                &[],
            )
            .await
            .map_err(|e| format!("cannot read the login's role: {}", db_error(&e)))?;
        Ok(row.get(0))
    }

    /// How big the database is: its size in bytes without InterLeave's
    /// saved copies, and the largest user table by Postgres's row estimate
    /// (D-143). A table never analyzed has no estimate and counts as 0 rows.
    pub async fn size(&self) -> Result<(i64, f64, String), String> {
        let row = self
            .client
            .query_one(
                // InterLeave's own saved copies do not count: a run killed
                // after it saved a big copy must still pass, to recover.
                "SELECT pg_database_size(current_database())
                          - coalesce((SELECT sum(pg_total_relation_size(c.oid))::int8
                                      FROM pg_class c
                                      JOIN pg_namespace n ON n.oid = c.relnamespace
                                      WHERE c.relkind IN ('r', 'p', 'm')
                                        AND n.nspname IN ('interleave_snapshot', 'interleave_snapshot_prefix')), 0),
                        coalesce((SELECT greatest(c.reltuples, 0)::float8 FROM pg_class c
                                  JOIN pg_namespace n ON n.oid = c.relnamespace
                                  WHERE c.relkind IN ('r', 'p')
                                    AND n.nspname NOT IN ('information_schema', 'pg_catalog')
                                    AND n.nspname NOT LIKE 'pg\\_%'
                                    AND n.nspname NOT IN ('interleave_snapshot', 'interleave_snapshot_prefix')
                                  ORDER BY c.reltuples DESC LIMIT 1), 0),
                        coalesce((SELECT c.relname::text FROM pg_class c
                                  JOIN pg_namespace n ON n.oid = c.relnamespace
                                  WHERE c.relkind IN ('r', 'p')
                                    AND n.nspname NOT IN ('information_schema', 'pg_catalog')
                                    AND n.nspname NOT LIKE 'pg\\_%'
                                    AND n.nspname NOT IN ('interleave_snapshot', 'interleave_snapshot_prefix')
                                  ORDER BY c.reltuples DESC LIMIT 1), '')",
                &[],
            )
            .await
            .map_err(|e| format!("cannot read the database size: {}", db_error(&e)))?;
        Ok((row.get(0), row.get(1), row.get(2)))
    }

    /// Run the scenario's invariants. `true` only if the first column of the
    /// first row is the boolean true; an error is kept as text.
    pub async fn invariants(&self, invariants: &[String]) -> Vec<Result<bool, String>> {
        let mut out = Vec::new();
        for sql in invariants {
            out.push(match self.client.simple_query(sql).await {
                Ok(messages) => Ok(first_value(&messages) == Some("t")),
                Err(e) => Err(db_error(&e)),
            });
        }
        out
    }
}

/// One saved table.
#[derive(Debug, Clone)]
struct Table {
    /// Quoted, with its schema: `public."Orders"`.
    name: String,
    /// What a SELECT reads: `ONLY name`, so a table that others inherit from
    /// is not read twice. A partitioned table is read whole, through its parent.
    source: String,
    /// For people: `orders`, or `shop.orders` outside `public`.
    label: String,
    columns: Vec<String>,
    quoted: Vec<String>,
    generated: Vec<bool>,
    unstable: Vec<bool>,
}

impl Table {
    /// The columns a restore inserts: all but generated ones.
    fn insertable(&self) -> String {
        self.quoted
            .iter()
            .zip(&self.generated)
            .filter(|(_, generated)| !**generated)
            .map(|(q, _)| q.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The start data, saved in the database. Made once per attack.
#[derive(Debug)]
pub struct Snapshot {
    /// The schema that holds the copy.
    schema: &'static str,
    tables: Vec<Table>,
    /// The reset of the rows. With `sequences` after it, sent as one simple
    /// Query, Postgres runs it as one transaction.
    rows: String,
    /// The `setval` calls. They are not transactional, so they come last:
    /// a reset that fails before them leaves the sequences alone.
    sequences: String,
}

/// The data after one run: each table's rows, as Postgres prints them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub tables: BTreeMap<String, Rows>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    pub columns: Vec<String>,
    /// Columns whose value can differ from run to run with no race: from a
    /// sequence (serial, identity), or a timestamp or time. The compare
    /// ignores them (D-122).
    pub unstable: Vec<bool>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl Snapshot {
    /// Save every user table and sequence. A schema left by an earlier run
    /// that stopped early is replaced. `lock_timeout` bounds each reset's
    /// wait for the app's locks.
    pub async fn take(db: &Db, lock_timeout: Duration) -> Result<Snapshot, String> {
        Snapshot::take_in(db, lock_timeout, SCHEMA).await
    }

    /// Save the data as it is now in the prefix schema, next to the start
    /// data (D-142). A second call replaces the first.
    pub async fn take_prefix(db: &Db, lock_timeout: Duration) -> Result<Snapshot, String> {
        Snapshot::take_in(db, lock_timeout, PREFIX_SCHEMA).await
    }

    async fn take_in(
        db: &Db,
        lock_timeout: Duration,
        schema: &'static str,
    ) -> Result<Snapshot, String> {
        // A restore turns off foreign keys and triggers for its own
        // transaction. Check now that this login may, not at the first reset.
        // A Query with two statements runs as one transaction, so nothing stays set.
        db.client
            .batch_execute("SET session_replication_role = replica; RESET session_replication_role")
            .await
            .map_err(|e| {
                format!(
                    "the database login (`database:` in interleave.yaml, or --db) must be a \
                     superuser, to reset the data without firing the app's triggers: {}",
                    db_error(&e)
                )
            })?;
        let rows = db
            .client
            .query(TABLES, &[])
            .await
            .map_err(|e| format!("cannot list the tables: {}", db_error(&e)))?;
        let tables: Vec<Table> = rows
            .iter()
            .map(|r| Table {
                name: r.get(0),
                source: r.get(1),
                label: r.get(2),
                columns: r.get(3),
                quoted: r.get(4),
                generated: r.get(5),
                unstable: r.get(6),
            })
            .collect();
        // No other role may read or change the saved copy: it holds the
        // test data, and its restore SQL runs as a superuser (D-148).
        let mut save = format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; \
             REVOKE ALL ON SCHEMA {schema} FROM PUBLIC;"
        );
        let mut rows = format!(
            "SET LOCAL session_replication_role = replica; SET LOCAL lock_timeout = {};",
            lock_timeout.as_millis().max(1)
        );
        if !tables.is_empty() {
            let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
            rows += &format!("TRUNCATE {};", names.join(", "));
        }
        for (i, t) in tables.iter().enumerate() {
            let columns = t.insertable();
            save += &format!(
                "CREATE TABLE {schema}.t{i} AS SELECT {columns} FROM {};",
                t.source
            );
            // A table with no columns takes no column list.
            let list = if columns.is_empty() {
                String::new()
            } else {
                format!("({columns}) ")
            };
            rows += &format!(
                "INSERT INTO {} {list}OVERRIDING SYSTEM VALUE SELECT * FROM {schema}.t{i};",
                t.name
            );
        }
        db.client
            .simple_query(&save)
            .await
            .map_err(|e| format!("cannot save the start data: {}", db_error(&e)))?;
        // Read the sequences after the copy: the app may insert meanwhile,
        // and a sequence read first could be behind a copied row. Read
        // after, it is at or past every copied value (a gap is harmless).
        let sequences = db
            .client
            .query(SEQUENCES, &[])
            .await
            .map_err(|e| format!("cannot list the sequences: {}", db_error(&e)))?;
        let sequences: String = sequences.iter().map(|r| r.get::<_, String>(0)).collect();
        // Keep the restore next to the copy, so a run that dies (kill -9,
        // power loss) can be undone by the next one (D-144).
        if schema == SCHEMA {
            db.client
                .batch_execute(&format!(
                    "CREATE TABLE {SCHEMA}.restore_sql (sql text NOT NULL)"
                ))
                .await
                .map_err(|e| format!("cannot save the start data: {}", db_error(&e)))?;
            db.client
                .execute(
                    &format!("INSERT INTO {SCHEMA}.restore_sql VALUES ($1)"),
                    // Recovery also drops the copy, before the sequences.
                    &[&format!("{rows}{}{sequences}", drop_both())],
                )
                .await
                .map_err(|e| format!("cannot save the start data: {}", db_error(&e)))?;
        }
        Ok(Snapshot {
            schema,
            tables,
            rows,
            sequences,
        })
    }

    /// If an earlier run died before it put the data back, put back the
    /// start data it saved, then drop its copy (D-144). `Ok(true)` if it did.
    /// Without this, the next `take` would replace that copy with the
    /// changed data, and the start data would be lost.
    pub async fn recover(db: &Db) -> Result<bool, String> {
        let found = db
            .client
            .query_one(
                // Only a copy a superuser made is trusted: its SQL runs with
                // this login's rights, so a table another role made could
                // smuggle in any command.
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM pg_namespace n
                                    JOIN pg_roles o ON o.oid = n.nspowner
                                    WHERE n.nspname = '{SCHEMA}' AND o.rolsuper
                                      -- The SQL and the saved rows it reads are one
                                      -- unit: every table in the schema must be
                                      -- superuser-owned and closed to other roles.
                                      AND NOT EXISTS (
                                          SELECT 1 FROM pg_class c
                                          JOIN pg_roles r ON r.oid = c.relowner
                                          WHERE c.relnamespace = n.oid
                                            AND (NOT r.rolsuper OR EXISTS (
                                                SELECT 1 FROM pg_roles x
                                                WHERE NOT x.rolsuper
                                                  -- Built-in roles such as pg_write_all_data
                                                  -- can write every table by design.
                                                  AND x.rolname NOT LIKE 'pg\\_%'
                                                  AND (has_table_privilege(x.oid, c.oid,
                                                           'INSERT, UPDATE, DELETE, TRUNCATE')
                                                       -- A grant on one column is enough too.
                                                       OR has_any_column_privilege(x.oid, c.oid,
                                                           'INSERT, UPDATE')))))
                                      AND NOT EXISTS (
                                          SELECT 1 FROM pg_roles x
                                          WHERE NOT x.rolsuper
                                            AND x.rolname NOT LIKE 'pg\\_%'
                                            AND (has_schema_privilege(x.oid, n.oid, 'CREATE')
                                                 -- SET ROLE pg_write_all_data works even
                                                 -- for a member that does not inherit it.
                                                 OR pg_has_role(x.oid, 'pg_write_all_data',
                                                                'MEMBER')))),
                            to_regclass('{SCHEMA}.restore_sql') IS NOT NULL"
                ),
                &[],
            )
            .await
            .map_err(|e| format!("cannot look for a saved copy: {}", db_error(&e)))?;
        let (trusted, exists): (bool, bool) = (found.get(0), found.get(1));
        if !exists {
            return Ok(false);
        }
        if !trusted {
            return Err(format!(
                "{SCHEMA}.restore_sql exists, but it is not owned only by superusers or other \
                 roles can change it, so InterLeave will not run it. Check it, then run: DROP SCHEMA {SCHEMA}, {PREFIX_SCHEMA} CASCADE"
            ));
        }
        let row = db
            .client
            .query_opt(&format!("SELECT sql FROM {SCHEMA}.restore_sql"), &[])
            .await
            .map_err(|e| format!("cannot read the saved copy: {}", db_error(&e)))?;
        // No row: the run stopped while it was still saving, before it
        // changed any data. The next save replaces the half-made copy.
        let Some(row) = row else {
            return Ok(false);
        };
        // It restores and drops the copy in one Query, so one transaction:
        // a stop between the two cannot leave a done restore to do again.
        let sql: String = row.get(0);
        db.client.simple_query(&sql).await.map_err(|e| {
            format!(
                "an earlier run stopped before it put the data back, and its saved \
                 copy cannot be restored ({}). Restore the database yourself, then \
                 run: DROP SCHEMA {SCHEMA}, {PREFIX_SCHEMA} CASCADE",
                db_error(&e)
            )
        })?;
        Ok(true)
    }

    /// Put the start data back, in one transaction.
    pub async fn restore(&self, db: &Db) -> Result<(), String> {
        let sql = format!("{}{}", self.rows, self.sequences);
        // The reset locks every table, one by one, while the app may still
        // read some (a background job, work left from the last request). When
        // the two wait for each other, Postgres fails one side. If that is the
        // reset, its transaction changed nothing, so it tries again (D-154).
        let mut tries = 1;
        loop {
            match db.client.simple_query(&sql).await {
                Ok(_) => return Ok(()),
                Err(e) if tries < DEADLOCK_TRIES && is_deadlock(&e) => tries += 1,
                Err(e) => return Err(format!("cannot reset the data: {}", db_error(&e))),
            }
        }
    }

    /// Put the start data back and drop the saved copy, in one transaction,
    /// so the saved restore SQL is gone exactly when it has run.
    pub async fn restore_and_remove(&self, db: &Db) -> Result<(), String> {
        // The drop comes before the sequences: if it cannot get its lock,
        // the transaction fails before any `setval` runs.
        let sql = format!(
            "{}DROP SCHEMA IF EXISTS {} CASCADE;{}",
            self.rows,
            self.schemas(),
            self.sequences
        );
        db.client
            .simple_query(&sql)
            .await
            .map(|_| ())
            .map_err(|e| format!("cannot reset the data: {}", db_error(&e)))
    }

    /// The schemas to drop: removing the start data also removes a prefix
    /// copy that an early stop left behind.
    fn schemas(&self) -> String {
        if self.schema == SCHEMA {
            format!("{SCHEMA}, {PREFIX_SCHEMA}")
        } else {
            self.schema.to_string()
        }
    }

    /// Remove the saved copy. Call after the last restore. Removing the
    /// start data also removes a prefix copy that an early stop left behind.
    pub async fn remove(&self, db: &Db) -> Result<(), String> {
        let schemas = self.schemas();
        db.client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schemas} CASCADE"))
            .await
            .map_err(|e| format!("cannot drop {schemas}: {}", db_error(&e)))
    }

    /// Read every saved table, all columns as text.
    pub async fn state(&self, db: &Db) -> Result<State, String> {
        let mut state = State::default();
        for t in &self.tables {
            let rows = if t.quoted.is_empty() {
                // `SELECT FROM t` has no columns to read; count the rows.
                let count = db
                    .client
                    .query_one(&format!("SELECT count(*) FROM {}", t.source), &[])
                    .await
                    .map_err(|e| format!("cannot read {}: {}", t.label, db_error(&e)))?
                    .get::<_, i64>(0);
                vec![Vec::new(); usize::try_from(count).unwrap_or(0)]
            } else {
                let sql = format!("SELECT {} FROM {}", t.quoted.join(", "), t.source);
                let messages = db
                    .client
                    .simple_query(&sql)
                    .await
                    .map_err(|e| format!("cannot read {}: {}", t.label, db_error(&e)))?;
                messages
                    .iter()
                    .filter_map(|m| match m {
                        SimpleQueryMessage::Row(row) => Some(
                            (0..row.len())
                                .map(|i| row.get(i).map(str::to_owned))
                                .collect(),
                        ),
                        _ => None,
                    })
                    .collect()
            };
            state.tables.insert(
                t.label.clone(),
                Rows {
                    columns: t.columns.clone(),
                    unstable: t.unstable.clone(),
                    rows,
                },
            );
        }
        Ok(state)
    }
}

fn first_value(messages: &[SimpleQueryMessage]) -> Option<&str> {
    messages.iter().find_map(|m| match m {
        SimpleQueryMessage::Row(row) => row.get(0),
        _ => None,
    })
}

/// Postgres's own message, not tokio-postgres's "db error" wrapper.
/// How many times a reset runs before a deadlock stops the run (D-154).
const DEADLOCK_TRIES: u32 = 5;

fn is_deadlock(e: &tokio_postgres::Error) -> bool {
    e.code() == Some(&tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED)
}

fn db_error(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!("{} ({})", db.message(), db.code().code()),
        None => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::hide_password;

    #[test]
    fn a_password_never_shows_in_an_error() {
        assert_eq!(
            hide_password("postgresql://shop:p@ss@127.0.0.1:5432/db?x=1"),
            "postgresql://shop:***@127.0.0.1:5432/db?x=1"
        );
        assert_eq!(
            hide_password("postgresql://shop@127.0.0.1/db"),
            "postgresql://shop@127.0.0.1/db"
        );
        assert_eq!(
            hide_password("postgres://u@127.0.0.1/db?sslmode=disable&password=pw"),
            "postgres://u@127.0.0.1/db?sslmode=disable&password=***"
        );
        assert_eq!(
            hide_password("postgresql+psycopg://u:pw@127.0.0.1:invalid/db"),
            "postgresql+psycopg://u:***@127.0.0.1:invalid/db"
        );
        // A raw `/` or `?` in the password is hidden too.
        assert_eq!(
            hide_password("postgres://u:demo?secret@127.0.0.1:invalid/db"),
            "postgres://u:***@127.0.0.1:invalid/db"
        );
        assert_eq!(
            hide_password("postgres://u:pa/ss@host/db"),
            "postgres://u:***@host/db"
        );
        // Another scheme is not parsed, so none of it is shown.
        for other in [
            "mysql://u:pw@127.0.0.1/db",
            "mysql://127.0.0.1/db?%70assword=pw",
        ] {
            assert!(!hide_password(other).contains("pw"), "{other}");
        }
        // key=value settings whose password holds "://" are not a URL.
        assert!(!hide_password("host=h password='a://b@c'").contains("a://b"));
        // The driver decodes query keys, so an encoded key is hidden too.
        assert_eq!(
            hide_password("postgres://u@127.0.0.1/db?%70assword=pw"),
            "postgres://u@127.0.0.1/db?%70assword=***"
        );
        assert_eq!(
            hide_password("host=h user=u password = 'se cret' dbname=d"),
            "(connection settings not shown; they may hold a password)"
        );
    }
}
