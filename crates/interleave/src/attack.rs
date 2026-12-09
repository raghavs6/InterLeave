//! `interleave attack`'s driver (phase 5): for each candidate, send two copies
//! of its recorded request at once while the gate holds the first copy before
//! its write (D-111, D-117).
//!
//! Phase 5 only runs the pair and reports how the hold ended. Resetting the
//! data, the serial runs and the verdict are phase 6.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

use crate::analyze::{Candidate, Candidates};
use crate::gate::{Gate, HoldPoint, Outcome, Release};
use crate::scenario::{self, Scenario};

type AppClient = Client<HttpConnector, Full<Bytes>>;

/// Settings from `interleave attack`'s flags.
#[derive(Debug, Clone)]
pub struct AttackConfig {
    /// The app's HTTP address.
    pub app: SocketAddr,
    /// Run only this candidate (1-based, as `interleave analyze` numbers them).
    pub only: Option<usize>,
    /// Copy B starts this long after copy A (D-073's start spread).
    pub spread: Duration,
    /// Longest wait for one answer.
    pub answer_timeout: Duration,
}

/// What happened to one candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairResult {
    /// 1-based, as `interleave analyze` numbers them.
    pub number: usize,
    pub method: String,
    pub path: String,
    pub table: String,
    /// Why the pair was not sent, if it was not.
    pub skipped: Option<String>,
    /// The status codes of copy A and copy B, or what went wrong.
    pub answers: [Result<u16, String>; 2],
    pub outcome: Outcome,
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

/// Send each candidate's pair, one candidate after another.
pub async fn run(
    candidates: &Candidates,
    scenario: &Scenario,
    gate: &Gate,
    config: &AttackConfig,
) -> Vec<PairResult> {
    let client: AppClient = Client::builder(TokioExecutor::new()).build_http();
    let mut results = Vec::new();
    for (i, candidate) in candidates.candidates.iter().enumerate() {
        let number = i + 1;
        if config.only.is_some_and(|only| only != number) {
            continue;
        }
        let request = scenario.requests.iter().find(|r| r.id == candidate.request);
        let skipped = match request {
            None => Some(format!(
                "request {} is not in the scenario",
                candidate.request
            )),
            Some(_) if !candidate.gateable => {
                Some("read and write are in one message; the gate cannot hold between them".into())
            }
            Some(_) => None,
        };
        let mut result = PairResult {
            number,
            method: candidate.method.clone(),
            path: candidate.path.clone(),
            table: candidate.table.clone(),
            skipped,
            answers: [Err("not sent".into()), Err("not sent".into())],
            outcome: Outcome::default(),
        };
        if let (None, Some(request)) = (&result.skipped, request) {
            let (answers, outcome) = pair(&client, candidate, request, gate, config).await;
            result.answers = answers;
            result.outcome = outcome;
        }
        results.push(result);
    }
    results
}

/// Arm the gate, send copy A and copy B, wait for both answers, disarm.
async fn pair(
    client: &AppClient,
    candidate: &Candidate,
    request: &scenario::Request,
    gate: &Gate,
    config: &AttackConfig,
) -> ([Result<u16, String>; 2], Outcome) {
    gate.arm(HoldPoint {
        sql: candidate.write.sql.clone(),
        occurrence: candidate.write.occurrence,
    });
    let a = send(client, request, config, Duration::ZERO);
    let b = send(client, request, config, config.spread);
    let (a, b) = tokio::join!(a, b);
    // Disarm also lets go of a copy that is still held (its answer timed out).
    (([a, b]), gate.disarm())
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

/// The summary `interleave attack` prints: one block per candidate.
pub fn summary(results: &[PairResult], hold_timeout: Duration) -> String {
    let mut out = String::new();
    for r in results {
        out += &format!("{}. {} {}  table {}\n", r.number, r.method, r.path, r.table);
        if let Some(why) = &r.skipped {
            out += &format!("   skipped: {why}\n");
            continue;
        }
        let answer = |a: &Result<u16, String>| match a {
            Ok(status) => status.to_string(),
            Err(e) => format!("error ({e})"),
        };
        out += &format!(
            "   answers: {}, {}\n   gate: {}\n",
            answer(&r.answers[0]),
            answer(&r.answers[1]),
            gate_line(&r.outcome, hold_timeout)
        );
    }
    out
}

fn gate_line(outcome: &Outcome, hold_timeout: Duration) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_says_how_each_hold_ended() {
        let base = PairResult {
            number: 1,
            method: "POST".into(),
            path: "/redeem".into(),
            table: "coupons".into(),
            skipped: None,
            answers: [Ok(200), Ok(200)],
            outcome: Outcome {
                held: true,
                release: Some(Release::SecondCopy),
                held_for: Duration::from_millis(12),
                pipelined: false,
            },
        };
        let lock = PairResult {
            number: 2,
            path: "/buy_safe".into(),
            answers: [Ok(200), Err("no answer within 30s".into())],
            outcome: Outcome {
                release: Some(Release::LockWait),
                ..base.outcome
            },
            ..base.clone()
        };
        let skipped = PairResult {
            number: 3,
            skipped: Some("why".into()),
            ..base.clone()
        };
        let text = summary(&[base, lock, skipped], Duration::from_secs(3));
        assert_eq!(
            text,
            "1. POST /redeem  table coupons\n\
             \x20  answers: 200, 200\n\
             \x20  gate: held the first copy 12 ms; released when the second reached the write\n\
             2. POST /buy_safe  table coupons\n\
             \x20  answers: 200, error (no answer within 30s)\n\
             \x20  gate: held the first copy 12 ms; released because the second waited on its lock\n\
             3. POST /redeem  table coupons\n\
             \x20  skipped: why\n"
        );
    }
}
