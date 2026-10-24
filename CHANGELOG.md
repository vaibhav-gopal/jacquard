# Changelog

## 0.1.0 (unreleased)

The first release: everything below is new. Built and tested in unit
tests, `nix eval` tests and NixOS VM tests; not yet run on real fleets.

**Machines (M1, M2)**
- The machine source (a flake of NixOS, nix-darwin and home-manager
  configurations) is used as it is; `jacquard plan` evaluates drvPaths
  only, `jacquard plan --json` is the versioned export (plan schema 2).
- `jacquard deploy --push` over Tailscale SSH with a connectivity guard
  (systemd, systemd --user and launchd backends) and health rollback.
- Controller and agents: polling releases, long-poll delivery, offline
  convergence, a signed binary cache (harmonia), remote builders by system
  with partial releases, agent tags checked against Tailscale WhoIs, the
  `agent` unit kind, `jacquard drift`.

**Apps (M3, M5)**
- Manifest schema 1 (processes, endpoints, needs, routes, params, health
  with start-up grace), placement, the port lock, secrets with age,
  `jacquard check` (with `--machines` for machine names and `--fix-lock`
  for ports and Postgres passwords), `jacquard place`, `jacquard dev`
  (with `--container`).
- Runtimes: native (systemd, launchd rendering), container, image and
  compose; built-in Postgres per machine; device needs (GPU, KVM) for
  hardened units; restic backups.

**Pipeline (M4)**
- Watched and scheduled input bumps in the deployments repo with the stage
  guard and regression-only gating; waves, approvals with supersession;
  lock-splice and release rollback.

**Dashboard (M6)**
- A Weft-generated API, the embedded TypeScript dashboard, typed actions
  for admins (release, approve, rollback, restart, health, logs), the
  event stream and ntfy/webhook notifications.

**Security**
- Hardening from a security review: no cross-site or DNS-rebinding use of
  the API, identity before a body is read, bounded reports, race-free
  approvals, expiring agent commands (DESIGN.md §16).

**Known limits**: see the Status table in README.md and the "Not yet"
notes in DESIGN.md.
