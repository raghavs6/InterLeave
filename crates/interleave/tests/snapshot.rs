//! The verdict's snapshot and reset on a real Postgres (D-120, D-122).
//!
//! Needs the test Postgres (`INTERLEAVE_TEST_PG`, `PGUSER=postgres`), as
//! `passthrough.rs` does. Each test makes its own database.

use std::net::SocketAddr;
use std::time::Duration;

use interleave::{Db, Snapshot};
use tokio_postgres::{Client, NoTls};

const PG_ENV: &str = "INTERLEAVE_TEST_PG";

/// Roles belong to the whole server, so a test that changes one could make
/// another test's recover refuse its copy. Tests that call recover take turns.
static ROLES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn upstream() -> SocketAddr {
    let value = std::env::var(PG_ENV)
        .unwrap_or_else(|_| panic!("{PG_ENV} is not set; see the top of tests/passthrough.rs"));
    value
        .parse()
        .unwrap_or_else(|e| panic!("{PG_ENV}={value:?} is not host:port: {e}"))
}

fn dsn(user: &str, db: &str) -> String {
    let pg = upstream();
    format!(
        "host={} port={} user={user} dbname={db}",
        pg.ip(),
        pg.port()
    )
}

async fn connect(dsn: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(dsn, NoTls)
        .await
        .expect("connect to the test Postgres");
    tokio::spawn(connection);
    client
}

/// A new, empty database `db`, built from `setup`.
async fn fresh(db: &str, setup: &str) -> Client {
    let admin = connect(&dsn("postgres", "postgres")).await;
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
        .await
        .expect("drop");
    admin
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .await
        .expect("create");
    let client = connect(&dsn("postgres", db)).await;
    client.batch_execute(setup).await.expect("setup");
    client
}

async fn text(client: &Client, sql: &str) -> String {
    let rows = client.query(sql, &[]).await.expect("query");
    rows.iter()
        .map(|r| {
            r.get::<_, Option<String>>(0)
                .unwrap_or_else(|| "NULL".into())
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The awkward cases together: a foreign key, an ALWAYS identity, a
/// generated column, a trigger that writes elsewhere, a mixed-case name in
/// another schema, inheritance, a partitioned table and a free sequence.
const SHOP: &str = r#"
CREATE TABLE coupons (code text PRIMARY KEY, used boolean NOT NULL);
CREATE TABLE redemptions (
    id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    code text NOT NULL REFERENCES coupons (code),
    shout text GENERATED ALWAYS AS (upper(code)) STORED
);
CREATE TABLE audit (n serial PRIMARY KEY, what text, at timestamptz(0) DEFAULT now());
CREATE FUNCTION log_it() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN INSERT INTO audit (what) VALUES (NEW.code); RETURN NEW; END $$;
CREATE TRIGGER log_it AFTER INSERT ON redemptions FOR EACH ROW EXECUTE FUNCTION log_it();
CREATE SCHEMA shop;
CREATE TABLE shop."Orders" (id serial PRIMARY KEY, "Qty" int);
CREATE TABLE animals (name text);
CREATE TABLE dogs (bark text) INHERITS (animals);
CREATE TABLE events (day int, what text) PARTITION BY RANGE (day);
CREATE TABLE events_low PARTITION OF events FOR VALUES FROM (0) TO (10);
CREATE TABLE events_high PARTITION OF events FOR VALUES FROM (10) TO (100);
CREATE SEQUENCE tickets;
INSERT INTO coupons VALUES ('SAVE10', false), ('SAFE10', false);
INSERT INTO redemptions (code) VALUES ('SAFE10');
INSERT INTO shop."Orders" ("Qty") VALUES (3);
INSERT INTO animals VALUES ('cat');
INSERT INTO dogs VALUES ('rex', 'woof');
INSERT INTO events VALUES (1, 'a'), (50, 'b');
"#;

/// What the app does in a run: change every table and sequence.
const RUN: &str = r#"
UPDATE coupons SET used = true;
INSERT INTO redemptions (code) VALUES ('SAVE10'), ('SAVE10');
INSERT INTO shop."Orders" ("Qty") VALUES (5);
DELETE FROM animals;
INSERT INTO events VALUES (2, 'c');
SELECT nextval('tickets');
"#;

async fn everything(c: &Client) -> String {
    let sql = [
        "SELECT string_agg(code || used, ',' ORDER BY code) FROM coupons",
        "SELECT string_agg(id || code || shout, ',' ORDER BY id) FROM redemptions",
        "SELECT string_agg(n || what || at, ',' ORDER BY n) FROM audit",
        r#"SELECT string_agg(id || ':' || "Qty", ',' ORDER BY id) FROM shop."Orders""#,
        "SELECT string_agg(name, ',' ORDER BY name) FROM animals",
        "SELECT string_agg(name || bark, ',') FROM dogs",
        "SELECT string_agg(day || what, ',' ORDER BY day) FROM events",
        // The next numbers each sequence hands out.
        "SELECT nextval('tickets')::text || ',' || nextval('audit_n_seq') \
         || ',' || nextval(pg_get_serial_sequence('redemptions', 'id'))",
    ]
    .join(" UNION ALL ");
    text(c, &sql).await
}

#[tokio::test]
async fn restore_puts_every_table_and_sequence_back() {
    let db = "interleave_test_snapshot";
    let app = fresh(db, SHOP).await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let snapshot = Snapshot::take(&side, Duration::from_secs(5))
        .await
        .expect("take");
    // `everything` itself calls nextval, so reset after each look.
    let start = everything(&app).await;
    snapshot
        .restore(&side)
        .await
        .expect("restore after the read");
    let before = text(&app, "SELECT count(*)::text FROM audit").await;

    for _ in 0..2 {
        app.batch_execute(RUN).await.expect("run");
        assert_ne!(everything(&app).await, start);
        snapshot.restore(&side).await.expect("restore");
        // The trigger did not fire during the restore: audit is as it was.
        assert_eq!(text(&app, "SELECT count(*)::text FROM audit").await, before);
        assert_eq!(everything(&app).await, start);
        snapshot.restore(&side).await.expect("restore");
    }
    snapshot.remove(&side).await.expect("remove");
    assert_eq!(
        text(
            &app,
            "SELECT count(*)::text FROM pg_namespace WHERE nspname = 'interleave_snapshot'"
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn state_reads_each_table_once_and_marks_sequence_columns() {
    let db = "interleave_test_state";
    let _app = fresh(db, SHOP).await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let snapshot = Snapshot::take(&side, Duration::from_secs(5))
        .await
        .expect("take");
    let state = snapshot.state(&side).await.expect("state");
    let names: Vec<&str> = state.tables.keys().map(String::as_str).collect();
    // No partitions on their own, and nothing from the snapshot schema.
    assert_eq!(
        names,
        [
            "animals",
            "audit",
            "coupons",
            "dogs",
            "events",
            "redemptions",
            "shop.Orders"
        ]
    );
    // `animals` holds only its own row; the dog is read once, under `dogs`.
    assert_eq!(state.tables["animals"].rows, [[Some("cat".to_string())]]);
    assert_eq!(state.tables["events"].rows.len(), 2);
    let r = &state.tables["redemptions"];
    assert_eq!(r.columns, ["id", "code", "shout"]);
    assert_eq!(r.unstable, [true, false, false]);
    assert_eq!(
        r.rows,
        [[
            Some("1".into()),
            Some("SAFE10".into()),
            Some("SAFE10".into())
        ]]
    );
    assert_eq!(state.tables["shop.Orders"].unstable, [true, false]);
    assert_eq!(state.tables["audit"].unstable, [true, false, true]);
    snapshot.remove(&side).await.expect("remove");
}

#[tokio::test]
async fn take_replaces_a_snapshot_left_by_a_stopped_run() {
    let db = "interleave_test_leftover";
    let app = fresh(
        db,
        "CREATE TABLE t (x int); INSERT INTO t VALUES (1);\
         CREATE SCHEMA interleave_snapshot; CREATE TABLE interleave_snapshot.t0 (junk text);",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let snapshot = Snapshot::take(&side, Duration::from_secs(5))
        .await
        .expect("take");
    app.batch_execute("INSERT INTO t VALUES (2)").await.unwrap();
    snapshot.restore(&side).await.expect("restore");
    assert_eq!(
        text(&app, "SELECT string_agg(x::text, ',') FROM t").await,
        "1"
    );
}

/// The app keeps a transaction open on a table: the reset gives up after its
/// lock timeout instead of hanging, and changes nothing.
#[tokio::test]
async fn a_reset_blocked_by_the_app_fails_after_its_timeout() {
    let db = "interleave_test_blocked";
    let app = fresh(db, "CREATE TABLE t (x int); INSERT INTO t VALUES (1);").await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let snapshot = Snapshot::take(&side, Duration::from_millis(200))
        .await
        .expect("take");
    app.batch_execute("INSERT INTO t VALUES (2); BEGIN; SELECT * FROM t;")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let err = snapshot.restore(&side).await.expect_err("blocked");
    assert!(err.contains("lock timeout"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(3));
    app.batch_execute("COMMIT").await.unwrap();
    assert_eq!(
        text(&app, "SELECT string_agg(x::text, ',' ORDER BY x) FROM t").await,
        "1,2"
    );
    // The side connection still works after the failed reset.
    snapshot.restore(&side).await.expect("restore");
    assert_eq!(
        text(&app, "SELECT string_agg(x::text, ',') FROM t").await,
        "1"
    );
}

#[tokio::test]
async fn take_needs_a_superuser() {
    let db = "interleave_test_nosuper";
    let app = fresh(db, "CREATE TABLE t (x int);").await;
    app.batch_execute(
        "DO $$ BEGIN CREATE ROLE interleave_plain LOGIN; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
    )
    .await
    .unwrap();
    let side = Db::connect(&dsn("interleave_plain", db))
        .await
        .expect("connect");
    let err = Snapshot::take(&side, Duration::from_secs(1))
        .await
        .expect_err("not a superuser");
    assert!(err.contains("superuser"), "{err}");
}

#[tokio::test]
async fn invariants_are_true_only_for_true() {
    let db = "interleave_test_invariants";
    let _app = fresh(db, "CREATE TABLE t (x int); INSERT INTO t VALUES (1);").await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let got = side
        .invariants(&[
            "SELECT count(*) = 1 FROM t".into(),
            "SELECT count(*) = 2 FROM t".into(),
            "SELECT NULL::boolean".into(),
            "SELECT x = 1 FROM t WHERE false".into(),
            "SELECT nope FROM t".into(),
        ])
        .await;
    assert_eq!(got[..4], [Ok(true), Ok(false), Ok(false), Ok(false)]);
    assert!(
        got[4].as_ref().is_err_and(|e| e.contains("nope")),
        "{got:?}"
    );
}

/// A run that was killed hard leaves the saved copy behind. The next run
/// finds it, puts the start data back and removes the copy (D-144).
#[tokio::test]
async fn recover_puts_back_the_data_a_killed_run_left_changed() {
    let _roles = ROLES.lock().await;
    let db = "interleave_test_recover";
    let app = fresh(db, "CREATE TABLE t (x int); INSERT INTO t VALUES (1);").await;
    {
        let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
        let _left = Snapshot::take(&side, Duration::from_secs(5))
            .await
            .expect("take");
        app.batch_execute("DELETE FROM t; INSERT INTO t VALUES (7), (8);")
            .await
            .unwrap();
        // The run dies here: no restore, no remove.
    }
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    assert!(Snapshot::recover(&side).await.expect("recover"));
    assert_eq!(
        text(&app, "SELECT string_agg(x::text, ',') FROM t").await,
        "1"
    );
    assert_eq!(
        text(
            &app,
            "SELECT count(*)::text FROM pg_namespace WHERE nspname LIKE 'interleave_snapshot%'"
        )
        .await,
        "0"
    );
    assert!(!Snapshot::recover(&side).await.expect("nothing to do"));
}

/// A run killed while it was still saving leaves `restore_sql` with no row.
/// Nothing was changed yet, so recover does nothing and the next save works.
#[tokio::test]
async fn recover_skips_a_copy_that_was_never_finished() {
    let _roles = ROLES.lock().await;
    let db = "interleave_test_recover_half";
    let app = fresh(
        db,
        "CREATE TABLE t (x int); INSERT INTO t VALUES (1);\
         CREATE SCHEMA interleave_snapshot;\
         CREATE TABLE interleave_snapshot.restore_sql (sql text NOT NULL);",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    assert!(!Snapshot::recover(&side).await.expect("recover"));
    let snapshot = Snapshot::take(&side, Duration::from_secs(5))
        .await
        .expect("take");
    app.batch_execute("INSERT INTO t VALUES (2)").await.unwrap();
    snapshot.restore(&side).await.expect("restore");
    assert_eq!(
        text(&app, "SELECT string_agg(x::text, ',') FROM t").await,
        "1"
    );
}

/// Only one run per database: a second claim fails while the first
/// connection holds it, and works once that connection is gone.
#[tokio::test]
async fn a_second_run_on_the_same_database_is_refused() {
    let db = "interleave_test_claim";
    fresh(db, "CREATE TABLE t (x int);").await;
    let first = Db::connect(&dsn("postgres", db)).await.expect("connect");
    first.claim().await.expect("first claim");
    let second = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let err = second.claim().await.expect_err("second claim");
    assert!(err.contains("another InterLeave run"), "{err}");
    drop(first);
    // The lock goes with the session; give the server a moment to see it.
    let mut ok = false;
    for _ in 0..50 {
        if second.claim().await.is_ok() {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ok, "the claim is free once the first run is gone");
}

/// A restore_sql table that no superuser owns is not run: its SQL would run
/// with InterLeave's superuser rights.
#[tokio::test]
async fn recover_refuses_a_copy_no_superuser_made() {
    let _roles = ROLES.lock().await;
    let db = "interleave_test_recover_untrusted";
    let app = fresh(
        db,
        "CREATE TABLE t (x int); INSERT INTO t VALUES (1);\
         DO $$ BEGIN CREATE ROLE il_untrusted; EXCEPTION WHEN duplicate_object THEN NULL; END $$;\
         CREATE SCHEMA interleave_snapshot AUTHORIZATION il_untrusted;\
         CREATE TABLE interleave_snapshot.restore_sql (sql text NOT NULL);\
         INSERT INTO interleave_snapshot.restore_sql VALUES ('DROP TABLE t');\
         ALTER TABLE interleave_snapshot.restore_sql OWNER TO il_untrusted;",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let err = Snapshot::recover(&side).await.expect_err("untrusted");
    assert!(err.contains("other roles can change it"), "{err}");
    assert_eq!(text(&app, "SELECT x::text FROM t").await, "1");
}

/// A copy a superuser made, but that another role was granted the right to
/// change, is not run either.
#[tokio::test]
async fn recover_refuses_a_copy_another_role_can_change() {
    let _roles = ROLES.lock().await;
    let db = "interleave_test_recover_granted";
    let app = fresh(
        db,
        "CREATE TABLE t (x int); INSERT INTO t VALUES (1);\
         DO $$ BEGIN CREATE ROLE il_untrusted; EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let _left = Snapshot::take(&side, Duration::from_secs(5))
        .await
        .expect("take");
    app.batch_execute(
        "GRANT USAGE ON SCHEMA interleave_snapshot TO il_untrusted;\
         GRANT UPDATE ON interleave_snapshot.restore_sql TO il_untrusted;",
    )
    .await
    .unwrap();
    let err = Snapshot::recover(&side).await.expect_err("granted");
    assert!(err.contains("other roles can change it"), "{err}");
    // A copy nobody else can change is trusted.
    app.batch_execute("REVOKE UPDATE ON interleave_snapshot.restore_sql FROM il_untrusted;")
        .await
        .unwrap();
    // A grant on the one column is enough to change the SQL, too.
    app.batch_execute("GRANT UPDATE (sql) ON interleave_snapshot.restore_sql TO il_untrusted;")
        .await
        .unwrap();
    let err = Snapshot::recover(&side).await.expect_err("column grant");
    assert!(err.contains("other roles can change it"), "{err}");
    app.batch_execute("REVOKE UPDATE (sql) ON interleave_snapshot.restore_sql FROM il_untrusted;")
        .await
        .unwrap();
    // The saved rows count too: the SQL puts them back as a superuser.
    app.batch_execute("GRANT UPDATE ON interleave_snapshot.t0 TO il_untrusted;")
        .await
        .unwrap();
    let err = Snapshot::recover(&side).await.expect_err("data grant");
    assert!(err.contains("other roles can change it"), "{err}");
    app.batch_execute("REVOKE UPDATE ON interleave_snapshot.t0 FROM il_untrusted;")
        .await
        .unwrap();
    // A role that can SET ROLE to pg_write_all_data can write it too, even
    // without inheriting its rights.
    app.batch_execute(
        "ALTER ROLE il_untrusted NOINHERIT; GRANT pg_write_all_data TO il_untrusted;",
    )
    .await
    .unwrap();
    let err = Snapshot::recover(&side).await.expect_err("predefined role");
    assert!(err.contains("other roles can change it"), "{err}");
    app.batch_execute(
        "REVOKE pg_write_all_data FROM il_untrusted; ALTER ROLE il_untrusted INHERIT;",
    )
    .await
    .unwrap();
    assert!(Snapshot::recover(&side).await.expect("trusted"));
}

#[tokio::test]
async fn a_failed_put_back_leaves_the_sequences_alone() {
    let _roles = ROLES.lock().await;
    let db = "interleave_test_put_back_locked";
    let app = fresh(
        db,
        "CREATE TABLE t (id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, x int);\
         INSERT INTO t (x) VALUES (1);",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let snapshot = Snapshot::take(&side, Duration::from_millis(200))
        .await
        .expect("take");
    app.batch_execute("INSERT INTO t (x) VALUES (2);")
        .await
        .unwrap();
    // Another session reads the saved copy, so dropping it must wait and
    // times out. Nothing may change: not the rows, not the sequence.
    let reader = connect(&dsn("postgres", db)).await;
    reader
        .batch_execute("BEGIN; SELECT * FROM interleave_snapshot.restore_sql;")
        .await
        .unwrap();
    snapshot
        .restore_and_remove(&side)
        .await
        .expect_err("the drop waits for the reader");
    assert_eq!(
        text(&app, "SELECT x::text FROM t ORDER BY x").await,
        "1 | 2"
    );
    app.batch_execute("INSERT INTO t (x) VALUES (3);")
        .await
        .expect("the sequence was not set back");
    reader.batch_execute("ROLLBACK").await.unwrap();
    // The saved SQL that recovery runs has the same order.
    assert!(Snapshot::recover(&side).await.expect("recover"));
    assert_eq!(text(&app, "SELECT x::text FROM t ORDER BY x").await, "1");
}

#[tokio::test]
async fn size_counts_a_user_schema_that_only_looks_like_the_copy() {
    let db = "interleave_test_size_names";
    let _app = fresh(
        db,
        "CREATE TABLE small (x int); INSERT INTO small VALUES (1);\
         CREATE SCHEMA interleave_snapshot_archive;\
         CREATE TABLE interleave_snapshot_archive.big AS SELECT g FROM generate_series(1, 500) g;\
         ANALYZE;",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    let (_, rows, table) = side.size().await.expect("size");
    assert_eq!(table, "big");
    assert!(rows >= 500.0, "{rows}");
}

/// A live app reads two tables while the reset locks them one by one, in
/// another order. Postgres breaks the deadlock by failing one side; when that
/// is the reset, it tries again (D-154) instead of stopping the whole run.
#[tokio::test]
async fn a_reset_that_loses_a_deadlock_tries_again() {
    let db = "interleave_test_deadlock";
    let app = fresh(
        db,
        "CREATE TABLE a (x int); CREATE TABLE b (x int); INSERT INTO a VALUES (1); INSERT INTO b VALUES (1);",
    )
    .await;
    let side = Db::connect(&dsn("postgres", db)).await.expect("connect");
    // Longer than deadlock_timeout (1 s), so the deadlock is found first.
    let snapshot = Snapshot::take(&side, Duration::from_secs(5))
        .await
        .expect("take");
    app.batch_execute("INSERT INTO a VALUES (2)").await.unwrap();
    app.batch_execute("BEGIN; SELECT * FROM b;").await.unwrap();
    // The reset locks a, then waits for b.
    let reset = tokio::spawn(async move { snapshot.restore(&side).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The app now waits for a: a deadlock. The reset waited first, so its
    // check runs first and Postgres fails the reset.
    app.batch_execute("SELECT * FROM a; COMMIT;").await.unwrap();
    reset
        .await
        .unwrap()
        .expect("the reset tries again and succeeds");
    assert_eq!(
        text(&app, "SELECT string_agg(x::text, ',') FROM a").await,
        "1"
    );
}
