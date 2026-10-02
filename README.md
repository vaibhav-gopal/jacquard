# Jacquard

**Continuous deployment for Nix machines and apps, over Tailscale.**

Jacquard keeps a fleet matching its sources:

- **Machines** are built from a flake of system configurations, such as a
  dotfiles repo, used exactly as it is.
- **Apps** come from their own project repos. Each project publishes a
  small manifest describing how it runs. A deployments repo says where
  each app runs and how it's exposed.

Targets are NixOS, NixOS-WSL, nix-darwin and standalone Nix. Apps run
natively or in containers built from the same Nix package. Every machine
pulls its updates, health-checks itself, and rolls back automatically if
something breaks.

## Status

**Pre-alpha — design phase.** See [DESIGN.md](DESIGN.md) for the full
proposal and [TODO.md](TODO.md) for progress.

## Three owners, one fact each

| | Lives in | Says |
|---|---|---|
| **Build** | the project flake's `packages` | how to build it |
| **Manifest** | the project flake's `jacquardApps.<name>` | how it runs: processes, named endpoints, needs, routes. No ports, hosts or Docker |
| **Placement** | the deployments repo | where it runs, native or container, how it's exposed, secrets |

Jacquard assigns ports, provisions databases and secrets, renders services,
and configures Tailscale ingress. Apps never describe networks.

## A manifest

```nix
# in the app's flake outputs: plain data, no library
jacquardApps.alfred = {
  schema = 1;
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

## A placement

```toml
# vg-deployments/placement.toml
[apps.alfred]
source  = "alfred"
machine = "vgnixmini"
runtime = "native"        # or "container": same package, no Dockerfile

[apps.alfred.routes.web]
expose = "tailnet"        # local | tailnet | public
host   = "alfred"         # → https://alfred.<tailnet>.ts.net
```

## Usage (planned)

```sh
jacquard dev                        # run this project's manifest locally
jacquard check                      # validate a manifest (use in the app's CI)
jacquard place alfred vgnixmini     # edit placement
jacquard status                     # fleet, units, health
jacquard deploy vgmacbook --push    # bootstrap / one-off push over Tailscale SSH
jacquard approve <release>          # let a gated machine move forward
jacquard rollback vgnixmini:app:alfred
jacquard rollback --input alfred    # undo one app's update fleet-wide
```

The CLI (`jacquard` / `jqd`) runs natively on Linux, macOS and Windows.

## Pull mode (M2)

```nix
# the controller host
imports = [ jacquard.nixosModules.controller ];
services.jacquard.controller = {
  enable = true;
  machines = "github:vaibhav-gopal/dotfiles?dir=nix";   # polled
  cache.signKeyFile = "/var/lib/jacquard/cache-key.sec";  # harmonia signs with it
};

# every machine, via the layer (composed onto the machine source)
services.jacquard.agent = {
  controllerUrl = "http://vgnixmini:7840";
  cache = { url = "http://vgnixmini:5000"; publicKey = "vgnixmini-1:…"; };
};
```

Agents are identified by Tailscale `WhoIs`; there are no agent tokens.

## Apps (M3)

See [`examples/hello-app`](examples/hello-app) (a manifest using state, a
secret, a health check and a route) and
[`examples/deployments`](examples/deployments) (`placement.toml`,
`machines.toml`, `secrets/*.age`, `jacquard.lock`).

```sh
jacquard check examples/hello-app              # validate the manifest
jacquard check examples/deployments --fix-lock # validate placement, assign ports
jacquard dev --path examples/hello-app         # needs .jacquard/secrets/greeting
jacquard plan --machines <dotfiles> --deployments <vg-deployments>
jacquard deploy vgnixmini --push --machines <dotfiles> --deployments <vg-deployments> --unit app:alfred
jacquard deploy vgnixmini --push --unit app:alfred --rollback
```

Secrets are age files encrypted to the machine's SSH host key
(`age -R <(echo "<hostKey from machines.toml>") -o secrets/<name>.age`).

## Building

```sh
cargo build
just test
nix build          # flake inputs: nixpkgs + crane only
```
