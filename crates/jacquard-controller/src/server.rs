//! The HTTP API (DESIGN.md §17), on `tiny_http`: one thread per request,
//! each with its own database connection. Routes are listed in
//! `jacquard_api`. Agent routes require the caller's identity to be the
//! machine it speaks for; every denial is audited.

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use jacquard_api::{PREFIX, Report};
use tiny_http::{Header, Method, Request, Response};

use crate::identity::Identify;
use crate::store::Store;
use crate::{Error, log};

/// Largest report body accepted.
const MAX_BODY: u64 = 1 << 20;
/// How often a long-poll re-checks the database (releases may come from
/// another process, `jacquard controller release`).
const POLL_STEP: Duration = Duration::from_millis(500);

/// Shared by all request threads.
#[derive(Debug)]
pub struct Context {
    /// The database file.
    pub db: PathBuf,
    /// Who callers are.
    pub identity: Box<dyn Identify>,
    /// Longest long-poll.
    pub max_wait: Duration,
}

/// A response: status and JSON body (none for 204).
type Reply = (u16, Option<String>);

fn json<T: serde::Serialize>(v: &T) -> Result<Reply, Error> {
    Ok((200, Some(serde_json::to_string(v)?)))
}

fn error(code: u16, msg: &str) -> Reply {
    (code, Some(serde_json::json!({ "error": msg }).to_string()))
}

/// Serve on `listen` until the listener fails.
pub fn serve(listen: &str, ctx: Arc<Context>) -> Result<(), Error> {
    let server =
        tiny_http::Server::http(listen).map_err(|e| format!("listening on {listen}: {e}"))?;
    log(&format!("controller listening on {listen}"));
    for req in server.incoming_requests() {
        let ctx = Arc::clone(&ctx);
        thread::spawn(move || handle(&ctx, req));
    }
    Ok(())
}

/// Bind `listen` and serve in a background thread; returns the bound
/// address (for tests: `127.0.0.1:0`).
pub fn spawn(listen: &str, ctx: Arc<Context>) -> Result<SocketAddr, Error> {
    let server =
        tiny_http::Server::http(listen).map_err(|e| format!("listening on {listen}: {e}"))?;
    let addr = server.server_addr().to_ip().ok_or("not an IP listener")?;
    thread::spawn(move || {
        for req in server.incoming_requests() {
            let ctx = Arc::clone(&ctx);
            thread::spawn(move || handle(&ctx, req));
        }
    });
    Ok(addr)
}

fn handle(ctx: &Context, mut req: Request) {
    let (code, body) = match req.remote_addr().copied() {
        Some(peer) => route(ctx, &mut req, peer).unwrap_or_else(|e| error(500, &e.to_string())),
        None => error(400, "no peer address"),
    };
    let resp = Response::from_string(body.unwrap_or_default()).with_status_code(code);
    let resp = match Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
        Ok(h) => resp.with_header(h),
        Err(()) => resp,
    };
    let _ = req.respond(resp);
}

/// `path?a=1&b=2` → path and query pairs.
fn split_url(url: &str) -> (&str, Vec<(&str, &str)>) {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let pairs = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect();
    (path, pairs)
}

fn param<'a>(q: &[(&str, &'a str)], name: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn route(ctx: &Context, req: &mut Request, peer: SocketAddr) -> Result<Reply, Error> {
    let url = req.url().to_owned();
    let (path, query) = split_url(&url);
    let Some(rest) = path.strip_prefix(PREFIX) else {
        return Ok(error(404, "not found"));
    };
    let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    let identity = ctx.identity.machine(peer);
    let store = Store::open(&ctx.db)?;

    // An agent route: the caller must be `machine`.
    let deny = |want: Option<&str>| -> Result<Option<Reply>, Error> {
        let who = match &identity {
            Ok(Some(m)) if want.is_none_or(|w| w == m) => return Ok(None),
            Ok(Some(m)) => m.clone(),
            Ok(None) => format!("unknown peer {peer}"),
            Err(e) => format!("identity lookup for {peer} failed: {e}"),
        };
        store.event("denied", &who, path, "denied", want.unwrap_or(""))?;
        Ok(Some(error(403, &format!("{who} may not call {path}"))))
    };

    match (req.method(), segments.as_slice()) {
        (Method::Get, ["status"]) => {
            // Read-only: loopback, or any fleet machine.
            if !peer.ip().is_loopback() {
                if let Some(r) = deny(None)? {
                    return Ok(r);
                }
            }
            json(&store.status()?)
        }
        (Method::Get, ["ping"]) => match deny(None)? {
            Some(r) => Ok(r),
            None => json(&serde_json::json!({ "machine": identity.ok().flatten() })),
        },
        (Method::Get, ["desired", machine]) => {
            if let Some(r) = deny(Some(machine))? {
                return Ok(r);
            }
            let since = param(&query, "since").and_then(|s| s.parse().ok());
            let wait = param(&query, "wait")
                .and_then(|s| s.parse().ok())
                .map_or(ctx.max_wait, Duration::from_secs)
                .min(ctx.max_wait);
            let deadline = Instant::now() + wait;
            loop {
                if let Some(d) = store.desired(machine, since)? {
                    return json(&d);
                }
                if Instant::now() >= deadline {
                    return Ok((204, None));
                }
                thread::sleep(POLL_STEP);
            }
        }
        (Method::Post, ["report"]) => {
            let mut body = String::new();
            req.as_reader().take(MAX_BODY).read_to_string(&mut body)?;
            let report: Report = match serde_json::from_str(&body) {
                Ok(r) => r,
                Err(e) => return Ok(error(400, &format!("bad report: {e}"))),
            };
            if let Some(r) = deny(Some(&report.machine))? {
                return Ok(r);
            }
            store.record_report(&report)?;
            log(&format!(
                "report from {}: release {} {}",
                report.machine,
                report.release,
                if report.healthy { "healthy" } else { "FAILED" }
            ));
            json(&serde_json::json!({ "ok": true }))
        }
        _ => Ok(error(404, "not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_urls() {
        let (p, q) = split_url("/api/v1/desired/box?since=3&wait=10&x");
        assert_eq!(p, "/api/v1/desired/box");
        assert_eq!(param(&q, "since"), Some("3"));
        assert_eq!(param(&q, "wait"), Some("10"));
        assert_eq!(param(&q, "x"), Some(""));
        assert_eq!(param(&q, "y"), None);
        assert_eq!(split_url("/a").1.len(), 0);
    }
}
