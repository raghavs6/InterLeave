//! Record mode's HTTP proxy: the front half of `interleave record` (D-078 to D-080).
//!
//! ```text
//! driver ──HTTP──> serve_http ──(1 at a time)──> app ──SQL──> SQL proxy
//!                    │ sets `current` = request id ───────────> tags each statement
//!                    └ rewrites scenario.yaml after each answer
//! ```
//!
//! Each request is handled in five parts:
//! 1. Read the whole request body, up to `max_body` bytes. Too big: 413.
//! 2. Wait for the turn. Only one request is at the app at a time (D-080).
//! 3. Give it the next id and set `current` to it (D-076).
//! 4. Forward the request to the app and read its whole answer. App down: 502.
//!    Set `current` back to 0. If the app answered, add the request to the
//!    scenario and rewrite the file (D-095).
//! 5. Give back the turn, then send the answer to the driver.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderName};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::scenario::{self, Scenario};
use crate::trace::CurrentRequest;

/// The client that talks to the app. It keeps connections to the app open
/// between requests (keep-alive).
type AppClient = Client<HttpConnector, Full<Bytes>>;

/// Settings for the HTTP half (from `interleave record`'s flags).
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// The app's HTTP address.
    pub app: SocketAddr,
    /// Largest request body, in bytes (D-079).
    pub max_body: usize,
    /// Where `scenario.yaml` goes. Replaced at start, rewritten after each request.
    pub scenario: PathBuf,
}

/// What `serve_http` reports when it stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    /// Requests written to the scenario.
    pub requests: usize,
    /// True if any of them has an `Authorization` or `Cookie` header (D-092).
    pub has_login_headers: bool,
}

/// What the turn guards: the only state that changes per request.
struct Recording {
    next_id: u64,
    scenario: Scenario,
}

/// What every request handler shares.
struct Shared {
    config: HttpConfig,
    client: AppClient,
    current: CurrentRequest,
    /// The "one at a time" turn. A request holds the lock while it is at the
    /// app (D-080). tokio's Mutex, because the lock is held across `.await`.
    /// It also guards the recording, so ids and file writes stay in order.
    turn: Mutex<Recording>,
}

/// Sets `current` to a request id, and back to 0 when dropped. Dropping
/// happens on every path, also when the driver hangs up and the task is
/// cancelled, so a stale id never tags later SQL.
struct Serving<'a>(&'a CurrentRequest);

impl<'a> Serving<'a> {
    fn start(current: &'a CurrentRequest, id: u64) -> Self {
        current.store(id, Ordering::SeqCst);
        Serving(current)
    }
}

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

/// Accept driver connections on `listener` and forward each request to the app,
/// one request at a time, setting `current` while each one is at the app.
/// Writes an empty scenario first, so a bad path fails at start. Runs until
/// `shutdown` finishes, then closes every open connection, like `serve` does
/// for SQL (D-060).
pub async fn serve_http(
    listener: TcpListener,
    config: HttpConfig,
    current: CurrentRequest,
    shutdown: impl Future<Output = ()>,
) -> io::Result<Recorded> {
    let empty = Scenario::new(config.app.to_string());
    empty.save(&config.scenario).await?;
    eprintln!(
        "interleave: HTTP listening on {}, app {}, scenario {}",
        listener.local_addr()?,
        config.app,
        config.scenario.display()
    );
    let shared = Arc::new(Shared {
        config,
        client: Client::builder(TokioExecutor::new()).build_http(),
        current,
        turn: Mutex::new(Recording {
            next_id: 1,
            scenario: empty,
        }),
    });
    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("interleave: HTTP accept failed: {e}");
                    continue;
                }
            },
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        // Small requests and answers: do not wait to fill a packet (D-024).
        if let Err(e) = stream.set_nodelay(true) {
            eprintln!("interleave: HTTP conn from {peer}: {e}");
        }
        let shared = Arc::clone(&shared);
        tasks.spawn(async move {
            // One driver connection can carry many requests (keep-alive);
            // hyper calls `handle` once for each.
            let service = service_fn(move |request| handle(Arc::clone(&shared), request));
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                eprintln!("interleave: HTTP conn from {peer}: {e}");
            }
        });
    }
    drop(listener);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    // Every task has ended, so nothing holds the turn now.
    let recording = shared.turn.lock().await;
    let requests = &recording.scenario.requests;
    Ok(Recorded {
        requests: requests.len(),
        has_login_headers: requests.iter().any(|r| {
            r.headers
                .iter()
                .any(|(name, _)| name == "authorization" || name == "cookie")
        }),
    })
}

/// Handle one request. It never fails: every problem becomes an HTTP error
/// answer (413, 400 or 502), so hyper keeps the connection in a known state.
async fn handle(
    shared: Arc<Shared>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (mut parts, body) = request.into_parts();

    // 1. Read the whole body, but never more than `max_body` bytes (D-079).
    let body = match Limited::new(body, shared.config.max_body).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            let text = format!(
                "interleave: request body is over {} bytes\n",
                shared.config.max_body
            );
            return Ok(plain(StatusCode::PAYLOAD_TOO_LARGE, text));
        }
        Err(e) => {
            return Ok(plain(
                StatusCode::BAD_REQUEST,
                format!("interleave: could not read the request body: {e}\n"),
            ));
        }
    };

    // The client needs a full address. Keep the path and query as sent.
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    parts.uri = match Uri::try_from(format!("http://{}{path}", shared.config.app)) {
        Ok(uri) => uri,
        Err(e) => return Ok(plain(StatusCode::BAD_REQUEST, format!("interleave: {e}\n"))),
    };
    remove_hop_by_hop(&mut parts.headers);
    // The body is now one piece of known size, so the old length or chunked
    // framing no longer applies. hyper writes a new Content-Length.
    parts.headers.remove(header::CONTENT_LENGTH);
    // What goes in the scenario: the request as the app gets it.
    let mut entry = scenario::Request {
        id: 0,
        method: parts.method.to_string(),
        path,
        headers: parts
            .headers
            .iter()
            .map(|(name, value)| {
                let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
                (name.as_str().to_owned(), value)
            })
            .collect(),
        body: String::new(),
        body_hex: false,
        status: 0,
        pair_with: None,
    };
    entry.set_body(&body);
    let request = Request::from_parts(parts, Full::new(body));

    // 2. Wait for the turn. The guard gives it back when it is dropped, also
    // if this task is cancelled (the driver hung up), so the turn is never lost.
    let mut turn = shared.turn.lock().await;

    // 3. Name the request. Its SQL is tagged with this id from now on.
    entry.id = turn.next_id;
    turn.next_id += 1;
    let serving = Serving::start(&shared.current, entry.id);

    // 4. Forward and read the whole answer, so all the app's work for this
    // request is done before the next request goes in.
    let answer = match shared.client.request(request).await {
        Ok(response) => {
            let (mut parts, body) = response.into_parts();
            match body.collect().await {
                Ok(collected) => {
                    entry.status = parts.status.as_u16();
                    turn.scenario.requests.push(entry);
                    // A failed write must not fail the request: the app has
                    // already done its work. Say so, and try again next time.
                    let path = &shared.config.scenario;
                    if let Err(e) = turn.scenario.save(path).await {
                        eprintln!("interleave: could not write {}: {e}", path.display());
                    }
                    remove_hop_by_hop(&mut parts.headers);
                    parts.headers.remove(header::CONTENT_LENGTH);
                    Response::from_parts(parts, Full::new(collected.to_bytes()))
                }
                Err(e) => plain(
                    StatusCode::BAD_GATEWAY,
                    format!("interleave: the app's answer broke off: {e}\n"),
                ),
            }
        }
        Err(e) => plain(
            StatusCode::BAD_GATEWAY,
            format!(
                "interleave: could not reach the app at {}: {e}\n",
                shared.config.app
            ),
        ),
    };

    // 5. Clear `current`, then give back the turn, in that order: the other way
    // round, the next request could set its id and this guard would wipe it.
    // (On cancellation, locals drop in reverse order of creation: also
    // `serving` first.) Then the answer goes to the driver.
    drop(serving);
    drop(turn);
    Ok(answer)
}

/// Headers that describe one connection, not the request, so a proxy must not
/// pass them on (RFC 9110, section 7.6.1). Also any header that `Connection` names.
fn remove_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::try_from(name.trim()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
}

/// A short plain-text answer made by the proxy itself.
fn plain(status: StatusCode, text: String) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(text)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_by_hop_headers_are_removed_and_others_kept() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, "keep-alive, x-private".parse().unwrap());
        headers.insert("keep-alive", "timeout=5".parse().unwrap());
        headers.insert("x-private", "only for this hop".parse().unwrap());
        headers.insert(header::TRANSFER_ENCODING, "chunked".parse().unwrap());
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer t".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        remove_hop_by_hop(&mut headers);
        let mut left: Vec<&str> = headers.keys().map(|k| k.as_str()).collect();
        left.sort_unstable();
        assert_eq!(left, ["authorization", "content-type"]);
    }
}
