//! Follow prepared statements on one connection: Parse, then Bind, then Execute (D-045).
//!
//! Each app connection has one `Tracker`, owned by its app-to-Postgres frame loop,
//! so no lock is needed.

use std::collections::HashMap;

use crate::decode::{AppMessage, BIND, PARSE, QUERY};

/// One statement run, ready to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Run {
    /// A simple Query ran.
    Query { sql: String },
    /// A prepared statement ran through Execute.
    Execute { statement: String, sql: String },
}

#[derive(Default)]
pub struct Tracker {
    /// Prepared statement name -> SQL. "" is the unnamed statement.
    statements: HashMap<String, String>,
    /// Portal name -> (statement name, SQL). "" is the unnamed portal.
    portals: HashMap<String, (String, String)>,
}

impl Tracker {
    /// Update the tables for one decoded message. Returns `Some` when a statement
    /// runs: `Ok` with the run, or `Err` with a note when the name is unknown.
    pub fn apply(&mut self, message: AppMessage) -> Option<Result<Run, String>> {
        match message {
            AppMessage::Query { sql } => {
                // A simple Query destroys the unnamed statement and portal
                // (Postgres docs, protocol-flow, section 55.2.3).
                self.statements.remove("");
                self.portals.remove("");
                Some(Ok(Run::Query { sql }))
            }
            AppMessage::Parse { name, sql } => {
                // A new Parse with the same name replaces the old one (D-045).
                self.statements.insert(name, sql);
                None
            }
            AppMessage::Bind { portal, statement } => {
                match self.statements.get(&statement) {
                    Some(sql) => {
                        self.portals.insert(portal, (statement, sql.clone()));
                        None
                    }
                    None => {
                        // Never report an older portal's SQL under this name.
                        self.portals.remove(&portal);
                        Some(Err(format!("Bind of unknown statement {statement:?}")))
                    }
                }
            }
            AppMessage::Execute { portal } => Some(match self.portals.get(&portal) {
                Some((statement, sql)) => Ok(Run::Execute {
                    statement: statement.clone(),
                    sql: sql.clone(),
                }),
                None => Err(format!("Execute of unknown portal {portal:?}")),
            }),
        }
    }

    /// A Parse or Bind that could not be decoded (bad, or over the size limit).
    /// We do not know which name it set, so forget every name of that kind:
    /// a later Execute then gives a note instead of the wrong SQL (D-046).
    pub fn forget(&mut self, kind: u8) {
        match kind {
            PARSE => self.statements.clear(),
            BIND => self.portals.clear(),
            // Any Query, readable or not, destroys the unnamed statement and portal.
            QUERY => {
                self.statements.remove("");
                self.portals.remove("");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(t: &mut Tracker, name: &str, sql: &str) {
        let none = t.apply(AppMessage::Parse {
            name: name.into(),
            sql: sql.into(),
        });
        assert_eq!(none, None);
    }

    fn bind(t: &mut Tracker, portal: &str, statement: &str) -> Option<Result<Run, String>> {
        t.apply(AppMessage::Bind {
            portal: portal.into(),
            statement: statement.into(),
        })
    }

    fn execute(t: &mut Tracker, portal: &str) -> Result<Run, String> {
        t.apply(AppMessage::Execute {
            portal: portal.into(),
        })
        .expect("Execute always reports")
    }

    fn ran(statement: &str, sql: &str) -> Result<Run, String> {
        Ok(Run::Execute {
            statement: statement.into(),
            sql: sql.into(),
        })
    }

    #[test]
    fn parse_bind_execute_reports_each_run() {
        let mut t = Tracker::default();
        parse(&mut t, "P_1", "SELECT 1");
        for _ in 0..3 {
            assert_eq!(bind(&mut t, "", "P_1"), None);
            assert_eq!(execute(&mut t, ""), ran("P_1", "SELECT 1"));
        }
    }

    #[test]
    fn unnamed_statement_and_portal_are_replaced() {
        let mut t = Tracker::default();
        parse(&mut t, "", "SELECT 1");
        bind(&mut t, "", "");
        parse(&mut t, "", "SELECT 2");
        bind(&mut t, "", "");
        assert_eq!(execute(&mut t, ""), ran("", "SELECT 2"));
    }

    #[test]
    fn query_clears_unnamed_but_keeps_named() {
        let mut t = Tracker::default();
        parse(&mut t, "", "SELECT 1");
        parse(&mut t, "s1", "SELECT 2");
        bind(&mut t, "", "");
        bind(&mut t, "c1", "s1");
        let q = t.apply(AppMessage::Query {
            sql: "SELECT 3".into(),
        });
        assert_eq!(
            q,
            Some(Ok(Run::Query {
                sql: "SELECT 3".into()
            }))
        );
        assert!(execute(&mut t, "").is_err(), "unnamed portal is gone");
        assert!(
            bind(&mut t, "", "").unwrap().is_err(),
            "unnamed statement is gone"
        );
        assert_eq!(execute(&mut t, "c1"), ran("s1", "SELECT 2"));
    }

    #[test]
    fn unknown_names_give_notes_not_old_sql() {
        let mut t = Tracker::default();
        assert!(execute(&mut t, "nope").is_err());
        parse(&mut t, "s1", "SELECT 1");
        bind(&mut t, "", "s1");
        // A Bind of an unknown statement must not leave the old portal in place.
        assert!(bind(&mut t, "", "missing").unwrap().is_err());
        assert!(execute(&mut t, "").is_err());
    }

    #[test]
    fn forget_clears_names_of_that_kind() {
        let mut t = Tracker::default();
        parse(&mut t, "s1", "SELECT 1");
        bind(&mut t, "c1", "s1");
        t.forget(BIND);
        assert!(execute(&mut t, "c1").is_err());
        t.forget(PARSE);
        assert!(bind(&mut t, "c1", "s1").unwrap().is_err());
    }
}
