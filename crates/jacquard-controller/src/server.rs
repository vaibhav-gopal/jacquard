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
//!
//! Browsers can't be used against it ([`request_refusal`]): every request's
//! `Host` must be a name the controller answers to (an IP, `localhost`, a
//! MagicDNS name, or one configured), which defeats DNS rebinding; a POST
//! must be `application/json`, which a cross-site page can only send after
//! a CORS preflight the controller never answers; and a request a browser
//! marks as cross-site (`Sec-Fetch-Site`, or an `Origin` other than the
//! `Host`) is refused. All are audited.
//!
//! tend: Jacquard / Daemons / Controller / Server

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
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
/// Most event streams open at once (each holds a thread and a connection).
const MAX_STREAMS: usize = 32;
/// Agent commands older than this are never handed out (a controller
/// restart or a lost action can't make a stale restart run days later).
const COMMAND_MAX_AGE: Duration = Duration::from_secs(15 * 60);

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
    /// Host names the controller answers to besides IPs, `localhost`,
    /// single-label (MagicDNS) names and `*.ts.net`: exact names, or
    /// suffixes starting with a dot (e.g. a headscale base domain).
    pub hosts: Vec<String>,
    /// Event streams open now.
    pub streams: Arc<AtomicUsize>,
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
            hosts: Vec::new(),
            streams: Arc::new(AtomicUsize::new(0)),
        }
    }
}

fn header_value<'r>(req: &'r Request, name: &str) -> Option<&'r str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().trim())
}

/// `host[:port]` → `host` (also `[v6]:port`).
fn host_only(h: &str) -> &str {
    if let Some(rest) = h.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    h.rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map_or(h, |(host, _)| host)
}

/// Whether the controller answers to `host` (DNS rebinding: a page on an
/// attacker's name that resolves to the controller sends that name).
pub(crate) fn host_allowed(host: &str, extra: &[String]) -> bool {
    let h = host_only(host).trim_end_matches('.').to_ascii_lowercase();
    !h.is_empty()
        && (h.parse::<std::net::IpAddr>().is_ok()
            || h == "localhost"
            || !h.contains('.')
            || h.ends_with(".ts.net")
            || extra.iter().any(|e| {
                let e = e.to_ascii_lowercase();
                if e.starts_with('.') {
                    h.ends_with(&e)
                } else {
                    h == e
                }
            }))
}

/// Why a request is refused before anything else looks at it, if it is:
/// an unknown `Host`, a POST that isn't JSON, or a browser's cross-site
/// request (see the module docs).
pub(crate) fn request_refusal(
    method: &Method,
    headers: &dyn Fn(&str) -> Option<String>,
    extra_hosts: &[String],
) -> Option<String> {
    let host = headers("Host").unwrap_or_default();
    if !host_allowed(&host, extra_hosts) {
        return Some(format!("unknown Host {host:?}"));
    }
    if *method == Method::Post {
        let ty = headers("Content-Type").unwrap_or_default();
        let media = ty.split(';').next().unwrap_or("").trim();
        if !media.eq_ignore_ascii_case("application/json") {
            return Some(format!("a POST must be application/json, not {ty:?}"));
        }
    }
    if let Some(site) = headers("Sec-Fetch-Site")
        && !matches!(site.as_str(), "same-origin" | "none")
    {
        return Some(format!("cross-site request (Sec-Fetch-Site: {site})"));
    }
    if let Some(origin) = headers("Origin") {
        let origin_host = origin
            .split_once("://")
            .map_or(origin.as_str(), |(_, rest)| rest)
            .trim_end_matches('/');
        if !origin_host.eq_ignore_ascii_case(&host) {
            return Some(format!("cross-site request (Origin {origin})"));
        }
    }
    None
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
    let headers = |name: &str| header_value(&req, name).map(str::to_owned);
    if let Some(why) = request_refusal(req.method(), &headers, &ctx.hosts) {
        if let Ok(store) = Store::open(&ctx.db) {
            let _ = store.event("denied", &peer.to_string(), path, "denied", &why);
        }
        return respond(req, error(403, &why));
    }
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
            Ok(after) => {
                if ctx.streams.fetch_add(1, Ordering::SeqCst) >= MAX_STREAMS {
                    ctx.streams.fetch_sub(1, Ordering::SeqCst);
                    return respond(req, error(503, "too many event streams open"));
                }
                stream_events(ctx, req, after);
                ctx.streams.fetch_sub(1, Ordering::SeqCst);
            }
            Err(reply) => respond(req, reply),
        };
    }
    let reply = route(ctx, &mut req, peer).unwrap_or_else(|e| {
        // The detail goes to the journal, not to whoever asked.
        log(&format!("{} {path}: {e}", req.method()));
        error(500, "internal error (see the controller's log)")
    });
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

/// Most units one report may list, and the longest id or detail kept.
const MAX_REPORT_UNITS: usize = 256;
const MAX_REPORT_FIELD: usize = 4096;

/// What's wrong with a report's size, if anything (each report is kept,
/// and its unit ids reach the audit log).
pub(crate) fn report_problem(r: &Report) -> Option<String> {
    if r.units.len() > MAX_REPORT_UNITS {
        return Some(format!("a report lists at most {MAX_REPORT_UNITS} units"));
    }
    r.units
        .iter()
        .find(|u| u.id.len() > 256 || u.path.len() > 512 || u.detail.len() > MAX_REPORT_FIELD)
        .map(|u| format!("unit {:.64}: id, path or detail too long", u.id))
        .or_else(|| (r.log.len() > 64 * 1024).then(|| "the log excerpt is over 64 KiB".to_owned()))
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
        // Who may read is settled before the body is read.
        let body = if who.can_read() {
            read_body(req)?
        } else {
            String::new()
        };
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
            // Only fleet machines get their body read.
            if let Some(r) = deny(None)? {
                return Ok(r);
            }
            let body = read_body(req)?;
            let report: Report = match serde_json::from_str(&body) {
                Ok(r) => r,
                Err(e) => return Ok(error(400, &format!("bad report: {e}"))),
            };
            if let Some(r) = deny(Some(&report.machine))? {
                return Ok(r);
            }
            if let Some(why) = report_problem(&report) {
                store.event(
                    "report",
                    &report.machine,
                    &report.release.to_string(),
                    "refused",
                    &why,
                )?;
                return Ok(error(400, &why));
            }
            // A report counts only for a release the machine was given:
            // a made-up release number can't start later waves.
            if !store.released_to(&report.machine, report.release)? {
                let why = format!(
                    "release {} was not released to {}",
                    report.release, report.machine
                );
                store.event(
                    "report",
                    &report.machine,
                    &report.release.to_string(),
                    "refused",
                    &why,
                )?;
                return Ok(error(409, &why));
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
            match long_poll(ctx, &query, || {
                store.claim_command(machine, COMMAND_MAX_AGE.max(ctx.action_timeout))
            })? {
                Some(c) => json(&c),
                None => Ok((204, None)),
            }
        }
        (Method::Post, ["commands", id, "result"]) => {
            if let Some(r) = deny(None)? {
                return Ok(r);
            }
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
    fn browsers_cannot_be_used_against_it() {
        let check = |method: Method, hs: &[(&str, &str)]| {
            let hs: Vec<(String, String)> = hs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            let get = move |name: &str| {
                hs.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
            };
            request_refusal(&method, &get, &[".corp.example".to_owned()])
        };
        let json = ("Content-Type", "application/json; charset=utf-8");
        // What the agent, the CLI, curl and the dashboard send.
        for host in [
            "127.0.0.1:7840",
            "[::1]:7840",
            "vgnixmini:7840",
            "vgnixmini.tail1234.ts.net",
            "localhost",
            "ctl.corp.example",
        ] {
            assert_eq!(check(Method::Post, &[("Host", host), json]), None, "{host}");
        }
        assert_eq!(
            check(
                Method::Post,
                &[
                    ("Host", "vgnixmini.tail1234.ts.net"),
                    json,
                    ("Origin", "https://vgnixmini.tail1234.ts.net"),
                    ("Sec-Fetch-Site", "same-origin"),
                ]
            ),
            None
        );
        // DNS rebinding: an attacker's name pointed at the controller.
        assert!(check(Method::Get, &[("Host", "evil.example")]).is_some());
        assert!(check(Method::Get, &[]).is_some());
        // A cross-site form or no-cors fetch can't send JSON without a
        // preflight, and a browser says it's cross-site.
        assert!(
            check(
                Method::Post,
                &[("Host", "vgnixmini"), ("Content-Type", "text/plain")]
            )
            .is_some()
        );
        assert!(check(Method::Post, &[("Host", "vgnixmini")]).is_some());
        assert!(
            check(
                Method::Get,
                &[("Host", "vgnixmini"), ("Sec-Fetch-Site", "cross-site")]
            )
            .is_some()
        );
        assert!(
            check(
                Method::Post,
                &[
                    ("Host", "vgnixmini"),
                    json,
                    ("Origin", "https://evil.example")
                ]
            )
            .is_some()
        );
    }

    #[test]
    fn reports_are_bounded() {
        let unit = |id: &str| jacquard_api::UnitReport {
            id: id.into(),
            path: "/nix/store/x".into(),
            outcome: jacquard_api::UnitOutcome::Activated,
            detail: String::new(),
        };
        let report = |units: Vec<jacquard_api::UnitReport>| Report {
            machine: "box".into(),
            release: 1,
            healthy: true,
            generation: None,
            units,
            log: String::new(),
        };
        assert_eq!(report_problem(&report(vec![unit("system")])), None);
        assert!(report_problem(&report((0..300).map(|_| unit("u")).collect())).is_some());
        assert!(report_problem(&report(vec![unit(&"x".repeat(300))])).is_some());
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
