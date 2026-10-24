//! `flake.lock` (version 7): reading, querying, writing and per-input
//! splicing (DESIGN.md §14).
//!
//! Splicing is how Jacquard rolls one input back without reverting commits:
//! the input's node is replaced with its node from an older lock (ported
//! from Loom's `_previous_locked_node` / `rollback_bundle`). Unlike Loom,
//! which copied only `locked`, the input's whole subtree is carried over so
//! the result stays consistent when the old revision had different inputs
//! of its own.
//!
//! tend: Jacquard / Libraries / Nix

use std::fs;
use std::path::Path;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The only lock version this module reads and writes.
pub const LOCK_VERSION: u32 = 7;

/// A parsed `flake.lock`. Unknown fields are preserved and output is
/// key-sorted like Nix's, so an unmodified lock round-trips byte for byte.
/// Equality ignores map order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlakeLock {
    /// Nodes by key; `root` names the top-level flake's node.
    pub nodes: IndexMap<String, Node>,
    /// Key of the root node.
    pub root: String,
    /// Lock file format version.
    pub version: u32,
}

/// One node: an input with its locked source and its own inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// `false` for non-flake inputs (`flake = false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flake: Option<bool>,
    /// The node's inputs.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, InputRef>,
    /// The pinned source (absent on the root node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<Map<String, Value>>,
    /// The reference as written in flake.nix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<Map<String, Value>>,
    /// Anything else (e.g. `parent` on relative path inputs).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An input edge: a node key, or a `follows` path from the root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputRef {
    /// The key of another node.
    Node(String),
    /// `inputs.x.follows = "a/b"` → `["a", "b"]`, resolved from the root.
    Follows(Vec<String>),
}

/// Errors reading, querying or editing a lock.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// Couldn't read or write the file.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: String,
        /// The OS error.
        source: std::io::Error,
    },
    /// Not valid lock JSON.
    #[error("invalid flake.lock: {0}")]
    Json(#[from] serde_json::Error),
    /// A version other than [`LOCK_VERSION`].
    #[error("unsupported flake.lock version {0} (expected {LOCK_VERSION})")]
    Version(u32),
    /// A referenced node key doesn't exist.
    #[error("flake.lock references missing node {0:?}")]
    MissingNode(String),
    /// The root has no input by that name.
    #[error("no direct input named {0:?}")]
    UnknownInput(String),
    /// The input follows another one, so it has no node of its own.
    #[error("input {input:?} follows {}; splice the input it follows instead", .follows.join("/"))]
    FollowsInput {
        /// The input name.
        input: String,
        /// Its follows path.
        follows: Vec<String>,
    },
    /// A follows path doesn't resolve (or loops).
    #[error("follows path {} doesn't resolve", .0.join("/"))]
    BadFollows(Vec<String>),
}

/// What [`FlakeLock::splice_input`] changed.
#[derive(Debug, Clone, PartialEq)]
pub struct SpliceReport {
    /// The direct input that was spliced.
    pub input: String,
    /// Its node key in the edited lock.
    pub node: String,
    /// Its `locked` before.
    pub from: Option<Map<String, Value>>,
    /// Its `locked` after.
    pub to: Option<Map<String, Value>>,
    /// Node keys added from the other lock.
    pub imported: Vec<String>,
    /// Node keys dropped because nothing references them any more.
    pub removed: Vec<String>,
}

/// A direct input's upstream repository (see [`FlakeLock::upstream`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    /// A URL `git ls-remote` understands.
    pub url: String,
    /// The branch or ref the input follows; `None` means the default
    /// branch (`HEAD`).
    pub reference: Option<String>,
    /// `(owner, repo)` for GitHub inputs (the checks gate).
    pub github: Option<(String, String)>,
}

impl SpliceReport {
    /// Whether the splice changed anything.
    pub fn is_noop(&self) -> bool {
        self.from == self.to && self.imported.is_empty() && self.removed.is_empty()
    }
}

impl FlakeLock {
    /// Parse lock JSON and check the version.
    pub fn parse(json: &str) -> Result<Self, LockError> {
        let lock: Self = serde_json::from_str(json)?;
        if lock.version != LOCK_VERSION {
            return Err(LockError::Version(lock.version));
        }
        lock.check()?;
        Ok(lock)
    }

    /// Read and parse a `flake.lock` file.
    pub fn read(path: &Path) -> Result<Self, LockError> {
        let text = fs::read_to_string(path).map_err(|source| LockError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Serialize the way Nix writes locks: keys sorted, 2-space indent,
    /// trailing newline.
    pub fn to_json(&self) -> Result<String, LockError> {
        let mut sorted = self.clone();
        sorted.nodes.sort_keys();
        for node in sorted.nodes.values_mut() {
            node.inputs.sort_keys();
        }
        let mut s = serde_json::to_string_pretty(&sorted)?;
        s.push('\n');
        Ok(s)
    }

    /// Write to a file (via [`FlakeLock::to_json`]).
    pub fn write(&self, path: &Path) -> Result<(), LockError> {
        let text = self.to_json()?;
        fs::write(path, text).map_err(|source| LockError::Io {
            path: path.display().to_string(),
            source,
        })
    }

    /// The root node.
    pub fn root_node(&self) -> Result<&Node, LockError> {
        self.node(&self.root)
    }

    fn node(&self, key: &str) -> Result<&Node, LockError> {
        self.nodes
            .get(key)
            .ok_or_else(|| LockError::MissingNode(key.to_owned()))
    }

    /// The top-level flake's inputs, in lock order.
    pub fn direct_inputs(&self) -> Result<&IndexMap<String, InputRef>, LockError> {
        Ok(&self.root_node()?.inputs)
    }

    /// Resolve a path of input names from the root (what `follows` means)
    /// to a node key.
    pub fn resolve(&self, path: &[String]) -> Result<&str, LockError> {
        self.resolve_depth(path, 0)
    }

    fn resolve_depth(&self, path: &[String], depth: usize) -> Result<&str, LockError> {
        // Lock graphs are small; deep recursion means a follows cycle.
        if depth > 64 {
            return Err(LockError::BadFollows(path.to_vec()));
        }
        let bad = || LockError::BadFollows(path.to_vec());
        let mut key = self.root.as_str();
        for name in path {
            key = match self.node(key)?.inputs.get(name).ok_or_else(bad)? {
                InputRef::Node(k) => k.as_str(),
                InputRef::Follows(p) => self.resolve_depth(p, depth + 1)?,
            };
        }
        Ok(key)
    }

    /// The node a direct input resolves to (following `follows`).
    pub fn input_node(&self, input: &str) -> Result<&Node, LockError> {
        if !self.direct_inputs()?.contains_key(input) {
            return Err(LockError::UnknownInput(input.to_owned()));
        }
        self.node(self.resolve(&[input.to_owned()])?)
    }

    /// A direct input's `locked` attributes.
    pub fn locked(&self, input: &str) -> Result<Option<&Map<String, Value>>, LockError> {
        Ok(self.input_node(input)?.locked.as_ref())
    }

    /// A direct input's locked `rev` (git-based inputs only).
    pub fn locked_rev(&self, input: &str) -> Result<Option<&str>, LockError> {
        Ok(self
            .locked(input)?
            .and_then(|l| l.get("rev"))
            .and_then(Value::as_str))
    }

    /// Check that every node reference and follows path resolves.
    pub fn check(&self) -> Result<(), LockError> {
        self.root_node()?;
        for node in self.nodes.values() {
            for input in node.inputs.values() {
                match input {
                    InputRef::Node(k) => {
                        self.node(k)?;
                    }
                    InputRef::Follows(p) => {
                        self.resolve(p)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Among older locks (`history`, newest first, as `(commit, lock)`),
    /// find the first where `input` is pinned to a different revision than
    /// here. This is Loom's `_previous_locked_node`, minus the git calls:
    /// the caller supplies the history.
    pub fn find_previous<I>(&self, input: &str, history: I) -> Option<(String, FlakeLock)>
    where
        I: IntoIterator<Item = (String, FlakeLock)>,
    {
        let current = self.locked(input).ok().flatten().and_then(pin_identity);
        history.into_iter().find(|(_, lock)| {
            let old = lock.locked(input).ok().flatten().and_then(pin_identity);
            old.is_some() && old != current
        })
    }

    /// Replace direct input `input` with its node from `other` (e.g. an
    /// older lock): its `locked` and its whole input subtree. `original`
    /// and `flake` stay as they are here, since flake.nix owns them.
    /// Follows paths inside the subtree keep their meaning (they're root
    /// paths). Nodes needed by the subtree are imported (reusing identical
    /// nodes, renaming on key clashes `name_2`, `name_3`, …), and nodes
    /// nothing references any more are dropped. On error, `self` is
    /// unchanged.
    pub fn splice_input(
        &mut self,
        input: &str,
        other: &FlakeLock,
    ) -> Result<SpliceReport, LockError> {
        let target = direct_node_key(self, input)?.to_owned();
        let source = direct_node_key(other, input)?;
        let source_node = other.node(source)?;

        let mut next = self.clone();
        // Detach the old subtree first, so nodes only it used free their
        // keys for the imported ones.
        let from = {
            let node = next
                .nodes
                .get_mut(&target)
                .ok_or_else(|| LockError::MissingNode(target.clone()))?;
            node.inputs.clear();
            node.locked.clone()
        };
        next.gc();

        let mut mapping = IndexMap::new();
        let mut inputs = IndexMap::new();
        for (name, r) in &source_node.inputs {
            let r = match r {
                InputRef::Follows(p) => InputRef::Follows(p.clone()),
                InputRef::Node(k) => InputRef::Node(next.import(other, k, &mut mapping, 0)?),
            };
            inputs.insert(name.clone(), r);
        }
        let node = next
            .nodes
            .get_mut(&target)
            .ok_or_else(|| LockError::MissingNode(target.clone()))?;
        node.locked = source_node.locked.clone();
        node.inputs = inputs;
        let to = node.locked.clone();
        next.check()?;

        let imported = next
            .nodes
            .iter()
            .filter(|(k, n)| **k != target && self.nodes.get(*k) != Some(*n))
            .map(|(k, _)| k.clone())
            .collect();
        let removed = self
            .nodes
            .keys()
            .filter(|k| !next.nodes.contains_key(*k))
            .cloned()
            .collect();
        *self = next;
        Ok(SpliceReport {
            input: input.to_owned(),
            node: target,
            from,
            to,
            imported,
            removed,
        })
    }

    /// The stage guard's lock half (DESIGN.md §13.2, after Loom's
    /// `update_bundle`): the direct inputs other than `input` whose locked
    /// subtree differs between `self` (before) and `after`, plus any input
    /// added or removed. Empty means only `input`'s nodes changed. Subtrees
    /// are compared by content, so Nix renaming node keys (`x_2`) is not a
    /// change.
    pub fn changed_outside(
        &self,
        after: &FlakeLock,
        input: &str,
    ) -> Result<Vec<String>, LockError> {
        let (old, new) = (self.direct_inputs()?, after.direct_inputs()?);
        let mut changed = Vec::new();
        for name in old
            .keys()
            .chain(new.keys().filter(|k| !old.contains_key(*k)))
        {
            if name == input {
                continue;
            }
            let a = old
                .get(name)
                .map(|r| self.canonical_ref(r, 0))
                .transpose()?;
            let b = new
                .get(name)
                .map(|r| after.canonical_ref(r, 0))
                .transpose()?;
            if a != b {
                changed.push(name.clone());
            }
        }
        // The root node itself (anything but its inputs) must not change.
        let strip = |n: &Node| Node {
            inputs: IndexMap::new(),
            ..n.clone()
        };
        if strip(self.root_node()?) != strip(after.root_node()?) {
            changed.push(self.root.clone());
        }
        Ok(changed)
    }

    /// A node and everything under it as one value, independent of keys.
    fn canonical(&self, key: &str, depth: usize) -> Result<Value, LockError> {
        if depth > 64 {
            return Err(LockError::MissingNode(key.to_owned()));
        }
        let node = self.node(key)?;
        let mut inputs = Map::new();
        for (name, r) in &node.inputs {
            inputs.insert(name.clone(), self.canonical_ref(r, depth + 1)?);
        }
        let mut v = serde_json::to_value(Node {
            inputs: IndexMap::new(),
            ..node.clone()
        })?;
        if let Value::Object(o) = &mut v {
            o.insert("inputs".into(), Value::Object(inputs));
        }
        Ok(v)
    }

    fn canonical_ref(&self, r: &InputRef, depth: usize) -> Result<Value, LockError> {
        match r {
            InputRef::Node(k) => self.canonical(k, depth),
            InputRef::Follows(p) => Ok(serde_json::json!({ "follows": p })),
        }
    }

    /// Where a direct input's upstream lives, for polling it with
    /// `git ls-remote` (DESIGN.md §13.1): `github` and `git` inputs only.
    pub fn upstream(&self, input: &str) -> Result<Option<Upstream>, LockError> {
        let node = self.input_node(input)?;
        let Some(orig) = node.original.as_ref() else {
            return Ok(None);
        };
        let s = |k: &str| orig.get(k).and_then(Value::as_str).map(str::to_owned);
        let reference = s("ref");
        Ok(match s("type").as_deref() {
            Some("github") => match (s("owner"), s("repo")) {
                (Some(owner), Some(repo)) => Some(Upstream {
                    url: format!("https://github.com/{owner}/{repo}.git"),
                    reference,
                    github: Some((owner, repo)),
                }),
                _ => None,
            },
            Some("git") => s("url").map(|url| Upstream {
                url,
                reference,
                github: None,
            }),
            _ => None,
        })
    }

    /// Copy node `key` of `other` (and what it references) into `self`;
    /// returns its key here.
    fn import(
        &mut self,
        other: &FlakeLock,
        key: &str,
        mapping: &mut IndexMap<String, String>,
        depth: usize,
    ) -> Result<String, LockError> {
        if let Some(k) = mapping.get(key) {
            return Ok(k.clone());
        }
        // Node references form a DAG; this deep means a cycle.
        if depth > 64 {
            return Err(LockError::MissingNode(key.to_owned()));
        }
        let mut node = other.node(key)?.clone();
        for r in node.inputs.values_mut() {
            if let InputRef::Node(k) = r {
                *k = self.import(other, k, mapping, depth + 1)?;
            }
        }
        let here = if self.nodes.get(key) == Some(&node) {
            key.to_owned()
        } else if let Some((k, _)) = self
            .nodes
            .iter()
            .find(|(k, n)| **n == node && **k != self.root)
        {
            k.clone()
        } else {
            let k = self.fresh_key(key);
            self.nodes.insert(k.clone(), node);
            k
        };
        mapping.insert(key.to_owned(), here.clone());
        Ok(here)
    }

    /// `base` if unused, else `base_2`, `base_3`, … (Nix's own scheme).
    fn fresh_key(&self, base: &str) -> String {
        if !self.nodes.contains_key(base) {
            return base.to_owned();
        }
        // Strip an existing numeric suffix so `x_2` becomes `x_3`, not `x_2_2`.
        let stem = match base.rsplit_once('_') {
            Some((s, n)) if !s.is_empty() && n.parse::<u32>().is_ok() => s,
            _ => base,
        };
        (2u32..)
            .map(|i| format!("{stem}_{i}"))
            .find(|k| !self.nodes.contains_key(k))
            .unwrap_or_else(|| format!("{stem}_x"))
    }

    /// Drop nodes unreachable from the root; returns their keys.
    fn gc(&mut self) -> Vec<String> {
        let mut reachable = IndexSet::new();
        let mut stack = vec![self.root.clone()];
        while let Some(k) = stack.pop() {
            if !reachable.insert(k.clone()) {
                continue;
            }
            if let Some(n) = self.nodes.get(&k) {
                for r in n.inputs.values() {
                    if let InputRef::Node(next) = r {
                        stack.push(next.clone());
                    }
                }
            }
        }
        let removed: Vec<String> = self
            .nodes
            .keys()
            .filter(|k| !reachable.contains(*k))
            .cloned()
            .collect();
        self.nodes.retain(|k, _| reachable.contains(k));
        removed
    }
}

/// The node key a direct input points at, refusing follows.
fn direct_node_key<'a>(lock: &'a FlakeLock, input: &str) -> Result<&'a str, LockError> {
    match lock.direct_inputs()?.get(input) {
        None => Err(LockError::UnknownInput(input.to_owned())),
        Some(InputRef::Follows(p)) => Err(LockError::FollowsInput {
            input: input.to_owned(),
            follows: p.clone(),
        }),
        Some(InputRef::Node(k)) => Ok(k),
    }
}

/// What identifies a pin: the git `rev` if any, else the `narHash`.
fn pin_identity(locked: &Map<String, Value>) -> Option<&Value> {
    locked.get("rev").or_else(|| locked.get("narHash"))
}
