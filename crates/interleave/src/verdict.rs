//! The verdict (phase 6): compare the gated run with the two serial runs and
//! say `race`, `safe` or `inconclusive`, with the proof (D-121..D-125).
//!
//! Everything here is pure: the data comes in, the report goes out. The
//! database work is in `snapshot.rs`, the requests in `attack.rs`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;

use crate::analyze::Protection;
use crate::gate::{Outcome, Release};
use crate::snapshot::{Rows, State};

/// At most this many differing rows per side and table go in the report.
const SHOWN_ROWS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Proof: an invariant broke, or the data differs from one after the other.
    Race,
    /// The gate forced the bad order, and nothing differs.
    Safe,
    /// The order was not forced, or the serial runs went wrong.
    Inconclusive,
}

/// The app's answer to one copy: its status code, or what went wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Answer {
    Status(u16),
    Error(String),
}

impl Answer {
    pub fn from_result(result: Result<u16, String>) -> Answer {
        match result {
            Ok(status) => Answer::Status(status),
            Err(e) => Answer::Error(e),
        }
    }

    /// A status below 500: the app handled the request (409 is a fine answer).
    fn handled(&self) -> bool {
        matches!(self, Answer::Status(s) if *s < 500)
    }
}

impl std::fmt::Display for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Answer::Status(s) => write!(f, "{s}"),
            Answer::Error(e) => write!(f, "error ({e})"),
        }
    }
}

/// What one run (serial or gated) left behind.
#[derive(Debug, Clone)]
pub struct Run {
    pub answers: [Answer; 2],
    pub state: State,
    /// One entry per scenario invariant, in order.
    pub invariants: Vec<Result<bool, String>>,
}

/// `report.json`'s top level.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub version: u32,
    pub candidates: Vec<Judged>,
}

impl Report {
    pub fn races(&self) -> usize {
        self.count(Verdict::Race)
    }

    fn count(&self, verdict: Verdict) -> usize {
        self.candidates
            .iter()
            .filter(|c| c.verdict == verdict)
            .count()
    }
}

/// One candidate's verdict and its evidence.
#[derive(Debug, Clone, Serialize)]
pub struct Judged {
    pub number: usize,
    pub method: String,
    pub path: String,
    pub table: String,
    pub verdict: Verdict,
    /// One sentence: why this verdict.
    pub why: String,
    pub read: String,
    pub write: String,
    /// The two serial runs' answers (empty if the candidate was skipped).
    pub serial: Vec<[Answer; 2]>,
    pub gated: Option<Gated>,
    pub proof: Proof,
    /// Things worth knowing that are not proof.
    pub notes: Vec<String>,
    /// A likely fix, for a race only.
    pub fix: Option<String>,
    /// Time for this candidate: resets, serial runs, gated run, reads.
    pub ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Gated {
    pub answers: [Answer; 2],
    /// `second_copy`, `lock_wait`, `timeout`, `closed`, `pipelined` or `not_held`.
    pub release: &'static str,
    pub held_ms: u64,
    /// The same, as a sentence.
    pub gate: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Proof {
    /// Invariants true after both serial runs and false after the gated run.
    pub invariants_failed: Vec<String>,
    pub tables_changed: Vec<TableDiff>,
}

impl Proof {
    fn found(&self) -> bool {
        !self.invariants_failed.is_empty() || !self.tables_changed.is_empty()
    }
}

/// A table whose rows after the gated run differ from one after the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableDiff {
    pub table: String,
    pub serial_rows: usize,
    pub gated_rows: usize,
    /// Columns left out of the compare: unstable, or noise (D-122).
    pub ignored_columns: Vec<String>,
    /// Rows only one after the other has (at most 5), as `col=value, ...`.
    pub only_serial: Vec<String>,
    /// Rows only the gated run has (at most 5).
    pub only_gated: Vec<String>,
}

/// The candidate's own facts, from `candidates.json`.
pub struct Facts<'a> {
    pub number: usize,
    pub method: &'a str,
    pub path: &'a str,
    pub table: &'a str,
    pub read: &'a str,
    pub write: &'a str,
    pub protection: &'a [Protection],
}

impl Facts<'_> {
    fn judged(&self, verdict: Verdict, why: String) -> Judged {
        Judged {
            number: self.number,
            method: self.method.into(),
            path: self.path.into(),
            table: self.table.into(),
            verdict,
            why,
            read: self.read.into(),
            write: self.write.into(),
            serial: Vec::new(),
            gated: None,
            proof: Proof::default(),
            notes: Vec::new(),
            fix: None,
            ms: 0,
        }
    }

    /// A candidate that was never sent.
    pub fn skipped(&self, why: &str) -> Judged {
        self.judged(Verdict::Inconclusive, format!("not attacked: {why}"))
    }
}

/// Decide one candidate (D-121, D-123).
pub fn judge(
    facts: &Facts,
    invariants: &[String],
    serial: &[Run; 2],
    gated: &Run,
    outcome: &Outcome,
    hold_timeout: Duration,
) -> Judged {
    let mut notes = Vec::new();
    let mut proof = Proof::default();
    let mut serial_broken = false;
    for (i, sql) in invariants.iter().enumerate() {
        let got = |run: &Run| run.invariants.get(i).cloned();
        match (got(&serial[0]), got(&serial[1]), got(gated)) {
            (Some(Ok(true)), Some(Ok(true)), Some(Ok(false))) => {
                proof.invariants_failed.push(sql.clone());
            }
            (Some(Ok(true)), Some(Ok(true)), Some(Ok(true))) => {}
            (a, b, g) => {
                let error = [a, b, g].into_iter().flatten().find_map(|r| r.err());
                if let Some(e) = error {
                    notes.push(format!("invariant failed to run: {sql}: {e}"));
                } else {
                    serial_broken = true;
                    notes.push(format!(
                        "invariant is false even one after the other: {sql}"
                    ));
                }
            }
        }
    }
    let (tables, compare_notes) = compare(&serial[0].state, &serial[1].state, &gated.state);
    proof.tables_changed = tables;
    notes.extend(compare_notes);

    let forced = outcome.held
        && matches!(
            outcome.release,
            Some(Release::SecondCopy) | Some(Release::LockWait)
        );
    let serial_ok = serial.iter().all(|r| r.answers.iter().all(Answer::handled));
    let gated_answered = gated.answers.iter().all(|a| matches!(a, Answer::Status(_)));
    let refused = |a: &Answer| !matches!(a, Answer::Status(200..=299));
    if serial[0].answers.iter().all(refused) {
        notes.push(format!(
            "one after the other, both copies were refused ({}): the start data may be \
             used up; reset it before the attack",
            answers(&serial[0].answers)
        ));
    }
    let (verdict, why) = if proof.found() {
        let why = if proof.invariants_failed.is_empty() {
            "the gated run left data that no serial order leaves".to_string()
        } else {
            "an invariant holds one after the other but breaks in the gated run".to_string()
        };
        (Verdict::Race, why)
    } else if !forced {
        (
            Verdict::Inconclusive,
            format!(
                "the bad order was not forced: {}",
                gate_line(outcome, hold_timeout)
            ),
        )
    } else if !serial_ok {
        (
            Verdict::Inconclusive,
            "one after the other, the app did not answer below 500".to_string(),
        )
    } else if serial_broken {
        (
            Verdict::Inconclusive,
            "an invariant is false even one after the other".to_string(),
        )
    } else if !gated_answered {
        (
            Verdict::Inconclusive,
            "a copy in the gated run got no answer".to_string(),
        )
    } else if outcome.release == Some(Release::LockWait) {
        (
            Verdict::Safe,
            "the second copy waited on the first copy's lock, and the data matches one \
             after the other"
                .to_string(),
        )
    } else {
        (
            Verdict::Safe,
            "both copies read before either wrote, and the data matches one after the other"
                .to_string(),
        )
    };
    if verdict == Verdict::Safe && sorted(&gated.answers) != sorted(&serial[0].answers) {
        // Not proof: a different answer can be fine. But it is worth a look.
        notes.push(format!(
            "together the answers are {}, one after the other {}; the data is the same, so \
             this is not proof",
            answers(&gated.answers),
            answers(&serial[0].answers)
        ));
    }
    Judged {
        serial: serial.iter().map(|r| r.answers.clone()).collect(),
        gated: Some(Gated {
            answers: gated.answers.clone(),
            release: release_name(outcome),
            held_ms: u64::try_from(outcome.held_for.as_millis()).unwrap_or(u64::MAX),
            gate: gate_line(outcome, hold_timeout),
        }),
        proof,
        notes,
        fix: (verdict == Verdict::Race).then(|| fix(facts.protection)),
        ..facts.judged(verdict, why)
    }
}

fn sorted(answers: &[Answer; 2]) -> Vec<String> {
    let mut out: Vec<String> = answers.iter().map(Answer::to_string).collect();
    out.sort();
    out
}

/// Compare the gated state with the first serial state, table by table
/// (D-122). Ignored: unstable columns (from a sequence, or a timestamp: a
/// `now()` rounded to seconds can match in both serial runs and still differ
/// in the gated run), and columns whose values differ between the two serial
/// runs (noise, like `gen_random_uuid()`).
/// A table whose row count differs between the serial runs is not compared.
pub fn compare(first: &State, second: &State, gated: &State) -> (Vec<TableDiff>, Vec<String>) {
    let mut diffs = Vec::new();
    let mut notes = Vec::new();
    for (name, s1) in &first.tables {
        let (Some(s2), Some(g)) = (second.tables.get(name), gated.tables.get(name)) else {
            notes.push(format!(
                "table {name} was not read after every run; not compared"
            ));
            continue;
        };
        if s1.rows.len() != s2.rows.len() {
            notes.push(format!(
                "table {name}: the two serial runs left {} and {} rows; not compared",
                s1.rows.len(),
                s2.rows.len()
            ));
            continue;
        }
        let keep: Vec<usize> = (0..s1.columns.len())
            .filter(|&i| {
                !s1.unstable.get(i).copied().unwrap_or(false)
                    && column_values(s1, i) == column_values(s2, i)
            })
            .collect();
        let ignored_columns = (0..s1.columns.len())
            .filter(|i| !keep.contains(i))
            .map(|i| s1.columns[i].clone())
            .collect();
        let serial_rows = rows_shown(s1, &keep);
        let gated_rows = rows_shown(g, &keep);
        if serial_rows == gated_rows {
            continue;
        }
        diffs.push(TableDiff {
            table: name.clone(),
            serial_rows: s1.rows.len(),
            gated_rows: g.rows.len(),
            ignored_columns,
            only_serial: minus(&serial_rows, &gated_rows),
            only_gated: minus(&gated_rows, &serial_rows),
        });
    }
    (diffs, notes)
}

/// Column `i`'s values, as a sorted list (the order of rows means nothing).
fn column_values(rows: &Rows, i: usize) -> Vec<Option<&str>> {
    let mut values: Vec<_> = rows
        .rows
        .iter()
        .map(|r| r.get(i).and_then(|v| v.as_deref()))
        .collect();
    values.sort();
    values
}

/// Each row as `col=value, ...` over the kept columns, counted.
fn rows_shown(rows: &Rows, keep: &[usize]) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for row in &rows.rows {
        let text = keep
            .iter()
            .map(|&i| {
                let value = row.get(i).and_then(|v| v.as_deref()).unwrap_or("NULL");
                format!("{}={value}", rows.columns[i])
            })
            .collect::<Vec<_>>()
            .join(", ");
        *out.entry(text).or_insert(0) += 1;
    }
    out
}

/// The rows in `a` that `b` does not have (as many times as they are extra).
fn minus(a: &BTreeMap<String, usize>, b: &BTreeMap<String, usize>) -> Vec<String> {
    let mut out = Vec::new();
    for (row, &n) in a {
        let extra = n.saturating_sub(b.get(row).copied().unwrap_or(0));
        let shown = if row.is_empty() { "(a row)" } else { row };
        out.extend(std::iter::repeat_n(shown.to_string(), extra));
    }
    out.truncate(SHOWN_ROWS);
    out
}

/// A likely fix, from the analyzer's labels (D-124). A hint, not a patch.
fn fix(protection: &[Protection]) -> String {
    if protection.contains(&Protection::Serializable) {
        "Run every transaction that touches this table under SERIALIZABLE, and retry on 40001."
    } else if protection.contains(&Protection::RepeatableRead) {
        "REPEATABLE READ does not stop this race: lock the row you read with \
         SELECT ... FOR UPDATE, or use SERIALIZABLE and retry on 40001."
    } else if protection.contains(&Protection::ForShare) {
        "FOR SHARE lets both requests read at once: use SELECT ... FOR UPDATE, \
         so the second request waits."
    } else if protection.contains(&Protection::ForUpdate) {
        "The FOR UPDATE lock does not cover what the check depends on: lock \
         those rows too, or add a unique index that makes the second write fail."
    } else {
        "Lock the row you read with SELECT ... FOR UPDATE, or check and write in \
         one statement (UPDATE ... WHERE <the check>)."
    }
    .into()
}

fn release_name(outcome: &Outcome) -> &'static str {
    match (outcome.held, outcome.release) {
        (true, Some(Release::SecondCopy)) => "second_copy",
        (true, Some(Release::LockWait)) => "lock_wait",
        (true, Some(Release::Timeout)) => "timeout",
        (true, Some(Release::Closed)) => "closed",
        (true, None) => "not_released",
        (false, _) if outcome.pipelined => "pipelined",
        (false, _) => "not_held",
    }
}

/// How the hold ended, as a sentence.
pub fn gate_line(outcome: &Outcome, hold_timeout: Duration) -> String {
    let ms = outcome.held_for.as_millis();
    match (outcome.held, outcome.release) {
        (true, Some(Release::SecondCopy)) => {
            format!("held the first copy {ms} ms; released when the second reached the write")
        }
        (true, Some(Release::LockWait)) => {
            format!("held the first copy {ms} ms; released because the second waited on its lock")
        }
        (true, Some(Release::Timeout)) => {
            format!("held the first copy {ms} ms; released by the {hold_timeout:?} timeout")
        }
        (true, Some(Release::Closed)) => {
            "held the first copy; its connection closed before any release".into()
        }
        (true, None) => "held the first copy until the pair ended (no release seen)".into(),
        (false, _) if outcome.pipelined => {
            "not held: the write was inside a batch (pipelined), where the gate never holds".into()
        }
        (false, _) => "not held: no copy reached the write at a batch start".into(),
    }
}

fn label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Race => "RACE BUG",
        Verdict::Safe => "safe",
        Verdict::Inconclusive => "inconclusive",
    }
}

fn totals(report: &Report) -> String {
    format!(
        "{} race bugs, {} safe, {} inconclusive\n",
        report.count(Verdict::Race),
        report.count(Verdict::Safe),
        report.count(Verdict::Inconclusive)
    )
}

fn answers(a: &[Answer; 2]) -> String {
    format!("{}, {}", a[0], a[1])
}

/// The short form on stdout: one line per candidate, details for a race.
pub fn summary(report: &Report) -> String {
    let mut out = String::new();
    for c in &report.candidates {
        out += &format!(
            "{}. {}: {} {}  (table {}): {}\n",
            c.number,
            label(c.verdict),
            c.method,
            c.path,
            c.table,
            c.why
        );
        if let (Some(serial), Some(gated)) = (c.serial.first(), &c.gated) {
            out += &format!(
                "   answers: one after the other {}; together {}\n   gate: {}\n",
                answers(serial),
                answers(&gated.answers),
                gated.gate
            );
        }
        if c.verdict == Verdict::Race {
            for sql in &c.proof.invariants_failed {
                out += &format!("   broken: {sql}\n");
            }
            for t in &c.proof.tables_changed {
                out += &format!(
                    "   {}: {} one after the other, {} together\n",
                    t.table,
                    rows(t.serial_rows),
                    rows(t.gated_rows)
                );
            }
            if let Some(fix) = &c.fix {
                out += &format!("   fix: {fix}\n");
            }
        }
        for note in &c.notes {
            out += &format!("   note: {note}\n");
        }
    }
    out + &totals(report)
}

/// `report.md`: everything in `report.json`, for people.
pub fn markdown(report: &Report) -> String {
    let mut out = format!("# InterLeave report\n\n{}\n", totals(report));
    for c in &report.candidates {
        out += &format!(
            "## {}. {}: {} {}\n\n{}.\n\n- Table: `{}`\n- Read: `{}`\n- Write: `{}`\n",
            c.number,
            label(c.verdict),
            c.method,
            c.path,
            capitalize(&c.why),
            c.table,
            c.read,
            c.write
        );
        for (i, s) in c.serial.iter().enumerate() {
            out += &format!("- Serial run {}: answers {}\n", i + 1, answers(s));
        }
        if let Some(g) = &c.gated {
            out += &format!(
                "- Gated run: answers {}; the gate {}\n",
                answers(&g.answers),
                g.gate
            );
        }
        out += &format!("- Time: {} ms\n", c.ms);
        if c.proof.found() {
            out += "\n**Proof**\n\n";
            for sql in &c.proof.invariants_failed {
                out += &format!("- Invariant broken: `{sql}`\n");
            }
            for t in &c.proof.tables_changed {
                out += &format!(
                    "- `{}`: {} one after the other, {} in the gated run\n",
                    t.table,
                    rows(t.serial_rows),
                    rows(t.gated_rows)
                );
                for row in &t.only_gated {
                    out += &format!("  - only in the gated run: `{row}`\n");
                }
                for row in &t.only_serial {
                    out += &format!("  - only one after the other: `{row}`\n");
                }
                if !t.ignored_columns.is_empty() {
                    out += &format!("  - not compared: {}\n", t.ignored_columns.join(", "));
                }
            }
        }
        if let Some(fix) = &c.fix {
            out += &format!("\n**Likely fix:** {fix}\n");
        }
        if !c.notes.is_empty() {
            out += "\n**Notes**\n\n";
            for n in &c.notes {
                out += &format!("- {n}\n");
            }
        }
        out += "\n";
    }
    out
}

fn rows(n: usize) -> String {
    if n == 1 {
        "1 row".into()
    } else {
        format!("{n} rows")
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One table, `redemptions (id from a sequence, code, at)`.
    fn state(rows: &[(&str, &str, &str)]) -> State {
        let mut s = State::default();
        s.tables.insert(
            "redemptions".into(),
            Rows {
                columns: vec!["id".into(), "code".into(), "at".into()],
                unstable: vec![true, false, false],
                rows: rows
                    .iter()
                    .map(|(id, code, at)| {
                        vec![
                            Some(id.to_string()),
                            Some(code.to_string()),
                            Some(at.to_string()),
                        ]
                    })
                    .collect(),
            },
        );
        s
    }

    fn run(answers: [u16; 2], s: State, invariants: &[bool]) -> Run {
        Run {
            answers: answers.map(Answer::Status),
            state: s,
            invariants: invariants.iter().map(|b| Ok(*b)).collect(),
        }
    }

    const FACTS: Facts = Facts {
        number: 1,
        method: "POST",
        path: "/redeem?code=SAVE10",
        table: "coupons",
        read: "SELECT used FROM coupons WHERE code = $1",
        write: "UPDATE coupons SET used = true WHERE code = $1",
        protection: &[],
    };

    fn released(by: Release) -> Outcome {
        Outcome {
            held: true,
            release: Some(by),
            held_for: Duration::from_millis(4),
            pipelined: false,
        }
    }

    fn judge_it(serial: [Run; 2], gated: Run, outcome: Outcome) -> Judged {
        let invariants = vec!["SELECT count(*) <= 1 FROM redemptions".to_string()];
        judge(
            &FACTS,
            &invariants,
            &serial,
            &gated,
            &outcome,
            Duration::from_secs(3),
        )
    }

    #[test]
    fn a_noisy_column_is_ignored_and_an_extra_row_is_proof() {
        // `at` differs between the serial runs (a timestamp): noise.
        let s1 = state(&[("1", "SAVE10", "10:00")]);
        let s2 = state(&[("1", "SAVE10", "10:01")]);
        let g = state(&[("1", "SAVE10", "10:02"), ("2", "SAVE10", "10:02")]);
        let (diffs, notes) = compare(&s1, &s2, &g);
        assert_eq!(notes, Vec::<String>::new());
        assert_eq!(
            diffs,
            [TableDiff {
                table: "redemptions".into(),
                serial_rows: 1,
                gated_rows: 2,
                ignored_columns: vec!["id".into(), "at".into()],
                only_serial: vec![],
                only_gated: vec!["code=SAVE10".into()],
            }]
        );
    }

    #[test]
    fn rows_in_another_order_with_other_ids_are_the_same_data() {
        // A safe twin in the gated run can use sequence numbers in another order.
        let s = state(&[("1", "A", "x"), ("2", "B", "x")]);
        let g = state(&[("3", "B", "x"), ("2", "A", "x")]);
        assert_eq!(compare(&s, &s, &g).0, vec![]);
    }

    #[test]
    fn a_timestamp_that_matches_in_both_serial_runs_is_still_ignored() {
        // `at` is `now()` rounded to seconds: both serial runs fell in 10:00,
        // the gated run in 10:01. Without the unstable mark this is a race.
        let mut s = state(&[("1", "SAFE10", "10:00")]);
        let mut g = state(&[("1", "SAFE10", "10:01")]);
        for st in [&mut s, &mut g] {
            st.tables.get_mut("redemptions").expect("table").unstable = vec![true, false, true];
        }
        assert_eq!(compare(&s, &s, &g).0, vec![]);
    }

    #[test]
    fn serial_runs_with_different_row_counts_are_not_compared() {
        let s1 = state(&[("1", "A", "x")]);
        let s2 = state(&[]);
        let g = state(&[("1", "A", "x"), ("2", "A", "x")]);
        let (diffs, notes) = compare(&s1, &s2, &g);
        assert_eq!(diffs, vec![]);
        assert_eq!(
            notes,
            ["table redemptions: the two serial runs left 1 and 0 rows; not compared"]
        );
    }

    #[test]
    fn a_broken_invariant_is_a_race_with_a_fix() {
        let one = state(&[("1", "SAVE10", "x")]);
        let two = state(&[("1", "SAVE10", "x"), ("2", "SAVE10", "x")]);
        let serial = [
            run([200, 409], one.clone(), &[true]),
            run([200, 409], one, &[true]),
        ];
        let j = judge_it(
            serial,
            run([200, 200], two, &[false]),
            released(Release::SecondCopy),
        );
        assert_eq!(j.verdict, Verdict::Race);
        assert_eq!(
            j.proof.invariants_failed,
            ["SELECT count(*) <= 1 FROM redemptions"]
        );
        assert_eq!(j.proof.tables_changed.len(), 1);
        assert!(j.fix.as_deref().is_some_and(|f| f.contains("FOR UPDATE")));
        let g = j.gated.as_ref().expect("gated");
        assert_eq!((g.release, g.held_ms), ("second_copy", 4));
    }

    #[test]
    fn same_data_after_a_forced_order_is_safe() {
        let s = state(&[("1", "SAFE10", "x")]);
        let serial = [
            run([200, 409], s.clone(), &[true]),
            run([200, 409], s.clone(), &[true]),
        ];
        let j = judge_it(
            serial,
            run([200, 409], s, &[true]),
            released(Release::LockWait),
        );
        assert_eq!(j.verdict, Verdict::Safe);
        assert_eq!(j.fix, None);
    }

    #[test]
    fn no_proof_without_a_forced_order_is_inconclusive() {
        let s = state(&[("1", "SAFE10", "x")]);
        let serial = || {
            [
                run([200, 409], s.clone(), &[true]),
                run([200, 409], s.clone(), &[true]),
            ]
        };
        for outcome in [
            released(Release::Timeout),
            released(Release::Closed),
            Outcome::default(),
            Outcome {
                pipelined: true,
                ..Outcome::default()
            },
        ] {
            let j = judge_it(serial(), run([200, 409], s.clone(), &[true]), outcome);
            assert_eq!(j.verdict, Verdict::Inconclusive, "{outcome:?}");
            assert!(
                j.why.starts_with("the bad order was not forced"),
                "{}",
                j.why
            );
        }
    }

    #[test]
    fn proof_counts_even_when_the_timeout_released() {
        let one = state(&[("1", "SAVE10", "x")]);
        let two = state(&[("1", "SAVE10", "x"), ("2", "SAVE10", "x")]);
        let serial = [
            run([200, 409], one.clone(), &[true]),
            run([200, 409], one, &[true]),
        ];
        let j = judge_it(
            serial,
            run([200, 200], two, &[true]),
            released(Release::Timeout),
        );
        assert_eq!(j.verdict, Verdict::Race);
        assert_eq!(j.why, "the gated run left data that no serial order leaves");
    }

    #[test]
    fn a_bad_serial_run_is_inconclusive() {
        let s = state(&[("1", "SAFE10", "x")]);
        let crash = [
            run([200, 500], s.clone(), &[true]),
            run([200, 500], s.clone(), &[true]),
        ];
        let j = judge_it(
            crash,
            run([200, 500], s.clone(), &[true]),
            released(Release::SecondCopy),
        );
        assert_eq!(j.verdict, Verdict::Inconclusive);
        let false_already = [
            run([200, 409], s.clone(), &[false]),
            run([200, 409], s.clone(), &[false]),
        ];
        let j = judge_it(
            false_already,
            run([200, 409], s, &[false]),
            released(Release::SecondCopy),
        );
        assert_eq!(j.verdict, Verdict::Inconclusive);
        assert_eq!(
            j.notes,
            ["invariant is false even one after the other: SELECT count(*) <= 1 FROM redemptions"]
        );
    }

    #[test]
    fn the_summary_leads_with_the_verdict() {
        let one = state(&[("1", "SAVE10", "x")]);
        let two = state(&[("1", "SAVE10", "x"), ("2", "SAVE10", "x")]);
        let serial = [
            run([200, 409], one.clone(), &[true]),
            run([200, 409], one, &[true]),
        ];
        let race = judge_it(
            serial,
            run([200, 200], two, &[false]),
            released(Release::SecondCopy),
        );
        let skipped = Facts { number: 2, ..FACTS }.skipped("why");
        let report = Report {
            version: 1,
            candidates: vec![race, skipped],
        };
        assert_eq!(
            summary(&report),
            "1. RACE BUG: POST /redeem?code=SAVE10  (table coupons): an invariant holds one \
             after the other but breaks in the gated run\n\
             \x20  answers: one after the other 200, 409; together 200, 200\n\
             \x20  gate: held the first copy 4 ms; released when the second reached the write\n\
             \x20  broken: SELECT count(*) <= 1 FROM redemptions\n\
             \x20  redemptions: 1 row one after the other, 2 rows together\n\
             \x20  fix: Lock the row you read with SELECT ... FOR UPDATE, or check and write in \
             one statement (UPDATE ... WHERE <the check>).\n\
             2. inconclusive: POST /redeem?code=SAVE10  (table coupons): not attacked: why\n\
             1 race bugs, 0 safe, 1 inconclusive\n"
        );
        let md = markdown(&report);
        assert!(
            md.contains("## 1. RACE BUG: POST /redeem?code=SAVE10"),
            "{md}"
        );
        assert!(
            md.contains("  - only in the gated run: `code=SAVE10, at=x`"),
            "{md}"
        );
    }
}
