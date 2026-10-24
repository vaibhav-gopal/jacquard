//! Running typed actions (DESIGN.md §16): each runs on its own thread
//! holding a lock on what it touches, with a deadline. When the deadline
//! passes the caller gets [`ActionError::TimedOut`] and the action is
//! cancelled ([`Cancel`]); its lock is released as soon as it stops.
//!
//! tend: Jacquard / Daemons / Controller

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use indexmap::IndexSet;

/// Set when an action should stop.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// Whether the action was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Why an action produced no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    /// Another action holds the lock.
    Busy(String),
    /// The deadline passed; the action was cancelled.
    TimedOut(Duration),
    /// The action failed.
    Failed(String),
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(key) => write!(f, "another action on {key} is running"),
            // Some actions can't stop midway (a release being recorded, an
            // input rollback building): asked to stop, they may still finish.
            Self::TimedOut(t) => write!(
                f,
                "timed out after {}s; asked to stop, it may still finish (see the audit log)",
                t.as_secs()
            ),
            Self::Failed(e) => f.write_str(e),
        }
    }
}

/// The locks of running actions.
#[derive(Debug, Default)]
pub struct Actions {
    locks: Mutex<IndexSet<String>>,
}

/// Releases a lock when the action's thread ends.
#[derive(Debug)]
struct Held {
    actions: Arc<Actions>,
    key: String,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Ok(mut locks) = self.actions.locks.lock() {
            locks.shift_remove(&self.key);
        }
    }
}

impl Actions {
    /// No action running.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Whether an action holds `key`.
    pub fn is_held(&self, key: &str) -> bool {
        self.locks.lock().is_ok_and(|l| l.contains(key))
    }

    /// Run `f` holding `key`, waiting at most `timeout` for its result.
    pub fn run<T, F>(self: &Arc<Self>, key: &str, timeout: Duration, f: F) -> Result<T, ActionError>
    where
        T: Send + 'static,
        F: FnOnce(&Cancel) -> Result<T, String> + Send + 'static,
    {
        {
            let mut locks = self
                .locks
                .lock()
                .map_err(|_| ActionError::Failed("action locks poisoned".into()))?;
            if !locks.insert(key.to_owned()) {
                return Err(ActionError::Busy(key.to_owned()));
            }
        }
        let held = Held {
            actions: Arc::clone(self),
            key: key.to_owned(),
        };
        let cancel = Cancel::default();
        let (tx, rx) = mpsc::channel();
        let theirs = cancel.clone();
        thread::spawn(move || {
            let result = f(&theirs);
            // Release before answering, so a caller that has the result can
            // start the next action on the same key at once.
            drop(held);
            let _ = tx.send(result);
        });
        match rx.recv_timeout(timeout) {
            Ok(r) => r.map_err(ActionError::Failed),
            Err(RecvTimeoutError::Timeout) => {
                cancel.cancel();
                Err(ActionError::TimedOut(timeout))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(ActionError::Failed("the action panicked".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn results_timeouts_cancellation_and_locks() {
        let a = Actions::new();
        // Back to back on one key: the lock is released before the result
        // is sent, so a finished action never leaves its key busy.
        for _ in 0..500 {
            assert_eq!(a.run("k", Duration::from_secs(5), |_| Ok(7)), Ok(7));
            assert!(!a.is_held("k"));
        }
        assert_eq!(
            a.run::<(), _>("k", Duration::from_secs(5), |_| Err("no".into())),
            Err(ActionError::Failed("no".into()))
        );

        // An action that runs until cancelled: the caller gets a timeout,
        // the action sees the cancellation, and the lock is released.
        let (seen_tx, seen_rx) = mpsc::channel();
        let t = Instant::now();
        let r = a.run::<(), _>("k", Duration::from_millis(200), move |c| {
            while !c.is_cancelled() {
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(100));
            let _ = seen_tx.send(());
            Err("cancelled".into())
        });
        assert_eq!(r, Err(ActionError::TimedOut(Duration::from_millis(200))));
        assert!(t.elapsed() < Duration::from_secs(2));
        // Still winding down: the lock is held.
        assert!(a.is_held("k"));
        assert_eq!(
            a.run("k", Duration::from_secs(1), |_| Ok(())),
            Err(ActionError::Busy("k".into()))
        );
        // Other keys are free meanwhile.
        assert_eq!(a.run("other", Duration::from_secs(1), |_| Ok(1)), Ok(1));
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while a.is_held("k") && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!a.is_held("k"));
        assert_eq!(a.run("k", Duration::from_secs(1), |_| Ok(2)), Ok(2));
    }
}
