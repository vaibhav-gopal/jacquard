//! The HTTP API (DESIGN.md §17), on `tiny_http`: one thread per request,
//! each with its own database connection. Routes are listed in
//! `jacquard_api`. Deny by default, and every denial is audited:
//!
//! - agent routes: the caller's identity must be the machine it speaks for;
//! - reads (dashboard queries, status, the event stream): any tailnet
//!   identity, or loopback;
//! - typed actions: a login on the admin list.
//!
//! People are identified by the `Tailscale-User-Login` header that
//! `tailscale serve` adds, trusted only from loopback (where `serve`
//! proxies from), else by `WhoIs` of the peer.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use jacquard_api::weft::{AgentCommandResultRequest, MessageMeta};
use jacquard_api::{Ack, Audit, Caller, PREFIX, Report};
use tiny_http::{Header, Method, Request, Response};

use crate::actions::Actions;
use crate::identity::Identify;
use crate::pipeline::Pipeline;
use crate::store::Store;
use crate::{Error, dashboard, log, web};

/// Largest request body accepted.
const MAX_BODY: u64 = 1 << 20;
/// How often a long-poll re-checks the database (releases may come from
/// another process, `jacquard controller release`).
const POLL_STEP: Duration = Duration::from_millis(500);
/// How often the event stream re-checks the audit log.
const SSE_STEP: Duration = Duration::from_millis(300);
/// Keep-alive comment interval on an idle event stream.
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
/// The header `tailscale serve` sets to the tailnet user's login.
pub const LOGIN_HEADER: &str = "Tailscale-User-Login";
/// The event stream (server-sent `Audit` events).
pub const EVENTS_PATH: &str = "/api/v1/events";

/// Asks the poller to poll now; it answers with the new release, if any.
pub type PollNow = mpsc::Sender<mpsc::Sender<Result<Option<i64>, String>>>;

/// Shared by all request threads.
#[derive(Debug)]
pub struct Context {
    /// The database file.
    pub db: PathBuf,
    /// Who callers are.
    pub identity: Box<dyn Identify>,
    /// Longest long-poll.
    pub max_wait: Duration,
    /// Tailnet logins allowed to run typed actions.
    pub admins: Vec<String>,
    /// Default and longest timeout of a typed action.
    pub action_timeout: Duration,
    /// Locks of running actions.
    pub actions: Arc<Actions>,
    /// The poller, when a source is configured.
    pub poll_now: Option<PollNow>,
    /// The pipeline, for input rollbacks (shared with the poller; one
    /// change at a time).
    pub pipeline: Option<Arc<Mutex<Pipeline>>>,
}

impl Context {
    /// No admins, 60 s actions, no poller or pipeline.
    pub fn new(db: PathBuf, identity: Box<dyn Identify>, max_wait: Duration) -> Self {
        Self {
            db,
            identity,
            max_wait,
            admins: Vec::new(),
            action_timeout: Duration::from_secs(60),
            actions: Actions::new(),
            poll_now: None,
            pipeline: None,
        }
    }
}

/// Who is calling.
#[derive(Debug, Clone)]
pub(crate) struct Who {
    pub(crate) peer: SocketAddr,
    /// The fleet machine at the peer address.
    pub(crate) machine: Result<Option<String>, String>,
    /// The tailnet login.
    pub(crate) login: Option<String>,
}

impl Who {
    pub(crate) fn admin(&self, admins: &[String]) -> bool {
        self.login.as_ref().is_some_and(|l| admins.contains(l))
    }

    pub(crate) fn can_read(&self) -> bool {
        self.login.is_some() || matches!(self.machine, Ok(Some(_))) || self.peer.ip().is_loopback()
    }

    pub(crate) fn name(&self) -> String {
        match (&self.login, &self.machine) {
            (Some(l), _) => l.clone(),
            (None, Ok(Some(m))) => m.clone(),
            (None, Ok(None)) => format!("unknown peer {}", self.peer),
            (None, Err(e)) => format!("identity lookup for {} failed: {e}", self.peer),
        }
    }
}

fn who(ctx: &Context, req: &Request, peer: SocketAddr) -> Who {
    let header = req
        .headers()
        .iter()
        .find(|h| h.field.equiv(LOGIN_HEADER))
        .map(|h| h.value.as_str().trim().to_owned())
        .filter(|l| !l.is_empty());
    let login = if peer.ip().is_loopback() {
        header
    } else {
        ctx.identity.user(peer).ok().flatten()
    };
    Who {
        peer,
        machine: ctx.identity.machine(peer),
        login,
    }
}

/// A response: status and JSON body (none for 204).
pub(crate) type Reply = (u16, Option<String>);

pub(crate) fn json<T: serde::Serialize>(v: &T) -> Result<Reply, Error> {
    Ok((200, Some(serde_json::to_string(v)?)))
}

pub(crate) fn error(code: u16, msg: &str) -> Reply {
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

fn header(name: &str, value: &str) -> Option<Header> {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).ok()
}

fn handle(ctx: &Context, mut req: Request) {
    let Some(peer) = req.remote_addr().copied() else {
        return respond(req, error(400, "no peer address"));
    };
    let url = req.url().to_owned();
    let (path, query) = split_url(&url);
    if *req.method() == Method::Get && !path.starts_with(PREFIX) {
        let resp = match web::asset(path) {
            Some((body, ty)) => {
                let resp = Response::from_data(body);
                match header("Content-Type", ty) {
                    Some(h) => resp.with_header(h),
                    None => resp,
                }
            }
            None => Response::from_data(&b"not found"[..]).with_status_code(404),
        };
        let _ = req.respond(resp);
        return;
    }
    if *req.method() == Method::Get && path == EVENTS_PATH {
        let w = who(ctx, &req, peer);
        let after = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Last-Event-ID"))
            .and_then(|h| h.value.as_str().parse().ok())
            .or_else(|| param(&query, "after").and_then(|s| s.parse().ok()));
        return match open_stream(ctx, &w, after) {
            Ok(after) => stream_events(ctx, req, after),
            Err(reply) => respond(req, reply),
        };
    }
    let reply = route(ctx, &mut req, peer).unwrap_or_else(|e| error(500, &e.to_string()));
    respond(req, reply);
}

fn respond(req: Request, (code, body): Reply) {
    let resp = Response::from_string(body.unwrap_or_default()).with_status_code(code);
    let resp = match header("Content-Type", "application/json") {
        Some(h) => resp.with_header(h),
        None => resp,
    };
    let _ = req.respond(resp);
}

/// Authorize a stream; it starts after `after` (default: now).
fn open_stream(ctx: &Context, w: &Who, after: Option<i64>) -> Result<i64, Reply> {
    let fail = |e: Error| error(500, &e.to_string());
    let store = Store::open(&ctx.db).map_err(fail)?;
    if !w.can_read() {
        store
            .event(
                "denied",
                &w.name(),
                EVENTS_PATH,
                "denied",
                "no tailnet identity",
            )
            .map_err(fail)?;
        return Err(error(
            403,
            &format!("{} may not call {EVENTS_PATH}", w.name()),
        ));
    }
    match after {
        Some(a) => Ok(a),
        None => store.last_event_id().map_err(fail),
    }
}

/// Server-sent events: every audit event after `after`, as
/// `event: api.v1.event` with an `Audit` payload, until the client goes.
/// Written to the raw connection so each event is flushed at once.
fn stream_events(ctx: &Context, req: Request, mut after: i64) {
    let mut w = req.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if w.write_all(head.as_bytes())
        .and_then(|()| w.flush())
        .is_err()
    {
        return;
    }
    let Ok(store) = Store::open(&ctx.db) else {
        return;
    };
    let mut quiet = Instant::now();
    loop {
        let events = store.events_after(after, 100).unwrap_or_default();
        let mut out = String::new();
        for event in events {
            after = event.id;
            let push = Audit { event }.into_push();
            out.push_str(&format!(
                "id: {after}\nevent: {}\ndata: {}\n\n",
                push.msg_type, push.payload
            ));
        }
        if out.is_empty() && quiet.elapsed() >= SSE_KEEPALIVE {
            out.push_str(": keep-alive\n\n");
        }
        if !out.is_empty() {
            if w.write_all(out.as_bytes())
                .and_then(|()| w.flush())
                .is_err()
            {
                return;
            }
            quiet = Instant::now();
        }
        thread::sleep(SSE_STEP);
    }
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

/// Long-poll `f` until it yields or `wait` (capped at `max_wait`) passes.
fn long_poll<T>(
    ctx: &Context,
    query: &[(&str, &str)],
    mut f: impl FnMut() -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    let wait = param(query, "wait")
        .and_then(|s| s.parse().ok())
        .map_or(ctx.max_wait, Duration::from_secs)
        .min(ctx.max_wait);
    let deadline = Instant::now() + wait;
    loop {
        if let Some(v) = f()? {
            return Ok(Some(v));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(POLL_STEP);
    }
}

fn read_body(req: &mut Request) -> Result<String, Error> {
    let mut body = String::new();
    req.as_reader().take(MAX_BODY).read_to_string(&mut body)?;
    Ok(body)
}

fn route(ctx: &Context, req: &mut Request, peer: SocketAddr) -> Result<Reply, Error> {
    let url = req.url().to_owned();
    let (path, query) = split_url(&url);
    let Some(rest) = path.strip_prefix(PREFIX) else {
        return Ok(error(404, "not found"));
    };
    let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    let who = who(ctx, req, peer);
    let identity = &who.machine;

    // The dashboard: `POST /<message path>` per method.
    let message = path.trim_start_matches('/').replace('/', ".");
    if *req.method() == Method::Post
        && MessageMeta::lookup(&message).is_some_and(|m| m.category == "dashboard")
    {
        let body = read_body(req)?;
        return dashboard::handle(ctx, &who, &message, &body);
    }

    let store = Store::open(&ctx.db)?;
    // An agent route: the caller must be `machine`.
    let deny = |want: Option<&str>| -> Result<Option<Reply>, Error> {
        let name = match identity {
            Ok(Some(m)) if want.is_none_or(|w| w == m) => return Ok(None),
            _ => who.name(),
        };
        store.event("denied", &name, path, "denied", want.unwrap_or(""))?;
        Ok(Some(error(403, &format!("{name} may not call {path}"))))
    };

    match (req.method(), segments.as_slice()) {
        (Method::Get, ["status"]) => {
            if !who.can_read() {
                if let Some(r) = deny(None)? {
                    return Ok(r);
                }
            }
            json(&store.status()?)
        }
        (Method::Get, ["latest"]) => {
            if !who.can_read() {
                if let Some(r) = deny(None)? {
                    return Ok(r);
                }
            }
            match store.latest_desired()? {
                Some(l) => json(&l),
                None => Ok((204, None)),
            }
        }
        (Method::Get, ["ping"]) => match deny(None)? {
            Some(r) => Ok(r),
            None => json(&Caller {
                login: who.login.clone(),
                machine: identity.clone().ok().flatten(),
                admin: who.admin(&ctx.admins),
            }),
        },
        (Method::Get, ["desired", machine]) => {
            if let Some(r) = deny(Some(machine))? {
                return Ok(r);
            }
            let since = param(&query, "since").and_then(|s| s.parse().ok());
            match long_poll(ctx, &query, || store.desired(machine, since))? {
                Some(d) => json(&d),
                None => Ok((204, None)),
            }
        }
        (Method::Post, ["report"]) => {
            let body = read_body(req)?;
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
            json(&Ack { ok: true })
        }
        (Method::Get, ["commands", machine]) => {
            if let Some(r) = deny(Some(machine))? {
                return Ok(r);
            }
            match long_poll(ctx, &query, || store.claim_command(machine))? {
                Some(c) => json(&c),
                None => Ok((204, None)),
            }
        }
        (Method::Post, ["commands", id, "result"]) => {
            let body = read_body(req)?;
            let result: AgentCommandResultRequest = match serde_json::from_str(&body) {
                Ok(r) => r,
                Err(e) => return Ok(error(400, &format!("bad result: {e}"))),
            };
            let machine = match (identity, id.parse::<i64>()) {
                (Ok(Some(m)), Ok(id)) if id == result.id => m.clone(),
                _ => return Ok(deny(Some(""))?.unwrap_or_else(|| error(403, "denied"))),
            };
            if store.finish_command(result.id, &machine, result.ok, &result.output)? {
                json(&Ack { ok: true })
            } else {
                Ok(error(
                    409,
                    &format!("command {id} is not running for {machine}"),
                ))
            }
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

    #[test]
    fn deny_by_default() {
        let admins = ["alice@example.com".to_owned()];
        let who = |peer: &str, machine: Option<&str>, login: Option<&str>| Who {
            peer: peer.parse().unwrap(),
            machine: Ok(machine.map(str::to_owned)),
            login: login.map(str::to_owned),
        };
        // A tailnet peer that is neither a fleet machine nor a person.
        let stranger = who("100.64.0.9:1234", None, None);
        assert!(!stranger.can_read());
        assert!(!stranger.admin(&admins));
        assert_eq!(stranger.name(), "unknown peer 100.64.0.9:1234");
        let failed = Who {
            machine: Err("tailscaled down".into()),
            ..stranger.clone()
        };
        assert!(!failed.can_read());
        // Machines and people read; only admins act.
        assert!(who("100.64.0.2:1", Some("box"), None).can_read());
        assert!(!who("100.64.0.2:1", Some("box"), None).admin(&admins));
        let bob = who("100.64.0.3:1", None, Some("bob@example.com"));
        assert!(bob.can_read() && !bob.admin(&admins));
        assert!(who("100.64.0.4:1", None, Some("alice@example.com")).admin(&admins));
        // Loopback (the controller host, `tailscale serve`) reads.
        assert!(who("127.0.0.1:1", None, None).can_read());
        assert!(!who("127.0.0.1:1", None, None).admin(&admins));
    }
}
