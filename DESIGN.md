# Jacquard: design

> Draft. This describes Jacquard after its rebuild around Clan: the manifest,
> its validation, local runs, the systemd renderer and port allocation exist;
> the Clan service (phase 2) is designed here but not written.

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
manifests and renders them into systemd units, and in phase 2 a Clan service
built from the manifest, so an operator places an app with Clan's inventory
without writing module code.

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
  own database setup: there is no database need.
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
| `{state}` | The app's state directory. |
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
user, `StateDirectory`, `ProtectSystem=strict`, `PrivateDevices`,
`PrivateTmp`, `NoNewPrivileges`, a system-call filter, and binds limited to
the process's assigned ports on 127.0.0.1. A scheduled process is a oneshot
service with a timer. Secrets reach the unit with `LoadCredential` from where
the machine keeps them. Health checks become probe commands (curl, nc, or the
command run as the app's user). The result is the unit texts plus meta: the
units to start, the health checks and their grace, the routes.

### 4.2 dev

`jacquard dev [app]` runs a manifest on the developer's machine: free
loopback ports, `./.jacquard/state/<app>`, dev secrets from
`./.jacquard/secrets/`, other apps bound with `--with need=url`. The binary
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

## 6. Phase 2: the Clan service

`jacquard.lib.mkClanService manifest` will return a Clan service module, so
an app's flake exports `clan.modules.<app> = jacquard.lib.mkClanService
self.jacquardApps.<app>;` and an operator places it with Clan's inventory
(`module.input`). It maps:

| Manifest | Clan |
|----------|------|
| processes | the systemd renderer's units, in the machine's NixOS configuration |
| `needs.<n>.type = "secret"` | a vars generator whose file the unit loads |
| `state` (and `backup`) | `clan.core.state` |
| routes | the `endpoints.hosts` export (Clan's certificates and DNS) |
| ports | `allocatePorts` over the apps on the machine |

Tailscale serve for routes is planned as a separate Clan service with a
serve role, and an optional `port` on Clan's endpoint exports as a design
question for Clan.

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
| `nix/tests/apps.nix` | Evaluation tests for all of the above. |
| `crates/jacquard` | The CLI: `check` and `dev`. |
| `crates/jacquard-nix` | `nix eval` and `nix build` over an argv-only process runner. |
| `examples/hello-app` | A small app with its manifest. |
