//! Notification sinks (DESIGN.md §17): ntfy topics and generic webhooks,
//! told about failures, pending approvals and rollbacks. A thread tails
//! the audit log, so anything audited can notify. Delivery uses `curl`
//! (argv only), which also covers https without a TLS stack here.
//!
//! tend: Jacquard / Daemons / Controller

use std::path::Path;
use std::thread;
use std::time::Duration;

use jacquard_api::Event;
use jacquard_nix::process::Command;

use crate::store::Store;
use crate::{Error, log};

/// How often the log is tailed.
const STEP: Duration = Duration::from_secs(2);
/// Longest delivery.
const TIMEOUT: Duration = Duration::from_secs(15);

/// Where notifications go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sink {
    /// An ntfy topic URL, e.g. `https://ntfy.sh/my-fleet`: plain-text body,
    /// `Title`/`Priority`/`Tags` headers.
    Ntfy(String),
    /// Any URL taking a JSON POST: `{ "title", "message", "priority", "event" }`.
    Webhook(String),
}

/// What an event is worth telling someone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// One line.
    pub title: String,
    /// The event's detail.
    pub message: String,
    /// ntfy priority: `default` or `high`.
    pub priority: &'static str,
}

/// Failures, pending approvals and rollbacks; `None` for the rest.
pub fn notice(e: &Event) -> Option<Notice> {
    let (title, priority) = match (e.kind.as_str(), e.outcome.as_str()) {
        ("approval", "pending") => (
            format!("release {} waits for approval on {}", e.target, e.detail),
            "default",
        ),
        ("report", "ok") if e.detail.contains("=rolled-back") => (
            format!("{}: rolled back in release {}", e.actor, e.target),
            "high",
        ),
        ("report", _) if e.detail.contains("=rolled-back") => (
            format!(
                "{}: release {} failed and was rolled back",
                e.actor, e.target
            ),
            "high",
        ),
        ("report", "ok") => return None,
        ("report", _) => (format!("{}: release {} failed", e.actor, e.target), "high"),
        ("release", _) if e.detail.starts_with("rollback:") => (
            format!("rollback: release {} by {}", e.target, e.actor),
            "high",
        ),
        ("build" | "eval" | "poll" | "action", "failed" | "timeout") => {
            (format!("{} {} for {}", e.kind, e.outcome, e.target), "high")
        }
        _ => return None,
    };
    Some(Notice {
        title: title.chars().filter(|c| !c.is_control()).collect(),
        message: e.detail.clone(),
        priority,
    })
}

/// Send `n` (about `e`) to one sink.
pub fn send(sink: &Sink, n: &Notice, e: &Event) -> Result<(), Error> {
    let cmd = Command::new("curl")
        .args(["-fsS", "--max-time", "10", "-X", "POST"])
        .timeout(TIMEOUT);
    let cmd = match sink {
        Sink::Ntfy(url) => cmd
            .arg("-H")
            .arg(format!("Title: {}", n.title))
            .args(["-H", &format!("Priority: {}", n.priority)])
            .args(["-H", "Tags: jacquard", "--data-raw"])
            .arg(if n.message.is_empty() {
                &n.title
            } else {
                &n.message
            })
            .arg(url),
        Sink::Webhook(url) => {
            let body = serde_json::json!({
                "title": n.title,
                "message": n.message,
                "priority": n.priority,
                "event": e,
            });
            cmd.args(["-H", "Content-Type: application/json", "--data-raw"])
                .arg(body.to_string())
                .arg(url)
        }
    };
    cmd.run_checked().map_err(|e| e.to_string())?;
    Ok(())
}

/// Notify every sink of the events after `after` that matter; returns the
/// newest event id seen.
pub fn deliver(store: &Store, sinks: &[Sink], mut after: i64) -> Result<i64, Error> {
    for e in store.events_after(after, 100)? {
        after = e.id;
        let Some(n) = notice(&e) else { continue };
        for sink in sinks {
            if let Err(err) = send(sink, &n, &e) {
                log(&format!("notification to {sink:?} failed: {err}"));
            }
        }
    }
    Ok(after)
}

/// Tail the audit log forever, from its current end.
pub fn run(db: &Path, sinks: &[Sink]) {
    let mut after = Store::open(db).and_then(|s| s.last_event_id()).unwrap_or(0);
    loop {
        match Store::open(db).and_then(|s| deliver(&s, sinks, after)) {
            Ok(a) => after = a,
            Err(e) => log(&format!("notifications: {e}")),
        }
        thread::sleep(STEP);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    use super::*;
    use crate::store::tests::temp_db;

    fn event(kind: &str, outcome: &str, detail: &str) -> Event {
        Event {
            id: 1,
            at: 0,
            kind: kind.into(),
            actor: "box".into(),
            target: "4".into(),
            outcome: outcome.into(),
            detail: detail.into(),
        }
    }

    #[test]
    fn what_is_worth_a_notice() {
        let t = |k, o, d| notice(&event(k, o, d)).map(|n| n.title);
        assert_eq!(
            t("approval", "pending", "mac").as_deref(),
            Some("release 4 waits for approval on mac")
        );
        assert_eq!(t("approval", "ok", "mac"), None);
        assert_eq!(t("report", "ok", "system=activated"), None);
        assert_eq!(
            t("report", "failed", "system=failed").as_deref(),
            Some("box: release 4 failed")
        );
        assert_eq!(
            t("report", "failed", "system=rolled-back").as_deref(),
            Some("box: release 4 failed and was rolled back")
        );
        assert!(t("release", "ok", "rollback: mac").is_some());
        assert_eq!(t("release", "ok", "poll: mac"), None);
        assert!(t("build", "failed", "boom").is_some());
        assert_eq!(t("denied", "denied", ""), None);
    }

    /// A one-shot HTTP receiver: the request's headers and body.
    fn receiver() -> (String, mpsc::Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
                tx.send((head, String::from_utf8(body).unwrap())).unwrap();
            }
        });
        (url, rx)
    }

    #[test]
    fn delivers_to_webhook_and_ntfy_receivers() {
        let (url, rx) = receiver();
        let db = temp_db("notify");
        let store = Store::open(&db).unwrap();
        store
            .event("report", "box", "1", "ok", "system=activated")
            .unwrap();
        let start = store.last_event_id().unwrap();
        store
            .event("report", "box", "2", "failed", "system=rolled-back")
            .unwrap();
        store.event("poll", "controller", "src", "ok", "").unwrap();

        let sinks = [Sink::Webhook(url.clone()), Sink::Ntfy(url)];
        let after = deliver(&store, &sinks, start).unwrap();
        assert_eq!(after, store.last_event_id().unwrap());

        let (_, body) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["title"], "box: release 2 failed and was rolled back");
        assert_eq!(body["priority"], "high");
        assert_eq!(body["event"]["target"], "2");
        let (head, body) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(
            head.contains("Title: box: release 2 failed and was rolled back"),
            "{head}"
        );
        assert!(head.contains("Priority: high"), "{head}");
        assert_eq!(body, "system=rolled-back");
        // Nothing else was worth sending.
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }
}
