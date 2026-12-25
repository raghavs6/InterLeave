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
use crate::verdict::{self, Answer, Facts, Judged, Report, Run};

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
        let facts = Facts {
            number,
            request: a_id,
            pair: match pair {
                Ok((a, b)) if a.id != b.id => Some((b.id, b.path.as_str())),
                _ => None,
            },
            method: &candidate.method,
            path: &candidate.path,
            table: &candidate.table,
            read: &candidate.read.sql,
            write: &candidate.write.sql,
            protection: &candidate.protection,
        };
        let one = match pair {
            Err(why) => facts.skipped(&why),
            Ok(_) if !candidate.gateable => facts
                .skipped("read and write are in one message; the gate cannot hold between them"),
            Ok((a, b)) => {
                let ctx = Context {
                    client: &client,
                    scenario,
                    db,
                    snapshot,
                    config,
                };
                judge_one(&ctx, &facts, candidate, a, b, gate).await?
            }
        };
        judged.push(one);
    }
    Ok(Report::new(judged))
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
