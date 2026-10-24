# Jacquard

**Continuous deployment for Nix machines and apps, over Tailscale.**

Jacquard keeps a fleet matching its sources:

- **Machines** are built from a flake of system configurations (a dotfiles
  repo, say), used exactly as it is. Jacquard never edits it.
- **Apps** come from their own project repos. Each project publishes a
  small manifest saying how it runs; a deployments repo says where each
  app runs and how it's exposed.

Targets are NixOS, NixOS-WSL and nix-darwin (standalone Nix on other
systemd Linux machines is planned). Apps run natively or in containers
built from the same Nix package. Machines pull their updates, check their
own health and roll back automatically when something breaks, including a
change that cuts them off the network.

## Status

**Alpha (0.1).** Built and tested in unit tests, `nix eval` tests and
NixOS VM tests, not yet on real fleets. What works, what's tested where,
and what's planned:

| Area | State |
|------|-------|
| Push deploys of the machine source, connectivity guard, health rollback | works (NixOS VM-tested; darwin and home-manager guards unit-tested) |
| App manifests, placement, port lock, secrets, `jacquard check`, `jacquard dev` | works |
| Native apps (systemd) with health probes and rollback | works (VM-tested) |
| Controller and agents: releases, partial releases, remote builders, signed cache | works (VM-tested with injected releases) |
| Input bumps, regression gating, waves, approvals, rollbacks | works (unit-tested against temporary repos) |
| Dashboard, typed actions, notifications | works (VM-tested) |
| Container, image and compose runtimes; Postgres, devices, backups | rendered and eval-tested; hosts don't configure the container engine yet |
| launchd apps on macOS | rendered only |
| Enrollment (`jacquard machines discover`, `enroll`), standalone Linux | planned |
| Access tiers: public and scoped routes through Cloudflare, personal names | designed (DESIGN.md §7), not built |

Untested against a real tailscaled so far: Tailscale Services ingress and
WhoIs identity (both covered with fakes).

## Three owners, one fact each

| | Lives in | Says |
|---|---|---|
| **Build** | the project flake's `packages` | how to build it |
| **Manifest** | the project flake's `jacquardApps.<name>` | how it runs: processes, named endpoints, needs, routes, params. No ports, hosts or Docker |
| **Placement** | the deployments repo | where it runs, native or container, how it's exposed, secrets, per-machine params |

Jacquard assigns ports, provisions databases and secrets, renders
services, and configures ingress. Apps never describe networks.

## A manifest

```nix
# in the app's flake outputs: plain data, no library
jacquardApps.notes = {
  schema = 1;
  processes.server = {
    package = "notes-server";
    command = [ "notes-server" "--listen" "{listen.http.addr}" ];
    env = { NOTES_DATA = "{state}"; DATABASE_URL = "{needs.db.url}"; };
    listen.http.protocol = "http";
    health = { http = "/healthz"; endpoint = "http"; };
  };
  needs.db.type = "postgres";
  state.backup = true;
  routes.web = { endpoint = "server.http"; prefix = "root-only"; };
  platforms = [ "linux" ];
};
```

## A placement

```toml
# deployments repo: placement.toml
[apps.notes]
source  = "notes"           # a flake input of the deployments repo
machine = "server1"         # a machine of the machine source
runtime = "native"          # or "container": same package, no Dockerfile
policy  = "auto"            # auto | approve | manual

[apps.notes.routes.web]
expose = "tailnet"          # local | tailnet
host   = "notes"            # → https://notes.<tailnet>.ts.net
```

## Using it

**The base case: no controller.** A laptop with Nix, the machine
reachable over Tailscale SSH.

```sh
jacquard plan --machines <machine source>                       # what each machine would get
jacquard deploy server1 --push --machines <machine source>      # build, copy, switch, verify
jacquard check <deployments repo> --machines <machine source> --fix-lock
                                                                # validate; assign ports, Postgres passwords
jacquard deploy server1 --push --deployments <deployments repo> --unit app:notes
jacquard deploy server1 --push --unit app:notes --rollback
jacquard dev --path <project>                                   # run a manifest locally
```

**The full setup: pull agents.** A NixOS host runs the controller and the
signed binary cache; every machine gets the Jacquard layer (composed onto
its configuration at deploy time, so the machine source stays unchanged)
and is bootstrapped once with a push deploy.

```nix
# the controller host
imports = [ jacquard.nixosModules.controller ];
services.jacquard.controller = {
  enable = true;
  machines = "github:<you>/<machine source>";
  deployments = { url = "git@github.com:<you>/<deployments>.git"; deployKeyFile = "/run/keys/deploy"; };
  builders = { aarch64-linux = "ssh-ng://builder1"; };
  admins = [ "<you>@github" ];
  cache.signKeyFile = "/var/lib/jacquard/cache-key.sec";
};
# every machine (through the layer)
services.jacquard.agent = {
  controllerUrl = "http://<controller>:7840";
  cache = { url = "http://<controller>:5000"; publicKey = "<controller>-1:…"; };
};
```

From then on, a push to the machine source releases system units, a push
to the deployments repo releases apps, watched app inputs and scheduled
bumps (nixpkgs) are committed to the deployments lock only if they add no
new failure, `auto` machines roll out in waves, and `approve`/`manual`
machines wait for `jacquard approve` or the dashboard (behind `tailscale
serve`). `jacquard rollback --release N [--machine M]` and `--input <app>`
undo a release or one app's update; `jacquard drift` shows machines that
differ from what they should run. `jacquard plan --json` is the stable,
versioned export of what runs where.

Agents are identified by Tailscale `WhoIs`; there are no agent tokens.

## Documentation

- [DESIGN.md](DESIGN.md): the full design, with an "as built" note per
  milestone.
- [`examples/hello-app`](examples/hello-app) (a manifest with state, a
  secret, a health check and a route) and
  [`examples/deployments`](examples/deployments) (`placement.toml`,
  `machines.toml`, `secrets/*.age`, `jacquard.lock`).
- [CHANGELOG.md](CHANGELOG.md).

## Building

```sh
nix develop        # rustup (the toolchain is pinned in rust-toolchain.toml), just, nextest
just test          # the Rust tests
just lint          # rustfmt and clippy with warnings denied
just web           # the dashboard: typecheck, test, rebuild web/dist (needs bun)
just nix-check     # nix flake check (the VM tests need KVM)
nix build          # flake inputs: nixpkgs + crane only
```

The CLI builds and runs on Windows too, but every command that evaluates
Nix (`plan`, `check`, `dev`, `deploy`) needs Nix, so use WSL there.

## License

GPL-3.0-only, or a royalty-free license, or a commercial license, the
licensee's choice: see [LICENSE.md](LICENSE.md).
