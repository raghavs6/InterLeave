//! `scenario.yaml`: the requests that record mode saw, in order (D-090, D-093).
//!
//! The SQL of each request is not copied here. It stays in `trace.jsonl`, where
//! each line's `request` field names the request that sent it (D-090).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The file format version. Bump it when a field changes meaning.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scenario {
    pub version: u32,
    /// The app's HTTP address, for example `127.0.0.1:8000`.
    pub app: String,
    pub requests: Vec<Request>,
    /// SQL queries that must be true after any run. Record mode writes none;
    /// you add them by hand (D-010).
    pub invariants: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The id on this request's trace lines.
    pub id: u64,
    pub method: String,
    /// Path and query, as sent: `/redeem?code=SAVE10`.
    pub path: String,
    /// Pairs, not a map: HTTP allows the same name twice, and order is kept.
    /// `Authorization` and `Cookie` are kept as sent (D-092). In the file each
    /// one is a line `"name: value"`, which is easy to read and edit (D-097).
    #[serde(with = "header_lines")]
    pub headers: Vec<(String, String)>,
    /// The body as text. If it is not UTF-8, it is written as hex and
    /// `body_hex` is true (D-094).
    pub body: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub body_hex: bool,
    /// The status code of the app's answer.
    pub status: u16,
    /// Added by hand: in the attack, copy B is the request with this id,
    /// not a second copy of this one. Use it when two copies of one request
    /// cannot race (the app locks it, as Medusa locks a cart) or when the
    /// bug needs two different rows (write skew) (D-131).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_with: Option<u64>,
}

impl Request {
    /// For a GraphQL request, the operation it runs: the root field names of
    /// its query, such as `checkoutComplete` (D-152). Every GraphQL request
    /// goes to one URL, so this is what tells two of them apart. `None` if
    /// it is not GraphQL or the reader cannot follow it (see [`Self::graphql`]).
    pub fn operation(&self) -> Option<String> {
        match self.graphql() {
            Graphql::Operation(op) => Some(op),
            Graphql::No | Graphql::Unread => None,
        }
    }

    /// What the request says about GraphQL: not GraphQL, a document this
    /// reader could not follow, or the operation it runs. It reads the three
    /// ways a client sends GraphQL: a JSON body `{"query": ...}`, a raw body
    /// with `Content-Type: application/graphql`, and `?query=` in the URL.
    pub fn graphql(&self) -> Graphql {
        let bytes = self.body_bytes().unwrap_or_default();
        if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(query) = body.get("query").and_then(|q| q.as_str()) {
                let name = body
                    .get("operationName")
                    .and_then(|n| n.as_str())
                    .filter(|n| !n.is_empty());
                return root_fields(query, name);
            }
            // A batch runs several operations, so it has no one operation.
            let batch = body.as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|i| i.get("query").is_some_and(|q| q.is_string()))
            });
            if batch {
                return Graphql::Unread;
            }
        }
        let raw = self.headers.iter().any(|(name, value)| {
            let media = value.split(';').next().unwrap_or_default();
            name.eq_ignore_ascii_case("content-type")
                && media.trim().eq_ignore_ascii_case("application/graphql")
        });
        if raw {
            return match std::str::from_utf8(&bytes) {
                Ok(query) => root_fields(query, None),
                Err(_) => Graphql::Unread,
            };
        }
        let Some((_, params)) = self.path.split_once('?') else {
            return Graphql::No;
        };
        let mut query = None;
        let mut name = None;
        for pair in params.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            match url_decode(key).as_deref() {
                Some("query") => query = url_decode(value),
                Some("operationName") => name = url_decode(value).filter(|n| !n.is_empty()),
                _ => {}
            }
        }
        match query {
            Some(query) => root_fields(&query, name.as_deref()),
            None => Graphql::No,
        }
    }

    /// The path, and the GraphQL operation if there is one, for reports:
    /// `/graphql/ checkoutComplete`.
    pub fn label(&self) -> String {
        match self.operation() {
            Some(op) => format!("{} {op}", self.path),
            None => self.path.clone(),
        }
    }
}

/// What a request body says about GraphQL (D-152).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Graphql {
    /// Not a GraphQL request (no `query` string, or text that does not
    /// start like a GraphQL document, such as a search query).
    No,
    /// A GraphQL document this reader could not follow: broken, nested
    /// deeper than it reads, a batch, or several operations with none
    /// named. Its operation is unknown.
    Unread,
    /// The root fields of the operation it runs, joined by `+`.
    Operation(String),
}

/// A piece of a GraphQL document, for [`root_fields`]. Strings, commas
/// and comments are dropped: only names and punctuation matter here.
#[derive(Debug, PartialEq)]
enum Token {
    Name(String),
    Spread,
    Punct(char),
}

fn tokens(query: &str) -> Vec<Token> {
    let chars: Vec<char> = query.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '#' {
            while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
        } else if c == '"' {
            let block = chars[i..].starts_with(&['"', '"', '"']);
            i += if block { 3 } else { 1 };
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                } else if block && chars[i..].starts_with(&['"', '"', '"']) {
                    i += 3;
                    break;
                } else if !block && chars[i] == '"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Token::Name(chars[start..i].iter().collect()));
        } else if chars[i..].starts_with(&['.', '.', '.']) {
            out.push(Token::Spread);
            i += 3;
        } else {
            // GraphQL ignores commas and a byte-order mark, like spaces.
            if !c.is_whitespace() && c != ',' && c != '\u{feff}' {
                out.push(Token::Punct(c));
            }
            i += 1;
        }
    }
    out
}

/// Inline fragments nested deeper than this are not followed.
const MAX_NESTING: usize = 64;

/// A root selection: a field, or a spread of a named fragment.
enum Item {
    Field(String),
    Fragment(String),
}

/// Reads a GraphQL document just far enough to find root fields. Not a
/// full parser: it trusts that the app accepted the document.
struct Doc<'a> {
    t: &'a [Token],
    i: usize,
}

impl Doc<'_> {
    fn peek(&self) -> Option<&Token> {
        self.t.get(self.i)
    }

    fn at(&self, c: char) -> bool {
        self.peek() == Some(&Token::Punct(c))
    }

    fn name(&mut self) -> Option<String> {
        match self.peek() {
            Some(Token::Name(n)) => {
                let n = n.clone();
                self.i += 1;
                Some(n)
            }
            _ => None,
        }
    }

    /// Skips a balanced `(...)` or `{...}` if one starts here.
    fn skip_group(&mut self, open: char, close: char) {
        if !self.at(open) {
            return;
        }
        let mut depth = 0usize;
        while let Some(t) = self.peek() {
            if *t == Token::Punct(open) {
                depth += 1;
            } else if *t == Token::Punct(close) {
                depth -= 1;
                if depth == 0 {
                    self.i += 1;
                    return;
                }
            }
            self.i += 1;
        }
    }

    /// Skips `@name(args)` directives.
    fn skip_directives(&mut self) {
        while self.at('@') {
            self.i += 1;
            self.name();
            self.skip_group('(', ')');
        }
    }

    /// The root items of the selection set that starts here. `depth`
    /// counts inline fragments around it; past [`MAX_NESTING`] the document
    /// gets no operation, so a hostile one cannot overflow the stack.
    fn selection_set(&mut self, depth: usize) -> Option<Vec<Item>> {
        if !self.at('{') || depth > MAX_NESTING {
            return None;
        }
        self.i += 1;
        let mut items = Vec::new();
        loop {
            match self.peek()? {
                Token::Punct('}') => {
                    self.i += 1;
                    return Some(items);
                }
                Token::Spread => {
                    self.i += 1;
                    match self.peek() {
                        // `... on Type { }` or `... { }`: its fields are root fields.
                        Some(Token::Name(n)) if n == "on" => {
                            self.i += 1;
                            self.name();
                            self.skip_directives();
                            items.extend(self.selection_set(depth + 1)?);
                        }
                        Some(Token::Name(_)) => {
                            items.push(Item::Fragment(self.name()?));
                            self.skip_directives();
                        }
                        _ => {
                            self.skip_directives();
                            items.extend(self.selection_set(depth + 1)?);
                        }
                    }
                }
                Token::Name(_) => {
                    let mut field = self.name()?;
                    if self.at(':') {
                        self.i += 1;
                        field = self.name()?;
                    }
                    self.skip_group('(', ')');
                    self.skip_directives();
                    self.skip_group('{', '}');
                    items.push(Item::Field(field));
                }
                Token::Punct(_) => return None,
            }
        }
    }
}

/// Decodes one URL query value: `+` is a space and `%XX` is a byte.
/// `None` if a `%` is not followed by two hex digits or the result is
/// not UTF-8.
fn url_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The root fields of the operation named `name`, or of the first
/// operation, with aliases dropped and fragments followed.
fn root_fields(query: &str, name: Option<&str>) -> Graphql {
    let t = tokens(query);
    let mut doc = Doc { t: &t, i: 0 };
    let mut operations: Vec<(Option<String>, Vec<Item>)> = Vec::new();
    let mut fragments: Vec<(String, Vec<Item>)> = Vec::new();
    while doc.peek().is_some() {
        let first = operations.is_empty() && fragments.is_empty();
        if doc.at('{') {
            let Some(items) = doc.selection_set(0) else {
                return Graphql::Unread;
            };
            operations.push((None, items));
            continue;
        }
        let keyword = doc.name();
        match keyword.as_deref() {
            Some("query" | "mutation" | "subscription") => {
                let op_name = doc.name();
                doc.skip_group('(', ')');
                doc.skip_directives();
                let Some(items) = doc.selection_set(0) else {
                    return Graphql::Unread;
                };
                operations.push((op_name, items));
            }
            Some("fragment") => {
                let (Some(f), Some(_on), Some(_type)) = (doc.name(), doc.name(), doc.name()) else {
                    return Graphql::Unread;
                };
                doc.skip_directives();
                let Some(items) = doc.selection_set(0) else {
                    return Graphql::Unread;
                };
                fragments.push((f, items));
            }
            // Text that does not start like GraphQL is not GraphQL.
            _ if first => return Graphql::No,
            _ => return Graphql::Unread,
        }
    }
    if operations.is_empty() && fragments.is_empty() {
        return Graphql::No;
    }
    // With several operations, the client must name one; else the server
    // refuses the request.
    let chosen = match name {
        Some(n) => operations.iter().find(|(o, _)| o.as_deref() == Some(n)),
        None if operations.len() == 1 => operations.first(),
        None => None,
    };
    let Some((_, items)) = chosen else {
        return Graphql::Unread;
    };
    let by_name: HashMap<&str, &[Item]> = fragments
        .iter()
        .map(|(f, items)| (f.as_str(), items.as_slice()))
        .collect();
    let mut acc = Expanded::default();
    expand(items, &by_name, &mut acc);
    if acc.fields.is_empty() || acc.missing_fragment {
        return Graphql::Unread;
    }
    Graphql::Operation(acc.fields.join("+"))
}

/// What [`expand`] has collected so far.
#[derive(Default)]
struct Expanded<'a> {
    fields: Vec<&'a str>,
    seen_fields: HashSet<&'a str>,
    seen_fragments: HashSet<&'a str>,
    /// A spread named a fragment the document does not define.
    missing_fragment: bool,
}

/// Adds the field names of `items` that are not collected yet, following
/// fragment spreads in document order. Each fragment is followed once, so a
/// fragment that spreads itself, or one spread many times, costs no more.
/// It walks with its own stack, not recursion, so a long chain of fragments
/// is followed to its end without risk to the thread's stack.
fn expand<'a>(items: &'a [Item], fragments: &HashMap<&'a str, &'a [Item]>, acc: &mut Expanded<'a>) {
    let mut stack = vec![items.iter()];
    while let Some(top) = stack.last_mut() {
        let Some(item) = top.next() else {
            stack.pop();
            continue;
        };
        match item {
            Item::Field(f) => {
                if acc.seen_fields.insert(f) {
                    acc.fields.push(f);
                }
            }
            Item::Fragment(name) => {
                if !acc.seen_fragments.insert(name) {
                    continue;
                }
                match fragments.get(name.as_str()) {
                    Some(inner) => stack.push(inner.iter()),
                    None => acc.missing_fragment = true,
                }
            }
        }
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Headers in the file: `- "content-type: application/json"`.
mod header_lines {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(headers: &[(String, String)], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(
            headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}")),
        )
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(String, String)>, D::Error> {
        Vec::<String>::deserialize(d)?
            .into_iter()
            .map(|line| match line.split_once(':') {
                Some((name, value)) => Ok((name.trim().to_owned(), value.trim().to_owned())),
                None => Err(D::Error::custom(format!("header {line:?} has no ':'"))),
            })
            .collect()
    }
}

impl Request {
    /// Store body bytes: as text if they are UTF-8, else as lowercase hex.
    pub fn set_body(&mut self, bytes: &[u8]) {
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                self.body = text.to_owned();
                self.body_hex = false;
            }
            Err(_) => {
                self.body = bytes.iter().map(|b| format!("{b:02x}")).collect();
                self.body_hex = true;
            }
        }
    }

    /// The body bytes, decoding hex if needed.
    pub fn body_bytes(&self) -> io::Result<Vec<u8>> {
        if !self.body_hex {
            return Ok(self.body.clone().into_bytes());
        }
        let hex = self.body.as_bytes();
        if !hex.len().is_multiple_of(2) {
            return Err(invalid("body_hex: odd number of hex digits"));
        }
        hex.chunks(2)
            .map(|pair| {
                std::str::from_utf8(pair)
                    .ok()
                    .and_then(|s| u8::from_str_radix(s, 16).ok())
                    .ok_or_else(|| invalid("body_hex: not a hex digit"))
            })
            .collect()
    }
}

fn invalid(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text.to_owned())
}

impl Scenario {
    pub fn new(app: String) -> Self {
        Scenario {
            version: VERSION,
            app,
            requests: Vec::new(),
            invariants: Vec::new(),
        }
    }

    /// Replace the file at `path` with this scenario. It writes a temp file
    /// next to it, then renames it over the old one, so a reader (or a crash)
    /// never sees half a file (D-095).
    pub async fn save(&self, path: &Path) -> io::Result<()> {
        let text = yaml_serde::to_string(self).map_err(io::Error::other)?;
        let tmp = temp_path(path);
        tokio::fs::write(&tmp, text).await?;
        tokio::fs::rename(&tmp, path).await
    }

    /// Read a scenario file.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let scenario: Scenario = yaml_serde::from_str(&text)
            .map_err(|e| invalid(&format!("{}: {e}", path.display())))?;
        if scenario.version != VERSION {
            return Err(invalid(&format!(
                "{}: version {} (this build reads {VERSION})",
                path.display(),
                scenario.version
            )));
        }
        // A hand-written pair must name another request in the file (D-131).
        for r in &scenario.requests {
            if let Some(other) = r.pair_with
                && (other == r.id || !scenario.requests.iter().any(|o| o.id == other))
            {
                return Err(invalid(&format!(
                    "{}: request {} has pair_with: {other}, which is not another request in the file",
                    path.display(),
                    r.id
                )));
            }
        }
        Ok(scenario)
    }
}

/// `scenario.yaml` -> `scenario.yaml.tmp`, in the same directory, so the
/// rename stays on one file system (a rename across file systems fails).
fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Scenario {
        let mut scenario = Scenario::new("127.0.0.1:8000".into());
        let mut text = Request {
            id: 7,
            method: "POST".into(),
            path: "/redeem?code=SAVE10".into(),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("cookie".into(), "a=1".into()),
                ("cookie".into(), "b=2".into()),
            ],
            body: String::new(),
            body_hex: false,
            status: 200,
            pair_with: None,
        };
        text.set_body(br#"{"src": 1, "note": "it's: fine"}"#);
        let mut binary = text.clone();
        binary.id = 8;
        binary.set_body(&[0xff, 0x00, 0x41]);
        binary.pair_with = Some(7);
        scenario.requests = vec![text, binary];
        scenario.invariants = vec!["SELECT count(*) <= 1 FROM redemptions".into()];
        scenario
    }

    #[tokio::test]
    async fn save_then_load_gives_the_same_scenario() {
        let path = std::env::temp_dir().join(format!(
            "interleave-scenario-{}-{}.yaml",
            std::process::id(),
            crate::trace::now_us()
        ));
        let scenario = sample();
        scenario.save(&path).await.expect("save");
        assert!(!temp_path(&path).exists(), "the temp file was renamed away");
        let back = Scenario::load(&path).expect("load");
        let text = std::fs::read_to_string(&path).expect("read");
        std::fs::remove_file(&path).ok();
        assert!(
            text.contains("- 'content-type: application/json'")
                || text.contains("- \"content-type: application/json\"")
                || text.contains("- content-type: application/json"),
            "{text}"
        );
        assert_eq!(back, scenario);
        assert_eq!(back.requests[1].body, "ff0041");
        assert_eq!(back.requests[1].body_bytes().unwrap(), [0xff, 0x00, 0x41]);
        assert_eq!(
            back.requests[0].body_bytes().unwrap(),
            br#"{"src": 1, "note": "it's: fine"}"#
        );
    }

    #[test]
    fn a_wrong_version_or_bad_hex_is_an_error_not_a_panic() {
        let path = std::env::temp_dir().join(format!(
            "interleave-scenario-v-{}-{}.yaml",
            std::process::id(),
            crate::trace::now_us()
        ));
        std::fs::write(&path, "version: 2\napp: x\nrequests: []\ninvariants: []\n").unwrap();
        let err = Scenario::load(&path).unwrap_err();
        std::fs::remove_file(&path).ok();
        assert!(err.to_string().contains("version 2"), "{err}");

        // pair_with must name another request in the file.
        for (pair, why) in [("8", "itself"), ("99", "missing")] {
            let text = format!(
                "version: 1\napp: x\nrequests:\n- id: 8\n  method: POST\n  path: /a\n  headers: []\n  body: ''\n  status: 200\n  pair_with: {pair}\ninvariants: []\n"
            );
            std::fs::write(&path, text).unwrap();
            let err = Scenario::load(&path).unwrap_err();
            assert!(err.to_string().contains("pair_with"), "{why}: {err}");
        }
        std::fs::remove_file(&path).ok();

        let mut request = sample().requests[0].clone();
        request.body = "abc".into();
        request.body_hex = true;
        assert!(request.body_bytes().is_err());
        request.body = "zz".into();
        assert!(request.body_bytes().is_err());
    }

    /// The checked-in example must stay readable by this build.
    #[test]
    fn the_vulnshop_example_scenario_loads() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/vulnshop/scenario.example.yaml"
        ));
        let scenario = Scenario::load(path).expect("load the example");
        assert_eq!(scenario.requests.len(), 10);
        assert_eq!(scenario.invariants.len(), 8);
        assert_eq!(scenario.requests[0].path, "/redeem?code=SAVE10");
    }

    fn with_body(body: &str) -> Request {
        Request {
            id: 1,
            method: "POST".into(),
            path: "/graphql/".into(),
            headers: Vec::new(),
            body: body.into(),
            body_hex: false,
            status: 200,
            pair_with: None,
        }
    }

    #[test]
    fn the_operation_is_the_root_field_of_a_graphql_query() {
        let op = |body: &str| with_body(body).operation();
        let complete = r#"{"query":"mutation Complete($id: ID!){ checkoutComplete(id:$id){ order{ id } errors{ message } } }","operationName":"Complete"}"#;
        assert_eq!(op(complete).as_deref(), Some("checkoutComplete"));
        // A query with no keyword, an alias, and two root fields.
        assert_eq!(
            op(r#"{"query":"{ shop { name } }"}"#).as_deref(),
            Some("shop")
        );
        assert_eq!(
            op(r#"{"query":"mutation { t: tokenCreate(email: \"a{b\") { token } }"}"#).as_deref(),
            Some("tokenCreate")
        );
        assert_eq!(
            op(r#"{"query":"query { me { id } shop { name } }"}"#).as_deref(),
            Some("me+shop")
        );
        // A fragment before the operation, and a comment.
        let fragment = r#"{"query":"fragment F on Order { id }\n# note {\nmutation M($i: X = {a: 1}) { orderFulfill(order: $i) { ...F } }"}"#;
        assert_eq!(op(fragment).as_deref(), Some("orderFulfill"));
        // Not GraphQL.
        assert_eq!(op(r#"{"code":"SAVE10"}"#), None);
        assert_eq!(op("code=SAVE10"), None);
        assert_eq!(op(""), None);
    }

    #[test]
    fn the_operation_follows_graphql_rules() {
        let op = |body: &str| with_body(body).operation();
        // operationName picks one of several operations.
        assert_eq!(
            op(r#"{"query":"mutation A { first } mutation B { second }","operationName":"B"}"#)
                .as_deref(),
            Some("second")
        );
        // Root fields through a named fragment and an inline fragment.
        assert_eq!(
            op(r#"{"query":"mutation { ...F } fragment F on Mutation { checkoutComplete(id: \"1\") { order { id } } }"}"#)
                .as_deref(),
            Some("checkoutComplete")
        );
        assert_eq!(
            op(r#"{"query":"mutation { ... on Mutation { checkoutComplete { order { id } } } }"}"#)
                .as_deref(),
            Some("checkoutComplete")
        );
        // A directive is not a field.
        assert_eq!(
            op(r#"{"query":"mutation M @a { checkoutComplete(id: \"1\") @include(if: true) { order { id } } shop { name } }"}"#)
                .as_deref(),
            Some("checkoutComplete+shop")
        );
        // A search query is not GraphQL.
        assert_eq!(op(r#"{"query":"title:{alpha TO omega}"}"#), None);
        // Several operations and no operationName: the server refuses it,
        // so the operation is unknown.
        let g = |body: &str| with_body(body).graphql();
        assert_eq!(
            g(r#"{"query":"mutation A { first } mutation B { second }"}"#),
            Graphql::Unread
        );
        // A spread of a fragment that is not defined: the document is broken.
        assert_eq!(
            g(r#"{"query":"mutation { checkoutComplete ...Missing }"}"#),
            Graphql::Unread
        );
    }

    #[test]
    fn the_operation_is_read_from_every_graphql_transport() {
        // GET with the query in the URL, percent-encoded or with `+` for a space.
        let mut get = with_body("");
        get.method = "GET".into();
        get.path = "/graphql/?query=%7B%20shop%20%7B%20name%20%7D%20%7D".into();
        assert_eq!(get.graphql(), Graphql::Operation("shop".into()));
        get.path = "/graphql/?operationName=B&query=query+A+{+first+}+query+B+{+second+}".into();
        assert_eq!(get.graphql(), Graphql::Operation("second".into()));
        // Encoded parameter names count too.
        get.path =
            "/graphql/?query=query+A+%7Bfirst%7D+query+B+%7Bsecond%7D&%6FperationName=B".into();
        assert_eq!(get.graphql(), Graphql::Operation("second".into()));
        // A REST search parameter is not GraphQL.
        get.path = "/products?query=red+shoes".into();
        assert_eq!(get.graphql(), Graphql::No);
        // A raw `application/graphql` body.
        let mut raw = with_body("mutation { checkoutComplete { order { id } } }");
        raw.headers = vec![(
            "Content-Type".into(),
            "application/graphql; charset=utf-8".into(),
        )];
        assert_eq!(raw.graphql(), Graphql::Operation("checkoutComplete".into()));
        // Another media type that starts the same way is not raw GraphQL.
        let mut other = with_body(r#"{"data":{"shop":null}}"#);
        other.headers = vec![(
            "content-type".into(),
            "application/graphql-response+json".into(),
        )];
        assert_eq!(other.graphql(), Graphql::No);
        // The same text without that header is not read as GraphQL.
        raw.headers.clear();
        assert_eq!(raw.graphql(), Graphql::No);
        // A batch of operations has no one operation.
        assert_eq!(
            with_body(r#"[{"query":"{ shop { name } }"},{"query":"{ me { id } }"}]"#).graphql(),
            Graphql::Unread
        );
        assert_eq!(with_body("[1, 2]").graphql(), Graphql::No);
    }

    #[test]
    fn the_operation_survives_odd_but_valid_documents() {
        let op = |body: &str| with_body(body).operation();
        // A comment ends at a bare CR; a byte-order mark is ignored.
        assert_eq!(
            op(r##"{"query":"# note\r{ shop { name } }"}"##).as_deref(),
            Some("shop")
        );
        assert_eq!(
            op(r#"{"query":"\ufeffmutation { checkoutComplete { order { id } } }"}"#).as_deref(),
            Some("checkoutComplete")
        );
        // A field selected twice is named once.
        assert_eq!(
            op(r#"{"query":"{ shop { name } shop { id } }"}"#).as_deref(),
            Some("shop")
        );
        assert_eq!(
            op(r#"{"query":"mutation { ...F ...F } fragment F on Mutation { checkoutComplete { order { id } } }"}"#)
                .as_deref(),
            Some("checkoutComplete")
        );
        // A chain of nine fragments, and a fragment that spreads itself.
        let mut chain = String::from("{ ...F1 }");
        for k in 1..9 {
            chain += &format!(" fragment F{k} on Query {{ ...F{} }}", k + 1);
        }
        chain += " fragment F9 on Query { shop { name } }";
        let body = serde_json::json!({ "query": chain }).to_string();
        assert_eq!(op(&body).as_deref(), Some("shop"));
        assert_eq!(
            op(r#"{"query":"{ ...F } fragment F on Query { shop ...F }"}"#).as_deref(),
            Some("shop")
        );
    }

    #[test]
    fn a_hostile_document_costs_little() {
        // Ten spreads of the next fragment at each of 8 levels: 10^8 fields
        // if each spread is expanded again.
        let mut doc = String::from("{ ");
        doc += &"...F0 ".repeat(10);
        doc += "}";
        for k in 0..7 {
            doc += &format!(
                " fragment F{k} on Query {{ {}}}",
                format!("...F{} ", k + 1).repeat(10)
            );
        }
        doc += " fragment F7 on Query { shop }";
        let body = serde_json::json!({ "query": doc }).to_string();
        assert_eq!(with_body(&body).operation().as_deref(), Some("shop"));
        // A valid chain of 70 named fragments is followed to its end.
        let mut doc = String::from("{ ...F0 }");
        for k in 0..69 {
            doc += &format!(" fragment F{k} on Query {{ ...F{} }}", k + 1);
        }
        doc += " fragment F69 on Query { shop }";
        let body = serde_json::json!({ "query": doc }).to_string();
        assert_eq!(with_body(&body).operation().as_deref(), Some("shop"));
        // 20,000 nested inline fragments must not overflow the stack.
        let deep = format!(
            "mutation {{ {}checkoutComplete{} }}",
            "... on Mutation { ".repeat(20_000),
            " }".repeat(20_000)
        );
        let body = serde_json::json!({ "query": deep }).to_string();
        assert_eq!(with_body(&body).operation(), None);
    }

    #[test]
    fn the_operation_reads_a_hex_body() {
        let mut r = with_body("");
        r.body = r#"{"query":"{shop{name}}"}"#.bytes().map(|b| format!("{b:02x}")).collect();
        r.body_hex = true;
        assert_eq!(r.operation().as_deref(), Some("shop"));
    }

    #[test]
    fn a_label_names_the_graphql_operation() {
        assert_eq!(
            with_body(r#"{"query":"mutation { checkoutComplete(id: \"1\") { order { id } } }"}"#)
                .label(),
            "/graphql/ checkoutComplete"
        );
        assert_eq!(with_body(r#"{"code":"A"}"#).label(), "/graphql/");
    }
}
