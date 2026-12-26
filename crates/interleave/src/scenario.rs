//! `scenario.yaml`: the requests that record mode saw, in order (D-090, D-093).
//!
//! The SQL of each request is not copied here. It stays in `trace.jsonl`, where
//! each line's `request` field names the request that sent it (D-090).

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
    /// the body is not a JSON object with a `query` string.
    pub fn operation(&self) -> Option<String> {
        let body: serde_json::Value = serde_json::from_str(&self.body).ok()?;
        let fields = root_fields(body.get("query")?.as_str()?);
        (!fields.is_empty()).then(|| fields.join("+"))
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

/// The names of the root fields of the first operation in a GraphQL
/// document (aliases are dropped). A small scan, not a full parser: it
/// skips strings, comments and fragment definitions, and counts `{}` and
/// `()` to know the depth.
fn root_fields(query: &str) -> Vec<String> {
    let chars: Vec<char> = query.chars().collect();
    let mut fields = Vec::new();
    let (mut braces, mut parens, mut i) = (0usize, 0usize, 0usize);
    // The words before the current top-level block, and whether that
    // block is a fragment (skipped) or the operation.
    let mut header = String::new();
    let mut in_fragment = false;
    let mut alias_next = false;
    let mut after_spread = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '"' {
            let block = chars[i..].starts_with(&['"', '"', '"']);
            i += if block { 3 } else { 1 };
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if block && chars[i..].starts_with(&['"', '"', '"']) {
                    i += 3;
                    break;
                }
                if !block && chars[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match c {
            '(' => parens += 1,
            ')' => parens = parens.saturating_sub(1),
            '{' if parens == 0 => {
                if braces == 0 {
                    in_fragment = header.split_whitespace().next() == Some("fragment");
                }
                braces += 1;
            }
            '}' if parens == 0 => {
                braces = braces.saturating_sub(1);
                if braces == 0 {
                    if !in_fragment && !fields.is_empty() {
                        return fields;
                    }
                    header.clear();
                }
            }
            '.' => after_spread = true,
            ':' if braces == 1 && parens == 0 => alias_next = true,
            _ if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let is_on = word == "on";
                if braces == 0 {
                    header.push_str(&word);
                    header.push(' ');
                } else if braces == 1 && parens == 0 && !in_fragment {
                    if after_spread {
                        // `...F` or `... on Mutation`: not a field.
                    } else if alias_next {
                        // `alias: field`: the field replaces the alias.
                        fields.pop();
                        fields.push(word);
                    } else {
                        fields.push(word);
                    }
                    alias_next = false;
                }
                after_spread = after_spread && is_on;
                continue;
            }
            _ => {}
        }
        if !c.is_whitespace() && c != '.' {
            after_spread = false;
        }
        i += 1;
    }
    if in_fragment { Vec::new() } else { fields }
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
    fn a_label_names_the_graphql_operation() {
        assert_eq!(
            with_body(r#"{"query":"mutation { checkoutComplete(id: \"1\") { order { id } } }"}"#)
                .label(),
            "/graphql/ checkoutComplete"
        );
        assert_eq!(with_body(r#"{"code":"A"}"#).label(), "/graphql/");
    }
}
