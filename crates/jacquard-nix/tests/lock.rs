//! flake.lock model, queries and splicing against fixture locks of a
//! deployments repo: `current.lock` (after an alfred bump that also swapped
//! its inputs) and `previous.lock` (before it, with an older nixpkgs too).

// Fixture helpers outside #[test] fns; this whole crate is test code.
#![allow(clippy::unwrap_used)]

use jacquard_nix::{FlakeLock, InputRef, LockError};

const CURRENT: &str = include_str!("fixtures/current.lock");
const PREVIOUS: &str = include_str!("fixtures/previous.lock");

fn lf(s: &str) -> String {
    s.replace("\r\n", "\n")
}

fn current() -> FlakeLock {
    FlakeLock::parse(CURRENT).unwrap()
}

fn previous() -> FlakeLock {
    FlakeLock::parse(PREVIOUS).unwrap()
}

#[test]
fn round_trips_byte_for_byte() {
    assert_eq!(current().to_json().unwrap(), lf(CURRENT));
    assert_eq!(previous().to_json().unwrap(), lf(PREVIOUS));
}

#[test]
fn reads_from_disk() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/current.lock");
    assert_eq!(FlakeLock::read(&path).unwrap(), current());
}

#[test]
fn lists_direct_inputs_with_follows() {
    let lock = current();
    let inputs = lock.direct_inputs().unwrap();
    assert_eq!(
        inputs.keys().collect::<Vec<_>>(),
        [
            "alfred",
            "jacquard",
            "nixpkgs",
            "nixpkgs-jacquard",
            "secrets"
        ]
    );
    assert_eq!(inputs["alfred"], InputRef::Node("alfred".into()));
    assert_eq!(
        inputs["nixpkgs-jacquard"],
        InputRef::Follows(vec!["jacquard".into(), "nixpkgs".into()])
    );
}

#[test]
fn locked_attrs_and_follows_resolution() {
    let lock = current();
    assert_eq!(
        lock.locked_rev("alfred").unwrap(),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    );
    // nixpkgs-jacquard → jacquard/nixpkgs → (follows) nixpkgs
    assert_eq!(
        lock.locked_rev("nixpkgs-jacquard").unwrap(),
        Some("n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1")
    );
    assert_eq!(
        lock.resolve(&["jacquard".into(), "crane".into()]).unwrap(),
        "crane_2"
    );
    // Path inputs have no rev, and keep their extra fields.
    let secrets = lock.input_node("secrets").unwrap();
    assert_eq!(lock.locked_rev("secrets").unwrap(), None);
    assert_eq!(secrets.flake, Some(false));
    assert_eq!(secrets.extra["parent"], serde_json::json!([]));
    assert!(matches!(
        lock.locked("nope"),
        Err(LockError::UnknownInput(_))
    ));
}

#[test]
fn splice_restores_one_input_and_its_subtree() {
    let mut lock = current();
    let report = lock.splice_input("alfred", &previous()).unwrap();

    assert_eq!(report.node, "alfred");
    assert_eq!(
        report.from.as_ref().unwrap()["rev"],
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    assert_eq!(
        report.to.as_ref().unwrap()["rev"],
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    // alfred's old crane is dropped; its old flake-utils comes back under a
    // fresh key (jacquard's flake-utils differs), sharing `systems`.
    assert_eq!(report.imported, ["flake-utils_2"]);
    assert_eq!(report.removed, ["crane"]);
    assert!(!report.is_noop());

    let alfred = lock.input_node("alfred").unwrap();
    assert_eq!(
        alfred.inputs.keys().collect::<Vec<_>>(),
        ["flake-utils", "nixpkgs"]
    );
    assert_eq!(
        alfred.inputs["nixpkgs"],
        InputRef::Follows(vec!["nixpkgs".into()])
    );
    assert_eq!(
        lock.resolve(&["alfred".into(), "flake-utils".into()])
            .unwrap(),
        "flake-utils_2"
    );
    assert_eq!(
        lock.resolve(&["alfred".into(), "flake-utils".into(), "systems".into()])
            .unwrap(),
        "systems"
    );

    // Everything else is untouched: nixpkgs keeps the *current* pin even
    // though the old lock had an older one.
    assert_eq!(
        lock.locked_rev("nixpkgs").unwrap(),
        Some("n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1")
    );
    let before = current();
    for key in [
        "jacquard",
        "crane_2",
        "flake-utils",
        "systems",
        "nixpkgs",
        "secrets",
        "root",
    ] {
        assert_eq!(lock.nodes[key], before.nodes[key], "{key} changed");
    }
    // `original` stays the current one (flake.nix owns it).
    assert_eq!(alfred.original, before.nodes["alfred"].original);

    // The result is a valid lock that survives a round trip.
    lock.check().unwrap();
    assert_eq!(FlakeLock::parse(&lock.to_json().unwrap()).unwrap(), lock);
}

#[test]
fn splice_then_splice_back_is_identity() {
    let mut lock = current();
    lock.splice_input("alfred", &previous()).unwrap();
    let report = lock.splice_input("alfred", &current()).unwrap();
    assert_eq!(report.imported, ["crane"]);
    assert_eq!(report.removed, ["flake-utils_2"]);
    assert_eq!(lock.to_json().unwrap(), lf(CURRENT));
}

#[test]
fn splicing_an_unchanged_input_is_a_noop() {
    let mut lock = current();
    // jacquard has the same pin and subtree in both locks (under different keys).
    let report = lock.splice_input("jacquard", &previous()).unwrap();
    assert!(report.is_noop(), "{report:?}");
    assert_eq!(lock, current());
}

#[test]
fn splice_errors_leave_the_lock_unchanged() {
    let mut lock = current();
    assert!(matches!(
        lock.splice_input("nixpkgs-jacquard", &previous()),
        Err(LockError::FollowsInput { .. })
    ));
    // `secrets` doesn't exist in the old lock.
    assert!(matches!(
        lock.splice_input("secrets", &previous()),
        Err(LockError::UnknownInput(_))
    ));
    assert!(matches!(
        lock.splice_input("nope", &previous()),
        Err(LockError::UnknownInput(_))
    ));
    assert_eq!(lock, current());
}

#[test]
fn splice_rejects_unresolvable_follows() {
    // The old alfred followed an input the current flake no longer has.
    let mut old = previous();
    old.nodes["alfred"]
        .inputs
        .insert("utils".into(), InputRef::Follows(vec!["gone".into()]));
    let mut lock = current();
    assert!(matches!(
        lock.splice_input("alfred", &old),
        Err(LockError::BadFollows(_))
    ));
    assert_eq!(lock, current());
}

#[test]
fn find_previous_skips_locks_with_the_same_pin() {
    // Newest first: a commit that only bumped nixpkgs, then the alfred bump.
    let mut nixpkgs_only = current();
    nixpkgs_only.nodes["nixpkgs"] = previous().nodes["nixpkgs"].clone();
    let history = vec![
        ("c3".to_string(), nixpkgs_only),
        ("c2".to_string(), previous()),
        ("c1".to_string(), previous()),
    ];
    let (commit, lock) = current().find_previous("alfred", history).unwrap();
    assert_eq!(commit, "c2");
    assert_eq!(
        lock.locked_rev("alfred").unwrap(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    // Rollback = find the previous lock, then splice from it.
    let mut rolled = current();
    rolled.splice_input("alfred", &lock).unwrap();
    assert_eq!(
        rolled.locked_rev("alfred").unwrap(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );

    assert!(
        current()
            .find_previous("alfred", vec![("c0".to_string(), current())])
            .is_none()
    );
}

#[test]
fn stage_guard_sees_changes_outside_the_input() {
    // previous → current bumped alfred *and* nixpkgs, and added two inputs:
    // an alfred-only bump must not look like that.
    assert_eq!(
        previous().changed_outside(&current(), "alfred").unwrap(),
        ["nixpkgs", "nixpkgs-jacquard", "secrets"]
    );
    // A clean alfred bump: only alfred's subtree differs (with renamed keys).
    let mut bumped = previous();
    bumped.splice_input("alfred", &current()).unwrap();
    assert!(
        previous()
            .changed_outside(&bumped, "alfred")
            .unwrap()
            .is_empty()
    );
    // Key renames alone are not changes.
    assert!(
        current()
            .changed_outside(&previous(), "jacquard")
            .unwrap()
            .contains(&"nixpkgs".to_owned())
    );
    let mut renamed = current();
    let crane = renamed.nodes.shift_remove("crane_2").unwrap();
    renamed.nodes.insert("crane_7".into(), crane);
    renamed.nodes["jacquard"]
        .inputs
        .insert("crane".into(), InputRef::Node("crane_7".into()));
    assert!(
        current()
            .changed_outside(&renamed, "alfred")
            .unwrap()
            .is_empty()
    );
    // An added input is a change too.
    let mut added = current();
    added.nodes["root"]
        .inputs
        .insert("extra".into(), InputRef::Node("systems".into()));
    assert_eq!(
        current().changed_outside(&added, "alfred").unwrap(),
        ["extra"]
    );
}

#[test]
fn upstreams_of_github_and_git_inputs() {
    let lock = current();
    let up = lock.upstream("alfred").unwrap().unwrap();
    assert_eq!(up.url, "https://github.com/vaibhav-gopal/alfred.git");
    assert_eq!(up.reference, None);
    assert_eq!(up.github, Some(("vaibhav-gopal".into(), "alfred".into())));
    // A path input has no upstream to poll.
    assert_eq!(lock.upstream("secrets").unwrap(), None);
    let mut git = current();
    git.nodes["alfred"].original = Some(
        serde_json::json!({ "type": "git", "url": "file:///srv/alfred", "ref": "main" })
            .as_object()
            .unwrap()
            .clone(),
    );
    let up = git.upstream("alfred").unwrap().unwrap();
    assert_eq!(
        (up.url.as_str(), up.reference.as_deref(), up.github),
        ("file:///srv/alfred", Some("main"), None)
    );
}

#[test]
fn rejects_other_versions_and_dangling_refs() {
    let v6 = CURRENT.replace("\"version\": 7", "\"version\": 6");
    assert!(matches!(FlakeLock::parse(&v6), Err(LockError::Version(6))));
    let dangling = CURRENT.replace("\"crane\": \"crane_2\"", "\"crane\": \"crane_9\"");
    assert!(matches!(
        FlakeLock::parse(&dangling),
        Err(LockError::MissingNode(k)) if k == "crane_9"
    ));
    assert!(matches!(FlakeLock::parse("{}"), Err(LockError::Json(_))));
}
