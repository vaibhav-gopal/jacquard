# Jacquard

**Your app's flake says how it runs. [Clan](https://clan.lol) says where.
Jacquard turns one into the other.**

Most Nix services are NixOS modules: to run someone's app, you write or
import module code for it. Jacquard gives the app's author a plain-data
**manifest** instead. It lives in the app's own flake, next to its
packages, and says what the app needs to run:

- its processes and the package each runs;
- the ports it listens on, as placeholders (`{listen.http.port}`), never
  numbers;
- where it keeps state, and whether to back it up;
- how to tell it's healthy;
- the secrets it needs;
- the routes it serves.

Jacquard turns that manifest into a Clan service. An operator places the app
on a machine with a few lines of Clan inventory, and never writes module
code: the author decides how the app runs, the operator decides where.

> Early. The manifest, its validator, `jacquard dev`, the systemd renderer
> and the Clan service are here, with evaluation tests. Expect the
> manifest's schema to stay at version 1 and the Clan service's settings to
> move a little as real apps use them.

## Five minutes: an app on a Clan machine

**1. Describe the app** in its own flake, next to its package:

```nix
# hello/flake.nix
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  inputs.jacquard.url = "github:vaibhav-gopal/jacquard";

  outputs = { self, nixpkgs, jacquard, ... }: {
    packages.x86_64-linux.hello-server =
      nixpkgs.legacyPackages.x86_64-linux.callPackage ./package.nix { };

    # How it runs: plain data.
    jacquardApps.hello = {
      schema = 1;
      description = "A tiny greeter";
      processes.web = {
        package = "hello-server";
        command = [ "hello-server" "--listen" "{listen.http.addr}" ];
        env.HELLO_STATE = "{state}";
        env.HELLO_GREETING_FILE = "{needs.greeting.path}";
        listen.http.protocol = "http";
        health = { http = "/healthz"; endpoint = "http"; };
      };
      needs.greeting.type = "secret";
      state.backup = true;
      routes.web.endpoint = "web.http";
      platforms = [ "linux" ];
    };

    # The same app as a Clan service. It takes the flake, not just the
    # manifest: the manifest names its packages, the flake holds them.
    clan.modules.hello = jacquard.lib.mkClanService { flake = self; app = "hello"; };
  };
}
```

Check it the way CI would:

```sh
nix run github:vaibhav-gopal/jacquard -- check .
```

**2. Place it** in your clan. Add the app's flake as an input, then an
inventory instance:

```nix
# your clan's flake.nix
inputs.hello.url = "github:you/hello";

# in the clan's configuration
inventory.instances.hello = {
  module = { input = "hello"; name = "hello"; };
  roles.default.machines.server.settings = {
    routes.web.host = "hello.example.org";
  };
};
```

**3. Give it its secret and deploy:**

```sh
clan vars generate server     # asks for `greeting`, once
clan machines update server
```

`server` now runs `jacquard-app-hello-web.service`: a hardened systemd unit
with a dynamic user, its state in `/var/lib/jacquard/hello` (registered
with `clan.core.state`, so a Clan backup service takes it), the secret
loaded with `LoadCredential`, a loopback port picked for it, and
`hello.example.org` exported to Clan as an endpoint.

A complete example app is in [`examples/hello-app`](examples/hello-app):
its package, its manifest and its `clan.modules.hello`, ready for a clan's
inventory to place.

## What the Clan service does

| The manifest says | On the machine |
|-------------------|----------------|
| `processes` | One hardened systemd service per process (a timer for a scheduled one). |
| `needs.<n>.type = "secret"` | A Clan vars generator with one prompt; the unit loads the file. |
| `needs.<n>.type = "app"` | A setting: the other app's URL. |
| `state.backup = true` | The state directory in `clan.core.state`, so Clan's backups take it. |
| `{cache}` | A cache directory (`/var/cache/jacquard/<app>`) that survives restarts and deploys but isn't backed up. |
| `routes` | The hostnames you set, exported as `endpoints.hosts`. |
| `listen` | A loopback port, allocated across every Jacquard app on the machine (pin one with `settings.ports`). |
| `params` | Settings, defaulting to the manifest's values. |

The settings of an instance (`roles.default.machines.<m>.settings`) are
generated from the manifest, so a name it doesn't declare is an error:

```nix
settings = {
  routes.<route>.host = "app.example.org";       # unset: the route stays on loopback
  ports."<process>.<endpoint>" = 41500;          # pin a port (1024 or above) instead of allocating one
  needs.<need>.url = "https://other.example.org"; # unset: the app placed on this machine
  needs.<need>.enable = false;                   # an optional secret this placement doesn't provide
  params.<param> = "value";                      # defaults to the manifest's
};
```

Unpinned ports are allocated over every Jacquard app on the machine, so
placing another app can renumber them. An app need left unset follows its
target on the same machine through the renumbering; a loopback URL you type
into `needs.<need>.url` doesn't, so pin the target's port if you write one.

Each machine also publishes its apps' routes (hostname and loopback
address) as `jacquard.apps.<app>.routes`, for whatever proxy serves them.
An app is placed at most once per machine. [DESIGN.md](DESIGN.md) has the
details.

## What it isn't

- **Not a deploy tool.** Clan deploys (`clan machines update`); Jacquard
  only produces the service Clan deploys.
- **No controller, no agent, nothing running.** Jacquard is a Nix library and
  a small CLI; there is no daemon on your machines.
- **Not a proxy.** Routes are exported and published; serving them is a
  proxy's job.
- **Not a container platform.** Apps are built by Nix and run as systemd
  services; no images, no compose files.
- **Not a scheduler.** You decide which machine runs what, in Clan's
  inventory.

## The pieces

| Piece | What it does |
|-------|--------------|
| `jacquard.lib.mkClanService` | A manifest as a Clan service. |
| `jacquard.lib.checkApps`, `validateManifest` | Validate manifests: schema, placeholders, needs, endpoints, routes. |
| `jacquard check [path]` | The same check from the command line, for a project's CI. |
| `jacquard dev [app]` | Run an app locally from its manifest, with free ports, local state and cache directories and dev secrets from `./.jacquard/secrets/`. |
| `jacquard.lib.renderers.systemd` | Render an app as hardened systemd units with health probes. |
| `jacquard.lib.allocatePorts` | Give each endpoint on a machine a loopback port (pure Nix): deterministic for the same apps, but placing another app can renumber unpinned ones. |

## Use it locally

```sh
# Check a project's manifests (Linux or macOS, with Nix).
nix run github:vaibhav-gopal/jacquard -- check .

# Run an app on your machine.
nix run github:vaibhav-gopal/jacquard -- dev hello
```

## Contributing

Pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) says how to
run the checks and send a change; [DESIGN.md](DESIGN.md) says how it fits
together, and [LICENSE.md](LICENSE.md) gives the license.
