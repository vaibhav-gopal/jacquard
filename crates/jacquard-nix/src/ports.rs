//! `jacquard.lock`: assigned ports per machine (DESIGN.md §6). Jacquard
//! writes it (`jacquard check --fix-lock`); `mkDeployments` only reads it.
//!
//! Allocation is stable: an endpoint that already has a port keeps it, a
//! new one gets the lowest free port in the range, and endpoints that are
//! gone are dropped (their ports become free).
//!
//! tend: Jacquard / Libraries / Nix

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// The lock format version.
pub const PORT_LOCK_VERSION: u32 = 1;

/// The ports Jacquard assigns from (inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    /// First port.
    pub start: u16,
    /// Last port.
    pub end: u16,
}

impl Default for PortRange {
    fn default() -> Self {
        Self {
            start: 41000,
            end: 41999,
        }
    }
}

/// `jacquard.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortLock {
    /// Always [`PORT_LOCK_VERSION`].
    pub version: u32,
    /// Where new ports come from.
    #[serde(default)]
    pub range: PortRange,
    /// machine → `<app>.<process>.<endpoint>` → port.
    #[serde(default)]
    pub ports: IndexMap<String, IndexMap<String, u16>>,
}

impl Default for PortLock {
    fn default() -> Self {
        Self {
            version: PORT_LOCK_VERSION,
            range: PortRange::default(),
            ports: IndexMap::new(),
        }
    }
}

/// One change made by [`PortLock::allocate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortChange {
    /// The machine.
    pub machine: String,
    /// `<app>.<process>.<endpoint>`.
    pub endpoint: String,
    /// The port.
    pub port: u16,
}

/// What [`PortLock::allocate`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allocation {
    /// New assignments.
    pub added: Vec<PortChange>,
    /// Assignments dropped because the endpoint is gone.
    pub removed: Vec<PortChange>,
}

/// Errors reading or allocating the lock.
#[derive(Debug, thiserror::Error)]
pub enum PortLockError {
    /// Not valid lock JSON.
    #[error("invalid jacquard.lock: {0}")]
    Json(#[from] serde_json::Error),
    /// A version this binary doesn't know.
    #[error("jacquard.lock version {0} is not supported (expected {PORT_LOCK_VERSION})")]
    Version(u32),
    /// The range is empty or used up on a machine.
    #[error("no free port left in {start}–{end} on {machine}")]
    Exhausted {
        /// The machine.
        machine: String,
        /// Range start.
        start: u16,
        /// Range end.
        end: u16,
    },
}

impl PortLock {
    /// Parse a lock.
    pub fn parse(json: &str) -> Result<Self, PortLockError> {
        let lock: Self = serde_json::from_str(json)?;
        if lock.version != PORT_LOCK_VERSION {
            return Err(PortLockError::Version(lock.version));
        }
        Ok(lock)
    }

    /// Pretty JSON with a trailing newline (reviewable in git).
    pub fn to_json(&self) -> Result<String, PortLockError> {
        Ok(serde_json::to_string_pretty(self)? + "\n")
    }

    /// Bring the lock in line with `endpoints` (machine → endpoint keys,
    /// as `mkDeployments` lists them). Never renumbers a kept endpoint.
    pub fn allocate(
        &mut self,
        endpoints: &IndexMap<String, Vec<String>>,
    ) -> Result<Allocation, PortLockError> {
        let mut changes = Allocation::default();
        let mut next = IndexMap::new();
        for (machine, wanted) in endpoints {
            let mut ports = self.ports.get(machine).cloned().unwrap_or_default();
            ports.retain(|endpoint, port| {
                let keep = wanted.contains(endpoint);
                if !keep {
                    changes.removed.push(PortChange {
                        machine: machine.clone(),
                        endpoint: endpoint.clone(),
                        port: *port,
                    });
                }
                keep
            });
            for endpoint in wanted {
                if ports.contains_key(endpoint) {
                    continue;
                }
                let port = (self.range.start..=self.range.end)
                    .find(|p| !ports.values().any(|used| used == p))
                    .ok_or_else(|| PortLockError::Exhausted {
                        machine: machine.clone(),
                        start: self.range.start,
                        end: self.range.end,
                    })?;
                ports.insert(endpoint.clone(), port);
                changes.added.push(PortChange {
                    machine: machine.clone(),
                    endpoint: endpoint.clone(),
                    port,
                });
            }
            ports.sort_keys();
            next.insert(machine.clone(), ports);
        }
        for (machine, ports) in &self.ports {
            if !endpoints.contains_key(machine) {
                changes
                    .removed
                    .extend(ports.iter().map(|(endpoint, port)| PortChange {
                        machine: machine.clone(),
                        endpoint: endpoint.clone(),
                        port: *port,
                    }));
            }
        }
        next.sort_keys();
        self.ports = next;
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(spec: &[(&str, &[&str])]) -> IndexMap<String, Vec<String>> {
        spec.iter()
            .map(|(m, es)| {
                (
                    (*m).to_owned(),
                    es.iter().map(|e| (*e).to_owned()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn new_endpoints_get_the_lowest_free_ports() {
        let mut lock = PortLock::default();
        let a = lock
            .allocate(&wanted(&[
                ("box", &["b.x.http", "a.x.http"]),
                ("mac", &["c.x.http"]),
            ]))
            .unwrap();
        assert_eq!(lock.ports["box"]["b.x.http"], 41000);
        assert_eq!(lock.ports["box"]["a.x.http"], 41001);
        assert_eq!(lock.ports["mac"]["c.x.http"], 41000);
        assert_eq!(a.added.len(), 3);
        assert!(a.removed.is_empty());
        // Sorted for review.
        assert_eq!(
            lock.ports["box"].keys().collect::<Vec<_>>(),
            ["a.x.http", "b.x.http"]
        );
    }

    #[test]
    fn existing_ports_never_change() {
        let mut lock = PortLock::parse(
            r#"{ "version": 1, "ports": { "box": { "a.x.http": 41005, "gone.x.http": 41000 } } }"#,
        )
        .unwrap();
        let a = lock
            .allocate(&wanted(&[(
                "box",
                &["a.x.http", "new.x.http", "new2.x.http"],
            )]))
            .unwrap();
        assert_eq!(lock.ports["box"]["a.x.http"], 41005);
        // The removed endpoint's port is free again.
        assert_eq!(lock.ports["box"]["new.x.http"], 41000);
        assert_eq!(lock.ports["box"]["new2.x.http"], 41001);
        assert_eq!(
            a.removed,
            [PortChange {
                machine: "box".into(),
                endpoint: "gone.x.http".into(),
                port: 41000
            }]
        );
        // Idempotent.
        let again = lock
            .allocate(&wanted(&[(
                "box",
                &["a.x.http", "new.x.http", "new2.x.http"],
            )]))
            .unwrap();
        assert_eq!(again, Allocation::default());
    }

    #[test]
    fn machines_without_apps_are_dropped() {
        let mut lock =
            PortLock::parse(r#"{ "version": 1, "ports": { "old": { "a.x.http": 41000 } } }"#)
                .unwrap();
        let a = lock.allocate(&IndexMap::new()).unwrap();
        assert!(lock.ports.is_empty());
        assert_eq!(a.removed.len(), 1);
    }

    #[test]
    fn exhausted_range_is_an_error() {
        let mut lock = PortLock {
            range: PortRange {
                start: 5000,
                end: 5001,
            },
            ..PortLock::default()
        };
        assert!(matches!(
            lock.allocate(&wanted(&[("box", &["a", "b", "c"])])),
            Err(PortLockError::Exhausted { .. })
        ));
    }

    #[test]
    fn writes_what_nix_reads() {
        let mut lock = PortLock::default();
        lock.allocate(&wanted(&[("demo", &["hello.web.http"])]))
            .unwrap();
        let json = lock.to_json().unwrap();
        // As committed in examples/deployments/jacquard.lock.
        assert_eq!(
            json,
            r#"{
  "version": 1,
  "range": {
    "start": 41000,
    "end": 41999
  },
  "ports": {
    "demo": {
      "hello.web.http": 41000
    }
  }
}
"#
        );
        assert_eq!(PortLock::parse(&json).unwrap(), lock);
        assert!(matches!(
            PortLock::parse(r#"{ "version": 2 }"#),
            Err(PortLockError::Version(2))
        ));
        assert!(PortLock::parse(r#"{ "version": 1, "extra": 1 }"#).is_err());
    }
}
