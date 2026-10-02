# Jacquard — TODO

Milestones follow DESIGN.md §21. The archived repos (`C:\vg-workspace\work\AMD-2025\MTAG-repos\{Loom,silk}`)
are reference only: port logic, never docs or org-specific config. **The
dotfiles repo is never modified**; Jacquard adapts to it.

## M0 — Scaffold
- [x] Cargo workspace with the first crates from DESIGN.md §19 (plan, nix, git, tailscale, activate, binary); the rest are added at their milestone
- [x] `flake.nix`: inputs nixpkgs (26.05) + crane only; package, dev shell, checks, `lib`, pure-eval `nix/tests`
- [x] `justfile`; CI: Rust on Linux/macOS/Windows, `nix flake check` on Linux/macOS

## M1 — Push deploys
- [x] `jacquard-plan`: plan schema v2, validation, pretty diff
- [x] `nix/lib`: machine-source default derivation (`?dir=nix`, WSL detection via `config.wsl.enable`, embedded `homeConfigurations`)
- [x] `jacquard plan --machines <flakeref> [--json]` (per-machine eval errors reported, not fatal)
- [x] `nix/modules/layer`: agent (stub `jacquard agent`) + app host for NixOS, applied via `extendModules`; `jacquard plan --layered`
- [ ] darwin: agent launchd plist install; check whether `darwinSystem` exposes `extendModules` (it does; layer untested: nix-darwin is not an input, so no pure-eval test)
- [x] `jacquard-nix`: eval/build/copy wrappers (argv only, timeouts)
- [x] `jacquard-nix`: `flake.lock` model + per-input splice (subtree-aware) + `find_previous`
- [ ] `jacquard-activate`: `nixos`, `darwin`, `home-manager`, `agent` activators — nixos + home-manager done, darwin structural (untested), `agent` left; local/ssh executors
- [x] `jacquard deploy <machine> --push` over Tailscale SSH + connectivity guard (VM test `checks.x86_64-linux.push-deploy`)
- [ ] vgwsl2 runs its own `tailscaled` node
- [ ] Deploy dotfiles to vgkraken, vgnixmini, vgwsl2, vgmacbook

## M2 — Agents
- [ ] `jacquard-tailscale`: LocalAPI `WhoIs`, status — `WhoIs` done (parsing unit-tested; untested against a real tailscaled), status left; WhoIs tags not yet checked against the plan
- [ ] Controller: polling both sources, releases, SQLite state — machine source done (`nix flake metadata` poll → layered eval → drvPath diff → build affected → `releases`/`release_machines`/`machine_status`/append-only `events`); deployments source is M3. Polling/eval isn't VM-tested (needs nixpkgs offline): the VM test injects releases with `jacquard controller release --store-path`
- [x] Signed binary cache on the controller (`nixosModules.controller` runs harmonia; agents trust it via `services.jacquard.agent.cache`)
- [x] Agent: long-poll, realise, activate in order, guard, health, report
- [x] Offline convergence to the latest release
- [ ] `jacquard drift` incl. "Jacquard layer missing" detection
- [x] NixOS VM tests: activation + rollback (`push-deploy`; `pull-deploy`: converge, guard rollback, offline catch-up, signature check)
- [ ] Agent: `agent` unit kind (self-update is implicit: the agent exits after a switch and systemd restarts it from the new generation); approvals/waves/`manual` policy are ignored until M4
- [ ] Fixture mirroring the dotfiles layout (root composing `path:` subflakes) deploys unchanged

## M3 — Apps (native)
- [x] Manifest schema v1 in `nix/lib` (validation function), placeholder resolution
- [x] `jacquard check` (evaluates the same library; no Rust re-implementation)
- [x] `mkDeployments`: placement.toml, machines.toml, third-party `apps/` (jacquard.toml stays `plan --overrides`)
- [x] Port allocation + `jacquard.lock` (stable, never renumbers; `jacquard check --fix-lock`)
- [x] Renderers: systemd (hardened, loopback-only, timers), launchd (pure-eval only), dev
- [x] `app` activator + app host linking units into `/run/systemd/system` (VM test `checks.x86_64-linux.app-deploy`)
- [x] Secrets: decrypted per machine to `/run/jacquard/secrets/<app>/` with the `age` CLI (no `jacquard-secrets` crate), `LoadCredential=`; `{needs.x.value}` wrapper (env only)
- [ ] Ingress: `local` + `tailnet` via Tailscale Services, path fallback for `prefix = "supported"` — rendered + `TailscaleServe` reconcile done (VM test uses a fake `tailscale`); untested against a real tailscaled
- [x] `app` needs: loopback on same machine, tailnet URL otherwise; startup ordering
- [x] `jacquard dev` (ports, `./.jacquard/state`, dev secrets, `--with`)
- [ ] `jacquard place` (skipped: `check --fix-lock` writes the lock)
- [ ] Platform checks at placement (DESIGN.md §4.2): manifest `platforms` and non-native runtimes done; builder availability per system left
- [ ] Controller polls the deployments source (plan/deploy take `--deployments`)
- [ ] App deploys on a non-NixOS systemd Linux machine with only Nix + agent (enroll installs Nix)
- [ ] Create the `vg-deployments` repo (`C:\vg-workspace\projects\vg-deployments`, github `vaibhav-gopal/vg-deployments`); add a manifest to alfred; deploy alfred to vgnixmini

## M4 — Input bumps
- [ ] App-input + scheduled triggers (poll; optional GitHub checks gate) → bump in the deployments lock only
- [ ] Stage guard (port from `Loom/loom-cli/loom_deploy/cd.py` `update_bundle`)
- [ ] drvPath diff → affected units; regression-only gating (port `_validate_bump`)
- [ ] Lock commit, rebase-or-abort, deploy key (deployments repo only; machine source is read-only)
- [ ] Policies, waves, approval supersession, partial releases

## M5 — Containers & needs
- [ ] `container` renderer: layered OCI image from the package closure + podman systemd unit
- [ ] `image` runtime: pinned digest fetched via Nix
- [ ] `compose` runtime: env file + publish-only override; never parse or generate networks
- [ ] Built-in per-machine Postgres app unit; per-app database/role; generated password
- [ ] `device` needs (gpu, kvm) against reported capabilities
- [ ] Backups for `state.backup` (restic target from placement)
- [ ] `jacquard dev --container`

## M6 — Dashboard
- [ ] `jacquard-api` + HTTP/SSE; `tailscale serve` identity; typed actions, deny by default
- [ ] `web/`: fleet grid, releases + diffs, approvals, audit, app detail

## M7 — Rollback & tailnet
- [ ] Lock-splice rollback per input (port `_previous_locked_node`, `rollback_bundle`)
- [ ] Release rollback
- [ ] `machines discover`, `enroll` (writes `machines.toml`, prints machine-source snippet, installs layer)
- [ ] `public` routes via Funnel; Funnel-only `/hooks/github`
- [ ] Key-expiry + tag-mismatch warnings

## M8 — Hardening
- [ ] Headscale end-to-end VM suite
- [ ] Notification sinks
- [ ] Weft-generated API types (`schema/jacquard.weft`)

## Decisions pending (DESIGN.md §22)
- [ ] Controller host
- [ ] `extendModules` on nix-darwin
- [ ] podman vs docker
- [ ] Tailscale Services availability
- [ ] Postgres major upgrades
- [ ] `lan` exposure level
- [ ] darwin builds when the Mac is offline
