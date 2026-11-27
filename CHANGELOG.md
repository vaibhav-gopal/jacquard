# Changelog

## Unreleased

Jacquard is rebuilt around [Clan](https://clan.lol): it is now an app
manifest for Nix, its validator, a local runner and the systemd renderer,
and Clan deploys. Machines, placement, deploys, secrets storage and
networking are Clan's.

**Kept**
- Manifest schema 1 (processes, endpoints, secret and app needs, state,
  routes, params, health with start-up grace) and `jacquard check`, which
  now validates a project's `jacquardApps` only.
- `jacquard dev`, for native processes.
- The systemd renderer: hardened units, secrets through `LoadCredential`
  from a path on the machine, health probes.
- Port allocation, now a pure Nix function (`jacquard.lib.allocatePorts`),
  optionally pinned by a lock.

**Added**
- `{cache}`: every app's cache directory, kept across restarts and deploys
  but never backed up (systemd `CacheDirectory=`, `./.jacquard/cache/<app>`
  under `jacquard dev`).
- `needs.<n>.optional = true`: a need a placement may leave unbound, its
  placeholders then empty. The Clan service gives an optional secret a
  `needs.<n>.enable` setting (default on; off: no vars generator), and an
  optional app need with no URL and no app on the machine is left empty.

**Removed**
- The controller, the agent and their NixOS modules; activation, the
  connectivity guard and `jacquard deploy`; `jacquard drift`, `place`,
  `plan`, `approve` and `rollback`.
- The deployments repo (`mkDeployments`, placement.toml, machines.toml),
  machine sources and the plan export.
- The API, its Weft schema and the dashboard.
- The launchd, container, image and compose renderers; Postgres, device
  needs and backups wiring.
- The NixOS VM tests of all of the above.

## 0.1.0 (never released)

A continuous-deployment system for Nix fleets (controller, agents, push
deploys with a connectivity guard, a deployments repo, a dashboard). Its
code is in git history before the rebuild above.
