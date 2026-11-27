# Jacquard: design

> Draft. This describes Jacquard after its rebuild around Clan: the manifest,
> its validation, local runs, the systemd renderer, port allocation and the
> Clan service exist; the Clan service hasn't deployed a real app yet.

## 1. The idea

Your app's flake says how it runs; Clan says where; Jacquard turns one into
the other.

[Clan](https://clan.lol) already manages NixOS machines: an inventory that
says which services run on which machines, deploys (`clan machines update`),
secrets (vars and their generators), networking, backups. Its services are
Nix modules, so running someone else's app means writing or importing module
code for it.

Jacquard adds the missing piece: an **app manifest** that the app's author
writes as plain data in the app's own flake (`jacquardApps.<name>`). The
manifest says how the app runs. It never says where. Jacquard validates
manifests and renders them into systemd units and a Clan service, so an
operator places an app with Clan's inventory without writing module code.

## 2. Who owns what

Every fact has one owner, and nobody reaches into another owner's insides.

| Owner | Owns |
|-------|------|
| The app's project | How it's built (`packages`) and how it runs (`jacquardApps`). |
| The operator, through Clan | Which machines exist, which apps run on which machine, the secrets' values, networking, deploys. |
| Jacquard | The manifest's schema and validation, rendering a manifest for a target, and port allocation (for now). |

A manifest never contains a port number, a host, a machine name, another
app's internals or a secret's value: those are placement's, resolved through
placeholders when the app is rendered for a machine.

## 3. The manifest

A manifest is `jacquardApps.<name>` in the app's flake: plain Nix data, no
Jacquard library imported. An app's name is `[a-z][a-z0-9-]*` and at most 22
characters (its unit user is `jacquard-<name>`).

```nix
jacquardApps.hello = {
  schema = 1;
  description = "A tiny greeter";
  processes.web = {
    package = "hello-server";               # one of the flake's packages
    command = [ "hello-server" "--listen" "{listen.http.addr}" ];
    env.HELLO_GREETING_FILE = "{needs.greeting.path}";
    listen.http.protocol = "http";           # Jacquard assigns the port
    health = { http = "/healthz"; endpoint = "http"; };
  };
  needs.greeting.type = "secret";
  state = { };                               # or { backup = true; }
  routes.web = { endpoint = "web.http"; prefix = "supported"; };
  platforms = [ "linux" ];
};
```

### 3.1 Schema (version 1)

- **processes.<p>**: `package` (required: a name in the flake's
  `packages.<system>`), `command` (argv; defaults to the package's main
  program), `env`, `listen.<endpoint>.protocol` (`http` or `tcp`), `health`
  (`{ http; endpoint; }`, `{ tcp; }` or `{ command; }`, each with optional
  `grace` and `firstGrace` seconds), `schedule` (`hourly`, `daily`,
  `weekly`, `monthly`: a timer job instead of a service, which can't listen
  or have health), and `after` (processes of the same app to start first).
- **needs.<n>**: `{ type = "secret"; }` (a file the operator provides) or
  `{ type = "app"; app; endpoint; }` (another app's route). Apps carry their
  own database setup: there is no database need. Either may say
  `optional = true`: a placement may then leave it unbound, and its
  placeholders are empty strings (the app decides what an empty one means).
  A required need is always bound, or rendering fails.
- **state**: `null` (stateless) or an attribute set, optionally
  `{ backup = true; }`. A stateful app gets one private directory.
- **routes.<r>**: `endpoint = "<process>.<endpoint>"` (an http endpoint),
  `prefix` (`supported` or `root-only`: whether it can live under a URL
  prefix), `websockets`.
- **params.<n>**: `{ default; description?; }`, values the operator may set
  per placement, used as `{param.<n>}`.
- **platforms**: operating systems it's built for (`linux`, `darwin`).

Unknown fields are errors, so a typo never passes silently.

### 3.2 Placeholders

Strings in `command`, `env` and a health command may hold placeholders,
resolved when the app is rendered for a target:

| Placeholder | Value |
|-------------|-------|
| `{listen.<e>.port}`, `.host`, `.addr` | The endpoint's assigned port, bind host, and `host:port`. |
| `{state}` | The app's state directory (a stateful manifest's only). |
| `{cache}` | The app's cache directory, every app's: it survives restarts and deploys but is never backed up, for data the app can download again (package caches). systemd: `CacheDirectory=` (`/var/cache/jacquard/<app>`); dev: `./.jacquard/cache/<app>`. |
| `{needs.<n>.path}` | Path of a secret's file. |
| `{needs.<n>.value}` | A secret's value: env only (a wrapper reads it at start, so it never reaches the Nix store or argv). |
| `{needs.<n>.url}` | Another app's route URL. |
| `{route.<r>.url}`, `{route.<r>.prefix}` | This app's own route. |
| `{app.name}`, `{machine.name}`, `{param.<n>}` | Names and parameters. |

The set of valid placeholders has one definition (`nix/lib/manifest.nix`'s
`table`), used both to validate and to resolve.

### 3.3 Validation

`jacquard.lib.checkApps` returns each app's errors; `validateManifest name
manifest` checks one. `jacquard check [path]` evaluates the same function on
a project's flake and fails on any error, for a project's CI. No rule is
implemented twice: the CLI only evaluates the Nix library.

## 4. Rendering

A renderer takes an *instance*: one app placed on one machine (app, machine,
manifest, the project's packages, the placeholder context: ports, secret
paths, route URLs), and produces what runs it.

### 4.1 systemd

One hardened service per process (`jacquard-app-<app>-<process>`): a dynamic
user, `StateDirectory`, `CacheDirectory`, `ProtectSystem=strict`, `PrivateDevices`,
`PrivateTmp`, `NoNewPrivileges`, a system-call filter, and binds limited to
the process's assigned ports on 127.0.0.1. A scheduled process is a oneshot
service with a timer. Secrets reach the unit with `LoadCredential` from where
the machine keeps them. Health checks become probe commands (curl, nc, or the
command run as the app's user). The result is the unit texts plus meta: the
units to start, the health checks and their grace, the routes.

### 4.2 dev

`jacquard dev [app]` runs a manifest on the developer's machine: free
loopback ports, `./.jacquard/state/<app>` and `./.jacquard/cache/<app>`, dev secrets from
`./.jacquard/secrets/`, other apps bound with `--with need=url`. An optional
secret without a file, or an optional app need without `--with`, is left
empty. The binary
only picks ports and directories and spawns processes; the dev renderer
resolves everything else. One manifest, rendered for another target.

## 5. Ports

`jacquard.lib.allocatePorts { endpoints; lock ? {}; range ? {...}; }` maps
each `<app>.<process>.<endpoint>` on one machine to a loopback port. It is a
pure function: new endpoints take the lowest free ports in sorted order, and
an optional committed lock pins ports so adding an app never renumbers the
running ones. `appEndpoints` lists a machine's endpoints from its manifests.

This is pending on Clan: Clan doesn't allocate ports, and its endpoint
exports carry none today. If they gain an optional port, allocation may move
there.

## 6. The Clan service

`jacquard.lib.mkClanService { flake; app; }` returns a Clan service module
(`_class = "clan.service"`), so an app's flake exports

```nix
clan.modules.hello = jacquard.lib.mkClanService { flake = self; app = "hello"; };
```

and an operator places it with Clan's inventory (`module.input`). It takes
the flake rather than the manifest alone because the manifest names neither
the app nor its packages: `flake.jacquardApps.<app>` is the manifest and
`flake.packages.<system>` the packages its processes name. An invalid
manifest fails when the service is loaded.

The service has one role, `default`. Its settings are generated from the
manifest, so a name the manifest doesn't declare is an error:

| Setting | What the operator sets |
|---------|------------------------|
| `routes.<r>.host` | The hostname a route is served at (unset: loopback only). |
| `ports."<proc>.<endpoint>"` | A port pin, instead of an allocated port: 1024 or above, since the app's dynamic user has no capabilities (a lower one fails evaluation). |
| `needs.<n>.url` | Another app's route URL, for each `type = "app"` need. Unset: that app's route on the same machine, read from its placement (`jacquard.apps.<app>.routes.<r>.url`), so a renumbered port is followed; if it isn't placed there, an evaluation error (an optional need is left empty instead). A loopback URL typed here needs a port pin on its target. |
| `needs.<n>.enable` | For each optional secret need: whether this placement provides it (default `true`, so leaving one out is a choice). Off: no vars generator, no credential, empty placeholders. |
| `params.<n>` | The manifest's parameters (default: the manifest's default). |

On each machine, an instance's NixOS module maps the manifest:

| Manifest | Clan / NixOS |
|----------|--------------|
| processes | the systemd renderer's units in `systemd.units`, started by `multi-user.target` (timers by `timers.target`) |
| `needs.<n>.type = "secret"` | a vars generator `jacquard-<app>_<n>` (`_` is in no app or need name, so two apps' generators can't meet) with one hidden prompt; the unit loads its file with `LoadCredential`, and a new value restarts the app's services but not its scheduled jobs |
| `state.backup = true` | `clan.core.state.jacquard-<app>` (`/var/lib/private/jacquard/<app>`, where a dynamic user's state lives) |
| `{cache}` | the units' `CacheDirectory` (`/var/cache/private/jacquard/<app>`), never in `clan.core.state`, so backups skip it |
| routes | the `endpoints.hosts` export (Clan's certificates and DNS); `{route.<r>.url}` is `https://<host>`, or the loopback address without one |
| ports | `allocatePorts` over every Jacquard app on the machine |

**Ports across apps.** An instance sees only its own service's instances,
never other apps', so ports can't be allocated in `perInstance`. Each app's
NixOS module instead adds its endpoints to a NixOS option shared by every
Jacquard app on the machine (`jacquard.endpoints`, with pins in
`jacquard.portPins`); one module, imported once by its `key`, allocates
`jacquard.ports` over the whole list. Unpinned ports follow the sorted list,
so placing a new app can renumber the others: all loopback, and all
redeployed together. Whatever reaches a port reads it from the configuration
for that reason: an app need resolves to its target's route through
`jacquard.apps`, never a number typed elsewhere, unless the operator gives
a URL (and a loopback one then needs a pin on its target).

**Serving routes.** The export gives a route a name and a certificate;
nothing in Jacquard proxies to it. Each machine publishes its apps' routes as
`jacquard.apps.<app>.routes.<r>` (`host`, `address`, `url`, `prefix`,
`websockets`) for a proxy module to read. A tailscale Clan service with a
serve role (vg-dotfiles', written for clan-community) serves a machine's
loopback ports on the tailnet from its own settings, and an optional `port`
on Clan's endpoint exports is a question for Clan.

**What reaches a route.** Every endpoint binds `127.0.0.1` through
`{listen.<e>.host}` (systemd limits which ports a service binds, not the
address), so a route is reachable from the machine itself and through
whatever ingress the operator puts in front of it. A manifest doesn't
restrict that: exposure is placement's, and Jacquard never sees the
ingress's configuration, so a check could only pretend. Apps that trust
the tailnet (Alfred believes a loopback peer's `Tailscale-User-Login`)
therefore rely on a rule for every ingress: it deletes client-sent
`Tailscale-User-*` headers and sets them from WhoIs of the peer, as
`tailscale serve` does, or it doesn't front such an app. Nothing in
Jacquard forwards raw TCP: routes need an http endpoint, and a tcp
endpoint stays on loopback.

**Limits.** An app is placed at most once per machine (its units, state and
secrets are named after the app; a second instance conflicts on
`jacquard.apps.<app>.instance`). Linux only: the service renders systemd
units. Backups copy the state directory while the app runs.

## 7. Out of scope

Machines, placement, deploys, rollbacks, secrets storage and networking are
Clan's. Jacquard doesn't run containers, compose files or prebuilt images;
doesn't manage databases (apps set up their own); doesn't schedule or
bin-pack (placement is declared); and isn't a CI system.

## 8. Layout

| Path | What |
|------|------|
| `nix/lib/manifest.nix` | Schema, validation, placeholders. |
| `nix/lib/ports.nix` | Port allocation. |
| `nix/renderers/` | `common.nix` (processes, health, secret wrappers), `systemd.nix`, `dev.nix`. |
| `nix/lib/clan.nix` | The Clan service (`mkClanService`) and the machine's shared options. |
| `nix/tests/apps.nix` | Evaluation tests for the manifest, ports and renderers. |
| `nix/tests/clan-service.nix` | The Clan service placed in a NixOS configuration, without Clan (a stub of its options). |
| `nix/tests/clan/` | The Clan service through Clan itself: a minimal clan with one machine (a flake of its own). |
| `nix/tests/fixtures/` | Real manifests the tests run. |
| `crates/jacquard` | The CLI: `check` and `dev`. |
| `crates/jacquard-nix` | `nix eval` and `nix build` over an argv-only process runner. |
| `examples/hello-app` | A small app with its manifest and its Clan service (`clan.modules.hello`). |
