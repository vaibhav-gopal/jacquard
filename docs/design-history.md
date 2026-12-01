# jacquard: design history

Exported from tend's design (`.tend/`) on 2026-12-01, when tend was taken out of this repo. The `.tend/` folder itself stays in git history before that commit. This document holds the design tree with each node's intent and claims, the journal (decisions, missteps, obstacles, pivots, notes), the todos and milestones, and the log of design batches.

## Design tree

### Project-wide claims

- **Carry over what worked in Loom and Silk, drop the rest**
  - Why: Ported from Loom (cd.py, deploy.yml): the bump pipeline, stage guard, regression-only validation and reset-on-push-failure (now applied to the deployments repo), lock-splicing rollback, approvals with supersession and the audit log (in SQLite), always deploying the validated revision, per-host policy; the command registry and safety tiers become typed actions, deny by default; the github_app.py credential broker simplifies to a deploy key. Kept from Silk: typed provisions resolved by the platform (needs), an endpoint declared once and resolved per context (endpoints and placeholders), eval-time validation and dependency ordering (in nix/lib), health declared once and rendered per target, Nix-built images (now the container runtime, a placement choice), a machine-readable manifest driving tools. Dropped: Silk's profiles, scopes, deployment modes, 13 provision types, gateway, compose generation and access groups; Loom's mkHostModule, /etc/loom contracts, nginx + oauth2-proxy, HTML in strings and SSH-from-CI.
- **Three owners: manifest, placement and machine source never mention each other**
  - Why: The app library and the deployer met in the middle: Silk let apps describe host topology (host ports, nginx paths, Docker networks, gateways, per-environment profiles and scopes: dev, compose-dev, compose-prod; self, host, container, gateway, network), and Loom patched it (mkForce on proxy targets, hard-coded generated unit names, a db:5432 resolver assuming an app's compose layout). One fact lived in up to three places, and a port or prefix change needed edits in the app repo, Silk and Loom. Jacquard splits the facts between the project's build and manifest, the deployments repo's placement and the machine source.
- **Small modules, typed actions and no passwords, after Loom's operations**
  - Why: Loom had three god files totalling about 8,300 lines, likely command injection from the dashboard, commands allowed by default, locks that could wedge forever and passwords piped to sudo; and it was one org, NixOS only, pushing over SSH from CI so offline machines missed deploys.
- **Manifests live in the project, not a per-project deployment repo**
  - Why: A manifest changes with the code (a new env var, endpoint or need); in a separate <project>-deployment repo every such change would be a two-repo change plus a lock bump, exactly the Silk/Loom failure. The deployments repo holds only where and how exposed, plus manifests for third-party software, where a separate definition is unavoidable.
- **Apps are separate units, not modules baked into the system build**
  - Why: Loom baked everything into one host build, so every app release was a fleet-repo lock bump and a full host rebuild. As separate units, an app release never touches the machine source or rebuilds the OS, every app has its own generations and instant rollback, and the blast radius of an app change is that app.
- **Rendering happens in Nix only, one renderer per target**
  - Why: The manifest and placement are rendered by jacquard.lib and only there; `jacquard check` evaluates the same library and nothing in Rust re-implements schema or wiring, which directly answers Silk's duplicated definitions.
- **Never generate Docker Compose; compose apps are an escape hatch**
  - Why: Generating compose from Nix produced two merged compose files, five layers of env injection and generated config nobody could debug. Jacquard builds OCI images from the Nix closure for the container runtime, and for existing compose apps only writes an env file and a publish-only override.
- **Native is the default runtime; containers are a placement choice**
  - Why: Nix already gives reproducibility and systemd hardening gives most of the isolation, so native is the default and the only runtime on macOS. Choose container for stronger isolation (untrusted code, CI runners) or to mirror a container-based production; image and compose exist for software you don't build. Switching an app between native and container is a one-line placement change.
- **Pull agents, with push mode kept for bootstrap and recovery**
  - Why: Push-over-SSH from CI meant offline machines missed deploys. Agents long-poll the controller and catch up when they return; laptops are first-class. `deploy --push` runs the same activator and guard over Tailscale SSH for bootstrap, recovery and controller-less use.
- **Compose the layer with extendModules instead of editing the machine source**
  - Why: A NixOS configuration normally has to declare every service it runs, so Jacquard builds nixosConfigurations.<m>.extendModules { modules = [ jacquard.nixosModules.layer ]; }: the dotfiles stay unchanged. On nix-darwin, which manages only the plists it declares, Jacquard's own plists coexist and no extension is needed.
- **Jacquard never writes the machine source; all input bumps go to the deployments repo**
  - Why: Each nixosConfigurations/darwinConfigurations output is consumed as one machine and updating its inputs is the owner's job (in dotfiles, just update and push); Jacquard deploys whatever revision is pushed. App-input and scheduled bumps happen in the deployments repo, a single ordinary flake.
- **The connectivity guard is a transient timer armed before the switch**
  - Why: systemd-run --on-active=<window> arms a timer that sets the system profile back and switches to it; after the switch the deployer opens a fresh connection (the agent: reaches the controller's ping) and stops the timer. The window starts before the switch, so it must cover it: a slow switch fails safe, rolled back and reported. The push-mode guard is reused unchanged by the agent.
- **Push mode copies closures with nix copy --no-check-sigs**
  - Why: As deploy-rs does: the operator built the closure and connects as root, whom the target's store trusts. Agents use the signed fleet cache instead.
- **Secrets use the age CLI from the app's closure, not a jacquard-secrets crate**
  - Why: The activator decrypts with /etc/ssh/ssh_host_ed25519_key into /run/jacquard/secrets/<app>/<need> (root, 0400, dir 0700), and units load them with LoadCredential=, so {needs.<n>.path} is /run/credentials/<unit>/<n>. The jacquard-secrets crate (and a separate jacquard-dev crate) from the original layout are not needed.
- **Sync, small HTTP and bundled SQLite**
  - Why: tiny_http (a thread per request) on the controller, ureq without TLS on the agent since the tailnet encrypts, and rusqlite bundled; the audit log is append-only, enforced by triggers.
- **Agents are identified by Tailscale WhoIs, not tokens**
  - Why: The controller asks tailscaled who is connecting; identity is a trait, so a static source-IP allowlist (--allow m=ip) covers networks without a tailnet (the VM test).
- **A failed path is never retried until a release changes it**
  - Why: The agent marks a path failed before activation and clears it on success, so a crash mid-switch can't loop; unchanged units are no-ops. The agent unit has restartIfChanged = false and exits after a successful switch so systemd restarts it from the new generation.
- **Tailscale-native inside the fleet: identity (WhoIs), transport (MagicDNS names, Tailscale SSH for push and bootstrap), builders, the cache and personal routes come from the tailnet, and there are no agent tokens. People outside the tailnet reach only scoped and public routes, through Cloudflare (one Tunnel per machine, an Access application per scoped host), which Jacquard configures from placement; nothing listens on a public port.**
  - Why: The access tiers put Cloudflare in front of everyone who isn't the owner; the fleet's own identity and transport stay on the tailnet.
- **M5 to M8 parked, unscheduled (2026-11-16)**
  - Why: The user's decision in a hub session: containers, the dashboard, edge and hardening (M5–M8) don't block the main path across the projects, so they're parked, unscheduled, and no worker takes them up until the user picks them back up. Nothing is dropped.
- **The gpu-need fork: a need names the capabilities it requires (option 1); Alfred goes to L3 on vgwsl2 after its #lib move**
  - Why: The user, 2026-11-22, in the hub session: (1) On the gpu-need fork (Deployments / Devices), option 1: a deployment's GPU need names the capabilities a machine must have (e.g. gpu:cuda), matched against each machine's capabilities from its machine source's export (todo 01a1c2a8..1962). This unblocks todo 01a1ed11; a Jacquard session settles the fork with `decide` citing this entry. (2) Go for Jacquard's first app at L3: Alfred's flake (packages.<system>.alfred-server and a jacquardApps.alfred manifest, todo 01a10e59-ec07) once Alfred's #lib round is merged, then placing Alfred on vgwsl2 and deploying (01a10e59-ec22), after the user's one-time `tailscale up` on vgwsl2 (01a10e59-ebec).
- **Jacquard moves to MIT and opens to contributions**
  - Why: The user chose MIT for Jacquard (and tend and thalam) on 2026-11-23, and asked that Jacquard welcome strangers: a README for someone new, CONTRIBUTING.md, PRs welcome. The license is the baseline's: an `mit` combo is asked of vg-paradigms (graft 01a207a7), and extends.toml then picks it; contributions open is extends.toml's `contributions = "open"`, which needs a public repo and brings the baseline's contribution terms, sign-off checks and CI with it.

### Jacquard (area, building)

An app manifest for Nix: the app's own flake says how it runs (jacquardApps.<name>, plain data), Clan says where, and Jacquard turns one into the other: the manifest's schema and validation (`jacquard check`), local runs (`jacquard dev`), the systemd renderer, port allocation, and (phase 2) a Clan service built from a manifest.

Code: `{"kind":"path","value":".claude/**"}`, `{"kind":"path","value":".gitattributes"}`, `{"kind":"path","value":".gitignore"}`, `{"kind":"path","value":".mcp.json"}`, `{"kind":"path","value":".tend/**"}`, `{"kind":"path","value":"AGENTS.md"}`, `{"kind":"path","value":"CHANGELOG.md"}`, `{"kind":"path","value":"CLAUDE.md"}`, `{"kind":"path","value":"Cargo.lock"}`, `{"kind":"path","value":"Cargo.toml"}`, `{"kind":"path","value":"DESIGN.md"}`, `{"kind":"path","value":"README.md"}`, `{"kind":"path","value":"clippy.toml"}`, `{"kind":"path","value":"flake.lock"}`, `{"kind":"path","value":"flake.nix"}`, `{"kind":"path","value":"justfile"}`, `{"kind":"path","value":"rust-toolchain.toml"}`, `{"kind":"path","value":"rustfmt.toml"}`

- **Every fact has exactly one owner (the project's build, the app manifest, the placement, the machine source, Jacquard), and nobody reaches into another owner's internals; the contracts are separate, versioned and validated, and changing one never requires editing another.**
- **Jacquard reads exactly two flakes and they stay independent: the machine source is read-only to Jacquard, and the deployments repo is the only flake whose lock it writes. A release is an immutable (machine source rev, deployments rev) pair with its evaluated plan and build results, so pushing dotfiles redeploys machines and pushing deployments redeploys apps, without either waiting on the other.**
- **A machine's units are system (its NixOS or darwin configuration), home or home:<user> (standalone home-manager, only for machines without a system config), agent, and app:<name> (one app's rendered units); each has its own generations and rollback.**
- **Destinations are NixOS, NixOS-WSL, nix-darwin and standalone Nix on any systemd Linux or macOS: apps need only Nix, an init system Jacquard can drive (systemd or launchd) and the agent, not NixOS; non-NixOS machines get a home system unit only (system-manager later), and macOS runs native apps only.**
- **Out of scope: native Windows (left to vg-dotfiles; Windows takes part via NixOS-WSL and the CLI runs natively), Linux without systemd, managed container platforms (Kubernetes, Fly, Cloud Run), scheduling or bin-packing (placement is declared, not computed), modelling or generating container networks, and being a CI system for projects.**
- **Git is the authority: only committed revisions of the sources are deployed, and only what is built from a Nix flake (prebuilt images are pinned and fetched through Nix).**
- **Every activation is verified and automatically reversible, including network-breaking ones; rollbacks are releases: audited, gated, verified.**
- **Processes are spawned with argv arrays, never through shell strings; actions are typed, deny by default, each with a timeout and cancellation, and locks release on cancel.**
- **No passwords: the agent runs as root and drops privileges per unit; nothing pipes to sudo.**
- **Tailscale-native: identity (WhoIs), transport (MagicDNS names, Tailscale SSH for push and bootstrap), ingress and access control all come from the tailnet; there are no agent tokens, and builders and the cache are protected by tailnet policy.**
- **Small footprint: one binary, SQLite, a Nix library; Jacquard's flake takes only nixpkgs and crane, the deployments repo depends on Jacquard, and Jacquard and app projects depend on nothing of the user's.**
- **Destinations are NixOS, NixOS-WSL, nix-darwin and standalone Nix on any systemd Linux or macOS: apps need only Nix, an init system Jacquard can drive (systemd or launchd) and the agent, not NixOS. NixOS, NixOS-WSL and nix-darwin deploy their full system; other systemd Linux machines (Ubuntu, Debian, Raspberry Pi OS, Ubuntu-on-WSL, a VPS) and macOS with Nix only get a home unit (system-manager later); macOS runs native apps only.**
- **Workspace lints deny unsafe code and warn on unwrap and printing**
  - Why: Cargo.toml's workspace lints deny unsafe_code and warn on unwrap_used, print_stdout/print_stderr, dbg_macro and todo; CI runs clippy with warnings denied. Edition 2024 with MSRV 1.85; the dev toolchain is pinned to 1.98.1 in rust-toolchain.toml.
- **MSRV 1.89 for rusqlite 0.41**
  - Why: rusqlite 0.41 (libsqlite3-sys 0.39) requires Rust 1.89. Jacquard isn't published as a crate, and every build uses a newer compiler (rust-toolchain.toml pins 1.98; crane builds with nixpkgs' rustc, 1.95 today), so the MSRV moved up instead of holding rusqlite back. 1.89 also allows let-chains, which clippy now prefers.
- **MSRV 1.89, which rusqlite 0.43 fits**
  - Why: rusqlite 0.41 moved the MSRV to 1.89. Moving to 0.43 (libsqlite3-sys 0.40) didn't raise it: cargo's MSRV-aware resolver locked both as 'Rust 1.89 compatible' without flagging either one. Jacquard isn't published, and every build uses a newer compiler (rust-toolchain.toml pins 1.98; crane uses nixpkgs' rustc). 1.89 also allows let-chains, which clippy prefers. Not built under 1.89 itself: that would need a second toolchain installed.
- **Jacquard's Nix checks need `nix`; a machine without Nix skips them**
  - Why: The user decided on 2026-11-22: every Nix check (nix flake check, lib-tests, lib-tests-nixos, lib-tests-apps and the VM tests push-deploy, pull-deploy, app-deploy) declares needs = ["nix"], so a machine without Nix (vghydra's Windows side, where the commit hook couldn't run them) skips them instead of failing; a later tend round makes Windows hosts with a NixOS-WSL distro run them there. `nix` is in the estate's capability vocabulary (vg-dotfiles exports it on every host using only vocabulary ids; thalam's note 01a1c20b). The VM tests also need KVM, but the vocabulary has no `kvm` yet (vg-dotfiles' graft 01a1c1db-427e asks vg-paradigms for it), so a `kvm` need would match no machine; their KVM need stays in their notes until the id exists. The earlier claim that the VM tests already declare kvm was wrong: they only said so in notes.
- **Jacquard becomes an app manifest for Nix, deployed through Clan; everything else is deleted**
  - Why: The user's decision of 2026-11-23. Their bottom line is that other people adopt their work, and they don't want to reinvent the wheel: Clan (clan.lol) already does machines, placement (its inventory), deploys (`clan machines update`), secrets (vars and generators) and networking. What Clan lacks is an app-author-owned, plain-data manifest: its services are Nix modules. So Jacquard keeps only that: the manifest (`jacquardApps.<name>` in the app's own flake: processes, port placeholders, state, health, needs such as secrets, routes), its validator (`jacquard check`), `jacquard dev` and the dev renderer, the systemd renderer (manifest to unit), and port allocation as a pure Nix function. Deleted: the controller, the agent, activation and the connectivity guard, the API and Weft, the dashboard, the git and Tailscale crates, deploy/drift/place/plan and the placement repo (placement.toml, mkDeployments, machine sources, the layer module), the launchd, container, image and compose renderers, devices, backups and Postgres (apps carry their own database setup), and the VM tests of all that. Phase 2, from the hub session's Clan investigation the same day: `jacquard.lib.mkClanService`, a Nix function an app's flake uses as `clan.modules.<app> = jacquard.lib.mkClanService self.jacquardApps.<app>`, placed by Clan's inventory; it maps secret needs to Clan vars generators, state to clan.core.state and routes to the `endpoints.hosts` export (Clan's pki and DNS). Clan's `webapps` service is a desktop-launcher generator, not a competitor. It supersedes the earlier trim round's design of the same day (its own module plus deploy-rs, agenix and Postgres; proposals 01a20779, 01a2077b, 01a2077d, withdrawn).
- **Every fact has exactly one owner: the app's project owns how it's built (packages) and how it runs (its manifest); the operator, through Clan, owns machines, placement, secrets' values, networking and deploys; Jacquard owns the manifest's schema and validation, rendering a manifest for a target, and port allocation. Nobody reaches into another owner's internals; the manifest is versioned and validated.**
  - Why: The user's decision of 2026-11-23: Clan already does machines, placement (its inventory), deploys, secrets and networking, so Jacquard keeps only the manifest Clan lacks, and reinventing the rest would keep others from adopting the work.
- **Out of scope: machines, placement, deploys, rollbacks, secrets storage and networking (Clan's); containers, compose files and prebuilt images; managing databases (apps set up their own); scheduling or bin-packing (placement is declared); being a CI system for projects.**
  - Why: The user's decision of 2026-11-23 to build on Clan, and to drop Postgres needs and the container runtimes.
- **Processes are spawned with argv arrays, never through shell strings, each with a timeout.**
  - Why: The actions, locks and cancellation it also spoke of were the controller's; the argv rule still holds for `check` and `dev` (jacquard-nix's process runner).
- **Small footprint: a Nix library and one small binary (check, dev); Jacquard's flake takes only nixpkgs and crane, and an app project needs nothing of Jacquard's to publish a manifest.**
  - Why: SQLite and the deployments repo went with the controller and placement (the user's decision of 2026-11-23); Cargo.lock went from 78 packages to 37.
- **Apps run as systemd services on the NixOS machines Clan manages; `jacquard dev` runs them on any Linux or macOS machine with Nix. A manifest's platforms say which operating systems the app is built for.**
  - Why: launchd, standalone-Nix destinations and the agent were removed (the user's decision of 2026-11-23); the Clan service renders systemd units into a machine's NixOS configuration.
- **MSRV 1.89 (let-chains)**
  - Why: rusqlite, which set it, went with the controller; let-chains still need 1.88+, and 1.89 is what the workspace declares.

#### Nix library (area, building)

jacquard.lib: the one implementation of the app manifest's schema and validation, placeholders, port allocation and the renderers (systemd, dev), in pure Nix; phase 2 adds mkClanService on top.

Code: `{"kind":"path","value":"nix/lib/default.nix"}`

- **Manifest and wiring logic lives in nix/lib only; nothing in Rust re-implements schema or wiring logic, and `jacquard check` is an evaluation of this library. Only Jacquard sees both a manifest and a placement, so it is the only place networking and wiring are decided.**
- **All placeholders resolve at evaluation time (ports from jacquard.lock, secrets as file paths); the only exception is {needs.<n>.value}, read by a wrapper at process start.**

##### Machine source (component, retired)

Reads a machine source's nixosConfigurations, darwinConfigurations and homeConfigurations as it is (the dotfiles repo: vgkraken, vgnixmini as nixos, vgwsl2 as nixos-wsl, vgmacbook as darwin), and derives each machine's platform, address, units and policy for the plan.

Code: `{"kind":"path","value":"nix/lib/machines.nix"}`, `{"kind":"symbol","value":"nix/lib/machines.nix#machineCapabilities"}`

- **Sources stay untouched: Jacquard adapts to how a machine source is laid out (dotfiles composes path: subflakes per platform, invisible to Jacquard), never requires restructuring it, and never writes to it; updating its inputs is the owner's job.**
- **Platform is detected from the config (darwin; nixos-wsl when config.wsl.enable; else nixos); the address defaults to the MagicDNS name; a homeConfigurations entry <m> or <user>@<m> (unit home or home:<user>) for a machine with a system config is embedded: listed with no drvPath, never evaluated or activated on its own; a machine with only home configurations is standalone; every unit records its attr path.**
- **Machines are evaluated one nix eval each, so a machine that fails to evaluate is reported on its own and the rest of the plan stands; overrides (machines.<m> = { address, exclude, policy }) come from jacquard.toml in the deployments repo, never the machine source.**

##### App manifest (component, done)

Schema v1 of the app manifest a project publishes as jacquardApps.<name>: processes, named endpoints, needs, state, routes and platforms, plus the placeholders that carry everything environment-specific. That is the entire contract; everything else is Jacquard's job.

Code: `{"kind":"path","value":"nix/lib/manifest.nix"}`

- **The manifest is data, not code: a project imports no Jacquard library to be deployable, and the manifest lives in the project, changing with its code.**
- **It describes running, not building (packages are named from the project's own packages.<system> and built per machine system), never decides containerization (a process description already runs natively or in a container), and never contains port numbers, hosts, URLs of other things, machines, exposure or other apps' internals.**
- **A process declares a package (or, for non-Nix software, a pinned image by ref and digest, runnable only by the container runtime), a command, env, listen endpoints (http or tcp; Jacquard assigns the port), health (an http path on an endpoint, a tcp endpoint, or a command), an optional schedule (a timer job instead of a service) and after ordering within the app. needs are postgres, secret (bound at placement), app (another app's route) or device (gpu, kvm); state.backup marks persistent state; routes name a <process>.<endpoint>, whether they run under a URL prefix (supported or root-only) and websockets. An existing compose app replaces processes with compose { file relative to the project flake, env, listen with the service and its container-internal port }.**
- **Placeholders: {listen.<e>.port|host|addr} (the assigned port; 127.0.0.1 natively, 0.0.0.0 in a container; host:port), {state}, {needs.<n>.url} (a Postgres URL, or another app's route URL: loopback on the same machine, tailnet URL otherwise), {needs.<n>.host|port|database|user|passwordFile}, {needs.<n>.path} (a secret as a file, preferred), {needs.<n>.value} (a secret's contents injected at start, never in the store; env only), {route.<r>.url|prefix} (the app's own external URL and prefix, for OAuth callbacks), {app.name}, {machine.name}. An unknown placeholder, or a reference to an undeclared need or endpoint, is an error at `jacquard check` time.**
- **A route may declare admin = true (it serves an admin page or has its own login); the manifest still never names an exposure, a host or a tier.**
  - Why: Admin pages are scoped, never public; that rule needs a fact only the app has, while placement decides the tier.
- **A manifest may declare params.<p> = { default; description?; } and use {param.<p>} in commands and env; placement may set [apps.<key>.params] for declared names only, and `jacquard check` refuses undeclared names and non-string values. Params are the only way placement shapes a process.**
  - Why: One manifest can then serve the same software tuned per machine (a model server's flags per GPU) while the manifest still owns what can vary and placement only picks values, so neither reaches into the other (manyhands' question, graft 01a10e59-e49c).
- **Per-placement tuning is declared params, not free overrides**
  - Why: manyhands asked whether placement may pass extra arguments or env. Free overrides (placement appending flags or env) would let placement reach into how an app runs, the Silk/Loom failure the three-owner model exists to prevent, and would break silently when the app renames a flag. One manifest per hardware variant keeps the split but duplicates the app for every machine. Declared params do both: the manifest names what may vary and its default, placement sets values, and an unknown name fails at check time.
- **A process declares a package (a name in the project's own packages), a command, env, listen endpoints (http or tcp; Jacquard assigns the port), health (an http path on an endpoint, a tcp endpoint, or a command), an optional schedule (a timer job instead of a service) and after ordering within the app. needs are secret (bound where the app is placed) or app (another app's route); state (optionally state.backup) marks persistent state; routes name a <process>.<endpoint>, whether they run under a URL prefix (supported or root-only) and websockets; params are values placement may set.**
  - Why: The user's decision of 2026-11-23: Jacquard keeps only the manifest Clan lacks. Postgres needs are dropped (apps carry their own database setup); pinned images, compose apps and device needs went with the container, compose and device machinery. Secrets stay a need because phase 2 maps them to Clan vars; state.backup stays as data for clan.core.state. Alfred's manifest uses only what remains.
- **Placeholders: {listen.<e>.port|host|addr} (the assigned loopback port, 127.0.0.1, host:port), {state} (a stateful manifest's state directory), {cache} (every app's cache directory: kept across restarts and deploys, never backed up), {needs.<n>.path} (a secret's file), {needs.<n>.value} (a secret's contents, read at start by a wrapper; env only), {needs.<n>.url} (another app's route URL), {route.<r>.url|prefix} (the app's own route), {app.name}, {machine.name}, {param.<n>}. An unknown placeholder, or one naming an undeclared need, endpoint, route or param, is an error at `jacquard check` time.**
  - Why: The remodel of 2026-11-23 removed the Postgres need placeholders and the container bind host; {cache} came from Alfred's graft 01a20224 (Tectonic and Typst package caches out of the backed-up state).
- **{cache} is every app's placeholder, not a manifest field**
  - Why: An app gets {cache} without declaring anything (unlike {state}, which needs state = { ... }), and the systemd renderer gives every service a CacheDirectory. Declaring it would add a field whose only effect is making the placeholder valid, and an empty cache directory costs nothing. Path: /var/cache/jacquard/<app> (with DynamicUser, /var/cache/private/jacquard/<app>, the same shape as state). Not in clan.core.state, so Clan's backups skip it. For Alfred's graft 01a20224 (XDG_CACHE_HOME = "{cache}").
- **A need may say optional = true: a placement may leave it unbound, and its placeholders ({needs.<n>.path|value|url}) are then empty strings; a required need is always bound, or rendering fails. Whether to bind an optional need is placement's, never conditional on a param in the manifest**
  - Why: Alfred reads its owner secret only under params.auth = tailnet, so a pairing placement had to provide a secret it never reads (graft 01a20667). Tying a need to param values would put placement logic into the manifest; the operator who sets the param also turns the need off.
- **No runtimes field: Jacquard runs no containers**
  - Why: Alfred asked for runtimes = [ "native" ] so a container placement with tailnet auth would fail at check time (graft 01a20667). Since the remodel of 2026-11-23 every app runs as a native systemd service on 127.0.0.1 (mkClanService) or a native process (jacquard dev); there is no container runtime to refuse, so the field would check nothing. If a runtime ever comes back, the manifest stating which it supports is the way, like platforms.

##### Deployments (component, retired)

mkDeployments: reads the deployments repo (vg-deployments) and wires each placed app into per-machine app derivations.

Code: `{"kind":"path","value":"nix/lib/deployments.nix"}`

- **The deployments repo holds flake.nix (inputs nixpkgs, jacquard and one input per app project; outputs.jacquard = jacquard.lib.mkDeployments { inherit inputs; root = ./.; }), placement.toml, machines.toml (system, host age key and capabilities, written by enrollment), apps/ (manifests for third-party software), secrets/*.age (encrypted to the owner and the machines that need them), the committed jacquard.lock, and an optional jacquard.toml (machine-source location and per-machine overrides).**
- **placement.toml decides, per [apps.<key>]: source (a flake input; the manifest defaults to jacquardApps.<key>, or app = "<name>" to place one manifest twice), machine, runtime (native or container; image and compose apps are always containers), policy (auto, approve, manual), each route's expose and host (or via = service|path), and needs bound to secrets (secret = <stem>, default <app>-<need>) or app placements; plus [tailnet] domain. It never says how an app works inside and refers to machines by name only, never importing the machine source. Hand-editing it is as valid as `jacquard place`.**
- **Port assignments are stable and reviewable in git: jacquard.lock is JSON { version, range, ports.<machine>."<app>.<proc>.<endpoint>" } in 41000-41999, written by `jacquard check --fix-lock`, only read by Nix, and an existing assignment is never renumbered.**
- **Exposure: local is loopback only (reachable by other apps on the machine through needs); tailnet is https://<host>.<tailnet>.ts.net through Tailscale Services (one hostname per app, so apps run at /), falling back to https://<machine>.<tailnet>.ts.net/<host> only when the route's prefix is supported; public is the same through Funnel, only if the machine's policy allows it.**
- **App-to-app calls go through app needs: loopback on the same machine, the target's tailnet URL otherwise, so the consuming code is identical; Jacquard checks the target exists, exposes that route and is reachable at the needed exposure, and orders startup. The traffic that really occurs is ingress, an app to its own database, and occasionally one app calling another: no queues, meshes or multi-tier networks.**
- **Placement-time checks: container-only apps can't be placed on macOS, a manifest's platforms must include the machine's, and an ARM Linux machine needs an aarch64-linux builder (emulation on an x86 builder, or the machine builds its own closure).**
- **state is /var/lib/jacquard/<app> on Linux and /Library/Application Support/jacquard/<app> on macOS; secrets are decrypted by the agent with the machine's host key into /run/jacquard/secrets/<app>/<name> (tmpfs, 0400).**
- **Exposure is one of four levels per route, set in placement: local (loopback only, reachable by other apps on the machine through needs; not a tier), personal (only the owner: reachable over the tailnet only, at https://<host>.<tailnet>.ts.net through Tailscale Services and, when placement sets a personal domain, at https://<host>.<personal domain> such as <host>.me.vaibhavgopal.dev, with no public DNS record and no tunnel), scoped (chosen people: https://<host>.<domain> through the machine's Cloudflare Tunnel, behind its own Cloudflare Access application and policy) and public (anyone: https://<host>.<domain> through the Tunnel, no Access). Every exposed route is in exactly one tier; the portfolio at the domain's root is on Cloudflare Pages, outside Jacquard.**
  - Why: The domain's three access tiers (public, scoped, personal), with local kept for app-to-app use only. Funnel is replaced by the Tunnel for public routes: one edge in front of everything outside the tailnet gives public and scoped the same path, and Funnel has no per-app access control.
- **Nothing Jacquard runs is reachable from the internet except through Cloudflare (a Tunnel: outbound only, no open ports), and SSH and RDP never are without Access in front: a tcp endpoint, and any machine service such as sshd, can be scoped or personal, never public.**
  - Why: Never expose SSH or RDP directly to the internet; Access or the tailnet always sits in front.
- **A route whose manifest says it has an admin page or its own login (routes.<r>.admin = true) can't be public: placement must make it scoped or personal, and `jacquard check` refuses otherwise.**
  - Why: Anything with an admin page or its own login is scoped, never public. Only the app knows it has one, so the manifest says so (a fact about the app, not about where it runs) and placement is checked against it.
- **A scoped route names who may use it: one or more access groups declared once in placement ([access.<group>]: a GitHub organization, optionally narrowed to teams, so membership grants and revokes everything; email addresses or domains; whether one-time PIN is allowed for them), and optionally the names of Access service tokens for machine clients. Placement holds names only: the GitHub OAuth app, its client secret and the service tokens' secrets stay in the Cloudflare dashboard.**
  - Why: Scoped access is by GitHub org/team (one-time PIN as the fallback for people without GitHub), with service tokens for machine clients; secrets never live in the design or the repo.
- **placement.toml decides, per [apps.<key>]: source (a flake input; the manifest defaults to jacquardApps.<key>, or app = "<name>" to place one manifest twice), machine, runtime (native or container; image and compose apps are always containers), policy (auto, approve, manual), each route's expose (local, personal, scoped, public), host (or via = service|path for personal), access groups and service tokens (scoped), and needs bound to secrets (secret = <stem>, default <app>-<need>) or app placements; plus [tailnet] domain, [edge] (the Cloudflare zone, e.g. vaibhavgopal.dev, and the Zero Trust team), [personal] domain (e.g. me.vaibhavgopal.dev), [access.<group>] and [machines.<m>.routes.<r>] for machine services (sshd, RDP) exposed scoped or personal. It never says how an app works inside and refers to machines by name only, never importing the machine source. Hand-editing it is as valid as `jacquard place`.**
  - Why: The tiers, access groups and edge settings are where-and-how-exposed facts, which placement owns.
- **App-to-app needs across machines resolve over the tailnet (the target route's Tailscale Service) whatever the target's tier, so an app never goes out to Cloudflare to reach another app; that path is reachable by the owner only, so it never widens a route's audience.**
  - Why: Keeps the consuming code identical and needs no service token for fleet-internal calls.
- **Four exposure levels (local, personal, scoped, public) replace local, tailnet and public-through-Funnel**
  - Why: personal is the old tailnet level plus an optional own-domain name; public moves from Funnel to the machine's Cloudflare Tunnel; scoped is new, Tunnel plus an Access application. local stays as the not-exposed level apps reach each other on. Funnel is dropped rather than kept beside the Tunnel: it has no per-app access control, so it could only ever serve public, and two public paths would be two things to secure.
- **Machine capabilities come from thalam's estate export, not from machines.toml**
  - Why: The user decided this on 2026-11-09, answering vg-paradigms' graft 01a19a4d-6e7b-713c-99d1-d9b3d6243296. Capabilities (a GPU, KVM, an FPGA board) are L2's fact: each machine's declaration says what it has, and thalam's estate export publishes them in the estate's capability vocabulary. Jacquard's placement checks (device needs such as gpu and kvm) and tend's check placement (needs = ["kvm"]) read them from that one owner, so a machine gaining or losing a GPU changes one declaration and both placers see it. Enrollment stops writing capabilities into machines.toml, which keeps what is Jacquard's alone (the host age key, per-machine overrides); a capability only known at enrollment goes into the machine's declaration in vg-dotfiles instead.  This goes against claim 01a10afe-f5e3-7798-a5ba-39b9774f48af (on Jacquard / Nix library / Deployments: machines.toml holds 'system, host age key and capabilities, written by enrollment'), and against the intents of Jacquard / CLI / Enrollment (collects capabilities into machines.toml) and Jacquard / Nix library / Deployments / Devices (validated against the machine's reported capabilities). The user notes that thalam was thought of after that claim was written. The claim must be rewritten or retired, and those intents updated, by Jacquard's own session: a hub session records the decision and the todo only.
- **The deployments repo holds flake.nix (inputs nixpkgs, jacquard and one input per app project; outputs.jacquard = jacquard.lib.mkDeployments { inherit inputs; root = ./.; }), placement.toml, machines.toml (each machine's system and host age key, written by enrollment, and [builders]), apps/ (manifests for third-party software), secrets/*.age (encrypted to the owner and the machines that need them), the committed jacquard.lock, and an optional jacquard.toml (machine-source location and per-machine overrides). A machine's capabilities are never in it: they are the machine source's.**
  - Why: The user's decision of 2026-11-09 (claim 01a1c2a8-9f65-7538-bff1-ec1f42d9efbe, answering vg-paradigms' graft 01a19a4d-6e7b): capabilities are L2's fact, so machines.toml keeps only what is Jacquard's. `system` is left as it was: whether it too is read from the machine source is not part of that decision.
- **A machine's capabilities are read where thalam reads them: the machine source's own export, `estate.<host>.capabilities`, a sorted list of ids in the estate's capability vocabulary (no `estate` output, or no entry for a host, states none). Whatever evaluates placement with the machine source at hand passes them to mkDeployments as data, as `jacquard check --machines` already passes machine names (machineErrors): `jacquard check --machines`, and the controller's release evaluation, since a release is a (machine source rev, deployments rev) pair. Device needs are checked against them only there; `jacquard check` without a machine source says those checks didn't run.**
  - Why: Jacquard reads exactly two flakes and depends on nothing of the user's. thalam's published export (export.json in the estate repo) would be a third input and a dependency on thalam; the machine source's `estate` output is L2's export itself, the one thalam republishes (thalam's claim 01a1c354-ae90-72d7-8252-7e00523543fd), so Jacquard's placement and tend's check placement read the same fact from its one owner. Passing the list as data keeps the two flakes independent: neither imports the other.
- **Jacquard doesn't read the capability vocabulary (the estate repo is neither of its two flakes): a capability a need asks for that the machine doesn't state fails placement, listing what the machine does state, whether the vocabulary lacks the id or only the machine does. Whether an id is in the vocabulary is checked where the vocabulary lives, by thalam's check.**
  - Why: The vocabulary has one owner, the estate repo (thalam's Model); reading it, or keeping a copy, would be a third input or a second owner. Refusing by what the machine states gives a misspelt id the same failure at the same moment.

###### Postgres (feature, retired)

A Jacquard-managed Postgres per machine, itself an app unit created on first use, with one database and role per app and a generated, encrypted password exposed as passwordFile; it works the same on every platform because it doesn't depend on the machine's system config.

###### Devices (feature, retired)

device needs (gpu, kvm) checked against the capabilities the machine source exports for the machine (estate.<host>.capabilities), and passed through (/dev/kvm, GPU devices) to native services or containers on Linux.

Code: `{"kind":"symbol","value":"nix/lib/deployments.nix#capabilityErrors"}`

- **A device need reaches a hardened native unit: DevicePolicy=closed with DeviceAllow for the device's nodes and SupplementaryGroups for the groups that own them (gpu: DRM, /dev/kfd, /dev/dxg, render and video; kvm: /dev/kvm, kvm). Nodes a machine lacks are skipped, so one rendering serves NixOS and NixOS-WSL; driver libraries are the machine source's.**
  - Why: manyhands runs CUDA roles on vgwsl2 (NixOS-WSL, /dev/dxg) and Vulkan roles on NixOS (/dev/dri) from hardened units with dynamic users, which are in none of the owning groups (graft 01a10e59-e48c).
- **What a gpu device need asks of the machine's capabilities**
  - Why: `kvm` meets the vocabulary one to one (a device need `kvm` needs the capability `kvm`). `gpu` doesn't: the estate vocabulary has no `gpu`, and machines state the API their driver turns on (vulkan and opencl with an AMD or NVIDIA driver, tenstorrent; cuda and rocm are ids nobody states yet). manyhands' roles are the users today: CUDA on vgwsl2 (NixOS-WSL, /dev/dxg), Vulkan on NixOS (graft 01a10e59-e48c). The agent's recommendation is option 1: the app knows the API it uses, Jacquard keeps no mapping, and a Vulkan app can't land on a CUDA-only machine.
- **kvm needs are checked against the machine source's capabilities wherever placement is evaluated with it: check --machines, plan and deploy with --deployments, and the controller, which refuses the release**
  - Why: mkDeployments exports capabilityErrors caps beside machineErrors (caps from jacquard.lib.machineCapabilities: estate.<host>.capabilities, no configuration evaluated); the kvm check leaves `errors`, gpu keeps its machines.toml check until todo 01a1ed11. jacquard-nix's Deployments takes the machine source (machine_source(lib_flake, locked ref)) and passes it to its eval: `errors` adds the failures and `units` throws while any fails, so the controller's poll and plan/deploy with --deployments refuse the same way an invalid placement already does (mkDeployments' `checked`). plan and deploy are included because they evaluate placement with the machine source at hand, which is what the claim on Deployments names as the condition. A deployments repo whose Jacquard input predates capabilityErrors: the controller's eval falls back to [] (that input still checks every device need against machines.toml in `errors`, so nothing goes unchecked); check --machines says to update the input, as it does for machineErrors.
- **What a gpu device need asks of the machine's capabilities: The need names its capabilities**
  - Why: The user chose option 1 on 2026-11-22 in the hub session (claim 01a201db-6051): a gpu need names the capabilities a machine must have, matched against the machine source's estate.<host>.capabilities. Implementing it is todo 01a1ed11-889d..714b, now unblocked by this and by todo 01a1c2a8..1962.

###### Backups (feature, retired)

A built-in scheduled backup job per app with state.backup, to the target set in placement.toml (restic to a tailnet machine, or external storage).

##### Renderers (component, done)

Render an app's manifest for one target: systemd (its units and meta: units to start, health probes and their grace, routes) and dev (the process list `jacquard dev` runs). A renderer takes an instance (app, machine, manifest, packages, placeholder context, secrets as paths on the machine) from its caller: `jacquard dev`, or phase 2's Clan service.

Code: `{"kind":"path","value":"nix/renderers/common.nix"}`

- **Nothing listens on a routable interface except the ingress: processes bind 127.0.0.1:<assigned> natively, containers bind 0.0.0.0:<assigned> inside and publish to 127.0.0.1:<assigned> on the host; with native runtime and local exposure Jacquard may bind a unix socket instead, invisible to apps using {listen.<e>.addr}.**

###### systemd (feature, done)

The native runtime on Linux, and the core of phase 2's Clan service: a hardened systemd service per process (dynamic user, StateDirectory, ProtectSystem=strict, PrivateDevices, PrivateTmp, NoNewPrivileges, loopback-only binds limited to its assigned ports), a timer for a scheduled process, secrets through LoadCredential from where the machine keeps them, and health probes rendered in Nix (curl, nc, or the command as the app's user via systemd-run).

Code: `{"kind":"path","value":"nix/renderers/systemd.nix"}`

- **{cache} is CacheDirectory=jacquard/<app> (mode 0700) on every service of the app and on its command probes: /var/cache/jacquard/<app>, under /var/cache/private with DynamicUser; it survives restarts and deploys and is never registered with clan.core.state**
  - Why: A cache the app can download again (TeX and Typst packages) shouldn't fill every backup, and PrivateTmp would lose it at each restart (a slow first compile every time). systemd keeps a CacheDirectory across stops; only state is backed up.

###### launchd (feature, retired)

The native runtime on macOS: a launchd daemon per process running as a dedicated service user (pure-eval tested only: no after ordering, no darwin app activation yet).

Code: `{"kind":"path","value":"nix/renderers/launchd.nix"}`

###### dev (feature, done)

The process list `jacquard dev` runs locally from a project directory.

Code: `{"kind":"path","value":"nix/renderers/dev.nix"}`

###### container (feature, retired)

A layered OCI image built from the package's own Nix closure (no Dockerfile) with the process's command and env, run under podman from a systemd unit with the state directory and secrets bind-mounted and assigned ports published to loopback.

Code: `{"kind":"path","value":"nix/renderers/container.nix"}`

###### image (feature, retired)

Non-Nix software as a pinned image fetched through Nix by digest (so cached and signed in the fleet cache), run like the container runtime.

###### compose (feature, retired)

An existing compose app run with podman compose (or docker compose), project name <app>, a generated env file, and an override that only publishes declared listen ports to loopback.

Code: `{"kind":"path","value":"nix/renderers/compose.nix"}`

- **The compose file is the app's own business: Jacquard never reads, generates or models its networks, and only connects its edges.**

##### Ports (component, done)

jacquard.lib.allocatePorts: a pure, deterministic function from one machine's app endpoints (and an optional committed lock of pins) to loopback ports from a range; jacquard.lib.appEndpoints lists the endpoints. PENDING on Clan's exports: Clan has no port allocation and its `endpoints.hosts` export carries no port today; if an optional port lands there, allocation may move to Clan and this goes.

Code: `{"kind":"path","value":"nix/lib/ports.nix"}`

- **Allocation is a pure Nix function of the endpoints and the lock: a pinned endpoint keeps its port, new endpoints take the lowest free ports in sorted order, pins for endpoints that are gone are dropped, and an exhausted range or a port pinned twice fails evaluation.**
  - Why: The hub session's Clan investigation (2026-11-23): mkClanService renders units inside a machine's NixOS evaluation, so ports must come from Nix, not from a Rust tool writing a lock; a committed lock keeps running apps from being renumbered when another app is added. Replaces jacquard-nix's PortLock (Rust), removed with `check --fix-lock`.

##### Clan service (component, building)

jacquard.lib.mkClanService { flake; app; }: an app's manifest as a clan.service module the app's own flake exports (clan.modules.<app>), placed with Clan's inventory (module.input) and no module code. Per machine it renders the systemd renderer's units into the NixOS configuration and wires in what Clan owns: secrets as vars generators, backed-up state as clan.core.state, routes as the endpoints.hosts export; ports are allocated across every Jacquard app on the machine.

Code: `{"kind":"path","value":"nix/lib/clan.nix"}`

- **mkClanService takes the app's flake and the app's name ({ flake = self; app = "<app>"; }), not the manifest alone**
  - Why: A manifest names neither its app (the attribute name in jacquardApps) nor its packages (process.package names one of the flake's packages), so the service needs both from the flake; the todo's first sketch (mkClanService self.jacquardApps.<app>) couldn't render a unit.
- **One role, default, whose settings are generated from the manifest: routes.<route>.host (unset: the route stays on loopback), ports."<process>.<endpoint>" (a pin, 1024 or above), needs.<need>.url and params.<param> (defaulting to the manifest's); a name the manifest doesn't declare is an error**
  - Why: The manifest owns what can vary per placement and the operator only picks values, so the interface is derived, never written by hand, and a typo fails evaluation instead of being ignored. A pin below 1024 would evaluate and then fail at start: the app's dynamic user has an empty CapabilityBoundingSet.
- **Ports are allocated over every Jacquard app on the machine through NixOS options the apps share (jacquard.endpoints, portPins, portRange, ports, apps), from one module deduplicated by its key jacquard/clan-machine/v1; unpinned ports follow the sorted list, so placing a new app may renumber the others' loopback ports, and whatever reaches a port reads it from the configuration**
  - Why: A Clan instance sees only its own service's instances, never other apps', so allocation can't happen in perInstance; the module system imports a key once, so apps from flakes pinning different Jacquard revisions still share one allocation (the interface stays stable, and the key's version is bumped if it changes).
- **An app need left unset (needs.<n>.url = null) resolves to the needed app's route placed on the same machine, read from that app's placement (jacquard.apps.<app>.routes.<r>.url), and fails evaluation if that app isn't placed there; a URL given is used as is, and a loopback one typed by hand needs a port pin on its target**
  - Why: A review found that a hand-typed loopback URL silently re-pointed at another app once placing a new app renumbered the ports, credentials included; read from the configuration, the URL follows the renumbering (test clanAppNeedFollowsRenumbering).
- **Each secret need is a vars generator jacquard-<app>_<need> with one hidden prompt (persist false) and one secret file, value, which the app's services load with LoadCredential; restartUnits lists the services of processes without a schedule**
  - Why: The value never reaches the store or the inventory. `_` is in no app or need name, so two apps' generators never meet (with `-`, app a-b's need c and app a's need b-c did). Long-running services read secrets only at start, so a new value restarts them; a scheduled job reads them afresh each run, and restarting its oneshot would run it off-schedule.
- **state.backup = true registers clan.core.state.jacquard-<app> with /var/lib/private/jacquard/<app>; routes are exported as endpoints.hosts (the hostnames set), and each machine publishes jacquard.apps.<app>.routes (host, loopback address, URL, prefix, websockets) for a proxy**
  - Why: With DynamicUser, StateDirectory keeps the data under /var/lib/private; Clan's endpoints export carries no port or prefix, so what a proxy needs stays on the machine.
- **An app is placed at most once per machine, and only on Linux (manifest platforms must include linux)**
  - Why: Units, state and secrets are named after the app, not the instance; jacquard.apps.<app>.instance conflicts when two instances place it. The service renders systemd units.
- **Clan's own evaluation of the service is a flake of its own (nix/tests/clan, its lock committed), with clan-core as its input; Jacquard's flake keeps taking only nixpkgs and crane, and lib-tests-clan evaluates the service in a NixOS configuration beside a stub of the Clan options it writes. Both place the example app's own clan.modules.hello**
  - Why: The small-footprint rule for Jacquard's flake inputs; the stub keeps a fast check in nix flake check, the minimal clan proves it against Clan itself, and placing the example's export proves what the README tells a newcomer to write.
- **mkClanService takes { flake; app; }, not a manifest**
  - Why: The phase-2 todo sketched `jacquard.lib.mkClanService self.jacquardApps.<app>`. A manifest names neither the app nor its packages, so the function takes the flake and the app's name. An app's flake writes `clan.modules.<app> = jacquard.lib.mkClanService { flake = self; app = "<app>"; };`, as examples/hello-app now does.
- **An optional secret need has a setting needs.<n>.enable (default true): off, it gets no vars generator and no LoadCredential, and its placeholders are empty. An optional app need with no URL whose app isn't placed on the machine is empty instead of an evaluation error; a required need keeps failing**
  - Why: Default on keeps leaving a secret out a choice the operator makes, never an oversight that starts the app without it; a required need still fails at evaluation, so nothing silently runs unwired.
- **Jacquard renders no ingress and a manifest can't restrict a route's exposure: every endpoint binds 127.0.0.1 through {listen.<e>.host}, and what reaches a route beyond the machine is the operator's ingress (today vg-dotfiles' tailscale service, its serve role on the tailnet and its funnel routes in public). Any ingress that fronts a Jacquard route, one Jacquard may render in future included, deletes client-sent Tailscale-User-* headers and sets Tailscale-User-Login, -Name and -Profile-Pic from WhoIs of the peer, as tailscale serve does, or doesn't front apps that trust the tailnet. Jacquard forwards no raw TCP: routes need an http endpoint**
  - Why: Alfred under tailnet trust believes a loopback peer's Tailscale-User-Login (graft 01a20667): an ingress passing a client's header through would let anyone claim the owner. Jacquard never sees the ingress's configuration, so a manifest field (routes.<r>.expose) could only be checked against nothing; the Cloudflare tiers, the personal-names ingress and cloudflared tcp routes it was asked about went with the remodel of 2026-11-23.
- **Route exposure stays the operator's; no routes.<r>.expose**
  - Why: Alfred asked for routes.<r>.expose = [ local personal ] and a jacquard check error on a wider placement (graft 01a20667). Under the remodel the manifest never names exposure, Jacquard serves nothing, and the ingress (vg-dotfiles' tailscale serve and funnel routes) is configured in the operator's own settings, which neither jacquard check nor mkClanService sees: the check would pass every placement. What holds instead: every endpoint binds loopback, endpoints.hosts only names a hostname for Clan's certificates and DNS, and any ingress must set Tailscale-User-* from WhoIs (the claim on Clan service). If an ingress ever reads jacquard.apps.<app>.routes, a route's declared trust could travel with it there; that's the place to reopen this.
- **An optional secret is provided by default (needs.<n>.enable = true)**
  - Why: Off by default would let Alfred's default tailnet placement start without its owner secret, unnoticed. On by default asks for the secret as before, and a pairing placement turns it off explicitly. An optional app need has no switch: unset URL and no app on the machine is what unbound means, and a required one still fails.

#### Modules (area, retired)

The Jacquard layer added to what Jacquard deploys on each platform, and the controller's NixOS module.

##### Layer (component, retired)

The NixOS (and NixOS-WSL) layer composed onto a machine-source configuration with extendModules: the agent plus the app host, which links the current app units into /run/systemd/system at boot and when the layer changes, and re-decrypts app secrets after a reboot.

Code: `{"kind":"path","value":"nix/modules/layer.nix"}`

- **The machine source never has to mention Jacquard: the layer exists only in what Jacquard deploys, deploys always use the layered drvPaths (`jacquard plan --layered` shows them), and the layer installs the Jacquard of the same revision, so the flake source the binary evaluates includes the Rust sources. On standalone Linux the agent and app host are ordinary systemd units in /etc/systemd/system, installed by enrollment.**

##### Darwin layer (component, retired)

Jacquard's own launchd plists for the agent and app host in /Library/LaunchDaemons on nix-darwin, coexisting with the plists nix-darwin manages (extendModules when the configuration exposes it).

##### Controller module (component, retired)

The NixOS module for the controller: the `jacquard controller` daemon plus the signed fleet binary cache.

Code: `{"kind":"path","value":"nix/modules/controller.nix"}`

- **The fleet cache is harmonia, not Rust**
  - Why: The controller module runs harmonia, which serves the controller's store and signs paths on the fly; agents point at it with services.jacquard.agent.cache. Nothing in jacquard-controller implements a cache.

#### Libraries (area, done)

The Rust crate the CLI uses: jacquard-nix.

##### Plan (component, retired)

The deploy IR (plan schema 2): sources (both revisions) and, per machine, platform, system, address, its units (id, kind, drvPath, layered, runtime, health, routes) and policy (mode, wave, rollback, connectivityTimeout); validation, diffing into affected units, and human-readable rendering.

Code: `{"kind":"path","value":"crates/jacquard-plan/**"}`

- **Affected units are exactly those whose drvPath changed; plans are evaluated with nix eval --json (drvPaths only, no builds) and combined from both sources.**
- **Plan maps are ordered, so rendering and diffs are deterministic**
  - Why: Every map in the plan model is an indexmap::IndexMap, so iteration, rendering and diffs follow the plan's own order (commit e37bcda).
- **The plan is Jacquard's published export: `jacquard plan --json` is the stable read (local, no controller), and every plan carries its schema version (2). Any change to its shape or meaning, a field added included, bumps the version, because readers (jacquard-plan among them) refuse unknown fields and unknown versions.**
  - Why: The estate's view of what runs where should come from what Jacquard computed, not from a second parser of its inputs (vg-paradigms' graft 01a16a18-44a6, read by Tend).

##### Nix (component, done)

jacquard-nix: typed `nix eval` and `nix build` wrappers over the argv-only process runner, for `check` and `dev`.

Code: `{"kind":"path","value":"crates/jacquard-nix/**"}`

- **The lock and flake logic lives in jacquard-nix only.**
- **An argv-only process runner wraps the nix CLI**
  - Why: jacquard-nix runs nix through one process runner that takes argv arrays (never a shell string), with timeouts via wait-timeout; eval, build, copy and flake metadata are typed wrappers over it (commit f5dade3).

##### Git (component, retired)

jacquard-git: clean worktrees per source, commits, rebase-or-abort for lock bumps.

Code: `{"kind":"path","value":"crates/jacquard-git/**"}`

- **Writes only to the deployments repo, with a deploy key scoped to it (a GitHub App optional); the machine source is read-only and private inputs are fetched with a read-only token.**
- **jacquard-git is the clone-based implementation (jq-m4); the worktree variant (jq-m2) is dropped**
  - Why: Both branches wrote jacquard-git. jq-m4's (Repo::clone_or_open, sync, changed_paths/staged, commit, push_or_rebase, deploy key via GIT_SSH_COMMAND) is the one the bump pipeline calls and tests; jq-m2's (worktree_add, Worktree::commit, rebase_or_abort) had no callers. Kept the used one.

##### Tailscale (component, retired)

jacquard-tailscale: tailscaled's LocalAPI (WhoIs, status, serve config, Services) and the Tailscale API.

Code: `{"kind":"path","value":"crates/jacquard-tailscale/**"}`

##### Activation (component, retired)

jacquard-activate: one activator per unit kind behind the Activator trait (current, activate, rollback, verify), where the commands run, and the connectivity guard.

Code: `{"kind":"path","value":"crates/jacquard-activate/**"}`

- **Activation lives in jacquard-activate only, shared by the agent and push mode; every unit is a Nix profile, so the machine's own generation history is the rollback mechanism.**
- **A link on the target (a profile, /run/current-system) resolves one plain readlink at a time, by exit codes alone: readlink exiting 1 is followed by test -e, so a missing link is 'no generation' and an existing non-link is an invalid store path; a chain that leaves the store, loops or is longer than 8 links is invalid too; any other failure is an error. stderr never decides, because ssh writes its own warnings there.**
  - Why: The VM tests: ssh's 'Permanently added ... to the list of known hosts' on stderr made a first app deploy's missing profile read as a broken readlink, so app-deploy failed.
- **Every profile the activators set (system, agent, app) is set with the target's nix-env: /run/current-system/sw/bin/nix-env when it is executable (the running system's Nix, what nixos-rebuild and darwin-rebuild run), else the Nix installer's /nix/var/nix/profiles/default/bin/nix-env (standalone Linux, macOS whose Nix nix-darwin doesn't manage). The guard's own rollback sets the system profile with the restored generation's sw/bin/nix-env, the Nix that was running before.**
  - Why: Root's PATH over ssh has no Nix on macOS or on a non-NixOS Linux, so a bare nix-env (agent and app units) fails there; and the new generation's own nix-env, which the round 2 fix used for system units, would let a newer Nix touch the store before the switch, which nixos-rebuild never does.

###### Executors (feature, retired)

Where activation commands run: locally on the machine (the agent) or over plain ssh [user@]host, default root@<address>, Tailscale SSH compatible (push mode), always as an argv.

Code: `{"kind":"path","value":"crates/jacquard-activate/src/exec.rs"}`

###### Quoting (feature, retired)

The one audited function that turns an argv into a remote shell string, since ssh joins its arguments into one string; correct for POSIX sh, bash, dash, zsh and fish.

Code: `{"kind":"path","value":"crates/jacquard-activate/src/quote.rs"}`

- **Every remote argv is quoted by this single function, which refuses NUL and backslash.**

###### System activators (feature, retired)

nixos (incl. WSL): set the system profile and switch-to-configuration switch in a transient unit that survives a dropped session, verified by systemctl is-system-running; darwin: set the system profile and run the generation's activate as root, verified by /run/current-system matching the system profile (unit-tested only); home-manager: run the generation's activate as the user. Each rolls back through its profile generations.

Code: `{"kind":"path","value":"crates/jacquard-activate/src/backends.rs"}`

- **A darwin activation is healthy when /run/current-system and the system profile resolve to the same store path: nix-darwin's activate links /run/current-system as its last step, so a mismatch means it didn't run to the end.**
  - Why: The darwin verify reported every activation healthy, against 'every activation is verified'. No darwin machine or VM test has run it yet, and nix-darwin's source couldn't be read from this session to confirm the layout, so the first push deploy to vgmacbook is its test.
- **System activators doesn't use App activator, Connectivity guard: they build on it**
  - Why: Layering as the code has it: the app activator and the guard call the system activators, never the other way.
- **Commands the activators run on a target use only what every destination has: plain `readlink` (no -e, followed hop by hop), POSIX `test`, and the generation's own `<gen>/sw/bin/nix-env`; root's PATH over ssh on macOS is /usr/bin:/bin:/usr/sbin:/sbin. A command that can't run (exit 127, an unsupported option on stderr) is an error, never read as a missing generation.**
  - Why: Round 2 used GNU `readlink -e` and bare `nix-env`: on a Mac, darwin current() was always None (every deploy went unguarded) and verify always failed. Fixed in 8109849; the fake-executor tests pin the exact argv (backends::tests resolve_follows_relative_profile_links_with_plain_readlink, a_readlink_that_cant_run_is_an_error_not_a_missing_link, darwin_verify_compares_current_system_with_the_profile).
- **The darwin activator's verify reports that activation completed (`test /run/current-system -ef /nix/var/nix/profiles/system`), not service health: no launchd job's state is checked.**
  - Why: nix-darwin's activate links /run/current-system as its last step, so the two agreeing means it ran to the end; nothing on macOS plays systemctl is-system-running's part yet.
- **The system profile is set with the generation's own nix-env, on NixOS too**
  - Why: One function (backends::set_system_profile) sets /nix/var/nix/profiles/system for the nixos and darwin activators and the guard's rollback, with `<gen>/sw/bin/nix-env`, as the guard already did. Bare nix-env isn't on root's ssh PATH on macOS; on NixOS it was, but two ways of doing one step drift. Caveat: a nix-darwin generation built with nix.enable = false (Nix managed outside nix-darwin, e.g. by the Determinate installer) has no sw/bin/nix-env; the todo on macOS nix-env covers checking vgmacbook before its first deploy.
- **Every profile the activators set (system, agent, app) is set with the target's nix-env: /run/current-system/sw/bin/nix-env when it is executable (the running system's Nix, what nixos-rebuild and darwin-rebuild run), else the Nix installer's /nix/var/nix/profiles/default/bin/nix-env (standalone Linux, macOS whose Nix nix-darwin doesn't manage). The guard's own rollback sets the system profile with the nix-env test -x finds when it is armed: the restored generation's sw/bin/nix-env, else the default profile's; with neither, arming fails before anything changes.**
  - Why: Root's PATH over ssh has no Nix on macOS or on a non-NixOS Linux, so a bare nix-env fails there; the new generation's own nix-env would let a newer Nix touch the store before the switch, which nixos-rebuild never does; and a nix-darwin generation whose Nix it doesn't manage (Determinate) has no sw/bin/nix-env, so a guard baked with <to>/sw/bin/nix-env couldn't roll back there.

###### App activator (feature, retired)

Activates an app unit: decrypts its secrets with the age CLI and the host key, sets /nix/var/nix/profiles/jacquard/apps/<app>, relinks units through the app host, (re)starts them dropping to the app user, reconciles ingress through tailscale serve (removing what the previous generation served), and verifies the rendered health probes; an unhealthy app rolls back to its previous generation.

Code: `{"kind":"path","value":"crates/jacquard-activate/src/app.rs"}`

- **Ingress is part of the app unit, so it deploys and rolls back with the app; there is one ingress per machine, owned by Jacquard, and apps get no in-app reverse proxy and no second proxy layer.**
- **Health probes get the app's grace: healthFirstGrace when the app's profile has a single generation (its first start on the machine), healthGrace after that (both from the manifest's health.grace and health.firstGrace, the longest of its processes, default 60 s), so a slow first start (a model download, a migration) isn't rolled back as unhealthy.**
  - Why: manyhands' llama-server roles download 15-50 GB on first start and load for a minute or more after; a fixed 60 s deadline rolled every first deploy back and restarted the download forever (graft 01a10e59-e479).

###### Edge routes (feature, retired)

Public and scoped routes on a machine: its cloudflared (a locally managed Tunnel, credentials decrypted by the agent like any secret) gets one ingress rule per route of the apps it runs, rendered into the app unit and reconciled at activation, so they deploy and roll back with the app; scoped rules require a valid Access JWT for that host's application (cloudflared's originRequest.access with the team and the application's audience), so an origin can't be reached by skipping Cloudflare.

###### Personal names (feature, retired)

Personal routes at https://<host>.<personal domain>: the controller answers the personal domain on its tailnet address (the record set comes from placement: each host to its Tailscale Service), for the owner's split DNS to point at; each machine's ingress terminates TLS for them with a wildcard certificate it obtains and renews itself (ACME DNS-01), and the ts.net name keeps working when that fails.

- **Certificates for personal names are issued per machine by Jacquard's ingress, as one wildcard (*.<personal domain>) so Certificate Transparency logs show no app names, through DNS-01 with a token that can only answer the challenge (the owner delegates _acme-challenge.<personal domain> to a zone of its own); the token is an age secret delivered only to machines with personal routes, and private keys never leave the machine.**
  - Why: .dev is HSTS-preloaded, so personal names need real certificates. Issuing centrally would make the controller hold and ship private keys and make renewals a pipeline concern; per machine, a renewal is local and a compromised machine can't rewrite the zone.

###### Connectivity guard (feature, retired)

Before a system switch, arm a transient timer on the target that restores the previous generation; disarm it only after reconnecting, so a config that breaks connectivity undoes itself.

Code: `{"kind":"path","value":"crates/jacquard-activate/src/guard.rs"}`

- **Disarming says whether the guard was pending; pending with the new generation inactive is a failed activation, rolled back**
  - Why: Before, any successful disarm counted as reconnecting, and a generation that wasn't active afterwards was reported RolledBackByGuard, though on darwin a reconnect inside the window had just removed the still-pending launchd job: nothing rolled back, and the system profile pointed at a half-activated generation. Now Guard::disarm returns whether the guard was still pending, and guarded_activate treats pending + not active as Outcome::Failed, rolling back under rollback = on-failure (any unit kind).  For systemd that needs two changes, since a transient timer stays loaded after it fires (RemainAfterElapse defaults to yes) and `systemctl stop` would succeed either way: the timer is armed with RemainAfterElapse=no, so once its rollback finishes it unloads and stop fails; and disarm first reads `systemctl [--user] is-active <guard>.service`, which isn't `inactive` while the guard's rollback runs, so a reconnect that lands mid-rollback (the push-deploy VM test's broken-SSH case) still reports the guard's rollback and doesn't start a second one. launchd needs neither: its job removes itself when done, so `launchctl remove` fails after it ran. Tests: guard::tests a_pending_guard_and_an_inactive_generation_is_a_failed_activation, darwin_reconnecting_inside_the_window_rolls_back_an_unfinished_activation, home_manager_reconnecting_inside_the_window_rolls_back_an_unfinished_activation, detects_a_guard_that_already_fired.
- **The guard stays armed until the new generation is confirmed active. After the activation (or a dropped connection) the deployer reads, on a fresh connection, whether the activation still runs (NixOS's switch has its own unit, jacquard-switch-to-configuration; darwin's and home-manager's activate can't be asked) and what is active, and disarms only once the new generation is. An activation that is over without the new generation active is rolled back by the deployer with the guard still armed, then the guard is disarmed; one whose end it can't see is waited on to the deadline and the guard rolls it back. A guard can't fire before its deadline (the target's timer starts after the deployer's clock), so before it a guard is pending for certain; after it, its state is read on the target and a guard that fired is waited on, never raced.**
  - Why: The review of the round 2 fixes found that 'guard pending and new generation not active' can't tell an activation that died from one still running: NixOS's switch runs on in its own unit after the ssh session drops and /run/current-system moves late in it, and darwin's and home-manager's activate may outlive the session. Rolling back then raced a live activation, and the rollback ran after the guard was disarmed.
- **Disarming stops the guard first, then decides by its state. systemd: a stop that finds no timer (exit 5) means it fired and finished (RemainAfterElapse=no unloads it then); a stopped timer and an inactive service mean pending; a running or failed service means fired. An answer systemctl can't give (empty is-active output, no bus) is an error, never 'fired', and a retry after a lost answer reads the state without stopping again. launchd: removing the job kills whatever it runs, so it is removed only while it surely still sleeps (more than twice a 5 s margin before the deadline, with a timeout that ends a margin before it); closer than that it is left to fire.**
  - Why: Reading the service before stopping left a window in which the guard could fire between the two; an unreachable or mute is-active read as 'fired' and skipped the stop; and launchctl remove of a job past its sleep killed its rollback part-way.
- **The guard is disarmed only after the new generation is confirmed active, has settled (GuardOptions::settle, never into the last CONFIRM_MARGIN of the window) and verified healthy; an unhealthy, failed or not-taken generation is rolled back by the deployer with the guard armed, then disarmed (Outcome::Unhealthy / Failed), and a target lost before the disarm is left to the guard.**
  - Why: Order settle, verify, disarm is what makes health part of the guarded step; the margin keeps the check and the disarm inside the window (more than a launchd guard's 2 x LAUNCHD_MARGIN).
- **Health is part of the guarded step: settle, verify, then disarm**
  - Why: guarded_activate owns the unhealthy rollback (Outcome::Unhealthy) for push mode and the agent alike, so it runs with the guard armed; callers only report it. The settle is bounded to end CONFIRM_MARGIN (15 s) before the guard's deadline; a window too short for that settles less and may let the guard roll back, which fails safe. A verify or disarm that can't reach the target is retried until the deadline, then reported Unreachable and left to the guard.
- **The deployer's rollback runs under a fresh guard, armed before the first is stopped**
  - Why: undo used to roll back with the first guard armed and look at it only past its deadline, so a rollback that started with little time left raced the firing guard (darwin and home-manager would run two activates at once), and past the deadline a systemd timer that hadn't fired yet read Pending and was raced too. Of the two options in the spec (wait for the guard when the time left is under a rollback budget, or arm a fresh guard before the rollback and stop the old one), the fresh guard was chosen: it needs no estimate of how long a rollback takes, which a budget would get wrong for a slow switch; it handles the past-the-deadline pending timer the same way (systemctl stop stops a timer that hasn't fired, and the disarm's answer says which happened); and it covers the rollback itself with a full window, so a rollback that breaks connectivity is undone too. Stopping the first guard decides: stopped before it fired, the deployer rolls back under the fresh guard (name <name>-undo), then disarms it; fired (or a launchd job too close to its deadline to remove), the fresh guard is stopped and the first left to finish (RolledBackByGuard). Cost: one more arm and disarm per rollback. With rollback = never nothing is armed: the guard is stopped, unless it fired first, which is now reported instead of ignored.
- **home-manager after a dropped connection is never confirmed: the guard rolls it back**
  - Why: home-manager's activate moves the current-home GC root part-way (linkGeneration, before files and user services are reloaded), and verify has nothing to check, so after a dropped connection 'current-home is the new generation' confirmed an activation that may have died part-way, and the deployer disarmed it. Options: wait for the activation's process (pgrep: but a process gone can't tell finished from died), a completion marker (home-manager writes none; wrapping activate in a shell to write one breaks the argv-only rule), running activate in a systemd-run --user unit like the NixOS switch (no help on macOS, and a unit that ended still doesn't say it finished), or treating it like an activation whose end can't be seen. Chosen: the last. Activator::current_marks_completion (true by default; darwin's activate links /run/current-system last, so it holds there) is false for home-manager, and observe then waits to the deadline and lets the guard roll back; past the fire grace with the guard still pending it is rolled back by the deployer under a fresh guard. A home-manager activation rarely drops the connection, so failing safe costs little.
- **A guard window under settle + 15 s is refused; under that + 60 s it is warned about**
  - Why: guard::check_window, used by push mode before anything is built and by the agent before realising: a window shorter than the settle (5 s) plus CONFIRM_MARGIN (15 s) is refused, since the guard would roll back before even an instant switch could be confirmed, so every deploy would fail. One shorter than that plus SWITCH_ESTIMATE (60 s, a usual NixOS switch or activate) is allowed with a warning (push prints a 'warning' line, the agent logs it), since a slow switch then fails safe: the guard rolls it back. Refusing up to 80 s was rejected: the VM tests use 30 s and 45 s windows on purpose, and a short window is a legitimate choice for a machine whose switch is fast. The default policy window (90 s) passes without a warning.
- **The guard stays armed until the new generation is confirmed active. After the activation (or a dropped connection) the deployer reads, on a fresh connection, whether the activation still runs (NixOS's switch has its own unit, jacquard-switch-to-configuration) and what is active. A darwin activate whose connection dropped is confirmed by /run/current-system, which activate links last; a home-manager one never is (current-home moves part-way through activate), so it is waited on to the deadline and the guard rolls it back. A guard can't fire before its deadline (the target's timer starts after the deployer's clock), so before it a guard is pending for certain; after it, its state is read on the target, a guard that fired is waited on, never raced, and a systemd timer that hasn't fired yet still reads pending, which is why a rollback stops it first (undo, under a fresh guard).**
  - Why: The review of the round 2 series (proposal 01a205d1) found that home-manager's current-home moves part-way through activate, so 'current-home is the new generation' confirmed an activation that may have died, and that a pending systemd timer past its deadline was raced by the deployer's rollback.
- **Health is part of the guarded step: settle, verify, then disarm. The guard is disarmed only after the new generation is confirmed active, has settled (GuardOptions::settle, never into the last CONFIRM_MARGIN of the window) and verified healthy; an unhealthy, failed or not-taken generation is rolled back by the deployer (policy rollback = on-failure) under a fresh guard, then that guard is disarmed (Outcome::Unhealthy / Failed); a target lost before the disarm is left to the guard.**
  - Why: guarded_activate owns the unhealthy rollback for push mode and the agent alike, so it runs guarded and callers only report it; the margin keeps the check and the disarm inside the window (more than a launchd guard's 2 x LAUNCHD_MARGIN). A verify or disarm that can't reach the target is retried until the deadline, then reported Unreachable and left to the guard. This merges two claims of proposal 01a2054e that said the same thing (…495e and …4961).
- **An error that stops the deployer with a guard armed (a command that failed, an answer it couldn't read) is Outcome::Interrupted, never a bare error: push mode prints which guard stays armed and what it restores at the end of its window, and the agent waits for that guard's rollback and reports rolled-back, or failed if it hasn't happened. guarded_activate returns Err only before a guard is armed or once it is stopped.**
  - Why: An Err from inside the guarded step printed only the error, so the operator didn't know the machine would roll itself back a minute later.
- **The deployer's -undo guard fires no earlier than a full window after the first guard's deadline, and arming is idempotent**
  - Why: The fresh guard is armed with the first's remaining time plus the window (so its deadline is the first's deadline + window), so if both are left armed (the target lost right after the fresh arm, a stop that fails, a lost answer) the first's rollback has a whole window to finish before the fresh one restores the same generation once more; darwin and home-manager never run two activates at once. Chosen over making the fresh job wait for the first (an ExecStartPre loop or After= ordering), which needs a shell or doesn't order against a running transient service. An arm whose command fails finds a timer (systemd) or label (launchd) of its own name already there and counts as armed: a retry after a lost answer no longer fails 'already exists'. Its deadline is taken from the first attempt, a lower bound.
- **home-manager's user-timer guard is refused where lingering is off; Jacquard doesn't enable lingering**
  - Why: A systemd --user timer lives in the user's manager, which stops about 10 s after the user's last session unless lingering is on, taking the guard with it; on reconnect it read as fired (a false RolledBackByGuard). Before arming, `loginctl show-user <uid> --property=Linger --value` must say yes, else the deploy is refused with how to turn it on (`loginctl enable-linger <user>` as root, or users.users.<name>.linger on NixOS). Jacquard doesn't enable it itself: lingering is machine configuration (the machine source's to own), it needs root (polkit's set-self-linger asks for admin over ssh), and the design allows no passwords or sudo. Independently, a guard that reads gone while the previous generation isn't active is reported NotRestored, never RolledBackByGuard.
- **Every guard that may still be on the target when guarded_activate returns (never stopped, a stop that failed, fired and maybe still rolling back) is in Guarded::left, with a line saying what it will do (stays armed; may still be armed, and why; fired); one that fired is never said to stay armed. An error that stops the deployer with any guard there is Outcome::Interrupted, never a bare error; guarded_activate returns Err only before a guard is armed or once every guard is stopped or finished. A guard that fired or is gone while the previous generation isn't active is Outcome::NotRestored, never RolledBackByGuard; RolledBackByGuard says when home-manager was reverted after a dropped connection even though its activation may have succeeded.**
  - Why: Two guards can be on the target during the deployer's rollback, and a report naming one, or calling a fired guard armed, or calling a vanished guard a rollback, misleads whoever acts on it.
- **The deployer's -undo guard is armed with the first guard's time left plus a full window, so it can't fire before a window after the first's deadline: where both stay armed, their rollbacks are a window apart and never overlap (darwin and home-manager never run two activates at once). Arming is idempotent: an arm command that fails while a timer (systemd) or label (launchd) of its name is on the target counts as armed, and its deadline is the first attempt's, a lower bound.**
  - Why: A lost answer, a target lost right after the fresh arm, or a stop that fails left both guards armed seconds apart.
- **home-manager's guard on Linux (a systemd --user timer) is armed only where lingering is on for the ssh user (`loginctl show-user <uid> --property=Linger --value` says yes); elsewhere guarded_activate refuses before arming (ActivateError::NoLinger) and says how to turn it on. Jacquard never enables lingering itself.**
  - Why: Without lingering the user manager stops about 10 s after the last session ends and takes the timer with it, so after a dropped connection nothing would roll back. Lingering is machine configuration and needs root, which the deployer doesn't use for home-manager.
- **The deployer's -undo guard is armed with the first guard's time left plus a full window, so it can't fire before a window after the first's deadline: where both stay armed, their rollbacks start at least a window apart (only the starts: a rollback longer than a window would still overlap the second, which restores the same generation once more). Arming is idempotent, the first guard's as the -undo guard's: an arm whose answer was lost is retried (retrying) until the guard's deadline, and an arm command that fails while a timer (systemd) or label (launchd) of its name is on the target counts as armed, its deadline the first attempt's, a lower bound. A first guard whose arm never got an answer is returned in Guarded::left (it may be armed) with Outcome::Interrupted and nothing activated; an arm that fails with nothing of its name there is a plain error.**
  - Why: A lost answer, a target lost right after the fresh arm, or a stop that fails left both guards armed seconds apart. The fresh guard's window was chosen over making it wait for the first (an ExecStartPre loop or After= ordering), which needs a shell or doesn't order against a running transient service. The first arm was tried once, so a lost answer left a maybe-armed guard nobody reported.
- **home-manager's guard on Linux (a systemd --user timer) is armed only where lingering is on for the ssh user (`loginctl show-user <uid> --property=Linger --value` says yes); elsewhere guarded_activate refuses before arming (ActivateError::NoLinger) with what it found (Linger=no, no value, no loginctl on the target, no logind record of the user) and how to turn it on. Jacquard never enables lingering itself.**
  - Why: Without lingering the user manager stops about 10 s after the last session ends and takes the timer with it, so after a dropped connection nothing would roll back (on reconnect it read as a false RolledBackByGuard). A loginctl that is missing or has no record can't say lingering is on, so it is the same refusal with the same fix, not a generic failed command. Lingering is machine configuration (the machine source's), needs root, and the design allows no passwords or sudo.
- **An arm that activated nothing is its own outcome, NotActivated**
  - Why: A first guard whose arm was lost until its deadline, failed after a lost answer, or succeeded with less than settle + CONFIRM_MARGIN left (then stopped) ends in Outcome::NotActivated, not Interrupted: Interrupted now means an error after the activation began. The callers can then tell 'nothing changed' from 'a guard restores previous', which the agent got wrong (it reported 'the guard restored ...', rolled-back). The late check uses LATE_MARGIN, CONFIRM_MARGIN in builds and zero in unit tests (whose windows are seconds; the test sets a settle to reach it), as LAUNCHD_MARGIN and FIRE_GRACE already do.
- **An error that stops the deployer with a guard on the target is never a bare error. After the activation began it is Outcome::Interrupted: push mode prints which guard stays armed and what it restores, and the agent waits for that guard and reports rolled-back, or failed if it hasn't restored. Before it (the first arm's answers lost to its deadline, an arm failing after a lost answer, a first guard armed too late) it is Outcome::NotActivated, the maybe-armed guard in Guarded::left: push mode prints NOT ACTIVATED, the agent reports the unit not applied. guarded_activate returns Err only before a guard is armed or once every guard is stopped.**
  - Why: An error with a guard there must say what will roll back; but one before the activation rolled nothing back, and as Interrupted the agent reported it 'the guard restored …' (rolled-back) and marked the path failed (review of c075b19).
- **The deployer's -undo guard is armed with the first guard's time left plus a full window, so it can't fire before a window after the first's deadline: where both stay armed, their rollbacks start at least a window apart (only the starts: a rollback longer than a window would still overlap the second, which restores the same generation once more). Arming is idempotent, the first guard's as the -undo guard's: an arm whose answer was lost is retried (retrying) until the guard's deadline, and an arm command that fails while a timer (systemd) or label (launchd) of its name is on the target counts as armed, its deadline the first attempt's, a lower bound. A first guard whose arm never got an answer is returned in Guarded::left (it may be armed) with Outcome::NotActivated; one armed with less than the settle and CONFIRM_MARGIN left of its window is stopped, NotActivated too; nothing is activated either way. An arm that fails with nothing of its name there is a plain error.**
  - Why: A lost answer, a target lost right after the fresh arm, or a stop that fails left both guards armed seconds apart. The fresh guard's window was chosen over making it wait for the first (an ExecStartPre loop or After= ordering), which needs a shell or doesn't order against a running transient service. The first arm was tried once, so a lost answer left a maybe-armed guard nobody reported; retried, it could get through with ~2 s left and the activation then ran with no time to be confirmed.
- **home-manager's guard on Linux (a systemd --user timer) is armed only where lingering is on for the ssh user (`loginctl show-user <uid> --property=Linger --value` says yes), checked before anything else on the target; elsewhere guarded_activate refuses before arming (ActivateError::NoLinger) with what it found (Linger=no, no value, no loginctl on the target, logind's own 'not logged in or lingering' / 'No such user') or how loginctl failed (the command, its exit and stderr, e.g. 'Failed to connect to bus'; a timeout), and how to turn lingering on. Jacquard never enables lingering itself.**
  - Why: Without lingering the user manager stops about 10 s after the last session ends and takes the timer with it, so after a dropped connection nothing would roll back. A loginctl that is missing, has no record, fails or doesn't answer can't say lingering is on, so it is the same refusal, saying what actually failed rather than 'no record' for a bus error. Lingering is machine configuration (the machine source's), needs root, and the design allows no passwords or sudo.
- **Before arming, guarded_activate (push mode and the agent alike) lists the target's guards of that unit's kind (guard::leftover: an active jacquard-guard-* timer or service, systemd or --user, or a launchd label), after the linger check, and refuses (ActivateError::LeftoverGuard), naming each with what to do (guard::leftover_advice): a waiting timer is waited out or, if the deploy that left it is known good, stopped with `systemctl [--user] stop <name>.timer`; a guard service is its rollback running, waited for (`systemctl [--user] status <name>.service`; stopping its timer does nothing); a launchd job is removed only while it still sleeps. A failed guard service left loaded doesn't count. The agent reports the refusal not applied, leaves the path unmarked and retries the release. The dry run shows the check. Guard names come from guard::NAME_PREFIX and guard::new_name.**
  - Why: A guard still on the target (an interrupted push, another operator's, an agent's activation in progress) restores an older generation when it fires, which would undo the new activation. Refusing was chosen over waiting: its deadline isn't known (another process armed it) and a silent wait of up to a window plus the rollback is worse than a refusal that names the guard. The agent didn't check at all, and push mode's advice told a running rollback's service to stop a timer, which did nothing (review of c075b19).

###### Agent activator (feature, retired)

The agent unit kind: set /nix/var/nix/profiles/jacquard/agent and restart, activated first.

##### API (component, retired)

jacquard-api: the controller's HTTP and SSE API as serde types shared by the controller and the agent, hand-written behind one crate until Weft's service layer generates them from schema/jacquard.weft.

Code: `{"kind":"path","value":"crates/jacquard-api/**"}`

- **Latest stays hand-written on GET /api/v1/latest**
  - Why: jacquard drift read the newest release from Status.latest (jq-m2), but Status is Weft-generated now (jq-m6) and Latest embeds jacquard-plan's typed Unit, which the schema can only call json. Like Desired, Latest stays hand-written in jacquard-api, served on its own read route.

#### Daemons (area, retired)

The long-running roles of the one binary: a controller on one always-on machine, and an agent on every machine (nixos, wsl, darwin, standalone Linux).

##### Controller (component, retired)

Runs on one always-on machine and owns the pipeline (trigger, update, evaluate, build, gate, release), the state, the signed binary cache, the API and the dashboard.

Code: `{"kind":"path","value":"crates/jacquard-controller/**"}`

- **The controller never decrypts secrets; state is SQLite (releases, units, machine status, approvals, health history, an append-only audit log in which denied calls are audited too), rebuildable from git and agent reports.**

###### Store (feature, retired)

SQLite state: releases, per-machine desired state and status, and the append-only audit log.

Code: `{"kind":"path","value":"crates/jacquard-controller/src/store.rs"}`

- **Short-lived SQLite connections per thread, WAL and a busy timeout**
  - Why: The poller, the HTTP handlers (a thread each) and `jacquard controller release` in another process share one database file; each opens its own short-lived connection, with WAL and a busy timeout (commit c88eb70).
- **rusqlite 0.41 -> 0.43: no source changes needed**
  - Why: 2026-11-19, hub worker. Bumped the workspace dependency to 0.43 (features = ["bundled"] kept); cargo update moved libsqlite3-sys 0.39.1 -> 0.40.0 and sqlite-wasm-rs 0.6.2 -> 0.6.3 (wasm-only). No breaking changes reached Jacquard: the workspace compiled and passed clippy -D warnings unchanged, and the store, rollout, release and pipeline tests (jacquard-controller 37/37), the agent's API integration tests and the CLI's tests all pass. The changelog wasn't read (the registry is outside the worktree); the compiler and the tests were the check. Not verified here: the Nix build and VM checks (no nix on this Windows machine).

###### Releases (feature, retired)

Poll the sources; when a locked revision moves, evaluate the layered plan, build the units whose drvPath changed and record what every machine should run; `jacquard controller release --store-path` records a manual release of prebuilt closures.

Code: `{"kind":"path","value":"crates/jacquard-controller/src/release.rs"}`

- **Triggers: a machine-source push releases system units; a deployments push releases the affected app units; an app project push bumps that input in the deployments lock (optionally after its GitHub checks); scheduled bumps (e.g. nixpkgs); and `jacquard release` or the dashboard. Changes are detected by polling (the default, needing no exposure) or a Funnel webhook (/hooks/github only, with an HMAC check).**
- **Affected units build on the controller, dispatched to fleet remote builders by system (vgkraken x86_64-linux, vgmacbook aarch64-darwin); outputs are served from the signed tailnet cache.**
- **Regression-only: evaluation and build failures are re-checked at the previous release and only new failures block; a machine whose eval or build fails, or whose builder is offline, keeps its previous desired state (a partial release), and the others proceed.**
- **The deployments source is a git clone in the controller's state directory, and a controller may run apps-only**
  - Why: jq-m2 polled the deployments repo as a flakeref (requiring --machines); jq-m4 clones it from a git URL so lock bumps can be committed and pushed, and evaluates it with or without a machine source (machines then come from jacquard.toml). Kept jq-m4's: bumps need a working copy, and an apps-only controller is a real use (a VPS running apps).
- **Remote builders are chosen per machine system inside the fleet's build, and unavailability means waiting**
  - Why: jq-m2 had explicit --builder system=uri with a nix store info ping and a waiting table; jq-m4 had BuildError::Unavailable classified from Nix's messages and a retry flag. Combined: Fleet::build takes the machine's system; with a configured builder it pings it (cached a minute) and builds with --builders, and an unreachable builder is BuildError::Unavailable, so the machine keeps its previous state and the pipeline retries next poll. The waiting table went: rollout state and the retry flag carry it.
- **Triggers: a machine-source push releases system units; a deployments push releases the affected app units; an app project push bumps that input in the deployments lock (optionally after its GitHub checks); scheduled bumps (e.g. nixpkgs); and `jacquard release` or the dashboard. Changes are detected by polling (the default, needing no exposure) or a webhook: /hooks/github only, a public route on the controller's machine through its Tunnel, with an HMAC check.**
  - Why: Funnel is gone from the design; the webhook is an ordinary public route.
- **A release keeps every unit it doesn't name: a manual release replaces only the units it lists, the pipeline rebuilds only units whose drvPath changed (machine_desired), and the rest keep the previous release's path, a path a machine failed on included; that machine then reports every later release unhealthy (the agent skips a failed path) and waves hold on it until a newer path or `jacquard rollback --release R --machine M` arrives. `jacquard controller release` and the pipeline (both release paths) warn for each unit a release keeps on a path its machine last reported rolled-back, failed or skipped, pointing at `jacquard rollback`, and audit it as a `release` event with outcome `warning` (release::warn_carried_failures); the release itself is unchanged.**
  - Why: Carrying forward is what offline convergence and partial releases need, but a carried failed path silently keeps a machine unhealthy (the pull-deploy VM test hit it: an app-only release carried the system path the guard had rolled back). Saying so at release time, without changing the semantics, points the operator at the fix.
- **A release keeps every unit it doesn't name: a manual release replaces only the units it lists, the pipeline rebuilds only units whose drvPath changed (machine_desired), and the rest keep the previous release's path, a path a machine failed on included. The agent skips a failed path unless it is the one active: a path rolled back or skipped isn't, so that machine reports every later release unhealthy and waves hold on it until a newer path or `jacquard rollback --release R --machine M` arrives; a path that failed may still be active (rollback = never leaves it so), and then the agent counts it unchanged and the machine reads healthy on it. `jacquard controller release`, the pipeline (both release paths, after the source is marked seen) and a release rollback warn for each unit a release keeps on a path its machine last reported rolled-back, failed or skipped, saying which case it is and pointing at `jacquard rollback`, and audit it as a `release` event with outcome `warn` (release::warn_carried_failures); the release itself is unchanged.**
  - Why: Carrying forward is what offline convergence and partial releases need, but a carried failed path silently keeps a machine unhealthy, or, left active, healthy on a path that failed. The first warning said 'unhealthy' for both, recorded 'warning' (no dashboard style; the pipeline uses 'warn'), skipped release rollbacks, and ran before set_seen in change_input (review of c075b19).

###### Server (feature, retired)

The HTTP API: long-poll desired state per machine (only the newest release, or 204 after the wait), agent reports, ping for the connectivity guard, status.

Code: `{"kind":"path","value":"crates/jacquard-controller/src/server.rs"}`

- **No browser can be used against the API: a request's Host must be an IP, localhost, a MagicDNS name or a configured name (allowHosts), a POST must be application/json, and a request a browser marks cross-site (Sec-Fetch-Site, a foreign Origin) is refused and audited; agent routes check the caller is a fleet machine before reading a body.**
  - Why: tailscale serve and WhoIs attach the caller's identity to every request, as a cookie would, so cross-site requests and DNS rebinding could act as an admin.

###### Identity (feature, retired)

Who is calling: Tailscale WhoIs maps the connection to a fleet machine (or a static source-IP allowlist without a tailnet); agent routes require the caller to be the machine named, and status is open to loopback and fleet machines. Checking WhoIs tags against the plan is still to come.

Code: `{"kind":"path","value":"crates/jacquard-controller/src/identity.rs"}`

###### Input bumps (feature, retired)

App-input and scheduled bumps in the deployments repo's lock: a clean worktree, nix flake update <input> under the stage guard, regression gating, and the lock committed only after eval and build succeed.

- **Stage guard: a bump's diff may touch only flake.lock, and only that input's node; Jacquard rebases if main moved and abandons the bump on conflict; scheduled bumps apply to the deployments repo only and default to the approve policy.**

###### Approvals and waves (feature, retired)

Per-machine policy: auto rolls out in waves (each starting when the previous is healthy), approve waits in a queue where a newer release supersedes the pending one, manual never moves until told.

- **One gating model: rollouts (jq-m4) back the dashboard's approvals (jq-m6)**
  - Why: jq-m6 kept its own approvals table inside create_release; jq-m4's rollouts table gates every release per machine (waves, approve/manual, supersession, Gate). Kept rollouts as the only owner; the Weft schema's Approval/ApprovalState became Rollout/RolloutState, and rollout.rs reuses the generated RolloutState instead of a second enum. A pending rollout is still announced as an 'approval' event, so the notifier is unchanged.

###### Rollback (feature, retired)

The rollback scopes beyond one unit (whose previous generation is reactivated instantly, no build): a release (mark an older release desired; agents converge) and one input fleet-wide (lock splicing: restore that input's previous locked node in the deployments repo and run it through the pipeline).

- **A release rollback names a machine or all, is gated by policy, and its asker's request is the approval**
  - Why: jq-m4 rolled the whole release back (gated); jq-m6 rolled back one machine or all and auto-approved it. Unified as rollback_release(release, machine?, actor): the named machines take that release's entries, the others keep the newest; gated by policy (waves still apply to auto machines), and the approve/manual machines it names are approved by the actor, since asking for a rollback is the decision. It records no source, because a source would make the pipeline see a moved source and re-release the newer revision on the next poll.

###### Notifications (feature, retired)

Optional ntfy or webhook sinks.

###### Edge (feature, retired)

The account-level half of public and scoped routes, reconciled by the controller from what machines run (released rollouts): a proxied DNS record <host>.<domain> to the machine's Tunnel, and for scoped hosts an Access application with its policies (the placement's access groups as Access groups; service tokens looked up by name), through Cloudflare's API with curl and a token file, like the GitHub checks gate. It manages only what it created (tagged as Jacquard's), never the portfolio, Pages or mail records; the dashboard shows every exposure and drift.

- **Scoped routes fail closed: an Access application exists before its DNS record and its Tunnel rule are published, and is deleted only after both are gone; a scoped rule whose application audience the agent doesn't know yet isn't served at all, and cloudflared rejects requests without a valid Access JWT, so a missing or wrong Access configuration makes a route unreachable, never open.**
  - Why: Creating, changing and deleting the Cloudflare objects can each fail halfway; ordering plus JWT validation at the connector means every partial state is closed rather than public.
- **The controller holds the only Cloudflare API token (DNS edit on the zone, Access applications and groups edit), as a file outside the store; machines hold only their own Tunnel's credentials. The token isn't an app secret, so the controller still never decrypts one.**
  - Why: DNS records and Access applications are per host, not per machine (an app moving machines repoints its record), so they belong to the one component that sees every machine; per-machine tokens would let any machine rewrite the whole zone.
- **Machine ingress rules live in the app unit; DNS records and Access applications are the controller's**
  - Why: Tunnel ingress rules are per machine and must change atomically with the app (a rollback restores the old rules), so the renderer writes them into the app unit and the agent reconciles cloudflared like it reconciles tailscale serve. DNS records and Access applications are per host: when an app moves to another machine its record must repoint, which only the controller (seeing every machine) can do, and it reconciles from released rollouts so nothing is published before a machine has been released the app. Considered: a remotely managed Tunnel configured through the API by the controller (rejected: its rules wouldn't roll back with the app unit); per-machine Cloudflare tokens (rejected: any machine could rewrite the zone).
- **The Cloudflare API is called through curl with a header file**
  - Why: As the GitHub checks gate and the notification sinks do: the binary has no TLS client (ureq is used without TLS on the tailnet), and a header file keeps the token out of every argv.
- **What a public or scoped host serves when its machine is down**
  - Why: The Tunnel only exists while cloudflared runs at home, so when the server is off, Cloudflare answers with its own error page. Static front ends on Pages stay up either way and can handle a failing API themselves.

##### Agent (component, retired)

One per machine, as root and as its own unit so it updates itself: long-poll for desired state, realise paths from the signed fleet cache, activate in order behind the connectivity guard, verify health, roll back failed units, and report generation, timings, health and a log excerpt.

Code: `{"kind":"path","value":"crates/jacquard-agent/**"}`, `{"kind":"symbol","value":"jacquard_agent::release_healthy"}`

- **Offline convergence: desired state waits until the agent asks, and a machine asleep for a week converges straight to the newest release.**
- **Agents trust only the fleet cache's signing key; secrets are decrypted only by the agent of a machine that is a recipient, onto tmpfs.**
- **Activation order: agent, then system, then the postgres app if present, then apps in dependency order. After a system activation the agent must reach the controller again within connectivityTimeout or it rolls back; health runs platform checks, then each app's probe, and a failing unit is rolled back.**
- **A release reads healthy only when every unit is unchanged or activated and verified; a unit skipped because its path failed before counts against it, even though what runs is healthy.**
  - Why: The machine isn't at the release, and a wave starts only once the earlier waves' machines report healthy on it: a machine that refused the release's system must not let the next wave roll that system out.
- **A skipped (previously failed) unit keeps a release unhealthy; the pull-deploy VM test was wrong, not the agent**
  - Why: Todo 01a2052b: release 3 of nix/tests/pull-deploy.nix (`--store-path agent:app:hello=…`) read [3,false]. A manual release carries forward every unit it doesn't name, so release 3's system was release 2's broken path, which the guard had rolled back and the agent had marked failed. The agent skipped it (system=skipped), so the report was unhealthy. Kept as is: waves gate on healthy (DESIGN.md §13.5), and a failed path isn't retried until a release changes it (§13.6). The test now names the running system (V2) beside the app. Pinned by jacquard-agent's a_carried_forward_failed_system_is_skipped_and_reads_unhealthy and jacquard-controller's manual_releases_carry_other_machines_and_units_forward. Commit 7886b88.
- **After a guarded activation the agent waits until every guard it left on the machine (Guarded::left) is gone, stopped or fired and finished, before it reads the result and moves on; only then is an unreachable or interrupted activation reported rolled back, and only if the previous generation is active (else failed).**
  - Why: A guard left armed restores the previous generation when it fires, which would silently undo a newer release applied in the meantime; reading the previous generation active isn't enough.
- **After a guarded activation the agent waits until every guard it left on the machine (Guarded::left) is gone, stopped or fired and finished, before it reads the result and moves on, giving up 60 s (FIRE_GRACE) plus 15 min (ROLLBACK_WAIT) past the latest guard's deadline, after which the guards still there are named in the unit's detail ('still there: …'); only then is an unreachable or interrupted activation reported rolled back, and only if the previous generation is active (else failed).**
  - Why: A guard left armed restores the previous generation when it fires, which would silently undo a newer release applied in the meantime; reading the previous generation active isn't enough. The bound keeps a guard that never goes from stalling the agent forever, and says so rather than hiding it.
- **A unit that activated nothing retries the release instead of marking its path failed**
  - Why: NotActivated (the controller unreachable while the guard was armed, or armed too late) is reported failed with 'not applied: ...; <previous> is still active', the path is unmarked failed, and the same release is retried, as a failed realise already was (Step::Realise became Step::Retry). The task asked only that the path not be marked failed; retrying is the conventional reading, since the cause is transient and the alternative (move on with last_release set) would leave the machine off the release until a newer one came.

#### CLI (component, building)

The jacquard binary (clap): `check` and `dev`, which evaluate the Nix library they shipped with. Runs on Linux and macOS (Nix doesn't run natively on Windows).

Code: `{"kind":"path","value":"crates/jacquard/**"}`

- **The binary evaluates the Nix library it shipped with**
  - Why: lib_flake.rs finds jacquard.lib from --jacquard-flake / $JACQUARD_FLAKE at run time, else JACQUARD_FLAKE baked in at build time (the Nix package points it at a store path holding this revision's flake.nix, flake.lock and nix/), else the checkout for cargo builds. So an installed binary and the Nix library never drift apart.

##### plan (feature, retired)

`jacquard plan [--rev]`: evaluate the sources into a plan and show it, or its diff against the current release.

Code: `{"kind":"path","value":"crates/jacquard/src/commands/plan.rs"}`

##### deploy (feature, retired)

`jacquard deploy <machine> [--unit U] --push`: build locally or on the controller (or take a prebuilt --store-path), copy the closure over Tailscale SSH and run the same activator behind the same guard, for bootstrap, recovery and controller-less use; app units deploy and roll back too (--unit app:<n> [--rollback]).

Code: `{"kind":"path","value":"crates/jacquard/src/commands/deploy.rs"}`

- **Push mode guards nixos units only; darwin and home-manager units activate without one, and it reports health (systemctl is-system-running) without rolling back on it.**
- **Push mode guards system units (nixos with a systemd timer, darwin with a launchd job) and standalone home-manager units with a previous generation (a user timer on Linux); agent and app units and first home-manager generations activate unguarded. Every unit is verified after activation, and an unhealthy one is rolled back to its previous generation unless the machine's policy says rollback = never.**
  - Why: deploy.rs does this (guard_kind, deploy_unguarded, rollback_unhealthy); the old claim predates the darwin and home-manager guards.
- **Push mode activates nixos, darwin and standalone home-manager units behind the connectivity guard (a systemd timer, a user systemd timer, a launchd job); any guarded unit with no current generation (a first deploy) activates unguarded, since there is nothing to roll back to; agent and app units are unguarded. After reconnecting it checks the new generation is active, then verifies it (nixos: systemctl is-system-running; darwin: activation completed only; home-manager: nothing, its verify is a stub) and rolls an unhealthy result back under rollback = on-failure. A verify that errors (its command can't run) propagates as an error, with no rollback.**
  - Why: Read from crates/jacquard/src/commands/deploy.rs (deploy, deploy_unguarded) and jacquard-activate's guard.rs at 8109849. The old claim said only nixos was guarded and health never rolled back; both changed in 6b3513d.
- **Push mode guards nixos, darwin and standalone home-manager units (a first home-manager generation and agent units activate unguarded); health (systemctl is-system-running on NixOS, an activation that ran to the end on darwin) is judged a settle after the new generation is confirmed active, with the guard still armed, and an unhealthy unit is rolled back (policy rollback = on-failure) before the guard is disarmed.**
  - Why: A unit that fails shortly after the switch must be caught while the guard can still undo the generation; a disarmed guard leaves an unhealthy system with nothing to fall back on if the deployer's own rollback breaks connectivity.
- **The dry run lists, for each guarded unit, the arm, the activation, the settle and the health check (systemctl is-system-running on NixOS, the activation-completed test on darwin, none for home-manager) and the disarm. With rollback = never the summary says the unit's profile may still point at the new generation. A guard window too short to confirm anything is refused before building; a short one prints a warning (guard::check_window).**
  - Why: The spec's minor items: an operator reading the dry run or a failed deploy should see what the guard does and what was left behind.
- **Before arming a guard, push mode lists the target's guards of that unit's kind (guard::leftover: an active jacquard-guard-* timer or service, systemd or --user, or a launchd label) and refuses the unit, naming them and how to clear them; a failed guard service left loaded doesn't count. The dry run shows the check. Guard names come from guard::NAME_PREFIX and guard::new_name, for push mode and the agent alike.**
  - Why: A guard left by an earlier deploy (an interrupted push, another operator's, the agent's) restores an older generation when it fires, which would undo the new deploy. Refusing was chosen over waiting: push mode can't know that guard's deadline (another process armed it), it may be a concurrent deploy in progress, and a silent wait of up to a window plus the rollback is worse than a refusal that names the guard; the operator re-runs once it is gone, or stops it if the deploy that left it is known good.

##### check (feature, done)

`jacquard check [path]`: validate a project's app manifests (its jacquardApps: schema, placeholders, needs, endpoints, routes, platforms) by evaluating the Nix library; it reports each app's errors and fails on any.

Code: `{"kind":"path","value":"crates/jacquard/src/commands/check.rs"}`

- **`jacquard check --machines <source>` also fails when placement.toml (apps.<key>.machine) or jacquard.toml's overrides name a machine the machine source doesn't define; the names come from jacquard.lib.machineNames, which reads configuration names without evaluating any.**
  - Why: Machine names are owned by the machine source and placement only refers to them, so a misspelled machine should fail where it is written, not when a deploy finds nothing to reach (vg-paradigms' graft 01a16a18-44a6). Optional, because an apps-only controller has no machine source.
- **`jacquard check` without `--machines` passes on what it could check and says what it didn't: the deployments repo's machine names, and device needs against the capabilities the machine source states.**
  - Why: The claim on Deployments says device needs are checked only where the machine source is at hand, and that check without it says those checks didn't run; a silent pass would read as 'kvm is fine'.

##### dev (feature, done)

`jacquard dev [app]`: run a project's manifest locally with free ports, ./.jacquard/state/<app>, dev secrets from ./.jacquard/secrets/, app needs bound with --with name=URL, and each route's URL printed.

Code: `{"kind":"path","value":"crates/jacquard/src/commands/dev.rs"}`

- **There is one manifest, rendered for a different target: dev replaces Silk's profiles, process-compose and compose-dev.**
- **`jacquard dev` gives {cache} ./.jacquard/cache/<app>, beside ./.jacquard/state/<app>, kept between runs**
  - Why: The same manifest runs locally; a local cache that survived only one run would make every run start cold, unlike the machine.

##### daemon commands (feature, retired)

`jacquard controller` and `jacquard agent`: run the daemons, plus manual releases of prebuilt closures.

Code: `{"kind":"path","value":"crates/jacquard/src/commands/agent.rs"}`, `{"kind":"path","value":"crates/jacquard/src/commands/controller.rs"}`

##### place (feature, retired)

`jacquard place <app> <machine>`: a convenience that edits placement.toml.

##### drift (feature, retired)

`jacquard drift`: active vs desired generations, and a missing Jacquard layer (a nixos-rebuild switch straight from dotfiles drops it, and the agent, until the next Jacquard deploy; `jacquard deploy` replaces `just build`).

##### fleet commands (feature, retired)

`jacquard status`, `release [--input I]`, `approve <release> [machine...]`, `rollback <machine>[:<unit>] | --input I | --release R` and `logs <machine> [unit]`: the typed actions from the terminal.

##### Enrollment (feature, retired)

`jacquard machines discover` lists tailnet devices not in the fleet; `jacquard enroll <device>` connects over Tailscale SSH, installs Nix if needed, collects facts (system, platform, host key, hardware config, the capabilities it can see), writes the system and host key into machines.toml, prints the machine-source snippet (its capabilities among it) and installs the layer.

- **Enrollment never edits the machine source: it prints the snippet to add.**
- **Enrollment writes only the machine's system and host key into machines.toml. Capabilities it finds on the machine go into the snippet it prints for the machine's declaration in the machine source, never into machines.toml. Two are known only by looking at the machine, not from a module that turns them on, so the machine source declares them by hand: `kvm` (/dev/kvm usable: virtualization enabled in firmware, or nested virtualization under WSL) and a NixOS-WSL machine's GPU (the Windows host's driver exposes /dev/dxg; no NixOS module turns it on), as vg-dotfiles would for vgwsl2.**
  - Why: Graft 01a19a4d asks which capabilities are only known at enrollment: each goes into the machine's declaration in vg-dotfiles, so that declaration stays their one owner and enrollment only suggests it, as it already only prints the machine-source snippet.

#### Dashboard (component, retired)

A tailnet-only TypeScript (Vite) SPA embedded in the binary: fleet grid with units per machine (current vs desired, health), releases with diffs (inputs, units affected, closure delta), approvals, audit log, app detail (routes, needs, logs).

Code: `{"kind":"path","value":"web/dist/*"}`, `{"kind":"path","value":"web/src/*"}`, `{"kind":"path","value":"web/src/gen/*"}`

- **Behind tailscale serve, which identifies the tailnet user against an admin list (no OAuth proxy); it offers only typed actions (release, approve, rollback, restart app, re-run health, logs of declared units), with no free-form commands.**
- **approve and rollback are dashboard actions for admin logins; the loopback-only endpoints are gone**
  - Why: jq-m4 took approve/rollback on POST /api/v1/approve|rollback from loopback only; jq-m6 identifies people (Tailscale-User-Login from tailscale serve on loopback, WhoIs otherwise) and gives actions to admins. Loopback isn't a person once tailscale serve proxies from it (a tagged node's request arrives on loopback without a login), so the loopback endpoints were removed: the CLI posts the Dashboard actions to --controller, identified by WhoIs as an admin. An input rollback became its own action (api.v1.actions.rollback.input).

##### Fleet health (feature, retired)

Online and last seen, Tailscale version, node key expiry warnings and tag/role mismatches.

#### Testing (component, building)

How Jacquard proves it works: pure Nix evaluation tests (nix/tests/apps.nix: the manifest's schema and placeholders, port allocation, the systemd and dev renderers' output) and the Rust unit tests of `check` and `dev`. Phase 2 adds a NixOS evaluation of an app placed through Clan.

Code: `{"kind":"path","value":"nix/tests/**"}`

- **A fixture mirroring the dotfiles layout (a root flake composing per-platform path: subflakes) proves the machine source deploys without any changes.**
- **VM tests inject prebuilt closures instead of evaluating in the VM**
  - Why: Evaluating a flake inside a NixOS VM test would need nixpkgs offline, so push-deploy, pull-deploy and app-deploy hand prebuilt closures in (--store-path, `jacquard controller release --store-path`), the allowlist replaces WhoIs and a fake tailscale records ingress. Polling, evaluation and real tailscaled are therefore not VM-tested; they rest on unit tests.
- **The KVM VM tests move to a Nix remote builder, eventually, rather than a CI workflow waiving ci.closed**
  - Why: The user decided this on 2026-11-09. Jacquard's NixOS VM tests (app-deploy, dashboard, dotfiles-plan, pull-deploy, push-deploy) need KVM, which no machine here has (the obstacle 'No local KVM: the NixOS VM tests can only run in CI'), so they only ever ran in CI's nix flake check. The baseline's ci.closed rule allows keeping a workflow for a check no machine here can run, with a decision that waives the rule; the user chose not to: the tests will run on a Nix remote builder with KVM once vg-dotfiles declares one (its todo 'Nix remote builders: a KVM Linux host for NixOS VM tests, vgmacbook for aarch64-darwin'), placed by what they need (kvm). Until that builder exists they run only where a machine has KVM, and no workflow is kept for them under a waiver.
- **A VM test that needs a unit to fail at a set moment pins its timer's AccuracySec: systemd's default (1 min) lets an OnActiveSec timer fire anywhere in the minute after it.**
  - Why: push-deploy's jacquard-fails timer (OnActiveSec=1s) fired ~5 s after the switch in one run, just after the 5 s settle, and the deploy passed as healthy.

##### End-to-end suite (feature, retired)

A controller plus agents on a headscale test tailnet.

#### Examples (component, done)

A sample app project (hello-app: a tiny HTTP greeter with its manifest: state, a secret, a health check and a route): what the evaluation tests render, and a template for real projects.

Code: `{"kind":"path","value":"examples/**"}`

## Journal

### 2026-10-05 note: The name

The Jacquard loom was the first programmable loom: punched cards chose which threads to raise, so the pattern wove itself. Here the flakes are the card deck, and machines weave themselves to match. Jacquard supersedes Loom and the app half of Silk (design proposal v0.2, 2026-09-30).

_(agent:claude-code)_

### 2026-10-21 misstep: Four milestones built in parallel worktrees, never merged or recorded

On 2026-10-08 one session worked M2, M4, M5 and M6 in parallel worktrees (../jacquard-wt/jq-m2, jq-m4, jq-m5, jq-m6) and stopped before merging: jq-m5 was never committed, jq-m2 and jq-m4 had uncommitted edits, none of it reached the design (M4-M6 stayed 'planned'), and the branches built overlapping pieces independently: two jacquard-git crates, two deployments-source designs, two partial-release mechanisms, two approval/rollback models. Merging them on 2026-10-21 cost more than building them in sequence would have.

Lesson: milestones that touch the same crates (here the controller, its store and the API) are built in sequence on one branch, or each worktree is merged and recorded before the next starts. Parallel worktrees only for work with disjoint files, and each one commits and records its decisions as it goes.

_(agent:claude-code)_

### 2026-10-21 misstep: A typed action's lock was released after its result was sent

actions::Actions::run sent the action's result and only then let the thread end and drop the lock guard, so a caller that had the result and at once ran another action on the same key could get Busy. It passed locally and in WSL and failed on CI (ubuntu under nix, windows). Lesson: release what an operation holds before reporting that it finished, so receiving the report happens after the release; a timing loop finds such a race only sometimes (1-2 runs in 10 here), so the ordering itself is the fix and the test asserts the key is free after every run.

_(agent:claude-code)_

### 2026-10-24 obstacle: No local KVM: the NixOS VM tests can only run in CI

vghydra's NixOS-WSL has no /dev/kvm: nested virtualization is set in .wslconfig (nestedVirtualization=true), but KVM on WSL is currently blocked by a Windows/Microsoft bug. CI's nix flake check is the only place the VM tests run, and on 2026-10-21 GitHub refused to start jobs for billing (run 39653728983), so the VM tests haven't passed on the merged main yet.

_(agent:claude-code)_

### 2026-10-24 misstep: The API trusted any browser request carrying the admin's identity

A fresh agent's review found that a page on any site could make an admin's browser POST a typed action (rollback, approve, restart) to the controller: a text/plain no-cors fetch needs no preflight, tailscale serve (or WhoIs) supplies the admin's login, and the dashboard parser accepted the body. DNS rebinding also made responses readable, since no Host was checked. Fixed in 9a47d8e: Host must be a name the controller answers to, POSTs must be application/json, and Sec-Fetch-Site/Origin cross-site requests are refused. Lesson: an identity that a proxy or the network attaches to every request (tailscale serve, WhoIs) is ambient authority, like a cookie; an API behind it needs the same cross-site defences as a cookie-authenticated web app.

_(agent:claude-code)_

### 2026-10-24 note: Security review: 13 findings, 9 fixed, 4 open

Fixed in 9a47d8e: cross-site use and DNS rebinding (high); body read before identity; reports for releases never released (unlocked later waves); approve racing a superseding release; rollback racing the poller; stale agent commands running after a restart; admin refusals not audited; internal errors returned to callers; unbounded event streams; logs output kept; agent restarting units outside its app; agent applying another machine's or an older desired state. Open (todos): headerless loopback reads through tailscale serve; thread and socket limits; denial rate limiting; real cancellation of release actions.

_(agent:claude-code)_

### 2026-10-24 note: 0.1.0 prepared, not released

Workspace and flake at 0.1.0 (32f745b), README rewritten with a status table, CHANGELOG listing 0.1.0 as unreleased. Not tagged or published: that, making the repo public, and the release blockers (real-fleet runs, the VM tests passing in CI once billing is fixed, enrollment, the four open hardening todos) are the user's call.

_(agent:claude-code)_

### 2026-10-31 note: Took vg-paradigms release 2026.10.9 by its auto subscription

The dry run broke nothing: no rule it would newly break, no license it would block. What moved:
- guidance changed

_(policy:Jacquard)_

### 2026-10-31 note: Took vg-paradigms release 2026.10.10 by its auto subscription

The dry run broke nothing: no rule it would newly break, no license it would block. What moved:
- + ci.contributors-only: Only a project open to contributions runs CI (it declares itself open, and its repo is public): on others' pull requests, and on its release tags when others build on its releases, on GitHub's hosted runners. Every other project has no workflows and GitHub Actions turned off; its checks run locally before every commit (the pre-commit hook, `tend code hook --install`). Projects are closed unless they say otherwise, and none is open yet.
- ~ rust.ci-reads-toolchain: Where a project runs CI, it takes the toolchain from rust-toolchain.toml (rustup reads it when cargo runs); a workflow never pins a second version beside it, except a nightly where only nightly will do (Miri, fuzzing).
- ~ rust.clippy-clean: Code is clippy-clean with warnings denied (cargo clippy --all-targets -- -D warnings), under every feature set the project builds.
- - ci.on-demand
- - ci.private-deps
- scaffold deny.toml changed
- guidance changed

_(policy:Jacquard)_

### 2026-10-31 note: Took vg-paradigms release 2026.10.11 by its auto subscription

The dry run broke nothing: no rule it would newly break, no license it would block. What moved:
- + ci.contributors-only: CI runs only where the checks before a push can't stand in for it: a project open to contributions (it declares itself open, and its repo is public), on others' pull requests and pushes, and on its release tags when others build on its releases; or a check no machine here can run, even handed to another through a Nix remote builder (say which, and why, beside the workflow). Every other project has no workflows and GitHub Actions turned off. Its declared tests and gates run in git hooks: tend's checks before every commit, and all of them before every push. Projects are closed unless they say otherwise, and none is open yet.
- ~ rust.ci-reads-toolchain: Where a project runs CI, it takes the toolchain from rust-toolchain.toml (rustup reads it when cargo runs); a workflow never pins a second version beside it, except a nightly where only nightly will do (Miri, fuzzing).
- ~ rust.clippy-clean: Code is clippy-clean with warnings denied (cargo clippy --all-targets -- -D warnings), under every feature set the project builds.
- - ci.on-demand
- - ci.private-deps
- scaffold deny.toml changed
- guidance changed

_(policy:Jacquard)_

### 2026-11-18 obstacle: A hub worker here couldn't run cargo or read the cargo registry, so rusqlite 0.43 wasn't tried

2026-11-18, hub worker on hub/caps-news-5fa5e883b4f3: every cargo command (even `cargo --version`) and any read under ~/.cargo needed an approval the session couldn't get, and there was no network. So whether rusqlite 0.43 is in the local registry cache, its changelog, and an offline build were all unknown; the news went to a todo instead of the upgrade. A dependency bump dispatched to a hub worker needs cargo allowed in that session (or impl_score run with the bump already in place).

_(agent:hub-worker)_

### 2026-11-22 obstacle: A hub worker on vghydra (Windows) can't commit nix changes: the pre-commit hook runs the nix tests the change reaches, and there is no nix here

Committing the capabilities change (nix/lib, nix/tests, the eval expressions) was refused by the pre-commit hook: `nix flake check -L`, `lib-tests-apps` and `lib-tests` fail in 0.3s with 'nix is not recognized' on vghydra, a native Windows machine with no Nix. The Rust checks it reaches pass. The tests declare no machine need, so the hook can't say they were skipped for want of nix; a commit here needs either those tests to declare what a machine must have (and vghydra to be known not to have it) or the work to be committed on a machine with Nix (vgwsl2, vgkraken). The hub worker didn't bypass the hook (--no-verify): the change waits, staged, in the worktree.

_(agent:hub-worker)_

### 2026-11-22 note: vg-deployments' placement couldn't be checked for kvm needs from here: it has no tend design to read by address

Before landing the kvm check (no machine states `kvm` yet, vg-paradigms' todo 01a1c20b), placement had to be checked for kvm needs that would stop placing. vg-deployments keeps no tend design (`@vg-deployments/...` isn't readable) and the hub worker can't open it otherwise. Indirect evidence only: the estate's Services graph shows no app placed on any machine, and alfred, the one app planned for it, is commented out there and has no device need in its planned manifest. Someone with the repo open should grep its placement and apps/ for `device = "kvm"` before this ships.

_(agent:hub-worker)_

### 2026-11-22 obstacle: Round 1's commits wait on the user's accepts: the commit hook can't pass on vghydra's Windows side

Hub worker, 2026-11-22, branch hub/goal-land-jacquard-round-1-c56204a510af. The capabilities commit (code, docs, review fixes) is refused because the hook runs nix flake check, lib-tests and lib-tests-apps, which fail in 0.3s with no `nix` on Windows; cargo tests, clippy and fmt pass. It commits once proposal 01a201fa (needs = ["nix"] on every Nix check) is accepted, so this machine skips them. The render + ci.yml removal commit is refused for the broken code link Jacquard -> .github/workflows/*, which proposal 01a201e3's unlink fixes. Both changes are left staged in the worktree. The Nix checks themselves passed against this change in the NixOS-WSL distro (vgwsl2), run by the hub session.

_(agent:hub-worker)_

### 2026-11-23 obstacle: nix-darwin's darwin-rebuild and activation scripts couldn't be read from a hub worker (web fetch denied), so the darwin sequence and verify rest on the layout as built before

Asked: what darwin-rebuild switch runs (profile, activate, whether activate-user still exists) and whether activate links /run/current-system itself. The fetch of raw.githubusercontent.com was refused by the session's permissions. The darwin activator keeps set-profile-then-activate as root, and verify assumes activate links /run/current-system last. Whoever next has the source or the Mac: confirm both, and that a generation from before nix-darwin's root-only activation (with activate-user) isn't deployed half-activated.

_(agent:hub-worker)_

### 2026-11-23 misstep: The darwin activator used GNU-only `readlink -e` and a PATH-dependent `nix-env`, and a failing readlink read as "no generation"

Round 2 (8fd14a9) wrote darwin current() and verify on `readlink -e`, which macOS's readlink lacks, and set the profile with bare `nix-env`, which root's ssh PATH on macOS doesn't have; resolve() turned any failure into None. On a Mac every darwin deploy would have gone unguarded and verify would always have failed. The unit tests passed because the fake executor answered any `readlink`.

Lesson: commands for a target that isn't the build machine use only what that target's base system has (or absolute paths from the generation), a command that can't run is kept apart from a negative answer (exit code and stderr), and fake-executor tests pin the exact argv rather than matching on argv[0].

_(agent:hub-worker)_

### 2026-11-23 note: The VM tests run on vghydra's NixOS WSL distro: on main, push-deploy and app-deploy pass, pull-deploy fails

vghydra's NixOS WSL distro (hostname vgwsl2, Nix 2.34.9) has /dev/kvm and system-features kvm nixos-test, so `nix build .#checks.x86_64-linux.{push-deploy,pull-deploy,app-deploy} -L` run there (from a path: copy of a checkout, since a hub worktree's .git holds a Windows path; as a systemd --user unit, with a wsl session held open so the distro doesn't idle out). On main (4c8cf0b, 2026-11-22): push-deploy passed (137s), app-deploy passed (142s), pull-deploy failed: test 'a release delivers an app unit next to the unchanged system' asserts the controller's status `.machines[0] | [release, healthy]` and got [3,false]. The same failure shows on the round 2 fix branch, so it predates it; the fix branch additionally breaks push-deploy and app-deploy (todo 'Guard reconnect rule and resolver…'). This is the KVM machine todo 01a1c2a8…079e waited on, for x86_64-linux.

_(agent:claude-code)_

### 2026-11-23 misstep: Round 2's resolver read stderr over ssh, and app-deploy's first deploy failed

resolve took 'readlink exit 1 with empty stderr' for a missing link and anything else for a broken command. Over ssh, stderr carries ssh's own warnings (the VM tests' UserKnownHostsFile /dev/null prints 'Permanently added' on every connection), so a first app deploy's missing profile became an error. The unit tests passed because their fake executor never wrote to stderr. Lesson: over ssh, decide by exit codes only; fakes that stand in for ssh carry its stderr (fake::SSH_WARNING). Fixed in e61a772.

_(agent:hub-worker)_

### 2026-11-23 misstep: The round 2 reconnect rule rolled back activations that were still running

Round 2 read 'guard pending and the new generation not active' as a died activation and rolled back after disarming. NixOS's switch runs on in its own unit after the ssh session drops, and darwin's and home-manager's activate may too, so the rule could race a live activation with the guard already gone. Lesson: before disarming, find out whether the activation is over (ask its unit where there is one), keep the guard armed while it can't be confirmed, and roll back only with the guard armed. Fixed in e61a772.

_(agent:hub-worker)_

### 2026-11-23 obstacle: push-deploy's unhealthy-generation deploy exited 0 on the round 2 fix branch, and the log didn't say why

In the first VM-test run (vghydra's NixOS-WSL with KVM, 2026-11-22), push-deploy passed on main and failed on the round 2 fix branch: `jacquard deploy target --push --store-path <unhealthy> --guard-timeout 30` exited 0, so health read 'running' 5 s after the switch. Reading the code didn't find the cause: on that path the branch differed only in plain readlink, an is-active before the stop, and the new generation's sw/bin/nix-env (now the running system's again). deployer.fail raised before the output was printed, so 6e62acd runs the expected failures with execute and prints the output and the target's failed units first. The next run on hub/goal-jacquard-round-2-s-09dbe1472233 says which.

_(agent:hub-worker)_

### 2026-11-23 misstep: Health was judged after the guard was disarmed, and push-deploy's failing unit raced the settle

Round 2's reconnect rule (e61a772) disarmed the guard as soon as the new generation was active, then slept HEALTH_SETTLE (5 s) and verified. main does the same (disarm, read current, settle, verify), so the diagnosis 'main settles, the branch skips it' was wrong: both settle 5 s after the disarm. What differed was timing: the test's jacquard-fails timer has OnActiveSec=1s with systemd's default AccuracySec=1min, so it fires anywhere from 1 s to 61 s after the switch; in the failing run it started at 95.83 s, ~0.1 s after the health check, and main passing was luck of the coalescing. Fix: settle, verify, then disarm, with an unhealthy result rolled back while the guard is armed (guarded_activate returns Outcome::Unhealthy), and AccuracySec=100ms on the test's timer. `systemctl is-system-running --wait` was considered and not used: it waits only while the system is 'starting' (boot), which a switch never returns to, so it adds nothing after an activation. Lesson: a timing-dependent VM assertion needs its timing pinned (AccuracySec), and a health check belongs inside the guarded step, before the disarm.

_(agent:hub-worker)_

### 2026-11-23 note: Answered: push-deploy's unhealthy deploy exited 0 because health was judged after the disarm

The obstacle 'push-deploy's unhealthy-generation deploy exited 0 on the round 2 fix branch, and the log didn't say why' (01a2053f-…1ee0) is answered by the misstep 'Health was judged after the guard was disarmed, and push-deploy's failing unit raced the settle' (01a2054e-…4960): the test's failing timer fired anywhere in the minute after the switch (AccuracySec defaulted to 1 min), and health was judged after the disarm. Fixed in 4616f6c; push-deploy passed in vghydra's NixOS-WSL on the merged series (28f7928).

_(agent:hub-worker)_

### 2026-11-23 misstep: pull-deploy assumed an app-only manual release leaves the system as it runs

The subtest 'a release delivers an app unit next to the unchanged system' released only app:hello after a release whose system the guard rolled back. The release carried that broken system forward, the agent skipped it, and the machine read unhealthy. An earlier review guessed at this but didn't confirm it. Lesson: a manual release (`jacquard controller release --store-path`) replaces only the units it names. After a rolled-back or failed release, name every unit whose desired path should move, the running system included.

_(agent:hub-worker)_

### 2026-11-23 obstacle: The remodel's removal commits were refused until the round's trust grant: retirements were proposals, and the hook refuses broken code links

Hub worker, 2026-11-23. The first removal commit was refused by the hook's `tend check`: the design's code links pointed at deleted files, and at `propose` trust the retirements were proposals. The worker couldn't set areas aside either (writing outside the worktree, git plumbing and the stash were not allowed). The user granted hub-worker `trusted` on Jacquard for the round; retirements then committed directly and each area committed with its retirement. Claim retirements and replacements still go to the user. Also learned: the hook's `tend check` reads the worktree, not the index, so a later area's deleted or new files in the worktree break an earlier area's commit; restore them (git restore --worktree) until their own commit.

_(agent:hub-worker)_

### 2026-11-23 note: The rewritten Nix evaluation tests haven't run yet

nix/tests/apps.nix was rewritten in the remodel (manifest validation, removed parts refused, port allocation, systemd and dev renderers) on vghydra's Windows side, where neither nix nor WSL was reachable from the worker's shell; the hook skips Nix checks there. Run `nix flake check` (or `nix build .#checks.x86_64-linux.lib-tests-apps`) on a machine with Nix before relying on them; expected strings were checked by reading manifest.nix, not by evaluation.

_(agent:hub-worker)_

### 2026-11-23 note: `jacquard plan --json` is gone, so thalam's reader of it loses its input

The plan export (plan schema 2) was removed with the placement machinery on 2026-11-23. thalam read it; it is to read Clan's inventory instead. Nothing in Jacquard replaces the export.

_(agent:hub-worker)_

### 2026-11-24 misstep: An app need was a typed URL, and renumbered ports re-pointed it silently

The first mkClanService took needs.<n> as a required URL. Ports on a machine follow the sorted list of every endpoint, so placing another app renumbers them (clanPortsAcrossApps moved hello from 41000 to 41001), and a loopback URL typed for a need then reached whatever took the old port, credentials included, with nothing failing. Lesson: anything that reaches an allocated port reads it from the configuration; needs.<n>.url is now optional and unset resolves through jacquard.apps on the same machine. Found by a fresh review of the branch.

_(agent:hub-worker)_

### 2026-11-24 note: Alfred's manifest through mkClanService: what isn't carried yet

Alfred's jacquardApps.alfred (fixture nix/tests/fixtures/alfred.nix) validates and renders: one hardened unit, two vars generators (key, owner), state backed up, alfred.example.org exported. What the service doesn't carry: (1) `--auth tailnet` reads the caller from a loopback peer's Tailscale login; behind a proxy serving the endpoints.hosts hostname the peer is the proxy, so tailnet auth needs `tailscale serve` in front (todo: the clan-community tailscale service) or the placement sets params.auth = "pairing". (2) The route's websockets and root-only prefix aren't in Clan's endpoints export; only jacquard.apps.alfred.routes says them, for a proxy to read. (3) XDG_CACHE_HOME = {state}/cache puts the cache in backed-up state, waiting on the {cache} graft (01a20224). (4) needs.owner can't be optional and a route can't say local/personal, Alfred's own todo. (5) The health check (/api/health) gates nothing under Clan: it is renderer meta only. The fixture was copied from Alfred's flake by an earlier worker and matches Alfred's claim on it; it wasn't diffed against Alfred's flake.nix here.

_(agent:hub-worker)_

### 2026-11-25 note: Took vg-paradigms release 2026.11.23 by its auto subscription

The dry run broke nothing: no rule it would newly break, no license it would block. What moved:
- nothing in the rules

_(policy:Jacquard)_

## Milestones

- **M0 Scaffold**: Workspace, flake, CI, justfile. (done)
- **M3 Manifest core**: The app manifest (schema 1) and its validation (`jacquard check`), `jacquard dev`, the systemd renderer and port allocation as pure Nix, with their evaluation tests; everything else removed (the user's decision of 2026-11-23). (open)
- **M4 Input bumps**: App-input and scheduled bumps in the deployments repo, regression gating, approvals, waves. (done)
- **M9 Clan service**: jacquard.lib.mkClanService: an app's flake exports clan.modules.<app> = jacquard.lib.mkClanService self.jacquardApps.<app>, placed with Clan's inventory; secret needs become vars generators, state becomes clan.core.state, routes become the endpoints.hosts export, ports come from allocatePorts. Proven on Alfred. (open)

## Todos

### Open

- [ ] jacquard.lib.mkClanService: a Clan service built from a manifest (doing, 2026-11-23)
- [ ] A clan-community `tailscale` service with a `tailscale serve` role, for apps' routes (open, 2026-11-23)
- [ ] Ask Clan for an optional `port` on its endpoints export (open, 2026-11-23)
- [ ] Prove the Clan service on Alfred (open, 2026-11-23)
- [ ] Declare Jacquard open to contributions (extends.toml contributions = "open") and re-render (open, 2026-11-24)

### Closed

- [x] Cargo workspace with the first crates from DESIGN.md §19 (plan, nix, git, tailscale, activate, binary); the rest are added at their milestone (done, 2026-10-05)
- [x] Create the `vg-deployments` repo (`C:\vg-workspace\projects\vg-deployments`, github `vaibhav-gopal/vg-deployments`); add a manifest to alfred; deploy alfred to vgnixmini (done, 2026-10-05)
- [x] App-input + scheduled triggers (poll; optional GitHub checks gate) → bump in the deployments lock only (done, 2026-10-05)
- [x] Stage guard (port from `Loom/loom-cli/loom_deploy/cd.py` `update_bundle`) (done, 2026-10-05)
- [x] drvPath diff → affected units; regression-only gating (port `_validate_bump`) (done, 2026-10-05)
- [x] Lock commit, rebase-or-abort, deploy key (deployments repo only; machine source is read-only) (done, 2026-10-05)
- [x] Policies, waves, approval supersession, partial releases (done, 2026-10-05)
- [x] `container` renderer: layered OCI image from the package closure + podman systemd unit (done, 2026-10-05)
- [x] `image` runtime: pinned digest fetched via Nix (done, 2026-10-05)
- [x] `compose` runtime: env file + publish-only override; never parse or generate networks (done, 2026-10-05)
- [x] Built-in per-machine Postgres app unit; per-app database/role; generated password (done, 2026-10-05)
- [x] `device` needs (gpu, kvm) against reported capabilities (done, 2026-10-05)
- [x] Backups for `state.backup` (restic target from placement) (done, 2026-10-05)
- [x] `jacquard dev --container` (done, 2026-10-05)
- [x] `jacquard-api` + HTTP/SSE; `tailscale serve` identity; typed actions, deny by default (done, 2026-10-05)
- [x] Controller polls the deployments source (plan/deploy take `--deployments`) (done, 2026-10-05)
- [x] `web/`: fleet grid, releases + diffs, approvals, audit, app detail (done, 2026-10-05)
- [x] Release rollback (done, 2026-10-05)
- [x] `machines discover`, `enroll` (writes the system and host key to `machines.toml`, prints the machine-source snippet with the capabilities it finds, installs layer) (dropped, 2026-10-05)
- [x] `public` routes via Funnel; Funnel-only `/hooks/github` (dropped, 2026-10-05)
- [x] Key-expiry + tag-mismatch warnings (dropped, 2026-10-05)
- [x] Headscale end-to-end VM suite (dropped, 2026-10-05)
- [x] Notification sinks (done, 2026-10-05)
- [x] Weft-generated API types (`schema/jacquard.weft`) (done, 2026-10-05)
- [x] Controller host (dropped, 2026-10-05)
- [x] `extendModules` on nix-darwin (dropped, 2026-10-05)
- [x] podman vs docker (dropped, 2026-10-05)
- [x] Tailscale Services availability (dropped, 2026-10-05)
- [x] Postgres major upgrades (dropped, 2026-10-05)
- [x] `lan` exposure level (dropped, 2026-10-05)
- [x] darwin builds when the Mac is offline (dropped, 2026-10-05)
- [x] Lock-splice rollback per input (port `_previous_locked_node`, `rollback_bundle`) (done, 2026-10-05)
- [x] Platform checks at placement (DESIGN.md §4.2): manifest `platforms` and non-native runtimes done; builder availability per system left (done, 2026-10-05)
- [x] App deploys on a non-NixOS systemd Linux machine with only Nix + agent (enroll installs Nix) (dropped, 2026-10-05)
- [x] `jacquard dev` (ports, `./.jacquard/state`, dev secrets, `--with`) (done, 2026-10-05)
- [x] `jacquard place` (skipped: `check --fix-lock` writes the lock) (done, 2026-10-05)
- [x] Deploy dotfiles to vgkraken, vgnixmini, vgwsl2, vgmacbook (dropped, 2026-10-05)
- [x] vgwsl2 runs its own `tailscaled` node (done, 2026-10-05)
- [x] `jacquard deploy <machine> --push` over Tailscale SSH + connectivity guard (VM test `checks.x86_64-linux.push-deploy`) (done, 2026-10-05)
- [x] `jacquard-activate`: `nixos`, `darwin`, `home-manager`, `agent` activators — nixos + home-manager done, darwin structural (untested), `agent` left; local/ssh executors (done, 2026-10-05)
- [x] `jacquard-nix`: `flake.lock` model + per-input splice (subtree-aware) + `find_previous` (done, 2026-10-05)
- [x] Controller: polling both sources, releases, SQLite state — machine source done (`nix flake metadata` poll → layered eval → drvPath diff → build affected → `releases`/`release_machines`/`machine_status`/append-only `events`); deployments source is M3. Polling/eval isn't VM-tested (needs nixpkgs offline): the VM test injects releases with `jacquard controller release --store-path` (done, 2026-10-05)
- [x] `jacquard-nix`: eval/build/copy wrappers (argv only, timeouts) (done, 2026-10-05)
- [x] `nix/modules/layer`: agent (stub `jacquard agent`) + app host for NixOS, applied via `extendModules`; `jacquard plan --layered` (done, 2026-10-05)
- [x] `jacquard plan --machines <flakeref> [--json]` (per-machine eval errors reported, not fatal) (done, 2026-10-05)
- [x] `nix/lib`: machine-source default derivation (`?dir=nix`, WSL detection via `config.wsl.enable`, embedded `homeConfigurations`) (done, 2026-10-05)
- [x] `jacquard-plan`: plan schema v2, validation, pretty diff (done, 2026-10-05)
- [x] `justfile`; CI: Rust on Linux/macOS/Windows, `nix flake check` on Linux/macOS (done, 2026-10-05)
- [x] `flake.nix`: inputs nixpkgs (26.05) + crane only; package, dev shell, checks, `lib`, pure-eval `nix/tests` (done, 2026-10-05)
- [x] darwin: agent launchd plist install; check whether `darwinSystem` exposes `extendModules` (it does; layer untested: nix-darwin is not an input, so no pure-eval test) (dropped, 2026-10-05)
- [x] Signed binary cache on the controller (`nixosModules.controller` runs harmonia; agents trust it via `services.jacquard.agent.cache`) (done, 2026-10-05)
- [x] `jacquard-tailscale`: LocalAPI `WhoIs`, status — `WhoIs` done (parsing unit-tested; untested against a real tailscaled), status left; WhoIs tags not yet checked against the plan (done, 2026-10-05)
- [x] Offline convergence to the latest release (done, 2026-10-05)
- [x] `app` needs: loopback on same machine, tailnet URL otherwise; startup ordering (done, 2026-10-05)
- [x] Ingress: `local` + `tailnet` via Tailscale Services, path fallback for `prefix = "supported"` — rendered + `TailscaleServe` reconcile done (VM test uses a fake `tailscale`); untested against a real tailscaled (dropped, 2026-10-05)
- [x] Secrets: decrypted per machine to `/run/jacquard/secrets/<app>/` with the `age` CLI (no `jacquard-secrets` crate), `LoadCredential=`; `{needs.x.value}` wrapper (env only) (done, 2026-10-05)
- [x] Agent: long-poll, realise, activate in order, guard, health, report (done, 2026-10-05)
- [x] Renderers: systemd (hardened, loopback-only, timers), launchd (pure-eval only), dev (done, 2026-10-05)
- [x] Port allocation + `jacquard.lock` (stable, never renumbers; `jacquard check --fix-lock`) (done, 2026-10-05)
- [x] `app` activator + app host linking units into `/run/systemd/system` (VM test `checks.x86_64-linux.app-deploy`) (done, 2026-10-05)
- [x] `jacquard check` (evaluates the same library; no Rust re-implementation) (done, 2026-10-05)
- [x] Manifest schema v1 in `nix/lib` (validation function), placeholder resolution (done, 2026-10-05)
- [x] Fixture mirroring the dotfiles layout (root composing `path:` subflakes) deploys unchanged (done, 2026-10-05)
- [x] Agent: `agent` unit kind (self-update is implicit: the agent exits after a switch and systemd restarts it from the new generation); approvals/waves/`manual` policy are ignored until M4 (done, 2026-10-05)
- [x] NixOS VM tests: activation + rollback (`push-deploy`; `pull-deploy`: converge, guard rollback, offline catch-up, signature check) (done, 2026-10-05)
- [x] `jacquard drift` incl. "Jacquard layer missing" detection (done, 2026-10-05)
- [x] `mkDeployments`: placement.toml, machines.toml, third-party `apps/` (jacquard.toml stays `plan --overrides`) (done, 2026-10-05)
- [x] Tests for jacquard-git once it has code (done, 2026-10-05)
- [x] Add `tend: <node path>` lines to module doc comments (done, 2026-10-05)
- [x] launchd renderer: `after` ordering and darwin app activation (dropped, 2026-10-05)
- [x] Connectivity guard for darwin and home-manager units (done, 2026-10-05)
- [x] Push mode: roll back on failed health (done, 2026-10-05)
- [x] Dispatch builds to remote builders by system; partial releases when a builder is offline (done, 2026-10-05)
- [x] Choose the project's license (done, 2026-10-05)
- [x] Baseline release 2026.10: render again (`tend baseline render --write`) (done, 2026-10-05)
- [x] Join vgwsl2 to the tailnet: sudo tailscale up --ssh (once, interactive) (dropped, 2026-10-05)
- [x] alfred: flake exposing packages.<system>.alfred-server plus a jacquardApps.alfred manifest, in the alfred repo (done, 2026-10-05)
- [x] Place alfred on vgwsl2 in vg-deployments ([apps.alfred], tailnet route alfred), run jacquard check --fix-lock, and deploy it (dropped, 2026-10-05)
- [x] Baseline release 2026.10.2: render again (`tend baseline render --write`) (dropped, 2026-10-09)
- [x] Baseline release 2026.10.3: render again (`tend baseline render --write`) (dropped, 2026-10-16)
- [x] Placement and manifest: expose = personal|scoped|public, [edge], [personal], [access.<group>], machine-service routes, routes.<r>.admin; checks for admin and tcp routes never public and scoped routes naming a group (dropped, 2026-10-21)
- [x] cloudflared per machine: render Tunnel ingress rules into the app unit, reconcile at activation (with Access JWT validation for scoped rules), Tunnel credentials as a machine secret; enrollment records the machine's Tunnel in machines.toml (dropped, 2026-10-21)
- [x] Controller edge reconcile: DNS records and Access applications, groups and service-token policies from released rollouts, in fail-closed order, only Jacquard-tagged objects; audiences to agents; exposures and drift in the dashboard (dropped, 2026-10-21)
- [x] Personal names: the controller answers the personal domain on the tailnet; per-machine wildcard certificate through DNS-01 in the ingress (dropped, 2026-10-21)
- [x] Owner's Cloudflare setup Jacquard relies on: Zero Trust team, GitHub login method (OAuth app on the team domain) and one-time PIN, the colleagues org/teams, service tokens, a Cloudflare API token for the controller (zone DNS edit, Access edit), and _acme-challenge.me delegated to a zone of its own (dropped, 2026-10-21)
- [x] Owner's Tailscale and machine setup: split DNS for the personal domain pointing at the controller, tailnet ACLs, node sharing for single trusted people, sshd trusting Cloudflare Access's SSH CA (dotfiles), WARP private networking for the few who need it (dropped, 2026-10-21)
- [x] Container runtimes on real hosts: the layer configures the engine (/etc/containers policy and storage for podman, or docker) when a machine has container apps, and a VM test runs a container, an image and a compose app (dropped, 2026-10-21)
- [x] Run the VM tests (app-deploy, dashboard, dotfiles-plan, pull-deploy, push-deploy) on the merged main: they evaluate, but nothing here has KVM; they run on a Nix remote builder with KVM (dropped, 2026-10-21)
- [x] Remove the finished worktrees (../jacquard-wt/jq-m2, jq-m4, jq-m5, jq-m6) and their branches: all four are merged into main (done, 2026-10-21)
- [x] Baseline release 2026.10.4: render again (`tend baseline render --write`) (dropped, 2026-10-23)
- [x] Baseline release 2026.10.4: LICENSE.md, LICENSES/ and REUSE.toml are as the baseline renders them (LICENSE.md differs from what the baseline renders, LICENSES/AdditionRef-Open-Project-Exception-1.0.txt differs from what the baseline renders, LICENSES/LicenseRef-Royalty-Free-1.0.txt differs from what the baseline renders) (dropped, 2026-10-23)
- [x] Baseline release 2026.10.5: LICENSE.md, LICENSES/ and REUSE.toml are as the baseline renders them (LICENSE.md differs from what the baseline renders, LICENSES/AdditionRef-Open-Project-Exception-1.0.txt differs from what the baseline renders, LICENSES/LicenseRef-Commercial-1.0.txt differs from what the baseline renders, LICENSES/LicenseRef-Royalty-Free-1.0.txt differs from what the baseline renders) (dropped, 2026-10-24)
- [x] Baseline release 2026.10.5: render again (`tend baseline render --write`) (dropped, 2026-10-24)
- [x] Run `tend baseline render --write` (it rewrites the Tend hooks in .claude/settings.json, so it's the user's): brings LICENSE.md, LICENSES/, AGENTS.md, the skills and deny.yml to baseline 2026.10.5 (done, 2026-10-24)
- [x] Loopback without a login header counts as a reader: tagged nodes through tailscale serve can read status, latest and events. Separate the local CLI path (a unix socket) from the port serve proxies, then require a login or a fleet machine for reads; until then Funnel must stay off the controller's port (dropped, 2026-10-24)
- [x] Bound the HTTP server: a worker pool and connection cap instead of a thread per request, socket read/write timeouts (slowloris), and a WhoIs cache per peer (dropped, 2026-10-24)
- [x] Rate-limit or coalesce denial events per actor and path before they reach the append-only audit log, and a retention scheme compatible with append-only (archived segments) (dropped, 2026-10-24)
- [x] Real cancellation for approve, rollback and input rollback: pass Cancel into the pipeline and store operations and check it between steps (today a timed-out action may still finish, and says so) (dropped, 2026-10-24)
- [x] Baseline release 2026.10.6: render again (`tend baseline render --write`) (done, 2026-10-31)
- [x] Baseline release 2026.10.7: render again (`tend baseline render --write`) (done, 2026-10-31)
- [x] Baseline release 2026.10.8: render again (`tend baseline render --write`) (done, 2026-10-31)
- [x] Baseline release 2026.10.9: render again (`tend baseline render --write`) (done, 2026-10-31)
- [x] Baseline release 2026.10.10: render again (`tend baseline render --write`) (done, 2026-10-31)
- [x] Baseline release 2026.10.11: render again (`tend baseline render --write`) (done, 2026-10-31)
- [x] Baseline release 2026.10.12: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.13: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.14: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.15: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.16: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.17: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.18: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.19: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.20: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.21: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.22: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.23: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Baseline release 2026.10.24: A project closed to contributions (the default) has no CI: no workflows, and GitHub Actions turned off. Its declared tests and gates run in git hooks (tend's checks and the tests a change reaches before a commit, all of them before a push), and checks for other systems run on your own machines through Nix remote builders. A check no machine here can run is the exception: its workflow stays, with a decision in the journal that waives ci.closed and says why. (done, 2026-11-02)
- [x] Render the baseline again for licensing: LICENSE.md (rendered 2026-10-25) predates combos.toml's change of 2026-10-31; a render after it (Weft's) says the project takes no contributions, where Jacquard's still carries the MIT-0/DCO contribution terms (done, 2026-11-09)
- [x] Read machine capabilities from the machine source's export (estate.<host>.capabilities), not machines.toml (done, 2026-11-10)
- [x] Run the NixOS VM tests on a Nix remote builder with KVM, not in CI (dropped, 2026-11-10)
- [x] Move rusqlite 0.41 to 0.42 (jacquard-controller's store and rollout), with the controller's tests as the check (dropped, 2026-11-16)
- [x] Check gpu device needs against the machine source's capabilities, then take capabilities out of machines.toml (dropped, 2026-11-18)
- [x] Move rusqlite 0.41 to 0.43 (jacquard-controller's store and rollout), with the controller's tests as the check (done, 2026-11-18)
- [x] Commit round 1 on hub/goal-land-jacquard-round-1-c56204a510af, then mark the capabilities and baseline-render todos done (done, 2026-11-22)
- [x] Clear what the CI removal left stale: todo 01a15f4f..395d, graft 01a19343, deny.toml's header (done, 2026-11-22)
- [x] home-manager verify: check the activated generation is current, not always healthy (dropped, 2026-11-23)
- [x] Darwin activation: portable link checks, absolute nix-env, honest guard reporting (round 2's review) (dropped, 2026-11-23)
- [x] macOS nix-env: absolute paths for the agent and app profiles, and vgmacbook's darwin generation has sw/bin/nix-env (dropped, 2026-11-23)
- [x] launchd guard: a reconnect that lands while the job is rolling back kills it with `launchctl remove` (dropped, 2026-11-23)
- [x] darwin health: check launchd jobs after activation, not only that activate completed (dropped, 2026-11-23)
- [x] home-manager verify checks something: the new generation is current-home, and on Linux `systemctl --user is-system-running` (dropped, 2026-11-23)
- [x] Guard reconnect rule and resolver: what the VM tests and the review of the round 2 fixes found (dropped, 2026-11-23)
- [x] pull-deploy VM test: a release with an app unit leaves the machine unhealthy ([3,false]) (done, 2026-11-23)
- [x] Run push-deploy, pull-deploy and app-deploy on hub/goal-jacquard-round-2-s-09dbe1472233 (e61a772, 6e62acd), and if push-deploy's unhealthy deploy still exits 0, find why from the printed output (done, 2026-11-23)
- [x] The guard's rollback on nix-darwin whose Nix nix-darwin doesn't manage (nix.enable = false, e.g. the Determinate installer): the restored generation has no sw/bin/nix-env, so the launchd job can't set the system profile (done, 2026-11-23)
- [x] Run push-deploy and app-deploy on hub/goal-jacquard-s-round-2-da5bb699670b in vghydra's NixOS-WSL distro (nix build .#checks.x86_64-linux.push-deploy -L, and app-deploy); then the branch is merge-ready (done, 2026-11-23)
- [x] Guard after round 2: rollback racing the guard near the deadline, home-manager confirmation, darwin nix-env, reporting (done, 2026-11-23)
- [x] Run push-deploy and app-deploy on hub/goal-make-the-push-deploy-5028ad7da964 (b8780e3) in vghydra's NixOS-WSL; then the branch is merge-ready (dropped, 2026-11-23)
- [x] Guard handover's error paths, home-manager's user-level guard surviving logout, and honest outcomes (done, 2026-11-23)
- [x] Say what a release carries forward, and warn when it carries a unit that failed (done, 2026-11-23)
- [x] Run push-deploy, pull-deploy and app-deploy on hub/goal-the-push-deploy-guard-01be04d57dc0 (2fef549) in vghydra's NixOS-WSL; then the branch is merge-ready (done, 2026-11-23)
- [x] Check on vgmacbook which launchd domain the guard's `launchctl submit` lands in over ssh, and whether it outlives the session (root for darwin, the user for home-manager) (dropped, 2026-11-23)
- [x] Guard after the handover: retry the first arm, duplicate claims, a leftover guard before a deploy (dropped, 2026-11-23)
- [x] Run push-deploy, pull-deploy and app-deploy on hub/goal-jacquard-s-guard-follow-f01adb69ea42 (65ae2d1, a616fd2) in vghydra's NixOS-WSL; then the branch is merge-ready (dropped, 2026-11-23)
- [x] Agent: a guarded activation interrupted before anything was activated (the first arm's answers lost) still marks the path failed (done, 2026-11-23)
- [x] Guard and release after the follow-ups: a late first arm, pull-mode Interrupted reported as rolled back, a false carried-failure warning, the agent skipping the leftover check (done, 2026-11-23)
- [x] Run push-deploy, pull-deploy and app-deploy on hub/goal-close-the-gaps-a-08a47764d182 (ca9b406..9d96f92) in vghydra's NixOS-WSL; then the branch is merge-ready (dropped, 2026-11-23)
- [x] Guard-gaps branch: a minimum window that never activates, an unbounded agent retry, not-applied reported as failed (dropped, 2026-11-23)
- [x] Switch Jacquard's license to MIT once the baseline has an mit combo (done, 2026-11-24)

## Design batches

```text
01a10ae1-7b02..8a6a  2026-10-05 07:05  user             1 op(s)  start the design of Jacquard
01a10ae1-cf22..766c  2026-10-05 07:05  user             1 op(s)  Extends vg-paradigms (rust) @ 06444df
01a10aed-2a89..bc9f  2026-10-05 07:17  user             90 op(s)  todos read from TODO.md
01a10aff-8705..f480  2026-10-05 07:38  agent:claude-code 203 op(s)  Read DESIGN.md (v0.2) into the design: areas, components and features with statuses from its as-built notes, milestones M0-M8, rules, relations, prior art and the decisions behind it. Checked with fresh agents (doc_check: 0.828). (proposal 01a10aff-8704-71f6-a484-b4fadafc8bf3, proposed by agent:claude-code, accepted by user)
01a10df6-5a44..1848  2026-10-05 21:26  agent:claude-code 299 op(s)  Link every node to its code so ownership covers the repo, add the examples the VM test renders, correct two statements the doc check flagged as overclaiming, and declare the crate dependencies Cargo shows.; Attach the test commands CI and the flake run (cargo test per crate, clippy, fmt, the Nix eval and VM checks) with the test files they run; declare the couplings the code shows between features inside a crate; record decisions visible in the commit history and code.; Project graphs for this repo: the crate dependency graph (from Cargo.toml), the release pipeline and its data flow (DESIGN.md §12-13, with what is built), the owners of each fact (§4), and the unit kinds with their sources and activators (§10.1, §11.2).; Link the todos imported from TODO.md to the nodes they belong to and the milestones they serve; hand the open design questions (DESIGN.md §22) to the user; add todos for gaps the adoption found.; Close the last ownership gaps (repo-level config, docs, agent and Tend metadata belong to the root), give the argv-only rule a deterministic check (it holds today), take the CLI off M1 since the one binary grows with every milestone (it depends on M2's controller and agent), and leave the license choice to the user. (proposal 01a10b05-eac4-709d-9f2c-1608fe84868f, proposed by agent:claude-code, accepted by user)
01a10dfd-24f6..252c  2026-10-05 21:34  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10 (The baseline brought up to date with its projects: nix, rust-python and cpp-cmake profiles; rust rules for CI toolchains, additive features and cargo-deny; toolbox tools, patterns and stacks; MPL-2.0 allowed; the owner's contact rendered as SECURITY.md and CONTACT.md; conduct: other projects and Tend are asked through grafts): 6 rule change(s), 0 new todo(s) (proposal 01a10dfc-5547-7792-b59e-e36e16db281e, proposed by baseline:vg-paradigms, accepted by user)
01a10e56-d33a..96ef  2026-10-05 23:12  user             1 op(s)  Licensed GPL-3.0-only WITH AdditionRef-Open-Project-Exception-1.0 OR LicenseRef-Royalty-Free-1.0 OR LicenseRef-Commercial-1.0
01a10e57-c8b0..04cd  2026-10-05 23:13  user             1 op(s)
01a10e57-c8e4..ed63  2026-10-05 23:13  user             1 op(s)
01a10e59-ebb5..3d78  2026-10-05 23:15  user             1 op(s)
01a10e59-ebd3..e8d6  2026-10-05 23:15  user             1 op(s)
01a10e59-ebef..74d1  2026-10-05 23:15  user             1 op(s)  todo: Join vgwsl2 to the tailnet: sudo tailscale up --ssh (once, interactive)
01a10e59-ec09..4776  2026-10-05 23:15  user             1 op(s)  todo: alfred: flake exposing packages.<system>.alfred-server plus a jacquardApps.alfred manifest, in the alfred repo
01a10e59-ec24..d4dd  2026-10-05 23:15  user             1 op(s)  todo: Place alfred on vgwsl2 in vg-deployments ([apps.alfred], tailnet route alfred), run jacquard check --fix-lock, and deploy it
01a122b6-ead9..14ac  2026-10-09 22:09  baseline:vg-paradigms 2 op(s)  Upgrade to vg-paradigms release 2026.10.1 (The conduct enforced: 30 guards in agents/guards.toml; the owner's links in global/contact.toml and CONTACT.md, whose royalty-free row shows only where the license offers it; README blocks for contact and socials; statuses of the user's tools rest on their milestones): 0 rule change(s), 0 new todo(s) (proposal 01a1229b-de70-74d2-828a-ffd9419e8f1f, proposed by baseline:vg-paradigms, accepted by user)
01a122c0-76fc..6944  2026-10-09 22:20  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.2 (CI reads private repos through a deploy key per dependency (pattern, avoid pattern, rule ci.private-deps); a powershell profile; pester and psscriptanalyzer on trial; commit.checks-first only in Rust repos; weft and jacquard re-judged at their milestones): 1 rule change(s), 0 new todo(s) (proposal 01a122bf-ebe8-7745-8ed4-b216a13bdb86, proposed by baseline:vg-paradigms, accepted by user)
01a1471e-7183..32b2  2026-10-16 23:48  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.3 (From nine moved projects: generated code is run, not only snapshotted; a stated preference is recorded as a decision; patterns for shared conformance vectors, verified generated output, a byte-order-mark check and alternating benchmarks; Rust CI per architecture and feature set, fuzzing for untrusted bytes (cargo-fuzz on trial); sanitizers for C++; the conduct's 'nothing enters a project uninvited'), by your propose subscription: 2 rule change(s), 0 new todo(s) (proposal 01a14715-4dc0-7229-bb2b-b147f0492266, proposed by baseline:vg-paradigms, accepted by user)
01a15b1b-1afa..f250  2026-10-20 20:57  agent:claude-code 2 op(s)  A stale decision re-read against Cargo.toml: its workspace lints are as decided. (proposal 01a15aff-3008-77df-9012-109205147d66, proposed by agent:claude-code, accepted by user)
01a15f8f-4052..b13e  2026-10-21 17:43  agent:claude-code 104 op(s)  Merging the parallel milestone worktrees (jq-m2, jq-m4, jq-m6, jq-m5) into main: the misstep that produced them and the decisions taken where they overlapped.; The access tiers of vaibhavgopal.dev, from the portfolio work, as Jacquard's exposure model: every self-hosted app is placed in exactly one tier, Cloudflare in front of everything people outside the tailnet reach, the tailnet for personal apps.; How Jacquard carries the access tiers: which part owns each Cloudflare and Tailscale object, the order that keeps scoped routes closed when anything is missing, where personal names and their certificates come from, and what stays the owner's own Cloudflare and Tailscale setup.; Bring the design level with the merged milestone work: statuses of what M2, M4, M5 and M6 built (done where tests cover it, building where only nix eval or no VM test does), links for files no node owned, claims reaffirmed after their code moved in the merges, and the todos the merges finished. (proposal 01a15f50-1813-733e-92cb-55da918cc2e5, proposed by agent:claude-code, accepted by user)
01a15f8f-4053..19ca  2026-10-21 17:43  user             1 op(s)  read 36 item(s), as accepted (proposal 01a15f50-1813..c2e5)
01a15fbe-ae39..d042  2026-10-21 18:34  agent:claude-code 3 op(s)  Record the lock-ordering race CI found after the merges, with its lesson. (proposal 01a15fbd-04fd-7787-b69f-f85edfa92060, proposed by agent:claude-code, accepted by user)
01a15fbe-ae39..86a6  2026-10-21 18:34  user             1 op(s)  read 1 item(s), as accepted (proposal 01a15fbd-04fd..2060)
01a15fee-e781..e605  2026-10-21 19:27  agent:claude-code 2 op(s)  The four milestone worktrees and their branches were removed at the user's request (all merged into main, all clean). (proposal 01a15fc3-a952-719f-bce3-b49d3238c015, proposed by agent:claude-code, accepted by user)
01a16a84-d174..b64e  2026-10-23 20:47  baseline:vg-paradigms 4 op(s)  Upgrade to vg-paradigms release 2026.10.4 (License texts reworked (end users licensed, a funding cap, Ontario law, the commercial indemnity capped); CI on demand with checks before every commit; no agent trailers in commits; Tend's own guards moved into Tend; the website is vaibhavgopal.dev; third-party paths in LICENSE.md; the baseline names no Tend tools and copies no project's facts), by your propose subscription: 5 rule change(s), 1 new todo(s) (proposal 01a16a6f-4ee6-768c-8f3a-df29b2d01234, proposed by baseline:vg-paradigms, accepted by user)
01a16a84-d174..0bb2  2026-10-23 20:47  user             1 op(s)  read 2 item(s), as accepted (proposal 01a16a6f-4ee6..1234)
01a16ba8-df75..3280  2026-10-24 02:06  baseline:vg-paradigms 4 op(s)  Upgrade to vg-paradigms release 2026.10.5 (License texts accepted provisionally (no DRAFT banner; a lawyer still reviews the commercial agreement before its first signature); combo withheld for code you don't own; each checkable rule says who fixes it and how; CI on demand; the Actions budget's state is expected, not a failure), by your propose subscription: 9 rule change(s), 1 new todo(s) (proposal 01a16b9d-3cf4-750a-9065-53a017999ee0, proposed by baseline:vg-paradigms, accepted by user)
01a16ba8-df75..4c22  2026-10-24 02:06  user             1 op(s)  read 2 item(s), as accepted (proposal 01a16b9d-3cf4..9ee0)
01a16bb9-e403..a032  2026-10-24 02:25  agent:claude-code 1 op(s)  Keep the answer to A startup grace for health checks where it was asked
01a16bb9-e989..6c8d  2026-10-24 02:25  agent:claude-code 1 op(s)  Keep the answer to GPU access for native units under hardening where it was asked
01a16bb9-eef2..d046  2026-10-24 02:25  agent:claude-code 1 op(s)  Keep the answer to Per-placement arguments or env where it was asked
01a16bb9-f452..a688  2026-10-24 02:25  agent:claude-code 1 op(s)  Keep the answer to The plan as a published export, and `jacquard check` checking placement's machine names where it was asked
01a16bba-80bf..500d  2026-10-24 02:25  agent:claude-code 1 op(s)  News reviewed: 12 item(s)
01a16c86-d08d..05b6  2026-10-24 06:08  agent:claude-code 3 op(s)  Record why the VM tests can't run locally and what they wait on. (proposal 01a16baa-d744-74d5-95ff-fc19106e0399, proposed by agent:claude-code, accepted by user)
01a16c86-d08d..a020  2026-10-24 06:08  user             1 op(s)  read 1 item(s), as accepted (proposal 01a16baa-d744..0399)
01a16c86-d181..6512  2026-10-24 06:08  agent:claude-code 3 op(s)  The local route to the VM tests waits on vg-dotfiles' KVM check; M4's nodes are all done. (proposal 01a16bac-0e0e-7380-b9fe-50c7d7788fb4, proposed by agent:claude-code, accepted by user)
01a16c86-d267..c6f0  2026-10-24 06:08  agent:claude-code 8 op(s)  What the grafts from manyhands (health grace, GPU access, per-placement params) and vg-paradigms (plan export, machine-name check) added to the design, built in f6f26cc. (proposal 01a16bb9-a1be-7312-b8ae-805d6035a128, proposed by agent:claude-code, accepted by user)
01a16c86-d267..70e2  2026-10-24 06:08  user             1 op(s)  read 6 item(s), as accepted (proposal 01a16bb9-a1be..a128)
01a16c86-d347..7f59  2026-10-24 06:08  agent:claude-code 9 op(s)  News reviewed: 12 item(s); One re-render to baseline 2026.10.5, the user's to run, replaces six re-render and license todos from earlier baseline releases. (proposal 01a16bbb-0fa6-74a2-9ad3-7ab0550f9be1, proposed by agent:claude-code, accepted by user)
01a16c86-d347..7853  2026-10-24 06:08  user             1 op(s)  read 1 item(s), as accepted (proposal 01a16bbb-0fa6..9be1)
01a16c86-d45b..02d2  2026-10-24 06:08  agent:claude-code 9 op(s)  A fresh agent's security review of the controller API, the agent and the CLI actions (2026-10-23): what it found, what 9a47d8e fixed, and what stays open before a public release. (proposal 01a16bc3-49e7-723a-896d-a0fcbaf21ca8, proposed by agent:claude-code, accepted by user)
01a16c86-d45b..91b0  2026-10-24 06:08  user             1 op(s)  read 7 item(s), as accepted (proposal 01a16bc3-49e7..1ca8)
01a16c86-d56d..96db  2026-10-24 06:08  agent:claude-code 5 op(s)  Housekeeping after the release prep: the tend-lines todo is done (f60af8b), CHANGELOG.md belongs to the root, and where 0.1.0 stands. (proposal 01a16bc9-188e-75ae-b9bf-abdb7c2b4771, proposed by agent:claude-code, accepted by user)
01a16c86-d56d..9591  2026-10-24 06:08  user             1 op(s)  read 1 item(s), as accepted (proposal 01a16bc9-188e..4771)
01a17585-509c..64f8  2026-10-26 00:03  agent:claude-code 1 op(s)  Keep the answer to Which Weft features does Jacquard need next, and what of Weft's output does it rely on? where it was asked
01a17587-ced7..ef87  2026-10-26 00:06  agent:claude-code 1 op(s)  News reviewed: 2 item(s)
01a17588-e2ba..597d  2026-10-26 00:07  agent:claude-code 2 op(s)  The user ran `tend baseline render --write`; committed in 8923fc8. (proposal 01a17584-857f-75d2-8a0b-732d85861e77, proposed by agent:claude-code, accepted by user)
01a17588-e39d..79df  2026-10-26 00:07  agent:claude-code 4 op(s)  rusqlite 0.41 (faab230) raised the workspace MSRV; the lints claim still holds. (proposal 01a17588-1978-77d1-bf29-c541dd6a4d9a, proposed by agent:claude-code, accepted by user)
01a17588-e39d..6234  2026-10-26 00:07  user             1 op(s)  read 1 item(s), as accepted (proposal 01a17588-1978..4d9a)
01a19087-a2d2..49d6  2026-10-31 05:56  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.6 (tend written lowercase; CONTACT.md and SECURITY.md route to the owner under the withheld combo), by your propose subscription: 1 rule change(s), 0 new todo(s) (proposal 01a19083-bdcb-77bd-a8db-594761778a05, proposed by baseline:vg-paradigms, accepted by user)
01a19087-a2d2..5536  2026-10-31 05:56  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19083-bdcb..8a05)
01a1933d-cf0a..e7ab  2026-10-31 18:34  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.7 (The rust profile's deny.yml takes its toolchain from rust-toolchain.toml (rule rust.ci-reads-toolchain)), by your propose subscription: 1 rule change(s), 0 new todo(s) (proposal 01a1933b-6c5e-7163-a9d7-6ca9a722c82a, proposed by baseline:vg-paradigms, accepted by user)
01a1933d-cf0a..26e7  2026-10-31 18:34  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1933b-6c5e..c82a)
01a1938e-0101..975f  2026-10-31 20:01  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.8 (Projects meet only through contracts: repo-model's six contracts as a principle in every AGENTS.md; machine policy and the toolbox stop repeating the machine sources), by your propose subscription: 1 rule change(s), 0 new todo(s) (proposal 01a19386-54c4-7201-939b-4008004c169c, proposed by baseline:vg-paradigms, accepted by user)
01a1938e-0101..f791  2026-10-31 20:01  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19386-54c4..169c)
01a193b5-4363..3ffc  2026-10-31 20:44  policy:Jacquard  3 op(s)  Upgrade to vg-paradigms release 2026.10.9 (Projects take releases automatically when their dry run breaks nothing (default subscription auto)), by your auto subscription: its dry run broke nothing
01a19400-222d..934e  2026-10-31 22:06  policy:Jacquard  3 op(s)  Upgrade to vg-paradigms release 2026.10.10 (No CI unless a project is open to contributions (closed by default, none open): rule ci.contributors-only, no rendered workflows, CI-only checks before a release), by your auto subscription: its dry run broke nothing
01a19408-2527..d455  2026-10-31 22:15  policy:Jacquard  3 op(s)  Upgrade to vg-paradigms release 2026.10.11 (CI only for contributor projects and checks no machine here can run; the rest in git hooks), by your auto subscription: its dry run broke nothing
01a19994-b57d..7c6c  2026-11-02 00:07  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.12 (ci.closed and ci.open by contribution level; deny.yml for open projects only; python and vivado-tcl profiles, fpga-course-lab retired), by your auto subscription: 4 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a1998d-b8ad-73df-a2da-1cee9a6a8005, proposed by baseline:vg-paradigms, accepted by user)
01a19994-b57d..d899  2026-11-02 00:07  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1998d-b8ad..8005)
01a199bc-1e65..3c6d  2026-11-02 00:50  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.13 (checks.flake: a project's checks are its flake's checks, with the conditions measured on weft), by your auto subscription: 5 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a199a3-3822-735c-a2dc-317734ef850e, proposed by baseline:vg-paradigms, accepted by user)
01a199bc-1e65..badf  2026-11-02 00:50  user             1 op(s)  read 1 item(s), as accepted (proposal 01a199a3-3822..850e)
01a199bc-1f2f..42cb  2026-11-02 00:50  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.14 (Principle: performance is part of correctness), by your auto subscription: 5 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a199b7-2448-700d-8f3d-3a829beaa727, proposed by baseline:vg-paradigms, accepted by user)
01a199bc-1f2f..f1a8  2026-11-02 00:50  user             1 op(s)  read 1 item(s), as accepted (proposal 01a199b7-2448..a727)
01a199c8-626c..0748  2026-11-02 01:03  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.15 (checks.commands: runtime pinned in the language's files, commands as justfile recipes; scaffold justfiles for rust and python), by your auto subscription: 6 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a199c8-4e79-77f4-a83d-952b8197a4c1, proposed by baseline:vg-paradigms, accepted by user)
01a199c8-626c..311d  2026-11-02 01:03  user             1 op(s)  read 1 item(s), as accepted (proposal 01a199c8-4e79..a4c1)
01a19a23-b6ab..96bb  2026-11-02 02:43  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.16 (checks.commands: build tool first, then a custom CLI, then idempotent scripts or Nix commands; no justfiles), by your auto subscription: 5 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a199d6-69d7-77c3-90dd-a640cea26a17, proposed by baseline:vg-paradigms, accepted by user)
01a19a23-b6ab..807e  2026-11-02 02:43  user             1 op(s)  read 1 item(s), as accepted (proposal 01a199d6-69d7..6a17)
01a19a23-b78d..5178  2026-11-02 02:43  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.17 (Less context per session: restated rules and a duplicate paragraph removed), by your auto subscription: 10 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a199db-50c7-7310-9f4f-c91450e9da4d, proposed by baseline:vg-paradigms, accepted by user)
01a19a23-b78d..f3b3  2026-11-02 02:43  user             1 op(s)  read 1 item(s), as accepted (proposal 01a199db-50c7..da4d)
01a19a23-b85c..4ab6  2026-11-02 02:43  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.18 (Principle: two secret backends, by who uses the secret), by your auto subscription: 10 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19a13-f3fd-763b-b843-e3e84c95df9b, proposed by baseline:vg-paradigms, accepted by user)
01a19a23-b85c..81b9  2026-11-02 02:43  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19a13-f3fd..df9b)
01a19a2b-6626..1a65  2026-11-02 02:51  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.19 (Rule checks.contract: exit codes, needs, per-machine benchmarks; gates are tend's policy), by your auto subscription: 11 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19a2a-5ba1-75fb-a248-0252bf0b1888, proposed by baseline:vg-paradigms, accepted by user)
01a19a2b-6626..c4e0  2026-11-02 02:51  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19a2a-5ba1..1888)
01a19a34-7ac9..22c3  2026-11-02 03:01  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.20 (checks.contract points to the structural contract: tend's check schema, exit 0/1/77/99, JUnit XML and BMF), by your auto subscription: 11 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19a2d-809e-7585-8acc-08a28a9d0557, proposed by baseline:vg-paradigms, accepted by user)
01a19a34-7ac9..cb58  2026-11-02 03:01  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19a2d-809e..0557)
01a19a38-554b..26e4  2026-11-02 03:05  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.21 (Principle: a question about another project is answered by reading it by address; a graft is for work), by your auto subscription: 11 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19a34-957d-775c-9ecb-428b7e6f94e1, proposed by baseline:vg-paradigms, accepted by user)
01a19a38-554b..575f  2026-11-02 03:05  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19a34-957d..94e1)
01a19a4d-8c50..d897  2026-11-02 03:28  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.22 (Rule deps.pinned: dependencies between your projects are pinned, never a committed path), by your auto subscription: 12 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19a3e-2042-703e-85b7-1ce125e2f2f5, proposed by baseline:vg-paradigms, accepted by user)
01a19a4d-8c50..f08f  2026-11-02 03:28  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19a3e-2042..f2f5)
01a19cc0-3799..182a  2026-11-02 14:53  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.23 (Context tiers: sections marked, rules triggered; rust default checks; dependencies propose), by your auto subscription: 12 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19b05-182e-75fc-94f9-be34298bc596, proposed by baseline:vg-paradigms, accepted by user)
01a19cc0-3799..eb8f  2026-11-02 14:53  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19b05-182e..c596)
01a19d4d-4af9..99fe  2026-11-02 17:27  baseline:vg-paradigms 3 op(s)  Upgrade to vg-paradigms release 2026.10.24 (Explore searches on Haiku first; learning-riscv out of the basis), by your auto subscription: 12 rule change(s), 1 new todo(s); its auto subscription proposes it, since it would break 1 thing(s) (proposal 01a19cf5-ce1a-7605-b686-cae11df5788f, proposed by baseline:vg-paradigms, accepted by user)
01a19d4d-4af9..9e78  2026-11-02 17:27  user             1 op(s)  read 1 item(s), as accepted (proposal 01a19cf5-ce1a..788f)
01a1c20d-ca2b..df57  2026-11-09 20:44  agent:claude-code 1 op(s)  Keep the answer to CI takes its toolchain from rust-toolchain.toml (rule rust.ci-reads-toolchain) where it was asked (from a hub session)
01a1c20e-388d..b1d2  2026-11-09 20:44  agent:claude-code 1 op(s)  News reviewed: 4 item(s) (from a hub session)
01a1c278-e6d2..1606  2026-11-09 22:41  agent:claude-code 2 op(s)  News reviewed: 4 item(s) (proposal 01a1c20e-388a-76f8-8018-8d1a54a30157, proposed by agent:claude-code from a hub session, accepted by user)
01a1c278-e6d2..c673  2026-11-09 22:41  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1c20e-388a..0157)
01a1c2c3-f8fc..015c  2026-11-10 00:03  agent:claude-code 5 op(s)  Two decisions the user made on 2026-11-09, recorded from a hub session with the todos that carry them: machine capabilities come from thalam's estate export (vg-paradigms' graft 01a19a4d), and the KVM-only NixOS VM tests move to a Nix remote builder instead of a CI workflow kept under a ci.closed waiver. A hub session changes a design only by todos and journal entries, so the claim that conflicts with the first decision is left for Jacquard's own session to rewrite or retire. (proposal 01a1c2a8-a756-76fb-bed8-b4029ad67f86, proposed by agent:claude-code from a hub session, accepted by user)
01a1c2c3-f8fd..0c26  2026-11-10 00:03  user             1 op(s)  read 4 item(s), as accepted (proposal 01a1c2a8-a756..7f86)
01a1e31a-99ec..e66e  2026-11-16 06:45  agent:claude-code 1 op(s)  News reviewed: 1 item(s) (from a hub session)
01a1e31b-b976..1e79  2026-11-16 06:46  agent:claude-code 2 op(s)  News reviewed: 1 item(s) (proposal 01a1e31a-9960-7581-a85b-60b7d7ca5bf6, proposed by agent:claude-code from a hub session, accepted by user)
01a1e31b-b976..41b3  2026-11-16 06:46  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1e31a-9960..5bf6)
01a1e51f-d247..6f7f  2026-11-16 16:10  agent:claude-code 2 op(s)  The user's decision of 2026-11-16 to park work that doesn't block the main path. (proposal 01a1e31f-432d-72f9-a335-711950e31a18, proposed by agent:claude-code from a hub session, accepted by user)
01a1e51f-d247..a259  2026-11-16 16:10  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1e31f-432d..1a18)
01a1ed11-c1c9..9de2  2026-11-18 05:12  agent:hub-worker 1 op(s)  Keep the answer to Machine capabilities read from L2's export, not written into machines.toml where it was asked (from a hub worker)
01a1ed12-e054..f1bd  2026-11-18 05:13  agent:hub-worker 1 op(s)  News reviewed: 1 item(s) (from a hub worker)
01a1ed2c-40b2..c5fa  2026-11-18 05:41  agent:hub-worker 13 op(s)  Carries out the user's decision of 2026-11-09 (claim 01a1c2a8-9f65-7538-bff1-ec1f42d9efbe, vg-paradigms' graft 01a19a4d-6e7b): capabilities leave machines.toml and are read from the machine source's export, which thalam now publishes (thalam's todo 01a193ac done; vg-dotfiles a5ac0eb exports estate.<host>.capabilities). The decision asked Jacquard's own session to rewrite claim 01a10afe-f5e3-7798-a5ba-39b9774f48af and the intents of Enrollment and Devices.; What carrying out the decision turned up: the estate vocabulary has no `gpu` (machines state the APIs their drivers turn on: vulkan, opencl, tenstorrent; cuda and rocm unused), so how a gpu need meets a capability is the user's choice; and Jacquard can't refuse ids the vocabulary lacks without reading the estate repo, a third input. (proposal 01a1ed11-a294-7649-b03f-795986740b0d, proposed by agent:hub-worker from a hub worker, accepted by user)
01a1ed2c-40b2..ab41  2026-11-18 05:41  user             1 op(s)  read 10 item(s), as accepted (proposal 01a1ed11-a294..0b0d)
01a1ed2c-42d1..1fee  2026-11-18 05:41  agent:hub-worker 2 op(s)  News reviewed: 1 item(s) (proposal 01a1ed12-dff7-7098-98f4-def4db5f9027, proposed by agent:hub-worker from a hub worker, accepted by user)
01a1ed2c-42d1..1bb7  2026-11-18 05:41  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1ed12-dff7..9027)
01a1ed2c-4479..f3c8  2026-11-18 05:41  agent:hub-worker 3 op(s)  One rusqlite bump, not two: 0.43.0 is out, so the 0.42 todo is superseded by the 0.43 one. (proposal 01a1ed13-05de-7330-8c31-b4ede360a1ea, proposed by agent:hub-worker from a hub worker, accepted by user)
01a1ed2c-45c1..4a48  2026-11-18 05:41  agent:hub-worker 3 op(s)  Record the obstacle that stopped the offline upgrade, as it happened. (proposal 01a1ed13-2c54-74eb-a3c8-606a0f142050, proposed by agent:hub-worker from a hub worker, accepted by user)
01a1ed2c-45c1..ab73  2026-11-18 05:41  user             1 op(s)  read 1 item(s), as accepted (proposal 01a1ed13-2c54..2050)
01a1f5db-afc0..dcee  2026-11-19 22:09  agent:hub-worker 4 op(s)  Resolves the rusqlite news item (filed as todo 01a1ed12) with the upgrade on branch hub/goal-resolve-jacquard-s-rusqlite-c70c370277fe; the MSRV claim named 0.41. (proposal 01a1f5c0-4a70-7291-90cb-62ac51acd499, proposed by agent:hub-worker from a hub worker, accepted by user)
01a1f5db-afc0..86d4  2026-11-19 22:09  user             1 op(s)  read 2 item(s), as accepted (proposal 01a1f5c0-4a70..d499)
01a201de-d8ad..eb9b  2026-11-22 06:08  agent:claude-code 2 op(s)  The user's answers in the hub session "all" on 2026-11-22, recorded so the Jacquard rounds that act on them carry them. (proposal 01a201db-6574-72e5-8253-a87689d70c3e, proposed by agent:claude-code from a hub session, accepted by user)
01a201de-d8ad..5520  2026-11-22 06:08  user             1 op(s)  read 1 item(s), as accepted (proposal 01a201db-6574..0c3e)
01a20207-d940..8845  2026-11-22 06:53  agent:hub-worker 11 op(s)  Record the obstacle when it happens, as the conduct asks.; ci.closed: the CI workflow is removed (user's decision of 2026-11-09, no waiver), so the root no longer links .github/workflows/*.; Record the capabilities change (code links, the check report's claim, the decision on where the check runs) and settle the gpu fork as the user decided it on 2026-11-22.; Todo progress and what couldn't be verified, as it stands. (proposal 01a201e3-75a1-7257-b761-22946684a3cc, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20207-d940..55af  2026-11-22 06:53  user             1 op(s)  read 5 item(s), as accepted (proposal 01a201e3-75a1..a3cc)
01a20207-da18..22b6  2026-11-22 06:53  agent:hub-worker 9 op(s)  Carries out the user's decision of 2026-11-22: Jacquard's Nix checks declare that they need Nix, so a machine without it skips them. (proposal 01a201fa-6296-760b-a9e7-9b56463104be, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20207-da18..d62c  2026-11-22 06:53  user             1 op(s)  read 1 item(s), as accepted (proposal 01a201fa-6296..04be)
01a20207-dc22..fd9b  2026-11-22 06:53  agent:hub-worker 4 op(s)  Records why round 1's commits couldn't land in this session, the follow-up that marks its todos done once they do, and the stale CI references a review of the change found. (proposal 01a201fd-1434-7514-9218-3d327124ad25, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20207-dc22..4a9f  2026-11-22 06:53  user             1 op(s)  read 3 item(s), as accepted (proposal 01a201fd-1434..ad25)
01a20219-463d..752f  2026-11-22 07:12  agent:hub-worker 1 op(s)  Keep the answer to CI takes its toolchain from rust-toolchain.toml (rule rust.ci-reads-toolchain) where it was asked (from a hub worker)
01a2062a-64e9..772c  2026-11-23 02:09  agent:hub-worker 26 op(s)  Round 1's commits landed (a2b918b capabilities, 62ab5bf render and CI removal, merged as 4682541), so the todos they carry are done; the follow-up todo of proposal 01a201fd is carried out (016fa2b: deny.toml and justfile no longer cite CI; graft 01a19343 answered done); the VM-test todo now waits on the remote-builder route instead of CI. (proposal 01a20219-af21-73b7-bc06-148b3e34cb68, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-64e9..cbb1  2026-11-23 02:09  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20219-af21..cb68)
01a2062a-6528..7667  2026-11-23 02:09  agent:hub-worker 11 op(s)  M1's activators: the darwin activator now verifies (8fd14a9), the executors and agent activator were already built and tested, so todo 896c is done in code; what's left is running them on real machines (todo 743b) and a home-manager verify that checks something. The CLI / deploy claim described push mode before the guard covered darwin and home-manager. (proposal 01a2021c-a839-7702-aa85-ec9184be2763, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-6528..c373  2026-11-23 02:09  user             1 op(s)  read 7 item(s), as accepted (proposal 01a2021c-a839..2763)
01a2062a-65b7..5c75  2026-11-23 02:09  agent:claude-code 2 op(s)  A fresh review of round 2 (hub/goal-jacquard-round-2-finish-8b52be9cbe33, held unmerged) found the darwin verify would fail on every Mac; recorded for the fix round that builds on that branch. (proposal 01a20223-38e6-74c3-9e3d-2a8a10d89cce, proposed by agent:claude-code from a hub session, accepted by user)
01a2062a-65b7..7989  2026-11-23 02:09  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20223-38e6..9cce)
01a2062a-66c9..4f56  2026-11-23 02:09  agent:hub-worker 13 op(s)  Round 2's review (proposal 01a20223) found the darwin activator couldn't run on a Mac and the guard misreported a pending guard as a guard rollback; commit 8109849 fixes both. This records how, re-files the parts of 01a2021c that were right (corrected: darwin verify is activation completed, not health; push mode's claim without its overstatements), and declares the cargo-deny check deny.toml says the hooks run. (proposal 01a20231-297e-766b-8ab9-7ca5d33558ec, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-66c9..1e17  2026-11-23 02:09  user             1 op(s)  read 10 item(s), as accepted (proposal 01a20231-297e..58ec)
01a2062a-67b0..5c87  2026-11-23 02:09  agent:claude-code 2 op(s)  A fresh review and the first VM-test run (NixOS WSL on vghydra, which has KVM) of the round 2 fix branch (hub/goal-fix-what-a-fresh-644809ded3c9, held unmerged) found the reconnect rule and the resolver wrong; recorded for the next fix round on that branch. (proposal 01a20526-bf49-7251-a070-978af990771a, proposed by agent:claude-code from a hub session, accepted by user)
01a2062a-67b0..68ae  2026-11-23 02:09  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20526-bf49..771a)
01a2062a-6899..5e68  2026-11-23 02:09  agent:claude-code 3 op(s)  The VM tests ran for the first time, on 2026-11-22, in vghydra's NixOS WSL distro (it has /dev/kvm and Nix's kvm and nixos-test features), which is the KVM builder they were waiting on; main's results, for the record and to separate a pre-existing failure from the fix branch's. (proposal 01a2052b-a641-77be-ad27-50817d14246a, proposed by agent:claude-code from a hub session, accepted by user)
01a2062a-6899..5c75  2026-11-23 02:09  user             1 op(s)  read 2 item(s), as accepted (proposal 01a2052b-a641..246a)
01a2062a-6989..d21e  2026-11-23 02:09  agent:hub-worker 11 op(s)  The second pass on the round 2 fixes (commits e61a772 and 6e62acd on hub/goal-jacquard-round-2-s-09dbe1472233): the VM tests' app-deploy regression (resolve read ssh's stderr), the review's points on the guard's reconnect rule, disarm and launchd removal, and the bare nix-env in the agent and app activators. It records the claims as the code now holds them, two missteps, and an obstacle: push-deploy's regression has no cause found yet, and the test now prints what the deploy saw. It builds on the pending proposals that carry the spec todo (01a20526) and round 2's claims (01a20231); its claims supersede 01a20231's claim on the darwin reconnect path (…5da29a5078), which said the deployer rolls back as soon as it finds the guard pending and the generation inactive. (proposal 01a2053f-90fd-70d6-9e3b-4ad28e8a1f36, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-6989..454b  2026-11-23 02:09  user             1 op(s)  read 9 item(s), as accepted (proposal 01a2053f-90fd..1f36)
01a2062a-6a78..98be  2026-11-23 02:09  agent:hub-worker 8 op(s)  Third pass on the round 2 fixes: push-deploy's unhealthy case failed because health was judged after the guard was disarmed, and the VM test's failing timer fired at an unpredictable moment. Health is now judged with the guard armed; the test's timer is pinned. The CLI/deploy claim was stale (it said push mode guards nixos only and never rolls back on health).; What's left before the round 2 branch can merge: the VM run this machine's Windows shell can't do. (proposal 01a2054e-77b2-735b-abe7-4bcd00ecd094, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-6a78..b527  2026-11-23 02:09  user             1 op(s)  read 6 item(s), as accepted (proposal 01a2054e-77b2..d094)
01a2062a-6b78..7495  2026-11-23 02:09  agent:claude-code 2 op(s)  A fresh review of the round 2 series (merged 28f7928; VM tests push-deploy and app-deploy pass in vghydra's NixOS WSL) found what's left before the first darwin and home-manager push deploys. (proposal 01a205d1-13d5-745a-a888-7867b8eb2c51, proposed by agent:claude-code from a hub session, accepted by user)
01a2062a-6b78..af6d  2026-11-23 02:09  user             1 op(s)  read 1 item(s), as accepted (proposal 01a205d1-13d5..2c51)
01a2062a-6c79..64b5  2026-11-23 02:09  agent:hub-worker 19 op(s)  Decisions taken while making the push-deploy guard safe for the first darwin and home-manager deploys (spec: todo 'Guard after round 2', proposal 01a205d1).; The guard after round 2 (spec: proposal 01a205d1's todo), carried out in b8780e3 on hub/goal-make-the-push-deploy-5028ad7da964: rollback under a fresh guard, home-manager never confirmed after a dropped connection, the guard's nix-env found with test -x, errors with a guard armed reported, short windows refused or warned about, the dry run and rollback=never output. Records the claims as the code now holds them; replaces 01a2053f's reconnect-rule claim (…8c85) and nix-env claim (…1edd), merges 01a2054e's duplicate claims …495e/…4961, resolves obstacle …1ee0 (answered by misstep …4960), closes the done VM-run todos (…73ff, …1ee1) and the darwin nix-env todo (…1ee2), and files the VM run for this branch.; The spec todo is carried out in code (b8780e3). (proposal 01a205e0-c814-74c9-ad78-b1026886704a, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-6c79..174f  2026-11-23 02:09  user             1 op(s)  read 10 item(s), as accepted (proposal 01a205e0-c814..704a)
01a2062a-6d72..3c6e  2026-11-23 02:09  agent:claude-code 2 op(s)  A fresh review of the guard fixes (hub/goal-make-the-push-deploy-5028ad7da964, b8780e3) found what's left on error and unreachable paths, and a home-manager guard that may not survive logout. (proposal 01a205e6-8b43-773b-b301-8f23649a87df, proposed by agent:claude-code from a hub session, accepted by user)
01a2062a-6d72..ff88  2026-11-23 02:09  user             1 op(s)  read 1 item(s), as accepted (proposal 01a205e6-8b43..87df)
01a2062a-6e74..14a0  2026-11-23 02:09  agent:hub-worker 6 op(s)  Root cause of the pull-deploy VM failure (todo 01a2052b): the test's expectation, not the agent. This states the health rule the agent already follows and records the decision and the test's misstep. (proposal 01a205ea-d5c9-77e7-a8b9-19cd03e4cc44, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2062a-6e74..858a  2026-11-23 02:09  user             1 op(s)  read 3 item(s), as accepted (proposal 01a205ea-d5c9..cc44)
01a2069b-28c6..7995  2026-11-23 04:12  agent:claude-code 2 op(s)  A fresh review of the pull-deploy fix (7886b88) confirmed the test was wrong, not the agent, and left these follow-ups. (proposal 01a20631-940b-7460-9e9c-59709abcb8ab, proposed by agent:claude-code from a hub session, accepted by user)
01a2069b-28c6..40f7  2026-11-23 04:12  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20631-940b..b8ab)
01a2069b-2998..995d  2026-11-23 04:12  agent:hub-worker 12 op(s)  Bookkeeping: the pull-deploy VM test fix is merged and all three VM tests passed.; Decisions made while implementing the guard-handover todo (01a205e6).; Implementation of todo 01a205e6 (guard handover's error paths, home-manager linger, honest outcomes) in commit 2fef549.; Item 3's darwin half: what couldn't be verified from here, with the probe that settles it. (proposal 01a20645-547c-7145-ab74-aac1c88d2dd0, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2069b-2998..9496  2026-11-23 04:12  user             1 op(s)  read 8 item(s), as accepted (proposal 01a20645-547c..2dd0)
01a2069b-2a75..b808  2026-11-23 04:12  agent:claude-code 2 op(s)  A fresh review of the guard handover (merged a5a61ee; push-, pull- and app-deploy pass) found these follow-ups. (proposal 01a2065e-d540-725a-b15c-2687c1391672, proposed by agent:claude-code from a hub session, accepted by user)
01a2069b-2a75..b5e8  2026-11-23 04:12  user             1 op(s)  read 1 item(s), as accepted (proposal 01a2065e-d540..1672)
01a2069b-2b5d..1bd7  2026-11-23 04:12  agent:hub-worker 13 op(s)  Carries out the two spec todos on hub/goal-jacquard-s-guard-follow-f01adb69ea42: guard follow-ups (commit 65ae2d1) and what a release carries forward (commit a616fd2). Records the claims as the code now holds them, retires the duplicate claims proposal 01a20645 filed beside 01a20639's (keeping one of each pair, corrected: only the rollbacks' starts are a window apart; the linger refusal covers a missing loginctl or logind record), adds the agent wait's bound to its claim, and closes the todos the work carries. (proposal 01a2066b-3667-7385-94b1-51456e8d6145, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2069b-2b5d..4285  2026-11-23 04:12  user             1 op(s)  read 7 item(s), as accepted (proposal 01a2066b-3667..6145)
01a2069b-2c2e..430d  2026-11-23 04:12  agent:claude-code 2 op(s)  A fresh review of the guard follow-ups and the release warning (hub/goal-jacquard-s-guard-follow-f01adb69ea42) found these gaps. (proposal 01a20671-d5a1-77fd-a2c9-f64c401e693a, proposed by agent:claude-code from a hub session, accepted by user)
01a2069b-2c2e..4eb4  2026-11-23 04:12  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20671-d5a1..693a)
01a2069b-2d1c..29c7  2026-11-23 04:12  agent:hub-worker 11 op(s)  Decisions made while closing the review's gaps in the guard follow-ups (items 1 and 2), recorded as they were made.; Closes the review's gaps in the guard follow-ups and the release warning (todo 01a20671-cf0f), commits ca9b406..9d96f92 on hub/goal-close-the-gaps-a-08a47764d182: records the claims as the code now holds them, replacing the ones proposal 01a2066b filed (Interrupted vs NotActivated, the late first arm, linger failures, the leftover check in both modes, what a carried failed path does), closes the spec todo and the agent todo the work carries, and adds the VM-run todo. (proposal 01a2068b-9dd9-7787-b858-cfe025485fe1, proposed by agent:hub-worker from a hub worker, accepted by user)
01a2069b-2d1c..ff92  2026-11-23 04:12  user             1 op(s)  read 8 item(s), as accepted (proposal 01a2068b-9dd9..5fe1)
01a206b0-a821..d525  2026-11-23 04:36  agent:claude-code 2 op(s)  A fresh review of the guard-gaps branch (hub/goal-close-the-gaps-a-08a47764d182, held unmerged) found a regression and these gaps. (proposal 01a2069c-212f-733a-9d6c-320d068b55fe, proposed by agent:claude-code from a hub session, accepted by user)
01a206b0-a821..a172  2026-11-23 04:36  user             1 op(s)  read 1 item(s), as accepted (proposal 01a2069c-212f..55fe)
01a2078e-5532..e0e8  2026-11-23 08:38  user             1 op(s)  trusts agent:hub-worker at trusted
01a2078e-edb9..1dba  2026-11-23 08:38  agent:hub-worker 17 op(s)  The remodel's first removal (the user's decision of 2026-11-23, proposal 01a20788-adb5): the controller, the agent, the controller module, the CLI commands that served them (controller, agent, approve, rollback, drift), flake.lock splicing (jacquard-nix lock.rs, used only by the controller's input rollback) and the pull-deploy and dashboard VM tests. (from a hub worker)
01a20791-49d4..711d  2026-11-23 08:41  agent:hub-worker 13 op(s)  The remodel's second removal (the user's decision of 2026-11-23): jacquard-activate (activators, the connectivity guard, executors, quoting), `jacquard deploy`, the layer module, and the push-deploy and app-deploy VM tests. (from a hub worker)
01a20791-e8ce..7b3c  2026-11-23 08:42  agent:hub-worker 1 op(s)  The remodel's third removal (the user's decision of 2026-11-23): the API crate, the Weft schema, the generated Rust and TypeScript clients, the Weft runtime and the `just gen` recipe. (from a hub worker)
01a20792-5031..277c  2026-11-23 08:42  agent:hub-worker 1 op(s)  The remodel's fourth removal (the user's decision of 2026-11-23): web/, the TypeScript dashboard, its generated client, its embedding in the flake's sources and the `just web` recipe. (from a hub worker)
01a20792-952e..e5f6  2026-11-23 08:42  agent:hub-worker 2 op(s)  The remodel's fifth removal (the user's decision of 2026-11-23): jacquard-git and jacquard-tailscale, whose users (the controller, the app activator) are gone. (from a hub worker)
01a20792-cece..7740  2026-11-23 08:43  agent:hub-worker 1 op(s)  The remodel's sixth removal (the user's decision of 2026-11-23): the CLI commands that served deploys and placement. controller, agent, approve, rollback, drift and deploy went with the code they drove; `place` goes here. (from a hub worker)
01a20795-f641..42f3  2026-11-23 08:46  agent:hub-worker 11 op(s)  The remodel's seventh removal (the user's decision of 2026-11-23): the placement-repo machinery (mkDeployments, placement.toml, machines.toml, machine sources, the plan IR and `jacquard plan`, `check --machines` and `--fix-lock`, the deployments example and the dotfiles-plan, lib-tests and lib-tests-nixos checks). Port allocation, which `--fix-lock` did in Rust, becomes a pure Nix function (Ports), as the hub session's Clan investigation asked. (from a hub worker)
01a20798-e2da..a79e  2026-11-23 08:49  agent:hub-worker 7 op(s)  The remodel's eighth removal (the user's decision of 2026-11-23): the launchd, container, image and compose renderers (and `jacquard dev --container`), and the schema's compose, image, postgres and device parts; systemd and dev render native processes only, and secrets reach a unit from a path the machine keeps (Clan vars in phase 2). (from a hub worker)
01a20799-71b1..859a  2026-11-23 08:50  agent:hub-worker 4 op(s)  The remodel's ninth step (the user's decision of 2026-11-23): the push-deploy, pull-deploy, app-deploy, dashboard and dotfiles-plan VM tests went in the commits that removed the code they tested, with the fixtures only they used (nix/tests/fixtures, examples/deployments). What tests Jacquard now is the Nix evaluation tests and the Rust unit tests. (from a hub worker)
01a2079d-4d2d..e7c6  2026-11-23 08:54  agent:hub-worker 45 op(s)  The user's decision of 2026-11-23 (Jacquard becomes the manifest core, deployed through Clan): every open todo that served removed code is dropped with what replaces it, if anything; Alfred's manifest exists, so its todo is done. (from a hub worker)
01a2079d-b7ae..ded5  2026-11-23 08:55  agent:hub-worker 12 op(s)  Milestones after the remodel (the user's decision of 2026-11-23): the deployment-system milestones whose nodes are all retired are removed; M3 becomes the manifest core this round leaves; phase 2 (the Clan service, from the hub session's Clan investigation) is the next milestone. Enrollment (planned) is retired with them. (from a hub worker)
01a2079e-042d..ccd9  2026-11-23 08:55  agent:hub-worker 11 op(s)  Phase 2's work from the hub session's Clan investigation (2026-11-23), and the intents of the nodes the remodel keeps, which still described the deployment system. (from a hub worker)
01a2079e-3d0e..748b  2026-11-23 08:55  agent:hub-worker 3 op(s)  Record as it happened: the commit obstacle and how it resolved, what wasn't verified, and the downstream reader that loses its input. (from a hub worker)
01a207a2-96fe..c44c  2026-11-23 09:00  user             1 op(s)  trusts agent:hub-worker at propose
01a20b38-39f0..3162  2026-11-24 01:42  agent:hub-worker 2 op(s)  Record the user's remodel decision before the code removals it drives, so each removal proposal rests on it. (proposal 01a20788-adb5-7589-9ad3-c4a8591cc1c5, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-39f0..9372  2026-11-24 01:42  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20788-adb5..c1c5)
01a20b38-3b9d..fada  2026-11-24 01:42  agent:hub-worker 5 op(s)  The claims the seventh removal changes: `check --machines` and Rust's port lock are gone, and port allocation is a pure Nix function whose rule is stated here. (proposal 01a20796-1b74-716c-ac4e-6f9ba5d1c9db, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-3b9d..2539  2026-11-24 01:42  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20796-1b74..c9db)
01a20b38-3c9b..b74b  2026-11-24 01:42  agent:hub-worker 2 op(s)  The manifest schema after the remodel: what a process and an app may declare now. (proposal 01a20798-f69f-76ee-8fc1-2e2d6c29eabe, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-3c9b..f5e7  2026-11-24 01:42  user             1 op(s)  read 1 item(s), as accepted (proposal 01a20798-f69f..eabe)
01a20b38-3d96..0c95  2026-11-24 01:42  agent:hub-worker 5 op(s)  The Testing claims that were about the removed VM tests and fixtures (the user's decision of 2026-11-23). (proposal 01a20799-a05e-759b-a244-058d2f380a83, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-3e76..76e8  2026-11-24 01:42  agent:hub-worker 13 op(s)  The root of the design after the remodel (the user's decision of 2026-11-23): the intent and the root claims that described the deployment system are replaced or retired so they describe the manifest core. (proposal 01a2079c-6730-7553-abfa-12be014b92d1, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-3e76..c9e4  2026-11-24 01:42  user             1 op(s)  read 7 item(s), as accepted (proposal 01a2079c-6730..92d1)
01a20b38-3f54..da87  2026-11-24 01:42  agent:hub-worker 2 op(s)  The user asked (through the hub, 2026-11-23) that Jacquard welcome strangers: LICENSE.md's 'doesn't take contributions' is rendered from extends.toml, and only `contributions = "open"` takes it out. Accepting it needs the GitHub repo public, and brings the baseline's contribution terms (MIT-0 inbound, DCO, patent grant), sign-off checks and the rules for open projects (CI). The license combo stays `library` until the baseline's mit combo exists (graft 01a207a7). (proposal 01a20aef-a3a2-74ec-8cb2-96d2bef4b156, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-4022..086f  2026-11-24 01:42  agent:hub-worker 19 op(s)  mkClanService is written (f8bfcd1, b14f2f5, and the review's fixes 2be0769, 4b6e39d, 4ef6db3, 61e3ca2) and its lib-tests-clan and minimal-clan checks passed in NixOS-WSL before the fixes; it needs its own node under the Nix library with the claims that say what it does and why. The user chose MIT and to open Jacquard to strangers on 2026-11-23, which waits on the baseline's MIT combo (graft 01a207a7) and on extends.toml declaring contributions open. Replaces the withdrawn 01a20aef-88f6. (proposal 01a20afe-d8c7-74a0-aa58-a3727aa333d4, proposed by agent:hub-worker from a hub worker, accepted by user)
01a20b38-4022..ac7d  2026-11-24 01:42  user             1 op(s)  read 15 item(s), as accepted (proposal 01a20afe-d8c7..33d4)
01a21163-ddb0..df44  2026-11-25 06:28  policy:Jacquard  2 op(s)  Upgrade to vg-paradigms release 2026.11.23, by your auto subscription: its dry run broke nothing
01a2116a-cbb7..4ef4  2026-11-25 06:35  user             1 op(s)  Licensed MIT
01a21e0a-6de7..0b54  2026-11-27 17:25  agent:claude-code 1 op(s)  News reviewed: 6 item(s) (from a hub session)
01a21e19-ad30..4599  2026-11-27 17:42  agent:hub-worker 1 op(s)  Keep the answer to A persistent, not-backed-up cache directory for apps ({cache}) where it was asked (from a hub worker)
01a21e19-edf0..7959  2026-11-27 17:42  agent:hub-worker 1 op(s)  Keep the answer to Let an app's manifest state which runtimes it supports (or require native) where it was asked (from a hub worker)
01a21e61-6684..14a7  2026-11-27 19:00  agent:hub-worker 13 op(s)  Alfred's graft 01a20224: a per-app cache directory that persists but isn't backed up. Built as {cache} (systemd CacheDirectory, dev ./.jacquard/cache/<app>, never in clan.core.state); the placeholder claim it extends still listed the Postgres and container placeholders the remodel removed.; Alfred's graft 01a20667 under the remodel: optional needs built; runtimes, route exposure in the manifest and raw TCP don't apply (no containers, no ingress in Jacquard); the rule any future ingress must follow is recorded where routes live; the stale admin claim (never in schema 1) is retired. The MIT license todo was done in 21be42a on 2026-11-25. (proposal 01a21e1a-11f7-747a-bc5f-2cea722f41ae, proposed by agent:hub-worker from a hub worker, accepted by user)
01a21e61-6684..6297  2026-11-27 19:00  user             1 op(s)  read 10 item(s), as accepted (proposal 01a21e1a-11f7..41ae)
```
