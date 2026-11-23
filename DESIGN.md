# Jacquard — Design Proposal

**Status:** Proposal · **Version:** 0.2 · **Date:** 2026-09-30
**Supersedes:** Loom and the app half of Silk (both archived and used only
as reference; their documentation is not carried over)

---

## 1. Summary

Jacquard continuously deploys Nix-built **machines** and **apps** to a fleet
over Tailscale.

- **Machines** come from a flake that defines system configurations. The
  first one is my dotfiles repo, used exactly as it is.
- **Apps** come from their own project repos. Each project publishes a small
  **manifest** (plain data) describing how the app runs and what it needs. A
  separate **deployments repo** decides where each app runs and how it is
  exposed.
- **Destinations**: NixOS, NixOS-WSL, nix-darwin, and standalone Nix on any
  Linux or macOS machine.
- **Runtimes**: every app can run **natively** (a hardened service) or in a
  **container** that Jacquard builds from the same Nix package. Prebuilt
  images and existing compose files are supported too.
- **The loop**: a change lands. Jacquard evaluates exactly what it affects,
  blocks only on *new* failures, builds once, and caches the result on the
  tailnet. Each machine then pulls and activates its new generation,
  verifies its health, and rolls itself back if anything breaks.

The Jacquard loom was the first programmable loom: punched cards chose which
threads to raise, so the pattern wove itself. Here the flakes are the card
deck, and machines weave themselves to match.

## 2. Lessons from Loom and Silk

### What worked and carries forward
- **Regression-only gating.** After an input bump, re-check each failure
  against the previous lock, and block only on regressions.
- **Per-input rollback by lock splicing.** Restore one input's previous
  locked node instead of reverting commits.
- **An approval queue with supersession**, an append-only audit log, and
  always deploying the *validated* revision.
- **Typed provision requests.** The app asks for a database or a secret, and
  the platform fills the request.
- **Declaring an endpoint once** and resolving it per context.
- **Eval-time validation**: missing providers, path conflicts, dependency
  ordering.
- **A machine-readable manifest** driving tools, instead of hard-coded lists.

### What went wrong
- **The app library and the deployer met in the middle.** Silk let apps
  describe host-level topology: host ports, nginx paths, Docker networks,
  gateways, and per-environment profiles and scopes. Loom still had to patch
  all of it. It used `mkForce` on proxy targets, hard-coded generated unit
  names, and shipped a `db:5432` resolver that assumed an app's internal
  compose layout. The same fact was declared in up to three places, and a
  port or prefix change needed edits in the app repo, Silk *and* Loom.
- **Environments lived inside the app library.** Profiles (dev, compose-dev,
  compose-prod) and scopes (self, host, container, gateway, network) made every
  app carry every environment's topology.
- **Jacquard generated Docker Compose from Nix.** The result was two
  merged compose files, five layers of env injection, and generated config
  nobody could debug.
- **Everything was baked into one host build.** Every app release was a lock
  bump in the fleet repo and a full host rebuild.
- **One org, NixOS only, push-over-SSH from CI.** Offline machines missed
  deploys.
- **Operationally**:
  - three god files totalling about 8,300 lines
  - likely command injection from the dashboard
  - commands allowed by default
  - locks that could wedge forever
  - passwords piped to `sudo`

### The rule that follows
**Every fact has exactly one owner, and nobody reaches into another owner's
internals.** Sections 4 and 5 define the owners.

## 3. Goals and non-goals

### Goals
1. **Clean contracts.** The app manifest, the placement and the machine
   config are separate, versioned and validated. Changing one never requires
   editing another.
2. **Any Nix platform, both runtimes.** Native and container execution,
   chosen at placement time, from the same package.
3. **Pull-based convergence.** Machines that are asleep or offline catch up
   when they return. Laptops are first-class.
4. **Safe by construction.** Every activation is verified and automatically
   reversible, including network-breaking ones.
5. **Tailscale-native.** Identity, transport, ingress and access control
   all come from the tailnet.
6. **Sources stay untouched.** Jacquard adapts to how a machine source is
   laid out, and never requires restructuring it.
7. **Small footprint.** One binary, SQLite, a Nix library.

### Non-goals
- Deploying anything that isn't built from a Nix flake. Prebuilt images are
  pinned and fetched through Nix.
- Scheduling or bin-packing. Placement is declared, not computed.
- Modelling or generating container networks.
- Managing Windows natively. Windows takes part via NixOS-WSL, and the CLI
  runs natively on Windows.
- Being a CI system for projects.

## 4. The model: three owners

| Owner | Lives in | Declares | Never mentions |
|---|---|---|---|
| **Build** | the project's flake `packages` | how to build the app (plain Nix, no Jacquard) | anything about deployment |
| **App manifest** | the project's flake output `jacquardApps.<name>` (plain data) | processes; named endpoints (**no port numbers**); needs; persistent state; routes and whether they can run under a URL prefix; supported platforms | machines, ports, hostnames, exposure, runtime choice, other apps' internals |
| **Placement** | the **deployments repo** | which machine runs each app; runtime (native or container); how each route is exposed; secret values; policy | how an app works inside |
| **Machine** | the machine source (dotfiles) | what each machine *is*: OS, users, system config | apps |
| **Jacquard** | — | assigns ports, provisions needs, renders units, configures ingress, validates everything | — |

Only Jacquard sees both a manifest and a placement, so it's the only place
where networking and wiring are decided.

**Jacquard reads exactly two flakes, and they stay independent:**
- **The machine source** (dotfiles) is read-only to Jacquard.
- **The deployments repo** is the only flake whose lock Jacquard writes.

The deployments repo never imports the machine source, and refers to
machines by name only. A release pairs one revision of each, so pushing
dotfiles redeploys machines and pushing deployments redeploys apps, without
either waiting on the other.

### 4.1 Terms

| Term | Meaning |
|------|---------|
| **Machine source** | A flake with `nixosConfigurations`/`darwinConfigurations` (the dotfiles repo). |
| **Deployments source** | The deployments repo: placement, secrets, third-party manifests, and the app projects as flake inputs. |
| **Unit** | One activatable thing on a machine: `system`, `home` (or `home:<user>`), `agent`, or `app:<name>`. Each has its own generations and rollback. |
| **Plan** | The deploy IR: for each machine, its units as derivations plus activation kind and policy. |
| **Release** | A (machine source rev, deployments rev) pair with its evaluated plan and build results. Immutable. |
| **Runtime** | How an app process executes: `native`, `container`, `image` or `compose`. |
| **Exposure** | How a route is reachable: `local`, `tailnet` or `public`. |

### 4.2 Platform support

Everything is built with Nix, but **apps require only Nix on the machine,
not NixOS**. On a target machine, an app needs Nix, an init system Jacquard
can drive (systemd or launchd), and the Jacquard agent. `jacquard enroll`
installs Nix and the agent where missing.

| Target | `system` unit (machine source) | Apps: native | Apps: container / image / compose |
|---|---|---|---|
| NixOS | full system | yes (systemd) | yes (podman) |
| NixOS-WSL | full system | yes (systemd in WSL) | yes |
| Other systemd Linux + Nix (Ubuntu, Debian, Raspberry Pi OS, Ubuntu-on-WSL, VPS) | `home` only (system-manager later) | yes (systemd) | yes |
| macOS + nix-darwin | full system | yes (launchd) | no |
| macOS, Nix only | `home` only | yes (launchd) | no |
| Windows native | — | — | — |

Out of scope:
- Windows native. That stays with `vg-dotfiles`, and Windows apps run
  through WSL.
- Linux without systemd.
- Managed container platforms (Kubernetes, Fly, Cloud Run).

Constraints that `jacquard check` enforces at placement time:
- container-only apps can't be placed on macOS
- a manifest's `platforms` must include the machine's
- an ARM Linux machine needs an `aarch64-linux` builder: emulation on an
  x86 builder, or the machine builds its own closure

## 5. The app manifest

### 5.1 Principles
- **It is data, not code.** A project imports no Jacquard library to be
  deployable. It publishes an attrset.
- **It describes *running*, not building.** Packages are referenced by name
  from the project's own `packages.<system>`, and Jacquard builds them for
  each machine's system. Nothing about the build appears in the manifest.
- **It never decides containerization.** A process description (command,
  env, endpoints, state) is already enough to run the process natively
  *or* in a container, and Jacquard chooses per placement.
- **It never contains port numbers, hosts or URLs of other things.**
  Everything environment-specific arrives through **placeholders**.

### 5.2 Schema (v1)

```nix
jacquardApps.<name> = {
  schema = 1;
  description = "…";

  processes.<process> = {
    package = "<name in packages.<system>>";   # or `image` (below) for non-Nix software
    command = [ "<exe>" "--flag" "{placeholder}" ];
    env     = { NAME = "literal or {placeholder}"; };
    listen.<endpoint> = { protocol = "http"; };  # "http" | "tcp"; Jacquard assigns the port
    health  = { http = "/healthz"; endpoint = "<endpoint>"; };   # or { tcp = "<endpoint>"; } / { command = [ … ]; }
              # optional: grace = 60; firstGrace = 3600;  seconds to become healthy after a start,
              # and after the first start on a machine (a model download, a migration)
    schedule = null;                            # e.g. "daily" → a timer job instead of a service
    after   = [ ];                              # start ordering within the app
  };

  needs.<need> = { type = "postgres"; }                                   # a database for this app
              // { type = "secret"; }                                     # a secret, bound at placement
              // { type = "app"; app = "<other>"; endpoint = "<route>"; } # another app
              // { type = "device"; device = "gpu"; };                    # "gpu" | "kvm"

  params.<param> = { default = "…"; description = "…"; };  # what placement may set per machine: {param.<param>}

  state = { backup = true; };                   # omit for stateless apps

  routes.<route> = {
    endpoint   = "<process>.<endpoint>";
    prefix     = "supported";                   # or "root-only": the app can't live under /path
    websockets = false;
  };

  platforms = [ "linux" "darwin" ];
};
```

That is the entire contract. Everything else is Jacquard's job.

**Non-Nix software** replaces `package` with a pinned image. Only the
container runtime can run it:

```nix
processes.grafana = {
  image = { ref = "docker.io/grafana/grafana"; digest = "sha256:…"; };
  env   = { GF_SERVER_HTTP_PORT = "{listen.http.port}"; GF_PATHS_DATA = "{state}"; };
  listen.http = { protocol = "http"; };
};
```

**Existing compose apps** use the escape hatch instead of `processes`. The
compose file is the app's own business, and Jacquard only connects its
edges:

```nix
compose = {
  file = "deploy/compose.yml";                  # relative to the project flake
  env  = { DATABASE_URL = "{needs.db.url}"; };  # written to an env file for compose
  listen.web = { service = "frontend"; port = 3000; protocol = "http"; };  # container-internal port
};
```

### 5.3 Placeholders

| Placeholder | Resolves to |
|-------------|-------------|
| `{listen.<e>.port}`, `{listen.<e>.host}`, `{listen.<e>.addr}` | the assigned port; the bind address (`127.0.0.1` natively, `0.0.0.0` inside a container); `host:port` |
| `{state}` | the persistent state directory |
| `{needs.<n>.url}` | Postgres URL, or another app's route URL (loopback if it's on the same machine, tailnet URL otherwise) |
| `{needs.<n>.host}` / `.port` / `.database` / `.user` / `.passwordFile` | Postgres parts |
| `{needs.<n>.path}` | a secret, as a file path (preferred) |
| `{needs.<n>.value}` | a secret's contents, injected at process start by a wrapper; never written to the store |
| `{route.<r>.url}`, `{route.<r>.prefix}` | the app's own external URL and path prefix (`""` at root), e.g. for OAuth callbacks |
| `{app.name}`, `{machine.name}` | identity |
| `{param.<p>}` | placement's value for a declared param, else its default |

An unknown placeholder, or a reference to an undeclared need or endpoint,
is an error at `jacquard check` time.

**Params** (manyhands' graft: one model server tuned per GPU) are the one
way placement shapes a process: the manifest declares each
(`params.<p> = { default; }`) and uses it as `{param.<p>}`; placement may
set `[apps.<key>.params] <p> = "<value>"` for declared names only, and
`jacquard check` refuses any other. The manifest still owns what can vary,
so placement never rewrites a command and the two never mention each
other's internals.

### 5.4 Example: alfred

```nix
# alfred/flake.nix (outputs)
jacquardApps.alfred = {
  schema = 1;
  description = "Personal hub: notes, files, duties";
  processes.server = {
    package = "alfred-server";
    command = [ "alfred-server" ];
    env = { ALFRED_PORT = "{listen.http.port}"; ALFRED_DATA = "{state}"; };
    listen.http = { protocol = "http"; };
    health = { http = "/api/health"; endpoint = "http"; };
  };
  state.backup = true;
  routes.web = { endpoint = "server.http"; prefix = "root-only"; };
  platforms = [ "linux" "darwin" ];
};
```

### 5.5 Tooling for app authors (no library needed)
- **`jacquard check`**, or `nix run github:<me>/jacquard#check` in CI,
  validates the manifest: schema, placeholders, needs, endpoints, routes,
  image digests, and platform/runtime combinations.
- **`jacquard dev`** runs the manifest locally from the project directory:
  - assigns free ports and creates `./.jacquard/state/<app>`
  - starts a throwaway Postgres from Nix if one is needed
  - reads dev secrets from `./.jacquard/secrets/`
  - binds `app` needs to URLs given with `--with search=http://…`
  - prints each route's URL
  - `--container` runs it in the container runtime (Linux)

  This replaces Silk's profiles, process-compose and compose-dev. There is
  one manifest, rendered for a different target.

## 6. Placement: the deployments repo (`vg-deployments`)

```
vg-deployments/
  flake.nix          inputs: nixpkgs, jacquard, and one input per app project
  placement.toml     what runs where, and how it's exposed
  machines.toml      machine identity facts: system, host age key (written by enrollment); capabilities are the machine source's
  apps/              manifests for third-party software I don't own (e.g. grafana.nix)
  secrets/*.age      app secrets, encrypted to me + the machines that need them
  jacquard.lock      assigned ports, generated by Jacquard and committed
  jacquard.toml      optional: machine-source location + per-machine overrides (address, policy, exclusions)
```

```nix
# vg-deployments/flake.nix
{
  inputs = {
    nixpkgs.url  = "github:NixOS/nixpkgs/nixos-25.11";
    jacquard     = { url = "github:<me>/jacquard"; inputs.nixpkgs.follows = "nixpkgs"; };
    alfred       = { url = "github:<me>/alfred";   inputs.nixpkgs.follows = "nixpkgs"; };
  };
  outputs = inputs: {
    jacquard = inputs.jacquard.lib.mkDeployments { inherit inputs; root = ./.; };
  };
}
```

```toml
# vg-deployments/placement.toml
[apps.alfred]
source  = "alfred"            # flake input; manifest defaults to jacquardApps.<table key>
machine = "vgnixmini"
runtime = "native"            # native | container   (image/compose apps are always containers)
policy  = "auto"              # auto | approve | manual

[apps.alfred.routes.web]
expose = "tailnet"            # local | tailnet | public
host   = "alfred"             # → https://alfred.<tailnet>.ts.net

# [apps.alfred.needs.openai]
# secret = "alfred-openai-key"   # → secrets/alfred-openai-key.age
```

Rules:
- Running the same manifest twice (e.g. on two machines) uses two tables with
  `app = "alfred"`.
- `jacquard.lock` makes port assignments stable across changes and
  reviewable in git. Jacquard allocates new ports and writes the lock, and
  never renumbers an existing assignment.
- The repo never imports the machine source. It refers to machines only by
  name.
- `jacquard place alfred vgnixmini` is a convenience that edits
  `placement.toml`. Hand-editing is equally valid.

### 6.1 Why not a per-project deployment repo
A manifest changes with the code (a new env var, endpoint or need). If it
lived in a separate `<project>-deployment` repo, every such change would be a
two-repo change plus a lock bump, which is exactly the Silk/Loom failure.
So manifests live **in the project**. The deployments repo holds only
*where and how exposed*, plus manifests for third-party software, where a
separate definition is unavoidable.

## 7. Networking

The survey of real apps (personal and former AMD) shows the traffic that
actually occurs:
- ingress into services on the same machine
- an app talking to its own database
- occasionally, one app calling another

There were no queues, no service meshes and no multi-tier networks. Jacquard
models exactly that:

- **Endpoints are assigned.** Natively, processes bind `127.0.0.1:<assigned>`.
  In containers they bind `0.0.0.0:<assigned>` inside and are published to
  `127.0.0.1:<assigned>` on the host. Nothing listens on a routable
  interface except the ingress.
- **There is one ingress per machine, owned by Jacquard.** Apps get no
  in-app reverse proxy and there is no second proxy layer.
- **Exposure has three levels, set in placement:**

  | `expose` | Result |
  |----------|--------|
  | `local` | loopback only (reachable by other apps on the machine through `needs`) |
  | `tailnet` | `https://<host>.<tailnet>.ts.net` via **Tailscale Services** (one hostname per app, so apps run at `/`). Fallback: `https://<machine>.<tailnet>.ts.net/<host>`, allowed only when the route's `prefix = "supported"` |
  | `public` | the same, via Tailscale Funnel, and only if the machine's policy allows it |

- **App-to-app** calls go through `needs` of `type = "app"`. On the same
  machine the need resolves to the loopback endpoint; otherwise it resolves
  to the target's tailnet URL. The consuming app's code is identical either
  way. Jacquard checks that the target exists, exposes that route, and is
  reachable at the needed exposure, and it orders startup.
- **Container networking is out of scope.** Jacquard-run containers use
  host-loopback publishing only. Compose apps keep whatever private
  networks their compose file defines, and Jacquard never reads or generates
  them.
- **Where unix sockets are possible** (native runtime, `local` exposure),
  Jacquard may bind a socket instead of a port. This is an optimization,
  invisible to the app when it uses `{listen.<e>.addr}`.

## 8. Runtimes

| Runtime | Source | Platforms | How Jacquard runs it |
|---------|--------|-----------|----------------------|
| `native` (default) | `package` | Linux, macOS | Linux: a systemd service with a dynamic user, `StateDirectory=`, `ProtectSystem=strict`, `PrivateTmp`, `NoNewPrivileges`, loopback-only. macOS: a launchd daemon running as a dedicated service user |
| `container` | `package` | Linux | Jacquard builds an OCI image **from the package's own Nix closure** (layered, no Dockerfile) with the process's command and env, then runs it under podman from a systemd unit. It bind-mounts the state directory and secrets, and publishes assigned ports to loopback |
| `image` | pinned `image` | Linux | same as `container`, but the image is fetched through Nix by digest, so it is cached and signed in the fleet cache |
| `compose` | the app's `compose` file | Linux | `podman compose` (or `docker compose`) with project name `<app>`, a generated env file, and a small override that only publishes declared `listen` ports to loopback |

**When to choose a container.**
- Nix already gives reproducibility, and systemd hardening gives most of
  the isolation. So `native` is the default and the only runtime on macOS.
- Choose `container` for stronger isolation, such as untrusted code or CI
  runners, or when you want to mirror a container-based production.
- `image` and `compose` exist for software you don't build.
- Switching an app between `native` and `container` is a one-line placement
  change.

## 9. Needs: what Jacquard provisions

| Need | Provisioned as |
|------|----------------|
| `state` | `/var/lib/jacquard/<app>` (Linux), `/Library/Application Support/jacquard/<app>` (macOS). Backed up if `backup = true` |
| `postgres` | a Jacquard-managed Postgres **per machine**, itself an app unit created on first use, with one database and role per app. The password is generated, stored encrypted, and exposed as `passwordFile`. It works the same on every platform, because it doesn't depend on the machine's system config |
| `secret` | decrypted **by the agent on the machine** with the machine's host key into `/run/jacquard/secrets/<app>/<name>` (tmpfs, mode 0400, owned by the app's user) |
| `app` | resolved to a URL (§7); startup ordering between apps on the same machine |
| `device` | validated against the capabilities the machine source states for the machine (`estate.<host>.capabilities`); on Linux, passes the device through to native services or containers (`/dev/kvm`, GPU devices) |

Backups are a built-in scheduled job per app with `state.backup`. The
backup target is set in `placement.toml` (restic to a machine on the
tailnet, or external storage).

## 10. How units reach a machine

### 10.1 Unit kinds

| Unit | From | Contains |
|------|------|----------|
| `system` | machine source | the machine's NixOS or darwin configuration |
| `home` | machine source | standalone home-manager, only for machines without a system config |
| `agent` | Jacquard | the agent and the app host |
| `app:<name>` | deployments source | one app's rendered units: service files, wrappers, image, env |

Apps are **separate units**, not modules baked into the system build.
- An app release never touches the machine source or rebuilds the OS.
- Every app has its own generations and instant rollback.
- The blast radius of an app change is that app.

### 10.2 Installing the Jacquard layer without touching the machine source

The machine source is deployed as it is. Jacquard adds its own layer:

- **NixOS / NixOS-WSL**: a NixOS configuration normally has to declare every
  service it runs, so Jacquard composes on top of it. It builds
  `nixosConfigurations.<m>.extendModules { modules = [ jacquard.nixosModules.layer ]; }`,
  which adds the agent plus a small **app host**. The app host links the
  current app units into `/run/systemd/system` at boot and whenever the
  layer changes (the `app` activator will trigger it on app activation).
  The dotfiles repo is unchanged; the layer exists only in what Jacquard
  deploys. `jacquard plan --layered` shows the layered drvPaths; deploys
  always use them. The layer installs the Jacquard of the same revision,
  so the flake source the binary evaluates includes the Rust sources.
- **nix-darwin**: Jacquard installs its own launchd plists in
  `/Library/LaunchDaemons`. nix-darwin manages only the plists it declares,
  so they coexist. No extension is needed. If nix-darwin's configuration
  exposes `extendModules`, that is used instead.
- **Standalone Linux**: the agent and app host are ordinary systemd units in
  `/etc/systemd/system`, installed by enrollment.

**Caveat.** If I run `nixos-rebuild switch` straight from dotfiles on a
NixOS machine, the layer (and with it the agent) disappears until the next
Jacquard deploy. `jacquard drift` and the dashboard flag this, and
`just build` can simply be replaced by `jacquard deploy`.

### 10.3 Rendering: one implementation, in Nix
The manifest and placement are rendered **by `jacquard.lib` in Nix, and only
there**. One renderer serves each target:
- systemd
- launchd
- container: the image plus a systemd unit
- compose: an env file plus an override
- dev: the process list consumed by `jacquard dev`

`jacquard check` is an evaluation of the same library. Nothing in Rust
re-implements schema or wiring logic. That rule directly answers Silk's
duplicated definitions.

Evaluation produces per-machine app derivations. All placeholders resolve at
evaluation time: ports come from `jacquard.lock`, and secrets are file paths.
The only exception is `{needs.<n>.value}`, which a wrapper reads at process
start.

### 10.4 As built (M3)
- **Library**: `nix/lib/manifest.nix` (schema v1, placeholders),
  `nix/lib/deployments.nix` (`mkDeployments`), `nix/renderers/{systemd,
  launchd,dev}.nix`. `jacquard check` evaluates `checkApps` and
  `mkDeployments.errors`; `jacquard dev` evaluates `renderDev`.
- **`jacquard.lock`** is JSON: `{ version, range, ports.<machine>."<app>.<proc>.<endpoint>" }`,
  range 41000–41999. `jacquard check --fix-lock` writes it; Nix only reads
  it. `jacquard place <app> <machine>` edits `placement.toml` with
  `toml_edit` (comments and layout kept; an existing `machine` value is
  replaced in place, a new `[apps.<app>]` table is appended).
- **Placement**: `[tailnet] domain` (needed by tailnet routes); routes take
  `via = "service" | "path"`; needs bind `secret = "<stem>"` (default
  `<app>-<need>`) or `app = "<placement key>"` (default the need's `app`).
  `machines.toml`: `system` (default `x86_64-linux`), `hostKey`,
  `capabilities` (gpu needs only, for now: §10.5 Devices), and an optional
  `[builders]` table (`"<system>" =
  "<builder>"`): when present, `jacquard check` requires a builder for every
  placed app's machine system (§4.2). `jacquard.toml` stays a
  `plan --overrides` input.
- **One store path per (machine, app)**: `units/`, `secrets/*.age` (still
  encrypted), `meta.json` (units to start, secrets, the `age` binary,
  health, probe argv, routes, ingress). Probes are rendered in Nix (curl,
  nc, or the command as the app's user via `systemd-run`).
- **Secrets** use the `age` CLI from the app's closure (no `jacquard-secrets`
  crate): the activator decrypts with `/etc/ssh/ssh_host_ed25519_key` into
  `/run/jacquard/secrets/<app>/<need>` (root, 0400, dir 0700), and units load
  it with `LoadCredential=`, so `{needs.<n>.path}` is
  `/run/credentials/<unit>/<n>`. The app host re-decrypts after a reboot.
  `{needs.<n>.value}` is allowed in `env` only.
- **Ingress** is the `Ingress` trait; `TailscaleServe` runs `tailscale
  serve --service=svc:<host>` (or `--set-path=/<host>`), removing what the
  previous generation served. Not yet run against a real tailscaled.
- **Push**: `deploy --unit app:<n> --store-path …`, `--deployments`, and
  `--unit app:<n> --rollback` (`nix-env --rollback`); an unhealthy app
  rolls back to the previous generation. The controller polls the
  deployments source too (§13.7). launchd output is pure-eval tested only
  (no `after` ordering, no darwin app activation).

### 10.5 As built (M5)
- **Runtimes** (`nix/renderers/container.nix`, `compose.nix`, used by the
  systemd renderer): `container` streams a layered image from the
  package's closure (`dockerTools.streamLayeredImage`) with the command
  and env baked in; `image` fetches the pinned image by digest
  (`dockerTools.pullImage`), so it is a store path like any other;
  `compose` runs `<engine> compose` with project `<app>`, a generated
  `compose.env` (secret values read at start, never in the store) and two
  override files (every service's `ports` reset, then the declared
  `listen` ports published on 127.0.0.1); networks are never read or
  written. Containers run with every capability dropped, no new
  privileges, a read-only root (Nix images), the state directory at the
  same path and secrets under `/run/secrets`. The engine is
  `placement.toml [containers] engine`, `podman` (default) or `docker`
  (§22.3), from the target's nixpkgs.
- Every runtime renders the same app unit (systemd units plus
  `meta.json`), so the app activator runs them all. Not yet: the layer
  doesn't configure the engine on the host (`/etc/containers`), and no VM
  test runs a container; the renderers are covered by `nix eval` tests
  (`nix/tests/apps.nix`).
- **Postgres**: one built-in `jacquard-postgres` app unit per Linux
  machine that has a `postgres` need, with one role and database per app
  (one `postgres` need per app); the key `jacquard-postgres` is reserved.
  Its port is in `jacquard.lock` like any endpoint. `jacquard check
  --fix-lock` generates each role's password (32 random bytes as hex),
  encrypted with `age` to the machine's host key into
  `secrets/<app>-<need>.age` (or the secret the need is bound to) when it
  doesn't exist yet (`age` from `PATH`, else built from the
  deployments repo's nixpkgs with `--inputs-from`); the plaintext only
  ever passes through a pipe. A compose app can't use Postgres or
  same-machine apps (they're on the host's loopback).
- **Devices**: a `kvm` need needs the capability `kvm` in what the machine
  source states for the machine (`estate.<host>.capabilities`, read by
  `jacquard.lib.machineCapabilities` and checked by mkDeployments'
  `capabilityErrors`). Only what evaluates placement with the machine
  source at hand checks it: `jacquard check --machines`, `plan` and
  `deploy` with `--deployments`, and the controller's release evaluation,
  which refuses the release. Everywhere else it goes unchecked: an
  apps-only controller (no `--machines`, so no machine source to read
  capabilities from) evaluates and deploys placement without it; `plan`
  and `deploy` without `--deployments` evaluate no placement at all (and
  `deploy --store-path` or `--unit app:<n> --rollback` activates without
  evaluating it); `jacquard check` without `--machines` doesn't check it,
  and says so. Reading the capabilities evaluates what the machine source
  exports: vg-dotfiles' `estate.<host>` is that host's
  `config.estate.export`, so a host whose configuration fails to evaluate
  fails the check, and only NixOS and nix-darwin hosts have an entry, so a
  standalone (home-manager-only) machine states no capabilities and a
  device need placed on one fails. A `gpu` need is still checked against `machines.toml`
  `capabilities` until it's decided what a gpu need asks of the
  capabilities. Containers get `/dev/kvm` or `/dev/dri`. A hardened
  native unit (manyhands' graft) gets `DevicePolicy=closed` with, for
  `gpu`, `DeviceAllow=` for DRM (`char-drm`: Vulkan, VA-API), `/dev/kfd`
  (ROCm) and `/dev/dxg` (CUDA and D3D12 on NixOS-WSL), plus
  `SupplementaryGroups=render video`; for `kvm`, `/dev/kvm` and the `kvm`
  group. Paths a machine lacks are skipped, so one rendering serves NixOS
  and WSL. Driver libraries are the machine's own (`/run/opengl-driver`,
  `/usr/lib/wsl/lib`, set up by its machine source) and stay readable
  under `ProtectSystem=strict`. Not yet run on real hardware.
- **Health grace** (manyhands' graft): `health.grace` and
  `health.firstGrace` (seconds) become `meta.json`'s `healthGrace` and
  `healthFirstGrace` (the longest of the app's processes, default 60).
  The activator gives probes `healthFirstGrace` when the app's profile has
  a single generation (its first start on the machine, e.g. a model
  download) and `healthGrace` after that, so a slow first start isn't
  rolled back as unhealthy.
- **Machine names** (vg-paradigms' graft): `jacquard check --machines
  <source>` fails when `placement.toml` (`apps.<key>.machine`) or
  `jacquard.toml` names a machine the machine source doesn't define
  (`jacquard.lib.machineNames` reads the configuration names without
  evaluating them). Without `--machines` it isn't checked, since an
  apps-only controller has no machine source.
- **Backups**: `placement.toml [backup] repository` (restic) and
  `password` (a secret stem, default `backup-password`); each app with
  `state.backup` gets a `jacquard-app-<app>-backup.{service,timer}` that
  runs restic as root over its state directory. Linux only.
- **`jacquard dev --container`** (Linux): each process runs in its image
  under the `podman` on `PATH`; the image is loaded first, and a stale
  container is removed before starting and after stopping. Postgres needs
  aren't supported by `jacquard dev` yet.

## 11. The plan (deploy IR)

Evaluated with `nix eval --json` (drvPaths only, no builds) and combined
from both sources.

**The plan is Jacquard's published export** (vg-paradigms' graft: the
estate reads what Jacquard computed, not a second parser of its inputs).
The stable read is `jacquard plan --json --machines <source>
[--deployments <repo>]`: it evaluates locally, needs no controller, and
prints exactly this document. Every plan carries `"schema"` (the library's
`planSchema`, 2 today); any change to its shape or meaning (a field
added, removed, renamed or retyped) bumps it, since Jacquard's own reader
refuses unknown fields as well as unknown versions, and so should any
other. The controller's own state (releases, rollouts) is not part of the
export.

```json
{
  "schema": 2,
  "sources": { "machines": "github:vaibhav-gopal/dotfiles?dir=nix@<rev>",
               "deployments": "github:vaibhav-gopal/vg-deployments@<rev>" },
  "machines": {
    "vgnixmini": {
      "platform": "nixos", "system": "x86_64-linux", "address": "vgnixmini",
      "units": [
        { "id": "system", "kind": "nixos", "drvPath": "…", "layered": true },
        { "id": "app:alfred", "kind": "app", "runtime": "native", "drvPath": "…",
          "health": [ { "http": "http://127.0.0.1:41003/api/health" } ],
          "routes": [ { "expose": "tailnet", "service": "svc:alfred", "target": "127.0.0.1:41003" } ] }
      ],
      "policy": { "mode": "auto", "wave": 1, "rollback": "on-failure", "connectivityTimeout": 90 }
    },
    "vgmacbook": {
      "platform": "darwin", "system": "aarch64-darwin", "address": "vgmacbook",
      "units": [ { "id": "system", "kind": "darwin", "drvPath": "…" },
                 { "id": "agent", "kind": "agent", "drvPath": "…" } ],
      "policy": { "mode": "approve", "wave": 2 }
    }
  }
}
```

### 11.1 Machine source: default derivation
Jacquard reads `nixosConfigurations` and `darwinConfigurations` directly.

- **Platform** is detected from the config: `darwin`, `nixos-wsl` when
  `config.wsl.enable` is set, otherwise `nixos`.
- **Address** defaults to the MagicDNS name.
- **home-manager**: a `homeConfigurations` entry named `<m>` or `<user>@<m>`
  (unit id `home` or `home:<user>`) for a machine that also has a system
  config is treated as embedded: listed with `embedded: true` and no
  `drvPath`, never evaluated and never activated on its own. A machine with
  only home configurations is `standalone`.
- **Overrides**: an optional `jacquard.toml` can live in the *deployments*
  repo (not the machine source) to override addresses, excluded machines and
  per-machine policy (`machines.<m> = { address, exclude, policy }`).
- Every unit also records its `attr` path in the source. Machines are
  evaluated one `nix eval` each, so a machine that fails to evaluate is
  reported on its own and the rest of the plan stands.

The dotfiles repo fits as it is:

| Machine | Output | Platform |
|---------|--------|----------|
| vgkraken | `nixosConfigurations` | nixos |
| vgnixmini | `nixosConfigurations` | nixos |
| vgwsl2 | `nixosConfigurations` | nixos-wsl |
| vgmacbook | `darwinConfigurations` | darwin |

### 11.2 Activation backends

```rust
trait Activator {
    fn current(&self, unit: &Unit) -> Result<Option<StorePath>>;
    fn activate(&self, unit: &Unit, path: &StorePath) -> Result<ActivationReport>;
    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport>;
    fn verify(&self, unit: &Unit) -> Result<Health>;
}
```

| Kind | Activate | Rollback source | Runs as |
|------|----------|-----------------|---------|
| `nixos` (incl. WSL) | set the system profile, `switch-to-configuration switch` | system profile generations | root |
| `darwin` | set the system profile, run `activate` | system profile generations | root |
| `home-manager` | run the generation's `activate` | home-manager generations | the user |
| `agent` | set `/nix/var/nix/profiles/jacquard/agent`, restart | its profile generations | root |
| `app` | set `/nix/var/nix/profiles/jacquard/apps/<app>`, relink units, reconcile ingress, (re)start | its profile generations | root, dropping to the app user |

Every unit is a Nix profile, so the machine's own generation history is the
rollback mechanism.

As built: plans carry an `agent` unit (Jacquard's package for the
machine's system) only on darwin and standalone machines, and only when
layered; on NixOS the agent ships in the layered `system` unit. The service
that runs it points at the profile, so pushing restarts it
(`systemctl restart --no-block`, `launchctl kickstart -k`). An agent
applying its own unit only sets the profile, then reports and exits, and
its supervisor restarts the new generation (as after a `system` switch).

## 12. Architecture

```
 GitHub ──webhook (Funnel, /hooks only)──┐          (or polling: no public exposure)
                                         ▼
                            ┌──────────────────────────┐   remote builders (tailnet)
 me ── CLI / dashboard ───▶ │   jacquard controller    │──▶ vgkraken (x86_64-linux)
   (tailnet identity)       │ trigger → update → eval  │──▶ vgmacbook (aarch64-darwin)
                            │ → build → gate → release │
     machine source ──────▶ │ SQLite · binary cache    │
     deployments source ──▶ └─────────────┬────────────┘
                                          │ tailnet: long-poll desired state,
                                          │ substitute closures, report status
                  ┌───────────────────────┼────────────────────────┐
                  ▼                       ▼                        ▼
            agent + app host        agent + app host         agent + app host
             (nixos / wsl)              (darwin)            (standalone linux)
```

All three roles are one Rust binary: `jacquard controller`, `jacquard agent`,
and the CLI (`jacquard`, alias `jqd`).

- **Controller**: runs on one always-on machine. It owns the pipeline,
  state, cache, API and dashboard.
- **Agent**: runs on every machine, as its own unit, so it updates itself.
- **CLI**: runs anywhere on the tailnet, including natively on Windows.

## 13. The pipeline

### 13.1 Triggers
1. **Machine source changed** (I pushed dotfiles): a release of `system`
   units.
2. **Deployments repo changed** (placement, secrets, third-party manifests):
   a release of the affected `app` units.
3. **App project changed** (e.g. alfred pushed): Jacquard bumps that input
   **in the deployments repo's lock**, never in dotfiles. If configured, it
   first waits for the commit's GitHub checks.
4. **Scheduled bumps** (e.g. nixpkgs) apply to the **deployments repo
   only** and default to the stricter `approve` policy.

**Jacquard never writes to the machine source.** It is read-only: each
`nixosConfigurations.<m>` / `darwinConfigurations.<m>` output is consumed as
one machine, and updating its inputs is the owner's job (in the dotfiles
repo, `just update` + push). Jacquard deploys whatever revision is pushed.
All automatic input bumps happen in the deployments repo, which is a single
ordinary flake.
5. **Manual**: `jacquard release`, or from the dashboard.

Changes are detected by polling (the default, needing no exposure) or by a
Funnel webhook.

### 13.2 Update
Jacquard works in a clean worktree of the deployments repo. For input bumps
it runs `nix flake update <input>` and applies the **stage guard**: the diff
may touch only `flake.lock`, and only that input's node.

How the machine source composes itself internally (dotfiles uses `path:`
subflakes per platform) is invisible to Jacquard. It only evaluates the
outputs.

### 13.3 Evaluate and diff
Jacquard evaluates the plan and compares each unit's `drvPath` with the
current release. **Affected units are exactly those whose drvPath
changed.** Evaluation failures are re-checked at the previous release, and
only new failures block.

### 13.4 Build
- Affected units build on the controller, dispatched to fleet remote
  builders by system.
- If a system's builder is offline, the release is **partial**: those
  machines wait and the others proceed.
- Build failures follow the regression-only rule.
- Outputs are served from a **signed binary cache on the tailnet**.

### 13.5 Gate and release
- Lock bumps are committed **after** evaluation and build succeed.
  Jacquard rebases if `main` moved, and abandons the bump on conflict.
- Then per-machine policy applies:
  - `auto`: rolls out in waves, and a wave starts only when the previous
    one is healthy
  - `approve`: waits in the approval queue, where a newer release
    supersedes the pending one
  - `manual`: never moves until told to

As built (M4):
- **Pipeline** (`jacquard-controller::pipeline`, ported from Loom's
  `cd.py`): each poll pins both sources, bumps watched and scheduled
  inputs, and makes a release when a locked ref moved. A bump runs in the
  controller's clone, reset to `origin/<branch>` first: `nix flake update
  <input>`, the **stage guard** (only `flake.lock` changed, and in it only
  that input's subtree), evaluation and build, **regression-only gating**
  (failures are re-evaluated at the pre-bump lock and only new ones
  refuse the bump), then a commit of `flake.lock` alone and a push. If
  `main` moved, it rebases and pushes again; on conflict or a failed push
  the local commit is reset away and the next poll tries again. The
  controller holds one mutex around the pipeline (Loom's `flock`).
- **Triggers**: `--watch INPUT[:checks]` polls an input's upstream with
  `git ls-remote`; with `:checks` a commit is bumped only once every
  GitHub check run passed (`success` or `skipped`, as Loom's gate), read
  through `curl` with an optional header file so a token never appears in
  an argv. `--schedule INPUT=EVERY[:auto|approve]` bumps on a timer, gated
  `approve` unless `:auto`.
- **Gating** (`rollout`): `auto` machines roll out by `policy.wave`; a
  wave starts once every changed `auto` machine of the earlier waves
  reported healthy on the release. `approve` and `manual` machines wait
  for `jacquard approve <release> [machine…]`, and a newer release
  supersedes a pending one. Unchanged machines are released at once, and a
  machine waiting for a builder never holds a wave. Rollout state per
  (release, machine) is in `GET /api/v1/status`.
- **`jacquard-git`**: a clone per source (`Repo::clone_or_open`, `sync`
  resets to the remote branch), `changed_paths`/`staged` for the stage
  guard, `commit`, and `push_or_rebase`; pushes and fetches use the deploy
  key (`GIT_SSH_COMMAND` with `IdentitiesOnly`) and never prompt. Tested
  against temporary repos.

### 13.6 Deliver, activate, verify (agent)
1. The agent long-polls for its desired state, per unit.
2. It realises paths from the fleet cache, with signatures checked.
3. It activates in order: `agent`, then `system`, then the `postgres` app
   if present, then apps in dependency order.
4. **Connectivity guard**: after a `system` activation it must reach the
   controller again within `connectivityTimeout`, or it rolls back. A
   config that breaks the tailnet undoes itself.
5. **Health**: platform checks, then each app's `health` probe. On failure,
   that unit is rolled back.
6. It reports generation, timings, health and a log excerpt.

### 13.7 Offline machines
Desired state waits until the agent asks. A machine that was asleep for a
week converges straight to the latest release.

As built (M2):
- **Releases** carry every machine's desired units (store paths), so
  `GET /api/v1/desired/<m>?since=N` answers with only the newest release
  (200) or 204 after the wait. That is offline convergence. Unchanged units
  are no-ops on the agent (already active, and not verified again).
- The poller compares the locked ref from `nix flake metadata`. On a change
  it evaluates the layered plan, builds the units whose drvPath changed, and
  records the release. A machine that fails eval or build keeps its previous
  desired state and plan entry, so the next poll retries it.
  `jacquard controller release --store-path m=/nix/store/…` records a
  manual release of prebuilt closures (bootstrap, recovery, the VM test). It
  needs local access to the state directory.
- **What a release carries forward**: a release keeps every unit it doesn't
  name. A manual release replaces only the units it lists; the pipeline
  rebuilds only the units whose drvPath changed and keeps the previous
  release's path for the rest (`machine_desired`). That includes a path a
  machine failed on (one its guard rolled back, one that failed, or one it
  skipped for having failed before): the agent skips a failed path, so that
  machine reports every later release unhealthy, and wave gating (§13.5)
  holds on it, until a release brings a newer path for the unit or a
  `jacquard rollback --release R --machine M` puts it back on a release it
  ran healthy. `jacquard controller release` and the pipeline say so: for
  each unit a release keeps on a path its machine last reported
  `rolled-back`, `failed` or `skipped`, they print a warning pointing at
  `jacquard rollback` and audit it (a `release` event, outcome `warning`);
  the release itself is unchanged.
- HTTP is sync and small: `tiny_http` (a thread per request) on the
  controller, `ureq` (no TLS, since the tailnet encrypts) on the agent.
  State is SQLite (`rusqlite`, bundled). The audit log is append-only,
  enforced by triggers, and denied calls are audited too.
- **Identity** is a trait: Tailscale `WhoIs`, or a static source-IP
  allowlist (`--allow m=ip`) for networks without a tailnet. Agent routes
  require the caller to be the machine named. `status` is open to loopback
  and fleet machines.
- **Realise**: `nix build <store path>`. The daemon substitutes it from the
  cache and checks the signature against the layer's trusted key.
- **Guard**: the push-mode guard is reused unchanged. Its reconnect step
  runs through an executor that first pings the controller, so the timer is
  only disarmed once the controller is reachable again. If it is still
  unreachable at the deadline, the timer restores the previous generation,
  and the agent waits for that and reports `rolled-back`.
- A failed path is marked before activation and cleared on success, and it
  is never retried until a release changes it. The agent unit has
  `restartIfChanged = false`, and after a successful switch it exits so
  systemd restarts it from the new generation.
- **Deployments source**: with `--deployments <git URL>` the controller
  keeps a clone of the deployments repo in its state directory, evaluates
  it with the machine source and merges its `app:<name>` units into the
  plan (§13.5, as built M4); a device need its machine doesn't state
  refuses the release. Without `--machines` it is an apps-only
  controller: machines come from `jacquard.toml`, and device needs go
  unchecked (§10.5, Devices). Agents activate units in
  order agent, system, home, apps.
- **Builders** (§13.4): `--builder <system>=<store-uri>` (module option
  `builders`); a machine's derivations build with
  `nix build --builders "<uri> <system>"`, others on the controller (or
  through its `nix.conf` builders). Before building, the builder is checked
  with `nix store info --store <uri>` (the answer is reused for a minute).
  If it is down, or Nix reports no machine for the system, its machines
  keep their previous desired state and plan entry and are recorded as
  *waiting* (the release is partial); the next poll re-evaluates and
  retries them, even with no new revision.
- **Tags**: a `WhoIs` peer counts as a fleet machine only if it carries one
  of the agent tags (`--agent-tag`, module option `agentTags`, default
  `tag:jacquard`); others are denied and audited.
  `jacquard_tailscale::LocalApi::status` reads `/localapi/v0/status`.
- **Health** is checked 5 s after the new generation is confirmed active
  (`HEALTH_SETTLE`, never into the last 15 s of the guard window), with the
  guard still armed, so units that fail just after a switch are caught. Only
  a healthy generation disarms the guard; an unhealthy one is rolled back
  under a fresh guard (armed before the first is stopped), then disarmed
  (§13.8). A guard window under settle + 15 s is refused before realising.
  A guard left on the machine (the controller unreachable, a stop that
  failed) is waited for until it is gone before the agent moves on, since
  it would otherwise undo the next release when it fires.
- **Drift**: `jacquard drift [machines] --controller URL [--local]`
  compares the newest release (`status.latest`) with what each unit's
  activator reports active (over SSH, or locally), and checks that a
  layered machine's *active* generation still contains the layer's agent
  unit (a regular file, so a masked unit counts as missing). Exit 2 on any
  drift.

### 13.8 Push mode
`jacquard deploy <machine> [--unit U] --push` builds locally or on the
controller. It then copies the closure over Tailscale SSH and runs the same
activator with the same guard. It is used for bootstrap, recovery and
controller-less use.

As built (M1):
- Remote commands go through plain `ssh [user@]host` (Tailscale SSH
  compatible), default `root@<address>`. ssh joins its arguments into one
  shell string, so every remote argv is quoted by a single audited function
  (`jacquard-activate::quote`; refuses NUL and backslash).
- **Guard**: before the switch, a transient timer is armed on the target
  (`systemd-run --on-active=<window>` on NixOS) that sets the system
  profile back to the previous generation and switches to it. Its profile
  step uses the previous generation's own `sw/bin/nix-env`, or the Nix
  installer's default profile's where that generation has none (nix-darwin
  that doesn't manage Nix, e.g. Determinate), whichever `test -x` finds
  first when it is armed. After the switch the deployer opens a fresh
  connection and keeps the guard armed until the new generation is
  confirmed active: after a dropped connection NixOS's switch unit is
  asked whether it still runs, darwin's `/run/current-system` (linked last
  by `activate`) confirms it, and home-manager, whose `current-home` moves
  part-way through `activate`, is never confirmed: the guard rolls it back.
  If the deployer can't get back in before the window ends, the machine
  rolls itself back. The window starts before the switch, so it must cover
  it, the settle and the confirmation (a slow switch fails safe: rolled
  back, reported): a window under settle + 15 s is refused, one under that
  + 60 s warned about. A rollback by the deployer runs under a fresh guard
  armed before the first is stopped, so the deployer's rollback doesn't
  run alongside the first guard's near its deadline; a first guard that
  fired before it could be stopped is left to finish. The fresh guard fires
  no earlier than a full window after the first's deadline, so where both
  stay armed (the target lost right after the fresh arm, a stop that fails)
  their rollbacks start at least a window apart, the second restoring the
  same generation again (only the starts are a window apart: a rollback
  longer than a window would still overlap the second). Arming is
  idempotent, the first guard's as the fresh one's: an arm whose answer was
  lost is retried until the guard's deadline, and a retry that finds its own
  timer or label counts it armed; a guard whose arm never got an answer is
  reported left (it may be armed), with nothing activated. Before a guarded
  unit is activated, push mode looks on the target for a guard of that kind
  still there from an earlier deploy (a `jacquard-guard-*` timer or service
  that is active, or launchd label) and refuses, naming it: it would
  restore an older generation when it fires, undoing this deploy, and push
  mode can't know its deadline. Every guard that may still be
  on the target when the deploy ends (never stopped, a stop that failed,
  fired and still running) gets a `left` line saying what it will do; one
  that fired is never said to stay armed. A guard that is gone while the
  previous generation isn't active is reported NOT RESTORED, never as a
  rollback. home-manager after a dropped connection is reverted even when
  its activation succeeded, and the output says so. home-manager's guard on
  Linux, a `systemd --user` timer, would stop with the user's manager when
  the last session ends, so it is armed only where lingering is on
  (`loginctl show-user <uid> -p Linger`); elsewhere, and where `loginctl`
  is missing or logind has no record of the user, the deploy is refused
  with what was found and how to turn it on (root's to do, in the machine's
  configuration).
  With `rollback = never` nothing is rolled back, and the output says the
  profile may still point at the new generation.
- The switch runs in a transient unit (like `nixos-rebuild`), so it
  survives a dropped SSH session.
- The guard has three timer backends behind one `Guard`: `systemd-run`
  (nixos), `systemd-run --user` (standalone home-manager on Linux, running
  the previous generation's `activate`) and a self-removing
  `launchctl submit` job (darwin, and home-manager on macOS), whose
  `/bin/sh -c` script is built only from validated store paths through
  `quote`. The launchd backend is unit-tested only. A first home-manager
  generation (nothing to roll back to) and `agent` units activate
  unguarded. Agents guard `system` units only (home-manager runs as its
  user).
- **Health**: push mode verifies health a settle (`HEALTH_SETTLE`, 5 s,
  never into the last 15 s of the window) after the new generation is
  confirmed active, with the guard still armed, and disarms only a healthy
  generation: `systemctl is-system-running` on NixOS, `activate` ran to the
  end on darwin (`/run/current-system` and the system profile are the same
  file), and nothing beyond `activate`'s success for home-manager. An
  unhealthy unit is rolled back to its previous generation (policy
  `rollback = on-failure`) under the fresh guard, then that guard is
  disarmed, as the agent does. The dry run shows the settle and the health
  check between the switch and the disarm.
- `--store-path` deploys a prebuilt system closure instead of evaluating.
- The closure is copied with `nix copy --no-check-sigs` (as deploy-rs
  does): the operator built it and connects as root, whom the target's
  store trusts. Agents use the signed fleet cache instead.

## 14. Rollback

| Scope | Mechanism |
|-------|-----------|
| **One unit** on one machine (e.g. `vgnixmini:app:alfred`) | reactivate its previous generation (instant, no build) |
| **A release** | mark an older release as desired; agents converge |
| **One input** (e.g. alfred's code, fleet-wide) | lock splicing: restore that input's previous locked node in the deployments repo and run it through the pipeline |

Rollbacks are releases: audited, gated, verified.

As built (M4):
- `jacquard rollback --input <name>` splices the input's previous pin back
  into `flake.lock` (`jacquard_nix::lock::FlakeLock::splice_input`, from
  Loom's `_previous_locked_node`; the whole subtree of the old node comes
  with it, so a revision with different inputs of its own stays
  consistent). The previous pin is found in the last 50 `flake.lock`
  commits, and the change runs through the pipeline like a bump.
- `jacquard rollback --release <id> [--machine M]` records a new release
  in which `M` (or every machine of release `id`) runs what `id` had and
  the others keep their newest desired state. It is gated by policy
  (waves for `auto` machines); the `approve`/`manual` machines it names
  are approved by whoever asked for it, since asking is the decision. It
  records no source, so polling doesn't take it for a moved source.
- Both, like `jacquard approve`, are the dashboard's typed actions
  (§17.1): the CLI posts them to `--controller` as an admin login.

## 15. Tailscale integration

- **Agent identity**: the controller asks tailscaled who is connecting
  (LocalAPI `WhoIs`) to get the node name and tags, which must match the
  plan. There are no agent tokens.
- **People**: the dashboard and API are behind `tailscale serve`, which
  identifies the tailnet user. An admin list replaces any OAuth proxy.
- **Transport**: MagicDNS names everywhere. Everything talks over the tailnet
  only, and Tailscale SSH is used for push mode and bootstrap.
- **App ingress**: each machine's routes are reconciled by the agent through
  the LocalAPI serve config.
  - `tailnet` routes use **Tailscale Services** (`svc:<host>` →
    `https://<host>.<tailnet>.ts.net`), falling back to paths on the machine
    name.
  - `public` routes use Funnel.
  - Ingress is part of the app unit, so it deploys and rolls back with the
    app.
- **App-to-app across machines**: `app` needs resolve to tailnet URLs, with
  access governed by tailnet policy.
- **Webhooks**: optionally only `/hooks/github` is exposed through Funnel,
  with an HMAC check.
- **Discovery and enrollment**:
  - `jacquard machines discover` lists tailnet devices that aren't in the
    fleet.
  - `jacquard enroll <device>`:
    1. Connects over Tailscale SSH and installs Nix if needed.
    2. Collects facts: system, platform, host key, capabilities, hardware
       config.
    3. Writes the system and host key to the deployments repo's
       `machines.toml` (never capabilities: they are the machine source's).
    4. For the machine source, prints the snippet to add, with the
       capabilities it found for `estate.<host>.capabilities` (`kvm`, and a
       NixOS-WSL machine's GPU, are known only by looking, so the machine
       source declares them by hand). It never edits dotfiles.
    5. Installs the Jacquard layer (§10.2).
- **Fleet health**: the dashboard shows online/last seen, Tailscale version,
  node key expiry warnings, and tag/role mismatches.
- **Builders and cache** are addressed by MagicDNS and protected by tailnet
  policy.

## 16. Security model

- **Git is the authority.** Only committed revisions of the sources are
  deployed.
- **Closures are signed** by the fleet cache key, and agents trust only that
  cache.
- **Secrets**: the controller never decrypts. Secrets live encrypted in the
  deployments repo, and each agent decrypts only what its machine is a
  recipient of, onto tmpfs.
- **App isolation**:
  - native services run as dynamic users with a read-only system and
    loopback-only binds
  - containers get only their state directory and secrets
  - no app binds a routable interface
- **Typed actions only**:
  - the dashboard/API offer release, approve, rollback, restart app, re-run
    health, and logs of *declared* units
  - no free-form commands; processes are spawned with argv arrays and never
    through shell strings
  - deny by default
  - every action has a timeout and cancellation, and locks release on
    cancel
- **No passwords.** The agent runs as root and drops privileges per unit.
  Nothing pipes to `sudo`.
- **Git credentials**: a deploy key with write access to the deployments
  repo only. The machine source is read-only for Jacquard, and private
  inputs are fetched with a read-only token.

As built, after a security review (2026-10-23):
- **No browser can be used against the API**: every request's `Host` must
  be an IP, `localhost`, a MagicDNS name (single label or `*.ts.net`) or a
  configured name (`allowHosts`), which defeats DNS rebinding; a POST
  must be `application/json` (a cross-site page can't send that without a
  CORS preflight, which the controller never answers); a request a browser
  marks cross-site (`Sec-Fetch-Site`, a foreign `Origin`) is refused. All
  audited.
- **Identity before the body**: agent routes check the caller is a fleet
  machine, and dashboard methods that it may read, before reading a body.
- **Reports**: at most 256 units with bounded fields, and only for a
  release that was released to that machine, so a made-up release number
  can't start later waves.
- **Gating races**: approving releases a machine only while its rollout is
  still pending (one conditional update); a release rollback runs under
  the pipeline's lock.
- **Commands**: an agent command older than 15 minutes (or the action
  timeout) is cancelled instead of handed out, the controller cancels
  what a previous run left at startup, and delivered logs output isn't
  kept. The agent restarts or reads only its app's own units
  (`jacquard-app-<app>-*`, after `--`), and applies a desired state only
  for its own machine and newer than what it applied.
- **Errors**: refusals of an admin's request are audited; internal errors
  reach the journal, callers get a generic message; at most 32 event
  streams are open at once; a timed-out action says it may still finish.
- **Not yet** (open todos): a request reaching loopback without a login
  header (through `tailscale serve` from a tagged node) still counts as a
  reader, so Funnel must stay off the controller's port; threads aren't
  pooled and sockets have no read timeout; denials aren't rate-limited
  before they reach the append-only log; approve, rollback and input
  rollback don't stop midway when they time out.

## 17. State, API, observability

- **SQLite** on the controller: releases, units, machine status, rollouts
  (approvals and waves), an append-only audit log, health history. It can
  be rebuilt from git and agent reports.
- **API**: HTTP + SSE, defined in a Weft schema (`schema/jacquard.weft`).
  `weft gen` writes the Rust types (`jacquard-api`) and the TypeScript
  client (`web/src/gen`), both checked in.
- **Dashboard** (tailnet-only), a TypeScript SPA embedded in the binary:
  - fleet grid, with units per machine, current vs desired, health
  - releases with diffs (inputs, units affected, closure delta)
  - rollouts and approvals
  - audit log
  - app detail: routes, needs, logs
- **Notifications**: optional ntfy or webhook sinks.

### 17.1 As built (M6)
- **Schema**: services `Agent` (the agent protocol) and `Dashboard`
  (queries, typed actions, the `Audit` event). JSON is Weft's: camelCase,
  i64 as decimal strings. `cargo test -p jacquard-api` runs `weft check
  --verify` in `schema/` when a `weft` binary is on `PATH` (required with
  `JACQUARD_CI=1`). Weft is not a Cargo dependency: `jacquard-api` compiles
  only the generated data and service types, over a small local stand-in
  for what they use of `weft-runtime`/`weft-wire`; the generated axum
  adapter, dispatch and clients are checked in but not built. `Desired`
  and `Latest` stay hand-written (they embed jacquard-plan's typed
  `Unit`); `Desired` is pinned to the generated shape by a test.
- **Routes**: each `Dashboard` method is `POST /<message path>`
  (`/api/v1/actions/approve`); `GET /api/v1/events` is SSE;
  `GET /api/v1/latest` is the newest release's desired state and
  addresses (`jacquard drift`); agents fetch typed actions with
  `GET /api/v1/commands/<machine>` (long-poll) and answer on
  `POST /api/v1/commands/<id>/result`.
- **Identity**: `Tailscale-User-Login` (set by `tailscale serve`) is
  trusted only from loopback; other peers are identified by `WhoIs`
  (untagged nodes' owner). Reads need any identity or loopback; actions
  need a login in `services.jacquard.controller.admins`. Denials are
  audited.
- **Typed actions**: release (a pipeline tick now), approve (machines of a
  release, or every pending one), rollback (§14), input rollback (lock
  splicing, §14), restart app, re-run health, logs (app units only,
  `journalctl`), cancel. Each runs on its own thread under a lock
  (`release`, or the unit), with a timeout capped by `actionTimeout`;
  on timeout it is cancelled and the agent command with it. An input
  rollback evaluates and builds under the pipeline's mutex, so it may need
  a longer `actionTimeout`. `jacquard approve` and `jacquard rollback`
  post the same actions.
- **Rollouts** (one model with §13.5's gating): every release has a
  rollout row per machine (`released`, `waiting` for a wave, `pending`
  approval, `superseded`); agents only receive released rows, and a
  pending row is announced as an `approval` event. The dashboard lists
  rollouts (pending first) and a release's rollout with its diff.
- **Dashboard**: `web/` (TypeScript, built with bun into the checked-in
  `web/dist/app.js`, embedded with `include_bytes!`); hash-routed views
  re-render on audit events. Needs aren't in the plan yet, so app detail
  shows runtime, routes, health and logs.
- **Notifications**: a thread tails the audit log and sends failures,
  pending approvals and rollbacks to `notify.ntfy` / `notify.webhook`
  with `curl`.

## 18. CLI

| Command | Purpose |
|---------|---------|
| `jacquard status` | fleet and units at a glance |
| `jacquard plan [--rev …]` | evaluate; show the diff vs the current release |
| `jacquard release [--input I]` | trigger a release, optionally bumping one input |
| `jacquard approve <release> [machine…]` | approve pending deploys |
| `jacquard rollback <machine>[:<unit>] \| --input I \| --release R` | the rollback scopes |
| `jacquard deploy <machine> [--unit U] --push` | push mode |
| `jacquard logs <machine> [unit]` | activation and app logs |
| `jacquard place <app> <machine>` | edit `placement.toml` |
| `jacquard check [path] [--machines <source>] [--fix-lock]` | validate a manifest (or the whole deployments repo; with `--machines`, also its machine names and its device needs against what the machine source defines and states, which without it go unchecked and the report says so); `--fix-lock` assigns ports and generates Postgres passwords |
| `jacquard dev [app]` | run a project's manifest locally |
| `jacquard machines discover` / `enroll <device>` | tailnet discovery and enrollment |
| `jacquard drift` | active vs desired generations; missing Jacquard layer |
| `jacquard controller` / `agent` | the daemons |

## 19. Implementation

```
jacquard/
  crates/
    jacquard-plan        plan schema, validation, diffing
    jacquard-nix         eval/build/copy wrappers; flake.lock read/edit/splice
    jacquard-git         worktrees, commits, rebase-or-abort
    jacquard-tailscale   LocalAPI (WhoIs, serve config, Services), Tailscale API
    jacquard-activate    activators (§11.2), app host, ingress reconciliation
    jacquard-secrets     age decryption on the agent
    jacquard-dev         local runner for `jacquard dev`
    jacquard-api         API types, generated by Weft from schema/
    jacquard-controller  pipeline, state, HTTP/SSE, cache
    jacquard-agent       poll loop, activation, guard, health, reporting
    jacquard             the binary (clap)
  web/                   dashboard (TypeScript, bun), embedded
  nix/
    lib/                 mkDeployments, manifest schema + validation, placeholder resolution,
                         port allocation against jacquard.lock, machine-source default derivation
    renderers/           systemd, launchd, container (image from closure), compose, dev
    modules/             layer (agent + app host) for nixos; controller for nixos
  schema/jacquard.weft
  flake.nix              inputs: nixpkgs, crane
```

- **Dependencies**: Jacquard's flake takes only `nixpkgs` and `crane`. The
  deployments repo depends on Jacquard; Jacquard depends on nothing of
  mine. App projects depend on nothing.
- **One implementation per concern**:
  - manifest and wiring logic lives in `nix/lib` only
  - activation lives in `jacquard-activate` only
  - the lock and flake logic lives in `jacquard-nix` only
- **Testing**:
  - pure tests: plan diffing, lock splicing, port allocation, placeholder
    resolution (`nix eval` tests)
  - golden tests: renderer output per target
  - NixOS VM tests: activation, connectivity-guard and health rollback, the
    app host, container and compose runtimes
  - end-to-end: a controller plus agents on a headscale test tailnet
  - a fixture that mirrors the dotfiles layout (root flake composing
    per-platform `path:` subflakes), proving it deploys without any changes
    (as built: `nix/tests/fixtures/dotfiles`, read by `jacquard plan` in
    the `dotfiles-plan` VM test, offline through the registry)
- **`jacquard-git`** (as built): see §13.5; over the `git` CLI with argv
  only.

## 20. What carries over

| From | Idea | Action |
|------|------|--------|
| Loom `cd.py` | bump pipeline, stage guard, regression-only validation, reset-on-push-failure | **Port**, applied to the deployments repo |
| Loom | lock splicing rollback | **Port** |
| Loom | approvals with supersession, audit log | **Port the model** to SQLite |
| Loom `deploy.yml` | deploy the validated revision; per-host policy | **Port the rules** |
| Loom | command registry + safety tiers | **Keep**: typed actions, deny by default |
| Loom `github_app.py` | credential broker | **Simplify** to a deploy key; GitHub App optional |
| Silk | typed provisions, resolved by the platform | **Keep** as `needs` |
| Silk | endpoint declared once, resolved per context | **Keep** as endpoints + placeholders |
| Silk | eval-time validation, dependency ordering | **Keep** in `nix/lib` |
| Silk | health declared once, rendered per target | **Keep** |
| Silk | Nix-built images | **Keep** as the `container` runtime, now a placement choice |
| Silk | profiles, scopes, deployment modes, 13 provision types, gateway, compose generation, access groups | **Drop** |
| Loom | `mkHostModule`, `/etc/loom` contracts, nginx + oauth2-proxy, HTML in strings, SSH-from-CI | **Replace** / **Drop** |

## 21. Roadmap

| Milestone | Outcome |
|-----------|---------|
| **M0 Scaffold** | workspace, flake, CI, `justfile` |
| **M1 Push deploys** | machine-source default derivation, `nixos`/`darwin`/`home-manager` activators, the Jacquard layer via `extendModules`, `jacquard deploy --push` with connectivity guard. Deploys the dotfiles repo to all four machines from one CLI. |
| **M2 Agents** | controller, polling releases, agent unit, long-poll delivery, signed cache, health + auto-rollback, offline convergence |
| **M3 Apps (native)** | manifest schema + `jacquard check`, deployments repo + `mkDeployments`, port lock, systemd + launchd renderers, app host, secrets, `local`/`tailnet` ingress via Tailscale Services, `jacquard dev`. First app: alfred on vgnixmini. |
| **M4 Input bumps** | app-input and scheduled bumps in the deployments repo, regression gating, approvals, waves |
| **M5 Containers & needs** | `container` (image from closure), `image`, `compose` runtimes; built-in Postgres; devices; backups |
| **M6 Dashboard** | API, TS dashboard, typed actions |
| **M7 Rollback & tailnet** | lock-splice rollback, release rollback, discovery, enrollment, public/Funnel routes, key-expiry warnings |
| **M8 Hardening** | headscale end-to-end suite, notifications, Weft-generated API |

## 22. Open questions

1. **Controller host.** vgnixmini, if it stays on. Otherwise a Raspberry Pi or
   VPS on the tailnet. Push mode works without one.
2. **`extendModules` on nix-darwin.** `darwinSystem` results do expose it
   (seen on vgmacbook); whether the layer composes cleanly through it is
   still to verify. Plist coexistence (§10.2) is the fallback either way.
3. **Container engine.** podman (proposed: daemonless, systemd-friendly),
   docker when a machine already has it, or both.
4. **Tailscale Services availability** on my tailnet plan. The path-based
   fallback covers it otherwise.
5. **Postgres major-version upgrades** for the built-in instance: dump and
   restore by Jacquard, or manual?
6. **LAN exposure** for devices not on the tailnet: add a `lan` exposure
   level through a small Caddy ingress later?
7. **Tailscale on vgwsl2**: run its own `tailscaled` as a separate node
   (proposed), since Tailscale SSH doesn't run on the Windows host.
8. **darwin builds** when the Mac is offline: queue (proposed), or build on
   the Mac itself at activation.
