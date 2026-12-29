//! `interleave attack`'s driver: for each candidate, reset the data, run two
//! copies of its recorded request one after the other (twice), reset again,
//! run them together through the gate, and judge (D-111, D-117, D-121).

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

use crate::analyze::{Candidate, Candidates};
use crate::gate::{Gate, HoldPoint, Outcome};
use crate::scenario::{self, Scenario};
use crate::snapshot::{Db, Snapshot};
use crate::verdict::{self, Answer, Facts, Judged, Report, Run, Verdict};

type AppClient = Client<HttpConnector, Full<Bytes>>;

/// Settings from `interleave attack`'s flags.
#[derive(Debug, Clone)]
pub struct AttackConfig {
    /// The app's HTTP address.
    pub app: SocketAddr,
    /// Run only this candidate (1-based, as `interleave analyze` numbers them).
    pub only: Option<usize>,
    /// Copy B starts this long after copy A in the gated run (D-073's start spread).
    pub spread: Duration,
    /// Longest wait for one answer.
    pub answer_timeout: Duration,
    /// The gate's hard timeout, for the report's words.
    pub hold_timeout: Duration,
    /// How long a reset waits for the app's locks.
    pub reset_timeout: Duration,
}

/// Wait until something accepts TCP connections at `app`, for at most `wait`.
/// The app usually starts after the proxy, because its pool connects at start.
pub async fn wait_for_app(app: SocketAddr, wait: Duration) -> io::Result<()> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if tokio::net::TcpStream::connect(app).await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the app at {app} did not accept connections within {wait:?}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Judge each candidate, one after another. An error means the tool could
/// not do its job (the database went away): no verdict is possible.
pub async fn run(
    candidates: &Candidates,
    scenario: &Scenario,
    gate: &Gate,
    db: &Db,
    snapshot: &Snapshot,
    config: &AttackConfig,
) -> Result<Report, String> {
    let client: AppClient = Client::builder(TokioExecutor::new()).build_http();
    let mut judged = Vec::new();
    let mut before = Before::default();
    for (i, candidate) in candidates.candidates.iter().enumerate() {
        let number = i + 1;
        if config.only.is_some_and(|only| only != number) {
            continue;
        }
        let pair = pick_pair(scenario, candidate);
        let a_id = match pair {
            Ok((a, _)) => a.id,
            Err(_) => candidate.request,
        };
        // A may be another request of the same shape (the one that names a
        // pair), so the label comes from A, not from the candidate.
        let a_label = match pair {
            Ok((a, _)) => a.label(),
            Err(_) => candidate.path.clone(),
        };
        let b_label = match pair {
            Ok((a, b)) if a.id != b.id => Some((b.id, b.label())),
            _ => None,
        };
        let facts = Facts {
            number,
            request: a_id,
            pair: b_label.as_ref().map(|(id, label)| (*id, label.as_str())),
            method: &candidate.method,
            path: &a_label,
            table: &candidate.table,
            read: &candidate.read.sql,
            write: &candidate.write.sql,
            protection: &candidate.protection,
        };
        let one = match pair {
            Err(why) => facts.skipped(&why),
            Ok(_) if !candidate.gateable => facts
                .skipped("read and write are in one message; the gate cannot hold between them"),
            Ok((a, b)) => 'one: {
                let first = a.id.min(b.id);
                let data = match before
                    .data(first, &client, scenario, db, snapshot, config)
                    .await?
                {
                    Ok(data) => data,
                    Err(why) => break 'one facts.skipped(&why),
                };
                let ctx = Context {
                    client: &client,
                    scenario,
                    db,
                    snapshot: data,
                    config,
                };
                let copies = judge_one(&ctx, &facts, candidate, a, b, gate).await?;
                // Two copies of one request could not race: try a request of
                // the same route with other values, if one was recorded (D-139).
                match sibling(scenario, a) {
                    Some(s) if a.id == b.id && copies.verdict != Verdict::Race => {
                        let s_label = s.label();
                        let facts = Facts {
                            pair: Some((s.id, s_label.as_str())),
                            ..facts
                        };
                        let first = a.id.min(s.id);
                        let data = match before
                            .data(first, &client, scenario, db, snapshot, config)
                            .await?
                        {
                            Ok(data) => data,
                            Err(why) => {
                                let mut copies = copies;
                                copies
                                    .notes
                                    .push(format!("did not try request {}: {why}", s.id));
                                break 'one copies;
                            }
                        };
                        let ctx = Context {
                            client: &client,
                            scenario,
                            db,
                            snapshot: data,
                            config,
                        };
                        let pair = judge_one(&ctx, &facts, candidate, a, s, gate).await?;
                        better(copies, pair)
                    }
                    _ => copies,
                }
            }
        };
        judged.push(one);
    }
    if let Some((_, prefix)) = before.saved.take() {
        prefix.remove(db).await?;
    }
    Ok(Report::new(judged))
}

/// The data each request saw when it was recorded (D-142): the start data,
/// plus what the requests recorded before it did (a sign-up before a
/// login, an article before a comment on it). Rebuilt by replaying those
/// requests in order, one at a time, then saved, so the runs of every
/// candidate of the same request reuse it.
///
/// A replayed request must get the same kind of answer as when it was
/// recorded (success, refusal, or server error). If one does not, the data
/// is not what the candidate saw, so the candidate is not attacked: the
/// inner `Err` says why. The outer `Err` is a database failure.
#[derive(Default)]
struct Before {
    /// The id of the first request of the pair, and the data before it.
    saved: Option<(u64, Snapshot)>,
}

impl Before {
    async fn data<'a>(
        &'a mut self,
        first: u64,
        client: &AppClient,
        scenario: &Scenario,
        db: &Db,
        start: &'a Snapshot,
        config: &AttackConfig,
    ) -> Result<Result<&'a Snapshot, String>, String> {
        let earlier: Vec<&scenario::Request> =
            scenario.requests.iter().filter(|r| r.id < first).collect();
        if earlier.is_empty() {
            return Ok(Ok(start));
        }
        if self.saved.as_ref().is_none_or(|(id, _)| *id != first) {
            start.restore(db).await?;
            let mut changed = Vec::new();
            for r in &earlier {
                match send(client, r, config, Duration::ZERO).await {
                    Ok(status) if status / 100 == r.status / 100 => {}
                    Ok(status) => changed.push(format!(
                        "request {} {} {} answered {status}, recorded {}",
                        r.id, r.method, r.path, r.status
                    )),
                    Err(e) => {
                        changed.push(format!("request {} {} {} ({e})", r.id, r.method, r.path))
                    }
                }
            }
            if !changed.is_empty() {
                return Ok(Err(format!(
                    "the earlier requests could not rebuild the data it saw: {}",
                    changed.join("; ")
                )));
            }
            let prefix = Snapshot::take_prefix(db, config.reset_timeout).await?;
            self.saved = Some((first, prefix));
        }
        match &self.saved {
            Some((_, prefix)) => Ok(Ok(prefix)),
            None => Ok(Ok(start)),
        }
    }
}

/// Requests A and B for a candidate (D-131). A is the candidate's request;
/// if another request of the same shape names a `pair_with`, that one is A,
/// so a hand-written pair is found whichever request carries it. B is A's
/// `pair_with`, or else a second copy of A.
fn pick_pair<'a>(
    scenario: &'a Scenario,
    candidate: &Candidate,
) -> Result<(&'a scenario::Request, &'a scenario::Request), String> {
    let find = |id: u64| scenario.requests.iter().find(|r| r.id == id);
    let a = candidate
        .same_shape
        .iter()
        .filter_map(|&id| find(id))
        .find(|r| r.pair_with.is_some())
        .or_else(|| find(candidate.request))
        .ok_or_else(|| format!("request {} is not in the scenario", candidate.request))?;
    let b = match a.pair_with {
        None => a,
        Some(id) => find(id).ok_or_else(|| {
            format!(
                "request {} pairs with request {id}, which is not in the scenario",
                a.id
            )
        })?,
    };
    Ok((a, b))
}

/// The route of a path: no query, and each segment with a digit in it
/// (an id like `42` or `cart_01J9`) is `*`. `/carts/cart_1/complete?x=1`
/// becomes `/carts/*/complete`.
fn route(path: &str) -> String {
    let path = path.split('?').next().unwrap_or_default();
    path.split('/')
        .map(|seg| {
            if seg.bytes().any(|b| b.is_ascii_digit()) {
                "*"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Another recorded request to pair with `a` when no pair is named (D-139):
/// the first one with the same method and route but another path or body,
/// such as `/oncall/leave?doctor=2` for `/oncall/leave?doctor=1`, or the
/// checkout of another cart. For GraphQL, where every request has one
/// route, the operation must match too (D-152). Two copies of one request cannot race when the
/// app locks the request itself, or when the bug needs two rows.
fn sibling<'a>(scenario: &'a Scenario, a: &scenario::Request) -> Option<&'a scenario::Request> {
    let a_route = route(&a.path);
    let a_graphql = a.graphql();
    // A GraphQL request whose operation is unknown has no safe sibling.
    if a_graphql == scenario::Graphql::Unread {
        return None;
    }
    scenario.requests.iter().find(|r| {
        r.id != a.id
            && r.method == a.method
            && (r.path != a.path || r.body != a.body || r.body_hex != a.body_hex)
            && route(&r.path) == a_route
            && r.graphql() == a_graphql
    })
}

/// Of two copies and an automatic pair (D-139), the result to report: a
/// race first, then a safe verdict (the bad order was forced and the data
/// was fine), else the copies. The other result becomes a note.
fn better(copies: Judged, pair: Judged) -> Judged {
    let pick_pair = pair.verdict == Verdict::Race
        || (copies.verdict != Verdict::Safe && pair.verdict == Verdict::Safe);
    let ms = copies.ms + pair.ms;
    let (mut kept, other, what) = if pick_pair {
        (pair, copies, "two copies of the request".to_string())
    } else {
        let what = format!(
            "with request {} ({})",
            pair.pair_with.unwrap_or_default(),
            pair.pair_path.as_deref().unwrap_or_default()
        );
        (copies, pair, what)
    };
    kept.notes.push(format!(
        "also tried {what}: {}: {}",
        verdict::label(other.verdict),
        other.why
    ));
    kept.ms = ms;
    kept
}

struct Context<'a> {
    client: &'a AppClient,
    scenario: &'a Scenario,
    db: &'a Db,
    snapshot: &'a Snapshot,
    config: &'a AttackConfig,
}

/// Serial runs, the gated run, then the verdict (D-121). For two copies of
/// one request: A;B twice. For two different requests: A;B twice and B;A
/// twice, because the two orders can leave different data (D-132).
async fn judge_one(
    ctx: &Context<'_>,
    facts: &Facts<'_>,
    candidate: &Candidate,
    a: &scenario::Request,
    b: &scenario::Request,
    gate: &Gate,
) -> Result<Judged, String> {
    let start = Instant::now();
    let ab = serial_pair(ctx, a, b).await?;
    let ba = if a.id == b.id {
        None
    } else {
        Some(serial_pair(ctx, b, a).await?)
    };
    ctx.snapshot.restore(ctx.db).await?;
    let (answers, outcome) = pair(ctx.client, candidate, a, b, gate, ctx.config).await;
    let gated = read_run(ctx, answers).await?;
    let invariants = &ctx.scenario.invariants;
    let hold_timeout = ctx.config.hold_timeout;
    let mut judged = match ba {
        None => verdict::judge(facts, invariants, &ab, &gated, &outcome, hold_timeout),
        Some(ba) => {
            verdict::judge_orders(facts, invariants, &[ab, ba], &gated, &outcome, hold_timeout)
        }
    };
    judged.ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(judged)
}

/// Two serial runs of `first` then `second`, each from the start data.
async fn serial_pair(
    ctx: &Context<'_>,
    first: &scenario::Request,
    second: &scenario::Request,
) -> Result<[Run; 2], String> {
    let mut runs = Vec::new();
    for _ in 0..2 {
        ctx.snapshot.restore(ctx.db).await?;
        let x = send(ctx.client, first, ctx.config, Duration::ZERO).await;
        let y = send(ctx.client, second, ctx.config, Duration::ZERO).await;
        runs.push(read_run(ctx, [x, y]).await?);
    }
    runs.try_into()
        .map_err(|_| "two serial runs expected".to_string())
}

/// What a run left: the answers, the data, the invariants.
async fn read_run(ctx: &Context<'_>, answers: [Result<u16, String>; 2]) -> Result<Run, String> {
    Ok(Run {
        answers: answers.map(Answer::from_result),
        state: ctx.snapshot.state(ctx.db).await?,
        invariants: ctx.db.invariants(&ctx.scenario.invariants).await,
    })
}

/// Arm the gate, send A and B (B after the start spread), wait for both
/// answers, disarm.
async fn pair(
    client: &AppClient,
    candidate: &Candidate,
    a: &scenario::Request,
    b: &scenario::Request,
    gate: &Gate,
    config: &AttackConfig,
) -> ([Result<u16, String>; 2], Outcome) {
    gate.arm(HoldPoint {
        sql: candidate.write.sql.clone(),
        fingerprint: candidate.write.fingerprint.clone(),
        occurrence: candidate.write.occurrence,
    });
    let first = send(client, a, config, Duration::ZERO);
    let second = send(client, b, config, config.spread);
    let (a, b) = tokio::join!(first, second);
    // Disarm also lets go of a copy that is still held (its answer timed out).
    ([a, b], gate.disarm())
}

/// Send one copy after `delay`; its status code, or what went wrong.
async fn send(
    client: &AppClient,
    request: &scenario::Request,
    config: &AttackConfig,
    delay: Duration,
) -> Result<u16, String> {
    tokio::time::sleep(delay).await;
    let uri: Uri = format!("http://{}{}", config.app, request.path)
        .parse()
        .map_err(|e| format!("bad path {:?}: {e}", request.path))?;
    let body = request.body_bytes().map_err(|e| e.to_string())?;
    let mut builder = Request::builder().method(request.method.as_str()).uri(uri);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let built = builder
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| format!("cannot build the request: {e}"))?;
    let answer = async {
        let response = client.request(built).await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        // Read the whole answer: the app has then finished its SQL.
        response
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?;
        Ok(status)
    };
    tokio::time::timeout(config.answer_timeout, answer)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {:?}", config.answer_timeout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: u64, method: &str, path: &str, body: &str) -> scenario::Request {
        scenario::Request {
            id,
            method: method.into(),
            path: path.into(),
            headers: Vec::new(),
            body: body.into(),
            body_hex: false,
            status: 200,
            pair_with: None,
        }
    }

    #[test]
    fn a_route_drops_the_query_and_the_ids() {
        assert_eq!(route("/oncall/leave?doctor=1"), "/oncall/leave");
        assert_eq!(
            route("/store/carts/cart_01JXYZ/complete"),
            "/store/carts/*/complete"
        );
        assert_eq!(route("/users/42/orders/7"), "/users/*/orders/*");
        assert_eq!(route("/redeem_safe?code=SAFE10"), "/redeem_safe");
    }

    #[test]
    fn a_sibling_has_the_same_route_and_other_values() {
        let mut scenario = Scenario::new("127.0.0.1:8000".into());
        scenario.requests = vec![
            request(1, "POST", "/oncall/leave?doctor=1", ""),
            request(2, "POST", "/oncall/leave_safe?doctor=3", ""),
            request(3, "GET", "/oncall/leave?doctor=2", ""),
            request(4, "POST", "/oncall/leave?doctor=1", ""),
            request(5, "POST", "/oncall/leave?doctor=2", ""),
            request(6, "POST", "/redeem", r#"{"code":"A"}"#),
            request(7, "POST", "/redeem", r#"{"code":"B"}"#),
        ];
        let find = |id: u64| sibling(&scenario, &scenario.requests[id as usize - 1]).map(|r| r.id);
        // Not 2 (another route), not 3 (another method), not 4 (the same request again).
        assert_eq!(find(1), Some(5));
        assert_eq!(find(2), None);
        // The same path with another body counts.
        assert_eq!(find(6), Some(7));
    }

    #[test]
    fn graphql_siblings_run_the_same_operation() {
        // Every GraphQL request is POST /graphql/; only the operation tells
        // them apart (D-152).
        let complete = |c: &str| {
            format!(
                r#"{{"query":"mutation Complete($id: ID!){{ checkoutComplete(id:$id){{ order{{id}} }} }}","variables":{{"id":"{c}"}}}}"#
            )
        };
        let promo = r#"{"query":"mutation { checkoutAddPromoCode(id:\"c1\", promoCode:\"X\"){ errors{field} } }"}"#;
        let mut scenario = Scenario::new("127.0.0.1:8000".into());
        scenario.requests = vec![
            request(1, "POST", "/graphql/", &complete("c1")),
            request(2, "POST", "/graphql/", promo),
            request(3, "POST", "/graphql/", &complete("c2")),
        ];
        let find = |id: u64| sibling(&scenario, &scenario.requests[id as usize - 1]).map(|r| r.id);
        assert_eq!(find(1), Some(3));
        assert_eq!(find(2), None);
    }

    #[test]
    fn an_unreadable_graphql_request_gets_no_automatic_sibling() {
        // Too deeply nested to read: the operation is unknown, so two such
        // requests must not pair by route alone (D-152).
        let deep = |field: &str| {
            let q = format!(
                "mutation {{ {}{field} {} }}",
                "... on Mutation { ".repeat(70),
                "}".repeat(70)
            );
            serde_json::json!({ "query": q }).to_string()
        };
        let mut scenario = Scenario::new("127.0.0.1:8000".into());
        scenario.requests = vec![
            request(1, "POST", "/graphql/", &deep("first")),
            request(2, "POST", "/graphql/", &deep("second")),
            request(3, "POST", "/search", r#"{"query":"title:{a TO b}"}"#),
            request(4, "POST", "/search", r#"{"query":"title:{c TO d}"}"#),
        ];
        let find = |id: u64| sibling(&scenario, &scenario.requests[id as usize - 1]).map(|r| r.id);
        assert_eq!(find(1), None);
        // A body that is not GraphQL still pairs by route.
        assert_eq!(find(3), Some(4));
    }
}
