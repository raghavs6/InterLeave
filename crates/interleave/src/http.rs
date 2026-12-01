//! Record mode's HTTP proxy: the front half of `interleave record` (D-078, D-079).
//!
//! ```text
//! driver ──HTTP──> serve_http ──(1 at a time)──> app
//!                    │ read whole body (limit), then wait for the turn,
//!                    │ forward, read whole answer, give back the turn
//! ```
//!
//! Each request is handled in four parts:
//! 1. Read the whole request body, up to `max_body` bytes. Too big: 413.
//! 2. Wait for the turn. Only one request is at the app at a time (D-080).
//! 3. Forward the request to the app and read its whole answer. App down: 502.
//! 4. Give back the turn, then send the answer to the driver.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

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

/// The client that talks to the app. It keeps connections to the app open
/// between requests (keep-alive).
type AppClient = Client<HttpConnector, Full<Bytes>>;

/// What every request handler shares.
struct Shared {
    app: SocketAddr,
    max_body: usize,
    client: AppClient,
    /// The "one at a time" turn. A request holds the lock while it is at the
    /// app (D-080). tokio's Mutex, because the lock is held across `.await`.
    turn: Mutex<()>,
}

/// Accept driver connections on `listener` and forward each request to the app
/// at `app`, one request at a time. Runs until `shutdown` finishes, then closes
/// every open connection, like `serve` does for SQL (D-060).
pub async fn serve_http(
    listener: TcpListener,
    app: SocketAddr,
    max_body: usize,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    eprintln!(
        "interleave: HTTP listening on {}, app {app}",
        listener.local_addr()?
    );
    let shared = Arc::new(Shared {
        app,
        max_body,
        client: Client::builder(TokioExecutor::new()).build_http(),
        turn: Mutex::new(()),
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
    Ok(())
}

/// Handle one request. It never fails: every problem becomes an HTTP error
/// answer (413, 400 or 502), so hyper keeps the connection in a known state.
async fn handle(
    shared: Arc<Shared>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (mut parts, body) = request.into_parts();

    // 1. Read the whole body, but never more than `max_body` bytes (D-079).
    let body = match Limited::new(body, shared.max_body).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            let text = format!(
                "interleave: request body is over {} bytes\n",
                shared.max_body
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
    parts.uri = match Uri::try_from(format!("http://{}{path}", shared.app)) {
        Ok(uri) => uri,
        Err(e) => return Ok(plain(StatusCode::BAD_REQUEST, format!("interleave: {e}\n"))),
    };
    remove_hop_by_hop(&mut parts.headers);
    // The body is now one piece of known size, so the old length or chunked
    // framing no longer applies. hyper writes a new Content-Length.
    parts.headers.remove(header::CONTENT_LENGTH);
    let request = Request::from_parts(parts, Full::new(body));

    // 2. Wait for the turn. The guard gives it back when it is dropped, also
    // if this task is cancelled (the driver hung up), so the turn is never lost.
    let turn = shared.turn.lock().await;

    // 3. Forward and read the whole answer, so all the app's work for this
    // request is done before the next request goes in.
    let answer = match shared.client.request(request).await {
        Ok(response) => {
            let (mut parts, body) = response.into_parts();
            match body.collect().await {
                Ok(collected) => {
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
                shared.app
            ),
        ),
    };

    // 4. Give back the turn before the answer goes to the driver.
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
