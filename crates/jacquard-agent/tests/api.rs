//! The agent's client and the dashboard API against a real controller
//! server on loopback.

// Test helpers.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use jacquard_agent::Client;
use jacquard_api::{
    ActionResult, Caller, CommandKind, DesiredUnit, MachineDesired, Report, UnitOutcome, UnitReport,
};
use jacquard_controller::server::{Context, spawn};
use jacquard_controller::{Allowlist, Gate, Store, release};
use jacquard_plan::{Plan, Sources};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("jacquard-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One HTTP/1.1 request; status and body.
fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    login: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let login = login
        .map(|l| format!("Tailscale-User-Login: {l}\r\n"))
        .unwrap_or_default();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{login}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    let body = out
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (code, body)
}

/// A controller whose newest release declares `app:web` on `box`
/// (127.0.0.1); `alice@example.com` is the admin.
fn dashboard_controller(name: &str) -> (SocketAddr, std::path::PathBuf) {
    let db = temp_dir(name).join("controller.db");
    let mut store = Store::open(&db).unwrap();
    let unit = serde_json::from_value(serde_json::json!({
        "id": "app:web", "kind": "app", "runtime": "native",
        "routes": [ { "expose": "tailnet", "service": "svc:web", "target": "127.0.0.1:8080" } ]
    }))
    .unwrap();
    let mut machines = IndexMap::new();
    machines.insert(
        "box".to_owned(),
        MachineDesired {
            policy: Default::default(),
            units: vec![DesiredUnit {
                unit,
                path: "/nix/store/00000000000000000000000000000000-web".into(),
            }],
        },
    );
    store
        .create_release(
            "manual",
            "cli",
            None,
            &Plan::new(Sources::default()),
            &machines,
            Gate::Immediate,
        )
        .unwrap();
    let ctx = Context {
        admins: vec!["alice@example.com".into()],
        action_timeout: Duration::from_secs(10),
        ..Context::new(
            db.clone(),
            Box::new(Allowlist::parse(&["box=127.0.0.1"]).unwrap()),
            Duration::from_secs(2),
        )
    };
    (spawn("127.0.0.1:0", Arc::new(ctx)).unwrap(), db)
}

#[test]
fn dashboard_denies_by_default() {
    let (addr, db) = dashboard_controller("authz");
    // Reads: any identity (here: loopback, the machine `box`).
    let (code, body) = http(addr, "POST", "/api/v1/whoami", Some("bob@example.com"), "");
    assert_eq!(code, 200);
    let me: Caller = serde_json::from_str(&body).unwrap();
    assert_eq!(me.login.as_deref(), Some("bob@example.com"));
    assert!(!me.admin);
    let (code, body) = http(addr, "POST", "/api/v1/fleet", None, "");
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("app:web"), "{body}");
    let (code, body) = http(
        addr,
        "POST",
        "/api/v1/app",
        None,
        r#"{"machine":"box","app":"web"}"#,
    );
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("svc:web"), "{body}");
    assert_eq!(
        http(addr, "POST", "/api/v1/release", None, r#"{"id":"1"}"#).0,
        200
    );
    assert_eq!(
        http(addr, "POST", "/api/v1/release", None, r#"{"id":"9"}"#).0,
        404
    );

    // Actions: an admin login only. A machine, no login, or another login: 403.
    let rollback = r#"{"release":"1"}"#;
    for login in [None, Some("bob@example.com"), Some("")] {
        let (code, body) = http(addr, "POST", "/api/v1/actions/rollback", login, rollback);
        assert_eq!(code, 403, "{login:?}: {body}");
    }
    let (code, body) = http(
        addr,
        "POST",
        "/api/v1/actions/rollback",
        Some("alice@example.com"),
        rollback,
    );
    assert_eq!(code, 200, "{body}");
    let r: ActionResult = serde_json::from_str(&body).unwrap();
    assert_eq!(r.release, Some(2));
    // Nothing pending to approve; no deployments repo to roll an input
    // back in.
    let alice = Some("alice@example.com");
    let (code, body) = http(
        addr,
        "POST",
        "/api/v1/actions/approve",
        alice,
        r#"{"release":"2","machines":[]}"#,
    );
    assert_eq!(code, 400, "{body}");
    let (code, body) = http(
        addr,
        "POST",
        "/api/v1/actions/rollback/input",
        alice,
        r#"{"input":"hello"}"#,
    );
    assert_eq!(code, 400, "{body}");
    // Unknown methods and bad bodies.
    assert_eq!(
        http(
            addr,
            "POST",
            "/api/v1/actions/shell",
            Some("alice@example.com"),
            ""
        )
        .0,
        404
    );
    assert_eq!(
        http(
            addr,
            "POST",
            "/api/v1/actions/rollback",
            Some("alice@example.com"),
            "{"
        )
        .0,
        400
    );

    let events = Store::open(&db).unwrap().status().unwrap().events;
    let denied = events.iter().filter(|e| e.kind == "denied").count();
    assert_eq!(denied, 3);
    assert!(
        events
            .iter()
            .any(|e| e.kind == "action" && e.actor == "alice@example.com" && e.outcome == "ok")
    );
}

#[test]
fn typed_actions_reach_the_agent_and_time_out() {
    let (addr, db) = dashboard_controller("actions");
    let admin = Some("alice@example.com");
    let base = format!("http://{addr}");
    let agent = Client::new(&base, "box");

    // An undeclared unit, or a restart of a non-app: refused up front.
    let (code, _) = http(
        addr,
        "POST",
        "/api/v1/actions/health",
        admin,
        r#"{"machine":"box","unit":"app:nope"}"#,
    );
    assert_eq!(code, 404);

    // A fake agent answers the logs command.
    let answer = std::thread::spawn(move || {
        let cmd = agent
            .next_command(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!((cmd.kind, cmd.lines), (CommandKind::Logs, 20));
        assert_eq!(cmd.unit["id"], "app:web");
        agent
            .command_result(cmd.id, true, "line 1\nline 2")
            .unwrap();
    });
    let (code, body) = http(
        addr,
        "POST",
        "/api/v1/actions/logs",
        admin,
        r#"{"machine":"box","unit":"app:web","lines":20}"#,
    );
    answer.join().unwrap();
    assert_eq!(code, 200, "{body}");
    let r: ActionResult = serde_json::from_str(&body).unwrap();
    assert!(r.ok);
    assert_eq!(r.output, "line 1\nline 2");

    // Nobody answers: the action times out, its command is cancelled and
    // the unit's lock is released.
    let t = Instant::now();
    let restart = r#"{"machine":"box","app":"web","timeout":1}"#;
    let (code, body) = http(addr, "POST", "/api/v1/actions/restart", admin, restart);
    assert_eq!(code, 504, "{body}");
    assert!(t.elapsed() < Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(600));
    let late = Client::new(&base, "box");
    assert!(late.next_command(Duration::from_secs(0)).unwrap().is_none());
    let (code, body) = http(addr, "POST", "/api/v1/actions/restart", admin, restart);
    assert_eq!(code, 504, "the lock was released: {body}");
    // Let the cancelled action wind down and release the unit.
    std::thread::sleep(Duration::from_millis(600));

    // A command can be cancelled while its action waits.
    let waiter = std::thread::spawn(move || {
        http(
            addr,
            "POST",
            "/api/v1/actions/health",
            admin,
            r#"{"machine":"box","unit":"app:web","timeout":20}"#,
        )
    });
    let store = Store::open(&db).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let id = loop {
        let e = store.status().unwrap().events;
        if let Some(e) = e
            .iter()
            .find(|e| e.outcome == "pending" && e.detail.starts_with("health"))
        {
            break e.target.trim_start_matches("command:").to_owned();
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    };
    let (code, _) = http(
        addr,
        "POST",
        "/api/v1/actions/cancel",
        admin,
        &format!(r#"{{"command":"{id}"}}"#),
    );
    assert_eq!(code, 200);
    let (code, body) = waiter.join().unwrap();
    assert_eq!(code, 400, "{body}");
    assert!(body.contains("cancelled"), "{body}");
}

#[test]
fn events_stream_as_sse() {
    let (addr, db) = dashboard_controller("sse");
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET /api/v1/events HTTP/1.1\r\nHost: test\r\n\r\n").unwrap();
    let mut reader = BufReader::new(s);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    // Appended after the stream opened: delivered.
    std::thread::sleep(Duration::from_millis(300));
    Store::open(&db)
        .unwrap()
        .event("report", "box", "1", "failed", "system=failed")
        .unwrap();
    let mut seen = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(data) = line.strip_prefix("data: ") {
            let push: serde_json::Value = serde_json::from_str(data).unwrap();
            assert_eq!(push["event"]["detail"], "system=failed");
            assert!(
                seen.iter().any(|l: &String| l == "event: api.v1.event\n"),
                "{seen:?}"
            );
            break;
        }
        seen.push(line);
    }
}

#[test]
fn long_poll_report_and_identity() {
    let dir = std::env::temp_dir().join(format!("jacquard-api-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("controller.db");
    let mut store = Store::open(&db).unwrap();

    let ctx = Arc::new(Context::new(
        db.clone(),
        Box::new(Allowlist::parse(&["box=127.0.0.1"]).unwrap()),
        Duration::from_secs(5),
    ));
    let addr = spawn("127.0.0.1:0", ctx).unwrap();
    let base = format!("http://{addr}");
    let client = Client::new(&base, "box");

    // Nothing released yet: the long-poll times out empty.
    let t = Instant::now();
    assert!(
        client
            .desired(None, Duration::from_secs(1))
            .unwrap()
            .is_none()
    );
    assert!(t.elapsed() >= Duration::from_millis(900));
    client.ping().unwrap();

    // Two releases while "offline": only the newest is delivered.
    for p in ["/nix/store/aaa-system", "/nix/store/bbb-system"] {
        let entry = ("box".to_owned(), "system".to_owned(), p.to_owned());
        release::manual_release(&mut store, &[entry]).unwrap();
    }
    let d = client
        .desired(None, Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert_eq!(d.release, 2);
    assert_eq!(d.desired.units[0].path, "/nix/store/bbb-system");
    assert!(
        client
            .desired(Some(2), Duration::from_secs(1))
            .unwrap()
            .is_none()
    );

    // A release arriving mid-poll wakes the waiter.
    let waiter = {
        let client = client.clone();
        std::thread::spawn(move || client.desired(Some(2), Duration::from_secs(5)))
    };
    std::thread::sleep(Duration::from_millis(600));
    let entry = release::parse_manual("box=/nix/store/ccc-system").unwrap();
    release::manual_release(&mut store, &[entry]).unwrap();
    let woke = waiter.join().unwrap().unwrap().unwrap();
    assert_eq!(woke.release, 3);

    client
        .report(&Report {
            machine: "box".into(),
            release: 3,
            healthy: true,
            generation: Some("/nix/store/ccc-system".into()),
            units: vec![UnitReport {
                id: "system".into(),
                path: "/nix/store/ccc-system".into(),
                outcome: UnitOutcome::Activated,
                detail: String::new(),
            }],
            log: String::new(),
        })
        .unwrap();
    let latest = client.latest().unwrap().unwrap();
    assert_eq!(latest.release, 3);
    assert_eq!(
        latest.machines["box"].units[0].path,
        "/nix/store/ccc-system"
    );
    let status = store.status().unwrap();
    assert_eq!(status.machines[0].machine, "box");
    assert_eq!(status.machines[0].release, 3);

    // 127.0.0.1 is `box`: it may not speak for another machine.
    let other = Client::new(&base, "other");
    let err = other.desired(None, Duration::from_secs(1)).unwrap_err();
    assert!(err.contains("403"), "{err}");
    let status = store.status().unwrap();
    assert_eq!(status.events[0].kind, "denied");
    assert_eq!(status.events[0].actor, "box");
}
