//! The analyzer (phase 4): find requests that read a table and later write it.
//!
//! Files in, file out: `trace.jsonl` and `scenario.yaml` go in, `candidates.json`
//! comes out. No network and no database. Each statement's text is parsed with
//! `pg_query`, the real Postgres parser (D-103), which tells us the tables a
//! statement reads and writes without running it.
//!
//! A *candidate* is a suspect, not a bug: only the attack (phases 5 and 6) can
//! prove a bug.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use pg_query::protobuf::{LockClauseStrength, a_const};
use pg_query::{Node, NodeEnum, NodeRef};
use serde::{Deserialize, Serialize};

use crate::scenario::{Request, Scenario};

/// The `candidates.json` format version. Bump it when a field changes meaning.
/// 3: `path` names the GraphQL operation too (D-152).
pub const VERSION: u32 = 3;

/// The fields of a `trace.jsonl` line that the analyzer uses (D-049, D-090).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TraceLine {
    pub seq: u64,
    pub request: Option<u64>,
    pub sql: String,
}

/// Read `trace.jsonl`. A line that is not valid JSON is an error that names
/// its line number: the file is ours, so a bad line means a bad file.
pub fn load_trace(path: &Path) -> io::Result<Vec<TraceLine>> {
    let text = std::fs::read_to_string(path).map_err(|e| with_path(path, e))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| {
            serde_json::from_str(line).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} line {}: {e}", path.display(), i + 1),
                )
            })
        })
        .collect()
}

/// An I/O error that names its file: "scenario.yaml: No such file or directory".
fn with_path(path: &Path, e: io::Error) -> io::Error {
    let text = e.to_string();
    if text.contains(&path.display().to_string()) {
        return e; // already named (a parse error from `Scenario::load`)
    }
    io::Error::new(e.kind(), format!("{}: {text}", path.display()))
}

/// What `candidates.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidates {
    pub version: u32,
    pub candidates: Vec<Candidate>,
    pub skipped: Skipped,
}

/// One request (shape) that reads `table` and later writes it (D-105).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// The example request: its id in `scenario.yaml` and the trace.
    pub request: u64,
    /// Every recorded request with the same SQL shape, this one first (D-107).
    pub same_shape: Vec<u64>,
    pub method: String,
    /// The request's path, for people: with the GraphQL operation after it,
    /// such as `/graphql/ checkoutComplete` (D-152).
    pub path: String,
    pub table: String,
    /// The hold point: the last read of `table` before the first write (D-110).
    pub read: Point,
    /// The first write of `table` after a read of it.
    pub write: Point,
    /// Row locks and isolation levels seen; labels, not a verdict (D-106).
    pub protection: Vec<Protection>,
    /// False when the read and the write are in one trace line (one message).
    /// The gate holds only between messages, so it cannot split them (D-110).
    pub gateable: bool,
}

/// One statement of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    /// The trace line's `seq`.
    pub seq: u64,
    /// Its place in the request: 0 is the request's first statement.
    pub index: usize,
    pub sql: String,
    pub fingerprint: String,
    /// Which run of a statement with this fingerprint it is in the request:
    /// 1 = the first. The gate holds before this run of `write` (D-112,
    /// D-130). A statement that does not parse has no fingerprint; then its
    /// exact text counts. Files from before this field read as 1.
    #[serde(default = "first")]
    pub occurrence: u32,
}

fn first() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    /// `SELECT ... FOR UPDATE` or `FOR NO KEY UPDATE` on a read of the table.
    ForUpdate,
    /// `SELECT ... FOR SHARE` or `FOR KEY SHARE` on a read of the table.
    ForShare,
    RepeatableRead,
    Serializable,
}

/// What the analyzer did not look at, and why (D-091: say how often, never guess).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    /// Trace lines with `"request": null`.
    pub untagged: u64,
    /// Request ids in the trace with no entry in the scenario (the app never
    /// answered, D-096). They cannot be replayed.
    pub no_scenario: Vec<u64>,
    /// Lines `pg_query` could not parse. They are left out of the analysis.
    pub unparsed: Vec<Unparsed>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unparsed {
    pub seq: u64,
    pub error: String,
}

/// What one trace line does, from its parse tree. A line can hold several
/// statements (`SELECT 1; UPDATE t ...` in one simple Query); then the sets
/// are the union.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Statement {
    pub reads: BTreeSet<String>,
    pub writes: BTreeSet<String>,
    /// Tables read with a row lock, and the strongest lock.
    pub locked: BTreeMap<String, Protection>,
    /// An isolation level this line sets (`SET TRANSACTION ...`, `BEGIN ISOLATION LEVEL ...`).
    pub isolation: Option<Protection>,
    pub fingerprint: String,
}

/// Parse one trace line's SQL. The error is `pg_query`'s message.
pub fn parse_statement(sql: &str) -> Result<Statement, String> {
    let parsed = pg_query::parse(sql, 0).map_err(|e| e.to_string())?;
    // FULL_RELNAME: by default the fingerprint ignores digits in table names,
    // so `orders_2024_01` and `orders_2024_02` would look the same (D-103).
    let fingerprint = pg_query::fingerprint(sql, 0, pg_query::FingerprintOptions::FULL_RELNAME)
        .map_err(|e| e.to_string())?
        .hex;
    let mut statement = Statement {
        fingerprint,
        ..Statement::default()
    };
    // `pg_query` lists a CTE's name as a table when the name is used before
    // the parser has seen the CTE, so drop CTE names here (D-103).
    let ctes: BTreeSet<&str> = parsed.cte_names.iter().map(String::as_str).collect();
    for (table, context) in &parsed.tables {
        let table = table_name(table);
        if ctes.contains(table.as_str()) {
            continue;
        }
        match context {
            pg_query::Context::Select => {
                statement.reads.insert(table);
            }
            pg_query::Context::DML => {
                statement.writes.insert(table);
            }
            // DDL (CREATE, DROP) and function calls are not reads or writes of rows.
            _ => {}
        }
    }
    for (node, _depth, _context, _) in parsed.protobuf.nodes() {
        match node {
            NodeRef::SelectStmt(select) => {
                let Some(lock) = strongest_lock(&select.locking_clause) else {
                    continue;
                };
                // The lock covers the tables in this SELECT's own FROM list.
                for table in from_tables(&select.from_clause) {
                    let entry = statement.locked.entry(table).or_insert(lock);
                    *entry = (*entry).min(lock); // ForUpdate < ForShare
                }
            }
            NodeRef::VariableSetStmt(set) => {
                // `SET TRANSACTION ISOLATION LEVEL ...` keeps the level in a
                // DefElem; `SET [default_]transaction_isolation = ...` in args.
                if set.name.ends_with("transaction_isolation") {
                    statement.isolation = set.args.first().and_then(level).or(statement.isolation);
                }
                statement.isolation = isolation_option(&set.args).or(statement.isolation);
            }
            NodeRef::TransactionStmt(begin) => {
                statement.isolation = isolation_option(&begin.options).or(statement.isolation);
            }
            _ => {}
        }
    }
    Ok(statement)
}

/// `public.coupons` and `coupons` are the same table for an app that uses
/// the default schema, so drop `public.` (D-105).
fn table_name(name: &str) -> String {
    name.strip_prefix("public.").unwrap_or(name).to_owned()
}

/// The strongest row lock in a SELECT's locking clauses, if any.
fn strongest_lock(clauses: &[Node]) -> Option<Protection> {
    clauses
        .iter()
        .filter_map(|n| match &n.node {
            Some(NodeEnum::LockingClause(c)) => match LockClauseStrength::try_from(c.strength) {
                Ok(LockClauseStrength::LcsForupdate | LockClauseStrength::LcsFornokeyupdate) => {
                    Some(Protection::ForUpdate)
                }
                Ok(LockClauseStrength::LcsForshare | LockClauseStrength::LcsForkeyshare) => {
                    Some(Protection::ForShare)
                }
                _ => None,
            },
            _ => None,
        })
        .min()
}

/// Table names directly in a FROM list (also inside joins).
fn from_tables(from: &[Node]) -> Vec<String> {
    let mut out = Vec::new();
    for node in from {
        match &node.node {
            Some(NodeEnum::RangeVar(v)) => {
                let name = if v.schemaname.is_empty() {
                    v.relname.clone()
                } else {
                    format!("{}.{}", v.schemaname, v.relname)
                };
                out.push(table_name(&name));
            }
            Some(NodeEnum::JoinExpr(j)) => {
                let sides = [j.larg.as_deref(), j.rarg.as_deref()];
                out.extend(from_tables(
                    &sides.into_iter().flatten().cloned().collect::<Vec<_>>(),
                ));
            }
            _ => {}
        }
    }
    out
}

/// The level in a `transaction_isolation` option, if the list has one.
fn isolation_option(options: &[Node]) -> Option<Protection> {
    options.iter().find_map(|n| match &n.node {
        Some(NodeEnum::DefElem(d)) if d.defname == "transaction_isolation" => {
            d.arg.as_deref().and_then(level)
        }
        _ => None,
    })
}

/// `'serializable'` or `'repeatable read'` as a label; other levels are none.
fn level(node: &Node) -> Option<Protection> {
    let text = match &node.node {
        Some(NodeEnum::AConst(c)) => match &c.val {
            Some(a_const::Val::Sval(s)) => s.sval.as_str(),
            _ => return None,
        },
        _ => return None,
    };
    match text.to_ascii_lowercase().as_str() {
        "serializable" => Some(Protection::Serializable),
        "repeatable read" => Some(Protection::RepeatableRead),
        _ => None,
    }
}

/// `interleave analyze`: read both files, analyze, write `candidates.json`
/// (pretty JSON, so a person can read it and delete a candidate by hand).
pub fn analyze_files(trace: &Path, scenario: &Path, out: &Path) -> io::Result<Candidates> {
    let lines = load_trace(trace)?;
    let scenario = Scenario::load(scenario).map_err(|e| with_path(scenario, e))?;
    let found = analyze(&lines, &scenario);
    let mut text = serde_json::to_string_pretty(&found).map_err(io::Error::other)?;
    text.push('\n');
    std::fs::write(out, text).map_err(|e| with_path(out, e))?;
    Ok(found)
}

/// Read `candidates.json` (for `interleave attack`).
pub fn load_candidates(path: &Path) -> io::Result<Candidates> {
    let text = std::fs::read_to_string(path).map_err(|e| with_path(path, e))?;
    let found: Candidates = serde_json::from_str(&text).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", path.display()),
        )
    })?;
    if found.version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: version {} (this build reads {VERSION}); run interleave analyze again",
                path.display(),
                found.version
            ),
        ));
    }
    Ok(found)
}

/// The summary `interleave analyze` prints: one block per candidate.
pub fn summary(found: &Candidates) -> String {
    let mut out = format!("{} candidates\n", found.candidates.len());
    for (i, c) in found.candidates.iter().enumerate() {
        let mut head = format!("{}. {} {}  table {}", i + 1, c.method, c.path, c.table);
        if c.same_shape.len() > 1 {
            head += &format!("  ({} requests with this shape)", c.same_shape.len());
        }
        if !c.protection.is_empty() {
            let labels: Vec<_> = c.protection.iter().map(label).collect();
            head += &format!("  [{}]", labels.join(", "));
        }
        if !c.gateable {
            head += "  [read and write in one message: the gate cannot hold between them]";
        }
        out += &format!(
            "{head}\n   hold after: {}\n   then:       {}\n",
            one_line(&c.read.sql),
            one_line(&c.write.sql)
        );
    }
    let skipped = &found.skipped;
    if skipped.untagged > 0 {
        out += &format!("skipped {} statements with no request\n", skipped.untagged);
    }
    if !skipped.no_scenario.is_empty() {
        out += &format!(
            "skipped requests {:?}: in the trace but not in the scenario (no answer from the app)\n",
            skipped.no_scenario
        );
    }
    for u in &skipped.unparsed {
        out += &format!("could not parse trace line {}: {}\n", u.seq, u.error);
    }
    out
}

fn label(p: &Protection) -> &'static str {
    match p {
        Protection::ForUpdate => "for_update",
        Protection::ForShare => "for_share",
        Protection::RepeatableRead => "repeatable_read",
        Protection::Serializable => "serializable",
    }
}

/// SQL on one line, cut to 100 characters, for the screen.
fn one_line(sql: &str) -> String {
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(100) {
        Some((cut, _)) => format!("{}...", &flat[..cut]),
        None => flat,
    }
}

/// One trace line of a request, with its parse (or `None` if it did not parse).
struct Step<'a> {
    line: &'a TraceLine,
    parsed: Option<Statement>,
}

/// Find the candidates in a recorded trace (D-104 to D-110).
///
/// 1. Group the tagged lines by request; skip and count untagged lines.
/// 2. Merge requests with the same SQL shape: same method, same fingerprint
///    and isolation level on every line (D-107). Only the first is analyzed.
/// 3. For each table the request writes, find a read of it before the write.
pub fn analyze(trace: &[TraceLine], scenario: &Scenario) -> Candidates {
    let mut skipped = Skipped::default();
    let mut by_request: BTreeMap<u64, Vec<Step>> = BTreeMap::new();
    let mut lines: Vec<&TraceLine> = trace.iter().collect();
    lines.sort_by_key(|l| l.seq);
    for line in lines {
        let Some(id) = line.request else {
            skipped.untagged += 1;
            continue;
        };
        let parsed = match parse_statement(&line.sql) {
            Ok(statement) => Some(statement),
            Err(error) => {
                skipped.unparsed.push(Unparsed {
                    seq: line.seq,
                    error,
                });
                None
            }
        };
        by_request
            .entry(id)
            .or_default()
            .push(Step { line, parsed });
    }

    // (shape, ids with that shape, candidates of the first one)
    let mut shapes: Vec<(Vec<String>, Vec<u64>, Vec<Candidate>)> = Vec::new();
    for (id, steps) in &by_request {
        let Some(request) = scenario.requests.iter().find(|r| r.id == *id) else {
            skipped.no_scenario.push(*id);
            continue;
        };
        let shape = shape_of(request, steps);
        if let Some((_, ids, _)) = shapes.iter_mut().find(|(s, _, _)| *s == shape) {
            ids.push(*id);
            continue;
        }
        let found = request_candidates(steps)
            .into_iter()
            .map(|(table, read, write, protection, gateable)| Candidate {
                request: *id,
                same_shape: Vec::new(),
                method: request.method.clone(),
                // With the GraphQL operation, if any (D-152).
                path: request.label(),
                table,
                read,
                write,
                protection,
                gateable,
            })
            .collect();
        shapes.push((shape, vec![*id], found));
    }

    let candidates = shapes
        .into_iter()
        .flat_map(|(_, ids, found)| {
            found.into_iter().map(move |mut c| {
                c.same_shape = ids.clone();
                c
            })
        })
        .collect();
    Candidates {
        version: VERSION,
        candidates,
        skipped,
    }
}

/// The method, the GraphQL operation (empty if none), then one entry per
/// line: its fingerprint and the isolation
/// level it sets (a fingerprint ignores constants, and the level is one).
/// A line that did not parse is compared by its text.
fn shape_of(request: &Request, steps: &[Step]) -> Vec<String> {
    // The GraphQL operation is part of the shape: two operations that send
    // the same SQL are still two requests to check (D-152).
    let mut shape = vec![
        request.method.clone(),
        request.operation().unwrap_or_default(),
    ];
    shape.extend(steps.iter().map(|s| match &s.parsed {
        Some(p) => format!("{} {:?}", p.fingerprint, p.isolation),
        None => format!("unparsed {}", s.line.sql),
    }));
    shape
}

type Found = (String, Point, Point, Vec<Protection>, bool);

/// For each table the request writes (in name order): the first write that
/// has a read of the table at or before it, and the last such read (D-110).
fn request_candidates(steps: &[Step]) -> Vec<Found> {
    let parsed = |i: usize| steps[i].parsed.as_ref();
    let written: BTreeSet<&String> = steps
        .iter()
        .filter_map(|s| s.parsed.as_ref())
        .flat_map(|p| p.writes.iter())
        .collect();
    let mut found = Vec::new();
    for table in written {
        let reads = |i: usize| parsed(i).is_some_and(|p| p.reads.contains(table));
        let writes = |i: usize| parsed(i).is_some_and(|p| p.writes.contains(table));
        let Some(w) = (0..steps.len()).find(|&w| writes(w) && (0..=w).any(reads)) else {
            continue;
        };
        // The last read strictly before the write; else the write's own line.
        let (r, gateable) = match (0..w).rev().find(|&r| reads(r)) {
            Some(r) => (r, true),
            None => (w, false),
        };
        let mut protection: BTreeSet<Protection> = BTreeSet::new();
        for p in (0..=w).filter_map(parsed) {
            if p.reads.contains(table) {
                protection.extend(p.locked.get(table));
            }
            protection.extend(p.isolation);
        }
        found.push((
            table.clone(),
            point(steps, r),
            point(steps, w),
            protection.into_iter().collect(),
            gateable,
        ));
    }
    found
}

fn point(steps: &[Step], index: usize) -> Point {
    let step = &steps[index];
    // Count by fingerprint, as the gate matches (D-130): an ORM that puts
    // values in the SQL text sends a new text on every run.
    let key = |s: &Step| match &s.parsed {
        Some(p) if !p.fingerprint.is_empty() => p.fingerprint.clone(),
        _ => s.line.sql.clone(),
    };
    let same = steps[..=index]
        .iter()
        .filter(|s| key(s) == key(step))
        .count();
    Point {
        occurrence: u32::try_from(same).unwrap_or(u32::MAX),
        seq: step.line.seq,
        index,
        sql: step.line.sql.clone(),
        fingerprint: step
            .parsed
            .as_ref()
            .map(|p| p.fingerprint.clone())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::Request;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn parse(sql: &str) -> Statement {
        parse_statement(sql).expect("valid SQL")
    }

    #[test]
    fn reads_and_writes_of_vulnshop_sql() {
        // The statements vulnshop sends (D-074), with their parameters as `$n`.
        let cases: [(&str, &[&str], &[&str]); 7] = [
            (
                "SELECT used FROM coupons WHERE code = $1",
                &["coupons"],
                &[],
            ),
            (
                "INSERT INTO redemptions (code) VALUES ($1)",
                &[],
                &["redemptions"],
            ),
            (
                "UPDATE coupons SET used = true WHERE code = $1",
                &[],
                &["coupons"],
            ),
            // The atomic twin: a write only, no separate read.
            (
                "UPDATE accounts SET balance = balance - $1 WHERE id = $2 AND balance >= $3",
                &[],
                &["accounts"],
            ),
            (
                "SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
                &["doctors"],
                &[],
            ),
            ("BEGIN", &[], &[]),
            ("COMMIT", &[], &[]),
        ];
        for (sql, reads, writes) in cases {
            let s = parse(sql);
            assert_eq!(s.reads, set(reads), "{sql}");
            assert_eq!(s.writes, set(writes), "{sql}");
            assert!(s.locked.is_empty() && s.isolation.is_none(), "{sql}");
        }
    }

    #[test]
    fn row_locks_are_labels_on_the_locked_tables() {
        let s = parse("SELECT stock FROM products WHERE id = $1 FOR UPDATE");
        assert_eq!(
            s.locked,
            BTreeMap::from([("products".into(), Protection::ForUpdate)])
        );
        let s = parse("SELECT 1 FROM a JOIN b ON a.id = b.id FOR NO KEY UPDATE");
        assert_eq!(s.locked.len(), 2);
        let s = parse("SELECT 1 FROM t FOR KEY SHARE");
        assert_eq!(s.locked["t"], Protection::ForShare);
        // FOR UPDATE wins over FOR SHARE on the same table.
        let s = parse("SELECT 1 FROM t FOR SHARE FOR UPDATE");
        assert_eq!(s.locked["t"], Protection::ForUpdate);
    }

    #[test]
    fn isolation_levels_in_every_spelling() {
        for (sql, level) in [
            (
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                Some(Protection::Serializable),
            ),
            (
                "BEGIN ISOLATION LEVEL REPEATABLE READ",
                Some(Protection::RepeatableRead),
            ),
            (
                "START TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ WRITE",
                Some(Protection::Serializable),
            ),
            (
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                Some(Protection::Serializable),
            ),
            (
                "SET default_transaction_isolation = 'serializable'",
                Some(Protection::Serializable),
            ),
            (
                "SET transaction_isolation TO 'repeatable read'",
                Some(Protection::RepeatableRead),
            ),
            ("SET TRANSACTION ISOLATION LEVEL READ COMMITTED", None),
            ("BEGIN", None),
        ] {
            assert_eq!(parse(sql).isolation, level, "{sql}");
        }
    }

    #[test]
    fn names_ctes_schemas_and_quotes() {
        // A CTE's name is not a table, even when used before pg_query sees it.
        let s = parse(
            "WITH x AS (SELECT * FROM orders) UPDATE products p SET stock = 1 FROM x WHERE p.id = x.product_id",
        );
        assert_eq!((s.reads, s.writes), (set(&["orders"]), set(&["products"])));
        // `public.` is dropped; other schemas and quoted names stay as written.
        let s = parse(r#"SELECT 1 FROM public.coupons, shop.coupons, "Coupons""#);
        assert_eq!(s.reads, set(&["coupons", "shop.coupons", "Coupons"]));
        // A read inside a write.
        let s = parse("INSERT INTO t (a) SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u)");
        assert_eq!((s.reads, s.writes), (set(&["t", "u"]), set(&["t"])));
        // Two statements in one message: the union.
        let s = parse("SELECT 1 FROM t; UPDATE u SET a = 1");
        assert_eq!((s.reads, s.writes), (set(&["t"]), set(&["u"])));
        // DELETE and MERGE write.
        assert_eq!(parse("DELETE FROM t WHERE id = $1").writes, set(&["t"]));
        assert_eq!(
            parse("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1").writes,
            set(&["t"])
        );
    }

    #[test]
    fn fingerprints_ignore_values_but_not_table_digits() {
        let fp = |sql: &str| parse(sql).fingerprint;
        assert_eq!(
            fp("SELECT used FROM coupons WHERE code = $1"),
            fp("SELECT used FROM coupons WHERE code = 'SAVE10'")
        );
        assert_ne!(
            fp("SELECT 1 FROM orders_2024_01"),
            fp("SELECT 1 FROM orders_2024_02")
        );
    }

    #[test]
    fn bad_sql_is_an_error_not_a_panic() {
        assert!(parse_statement("SELEC used FROM").is_err());
        assert!(parse_statement("SELECT '\0'").is_err()); // a NUL byte cannot reach C
    }

    // ---- analyze ----

    fn request(id: u64, method: &str, path: &str) -> Request {
        Request {
            id,
            method: method.into(),
            path: path.into(),
            headers: Vec::new(),
            body: String::new(),
            body_hex: false,
            status: 200,
            pair_with: None,
        }
    }

    fn scenario(requests: Vec<Request>) -> Scenario {
        let mut s = Scenario::new("127.0.0.1:8000".into());
        s.requests = requests;
        s
    }

    /// Trace lines numbered from 1: (request, sql).
    fn trace(lines: &[(Option<u64>, &str)]) -> Vec<TraceLine> {
        lines
            .iter()
            .enumerate()
            .map(|(i, (request, sql))| TraceLine {
                seq: i as u64 + 1,
                request: *request,
                sql: sql.to_string(),
            })
            .collect()
    }

    const REDEEM: [&str; 5] = [
        "BEGIN",
        "SELECT used FROM coupons WHERE code = $1",
        "INSERT INTO redemptions (code) VALUES ($1)",
        "UPDATE coupons SET used = true WHERE code = $1",
        "COMMIT",
    ];

    #[test]
    fn redeem_is_one_candidate_held_after_its_read() {
        let t = trace(&REDEEM.map(|sql| (Some(1), sql)));
        let out = analyze(
            &t,
            &scenario(vec![request(1, "POST", "/redeem?code=SAVE10")]),
        );
        assert_eq!(out.candidates.len(), 1, "{out:#?}");
        let c = &out.candidates[0];
        assert_eq!(
            (c.request, c.table.as_str(), c.gateable),
            (1, "coupons", true)
        );
        assert_eq!((c.read.seq, c.read.index), (2, 1));
        assert_eq!((c.write.seq, c.write.index), (4, 3));
        assert_eq!(c.read.sql, REDEEM[1]);
        assert_eq!(c.same_shape, vec![1]);
        assert!(c.protection.is_empty());
        assert_eq!(out.skipped, Skipped::default());
    }

    #[test]
    fn hold_after_the_last_read_before_the_write() {
        let t = trace(&[
            (Some(7), "BEGIN"),
            (Some(7), "SELECT shift FROM doctors WHERE id = $1"),
            (
                Some(7),
                "SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
            ),
            (Some(7), "UPDATE doctors SET on_call = false WHERE id = $1"),
            (Some(7), "SELECT 1 FROM doctors"), // after the write: not the hold point
            (Some(7), "COMMIT"),
        ]);
        let out = analyze(
            &t,
            &scenario(vec![request(7, "POST", "/oncall/leave?doctor=1")]),
        );
        assert_eq!(out.candidates.len(), 1);
        assert_eq!(out.candidates[0].read.index, 2);
        assert_eq!(out.candidates[0].write.index, 3);
    }

    #[test]
    fn no_candidate_without_a_read_before_the_write() {
        let t = trace(&[
            // transfer_safe: atomic updates only.
            (Some(1), "BEGIN"),
            (
                Some(1),
                "UPDATE accounts SET balance = balance - $1 WHERE id = $2 AND balance >= $3",
            ),
            (
                Some(1),
                "UPDATE accounts SET balance = balance + $1 WHERE id = $2",
            ),
            (Some(1), "COMMIT"),
            // A read only.
            (Some(2), "SELECT * FROM products"),
            // Read t, write u: different tables (D-105).
            (Some(3), "SELECT balance FROM accounts WHERE id = $1"),
            (Some(3), "INSERT INTO withdrawals (amount) VALUES ($1)"),
            // The write comes before the read.
            (Some(4), "INSERT INTO log (a) VALUES (1)"),
            (Some(4), "SELECT * FROM log"),
        ]);
        let s = scenario((1..=4).map(|i| request(i, "POST", "/x")).collect());
        let out = analyze(&t, &s);
        assert_eq!(out.candidates, Vec::new());
    }

    #[test]
    fn autocommit_read_and_write_still_count() {
        // No BEGIN: each statement is its own transaction, as in Django's
        // default. The race is the same (D-104).
        let t = trace(&[
            (Some(1), "SELECT stock FROM products WHERE id = $1"),
            (Some(1), "UPDATE products SET stock = $1 WHERE id = $2"),
        ]);
        let out = analyze(&t, &scenario(vec![request(1, "POST", "/buy")]));
        assert_eq!(out.candidates.len(), 1);
        assert_eq!(out.candidates[0].table, "products");
    }

    #[test]
    fn requests_interleave_in_the_trace_but_group_by_id() {
        // Lines of two requests mixed (not possible in record mode, but the
        // grouping must not depend on it).
        let t = trace(&[
            (Some(1), "SELECT used FROM coupons WHERE code = $1"),
            (Some(2), "UPDATE coupons SET used = true WHERE code = $1"),
            (Some(1), "INSERT INTO redemptions (code) VALUES ($1)"),
        ]);
        let s = scenario(vec![request(1, "POST", "/a"), request(2, "POST", "/b")]);
        assert_eq!(analyze(&t, &s).candidates, Vec::new());
    }

    #[test]
    fn protection_labels_for_update_and_serializable() {
        let t = trace(&[
            (Some(1), "BEGIN"),
            (
                Some(1),
                "SELECT stock FROM products WHERE id = $1 FOR UPDATE",
            ),
            (Some(1), "UPDATE products SET stock = $1 WHERE id = $2"),
            (Some(1), "COMMIT"),
            (Some(2), "BEGIN"),
            (Some(2), "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            (
                Some(2),
                "SELECT count(*) FROM doctors WHERE shift = $1 AND on_call",
            ),
            (Some(2), "UPDATE doctors SET on_call = false WHERE id = $1"),
            (Some(2), "COMMIT"),
            // A lock on another table does not protect this one.
            (Some(3), "SELECT 1 FROM users WHERE id = $1 FOR UPDATE"),
            (Some(3), "SELECT stock FROM products WHERE id = $1"),
            (Some(3), "UPDATE products SET stock = $1 WHERE id = $2"),
        ]);
        let s = scenario((1..=3).map(|i| request(i, "POST", "/x")).collect());
        let out = analyze(&t, &s);
        let labels: Vec<_> = out
            .candidates
            .iter()
            .map(|c| c.protection.clone())
            .collect();
        assert_eq!(
            labels,
            vec![
                vec![Protection::ForUpdate],
                vec![Protection::Serializable],
                vec![]
            ]
        );
    }

    #[test]
    fn same_shape_requests_merge_into_one_candidate() {
        let mut lines = Vec::new();
        for id in [1, 2, 3] {
            lines.extend(REDEEM.map(|sql| (Some(id), sql)));
        }
        // Same SQL, but a GET: another shape.
        lines.extend(REDEEM.map(|sql| (Some(4), sql)));
        let t = trace(&lines);
        let s = scenario(vec![
            request(1, "POST", "/redeem?code=A"),
            request(2, "POST", "/redeem?code=B"),
            request(3, "POST", "/redeem?code=C"),
            request(4, "GET", "/redeem?code=D"),
        ]);
        let out = analyze(&t, &s);
        let got: Vec<_> = out
            .candidates
            .iter()
            .map(|c| (c.request, c.same_shape.clone()))
            .collect();
        assert_eq!(got, vec![(1, vec![1, 2, 3]), (4, vec![4])]);
    }

    #[test]
    fn graphql_operations_split_shapes() {
        // Same SQL, but two GraphQL operations: two candidates (D-152).
        let mut lines = Vec::new();
        for id in [1, 2, 3] {
            lines.extend(REDEEM.map(|sql| (Some(id), sql)));
        }
        let t = trace(&lines);
        let gql = |id: u64, field: &str, code: &str| Request {
            body: format!(r#"{{"query":"mutation {{ {field}(code: \"{code}\") {{ ok }} }}"}}"#),
            ..request(id, "POST", "/graphql/")
        };
        let s = scenario(vec![
            gql(1, "redeem", "A"),
            gql(2, "redeemGift", "A"),
            gql(3, "redeem", "B"),
        ]);
        let out = analyze(&t, &s);
        let got: Vec<_> = out
            .candidates
            .iter()
            .map(|c| (c.path.clone(), c.same_shape.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/graphql/ redeem".to_string(), vec![1, 3]),
                ("/graphql/ redeemGift".to_string(), vec![2]),
            ]
        );
    }

    #[test]
    fn isolation_level_splits_shapes() {
        // A fingerprint ignores constants, and the level is one.
        assert_eq!(
            parse("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").fingerprint,
            parse("SET TRANSACTION ISOLATION LEVEL READ COMMITTED").fingerprint,
        );
        let t = trace(&[
            (Some(1), "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            (Some(1), "SELECT a FROM t"),
            (Some(1), "UPDATE t SET a = 1"),
            (Some(2), "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
            (Some(2), "SELECT a FROM t"),
            (Some(2), "UPDATE t SET a = 1"),
        ]);
        let s = scenario(vec![request(1, "POST", "/x"), request(2, "POST", "/x")]);
        assert_eq!(analyze(&t, &s).candidates.len(), 2);
    }

    #[test]
    fn read_and_write_in_one_message_is_not_gateable() {
        let t = trace(&[
            (
                Some(1),
                "INSERT INTO t (a) SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM t)",
            ),
            (Some(2), "SELECT a FROM u; UPDATE u SET a = 2"),
        ]);
        let s = scenario(vec![request(1, "POST", "/x"), request(2, "POST", "/y")]);
        let out = analyze(&t, &s);
        let got: Vec<_> = out
            .candidates
            .iter()
            .map(|c| (c.table.as_str(), c.gateable, c.read.seq, c.write.seq))
            .collect();
        assert_eq!(got, vec![("t", false, 1, 1), ("u", false, 2, 2)]);
    }

    #[test]
    fn skipped_lines_are_counted_not_guessed() {
        let t = trace(&[
            (None, "ROLLBACK"),
            (Some(1), "SELEC broken"),
            (Some(1), "SELECT a FROM t"),
            (Some(1), "UPDATE t SET a = 1"),
            (Some(9), "SELECT a FROM t"), // the app never answered request 9
            (Some(9), "UPDATE t SET a = 1"),
        ]);
        let out = analyze(&t, &scenario(vec![request(1, "POST", "/x")]));
        assert_eq!(out.skipped.untagged, 1);
        assert_eq!(out.skipped.no_scenario, vec![9]);
        assert_eq!(out.skipped.unparsed.len(), 1);
        assert_eq!(out.skipped.unparsed[0].seq, 2);
        // The bad line still counts as the request's statement 0.
        assert_eq!(out.candidates.len(), 1);
        assert_eq!(out.candidates[0].read.index, 1);
    }

    #[test]
    fn several_tables_give_one_candidate_each_in_name_order() {
        let t = trace(&[
            (Some(1), "SELECT a FROM t JOIN s ON t.id = s.id"),
            (Some(1), "UPDATE t SET a = 1"),
            (Some(1), "UPDATE s SET a = 1"),
        ]);
        let out = analyze(&t, &scenario(vec![request(1, "POST", "/x")]));
        let tables: Vec<_> = out.candidates.iter().map(|c| c.table.as_str()).collect();
        assert_eq!(tables, vec!["s", "t"]);
    }

    #[test]
    fn summary_names_each_candidate_and_what_was_skipped() {
        let mut lines: Vec<(Option<u64>, &str)> = vec![(None, "ROLLBACK")];
        lines.extend(REDEEM.map(|sql| (Some(1), sql)));
        lines.extend(REDEEM.map(|sql| (Some(2), sql)));
        lines.push((
            Some(3),
            "SELECT stock\n  FROM products WHERE id = $1 FOR UPDATE",
        ));
        lines.push((Some(3), "UPDATE products SET stock = $1 WHERE id = $2"));
        let s = scenario(vec![
            request(1, "POST", "/redeem?code=A"),
            request(2, "POST", "/redeem?code=B"),
            request(3, "POST", "/buy_safe"),
        ]);
        let text = summary(&analyze(&trace(&lines), &s));
        assert_eq!(
            text,
            "2 candidates\n\
             1. POST /redeem?code=A  table coupons  (2 requests with this shape)\n\
             \x20  hold after: SELECT used FROM coupons WHERE code = $1\n\
             \x20  then:       UPDATE coupons SET used = true WHERE code = $1\n\
             2. POST /buy_safe  table products  [for_update]\n\
             \x20  hold after: SELECT stock FROM products WHERE id = $1 FOR UPDATE\n\
             \x20  then:       UPDATE products SET stock = $1 WHERE id = $2\n\
             skipped 1 statements with no request\n"
        );
        assert_eq!(
            one_line(&"x".repeat(150)),
            format!("{}...", "x".repeat(100))
        );
    }

    #[test]
    fn a_bad_trace_line_names_its_line_number() {
        let dir = std::env::temp_dir().join(format!("interleave-analyze-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("trace.jsonl");
        std::fs::write(
            &path,
            "{\"seq\":1,\"request\":1,\"sql\":\"BEGIN\"}\n\nnot json\n",
        )
        .expect("write");
        let err = load_trace(&path).expect_err("line 3 is bad");
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("line 3"), "{err}");
    }

    #[test]
    fn occurrence_counts_the_same_sql_earlier_in_the_request() {
        let t = trace(&[
            (Some(1), "UPDATE t SET a = 1"), // a write with no read before it
            (Some(1), "SELECT a FROM t"),
            (Some(1), "UPDATE t SET a = 1"),
        ]);
        let out = analyze(&t, &scenario(vec![request(1, "POST", "/x")]));
        let c = &out.candidates[0];
        assert_eq!(
            (c.read.occurrence, c.write.index, c.write.occurrence),
            (1, 2, 2)
        );
        // A file written before the field existed reads as occurrence 1.
        let old = r#"{"seq":1,"index":0,"sql":"x","fingerprint":"f"}"#;
        assert_eq!(
            serde_json::from_str::<Point>(old)
                .expect("old point")
                .occurrence,
            1
        );
    }

    #[test]
    fn occurrence_counts_by_fingerprint_not_text() {
        // An ORM that puts values in the text: two writes of one shape (D-130).
        let t = trace(&[
            (Some(1), "UPDATE t SET a = 1, at = '10:00' WHERE id = 7"),
            (Some(1), "SELECT a FROM t WHERE id = 7"),
            (Some(1), "UPDATE t SET a = 2, at = '10:01' WHERE id = 7"),
        ]);
        let out = analyze(&t, &scenario(vec![request(1, "POST", "/x")]));
        let c = &out.candidates[0];
        assert_eq!((c.write.index, c.write.occurrence), (2, 2));
    }

    #[test]
    fn candidates_json_reads_back_equal() {
        let t = trace(&REDEEM.map(|sql| (Some(1), sql)));
        let out = analyze(&t, &scenario(vec![request(1, "POST", "/redeem")]));
        let text = serde_json::to_string_pretty(&out).expect("serialize");
        assert!(text.contains("\"protection\": []"));
        let back: Candidates = serde_json::from_str(&text).expect("parse back");
        assert_eq!(back, out);
    }
}
