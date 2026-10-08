//! The agent's client against a real controller server on loopback.

use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use jacquard_agent::Client;
use jacquard_api::{Report, UnitOutcome, UnitReport};
use jacquard_controller::server::{Context, spawn};
use jacquard_controller::{Allowlist, Store, release};

#[test]
fn long_poll_report_and_identity() {
    let dir = std::env::temp_dir().join(format!("jacquard-api-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("controller.db");
    let mut store = Store::open(&db).unwrap();

    let ctx = Arc::new(Context {
        db: db.clone(),
        identity: Box::new(Allowlist::parse(&["box=127.0.0.1"]).unwrap()),
        max_wait: Duration::from_secs(5),
        pipeline: None,
    });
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
        let mut paths = IndexMap::new();
        paths.insert("box".to_owned(), p.to_owned());
        release::manual_release(&mut store, &paths).unwrap();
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
    let mut paths = IndexMap::new();
    paths.insert("box".to_owned(), "/nix/store/ccc-system".to_owned());
    release::manual_release(&mut store, &paths).unwrap();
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

    // Typed actions from loopback: a release rollback, an approval with
    // nothing pending, an input rollback without a deployments repo.
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let post = |route: &str, body: serde_json::Value| {
        let mut resp = http
            .post(format!("{base}/api/v1/{route}"))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .unwrap();
        let code = resp.status().as_u16();
        (code, resp.body_mut().read_to_string().unwrap())
    };
    let (code, body) = post("rollback", serde_json::json!({ "release": 1 }));
    assert_eq!(code, 200, "{body}");
    let r: jacquard_api::RollbackResponse = serde_json::from_str(&body).unwrap();
    assert_eq!((r.outcome.as_str(), r.release), ("released", Some(4)));
    let d = client
        .desired(Some(3), Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert_eq!(d.desired.units[0].path, "/nix/store/aaa-system");
    let (code, body) = post("approve", serde_json::json!({ "release": 4 }));
    assert_eq!(code, 409, "{body}");
    let (code, _) = post("rollback", serde_json::json!({ "input": "hello" }));
    assert_eq!(code, 409);
    let (code, _) = post("rollback", serde_json::json!({}));
    assert_eq!(code, 400);
}
