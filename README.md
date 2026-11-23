# Jacquard

**Your app's flake says how it runs. [Clan](https://clan.lol) says where.
Jacquard turns one into the other.**

> Draft. Jacquard is being rebuilt around Clan. The manifest, its validator,
> `jacquard dev` and the systemd renderer are here. The Clan service that
> deploys an app (`jacquard.lib.mkClanService`) is the next phase and isn't
> written yet.

Most Nix services are NixOS modules: to run someone's app, you write or
import module code for it. Jacquard gives the app's author a plain-data
**manifest** instead. It lives in the app's own flake, next to its
packages, and says what the app needs to run:

- its processes and the package each runs;
- the ports it listens on, as placeholders (`{listen.http.port}`), never
  numbers;
- where it keeps state;
- how to tell it's healthy;
- the secrets it needs;
- the routes it serves.

An operator places the app on a machine without writing module code. The
operator decides where it runs (Clan's inventory); the author decides how.

```nix
# In the app's flake.nix
outputs = { nixpkgs, ... }: {
  packages.x86_64-linux.hello-server = /* … */;

  jacquardApps.hello = {
    schema = 1;
    processes.web = {
      package = "hello-server";
      command = [ "hello-server" "--listen" "{listen.http.addr}" ];
      env.HELLO_STATE = "{state}";
      env.HELLO_GREETING_FILE = "{needs.greeting.path}";
      listen.http.protocol = "http";
      health = { http = "/healthz"; endpoint = "http"; };
    };
    needs.greeting.type = "secret";
    state = { };
    routes.web.endpoint = "web.http";
    platforms = [ "linux" ];
  };
};
```

A working example is in [`examples/hello-app`](examples/hello-app).

## What's here

| Piece | What it does |
|-------|--------------|
| `jacquard.lib.checkApps`, `validateManifest` | Validate manifests: schema, placeholders, needs, endpoints, routes. |
| `jacquard check [path]` | The same check from the command line, for a project's CI. |
| `jacquard dev [app]` | Run an app locally from its manifest, with free ports, a local state directory and dev secrets from `./.jacquard/secrets/`. |
| `jacquard.lib.renderers.systemd` | Render a placed app as hardened systemd units (dynamic user, state directory, secrets through `LoadCredential`, loopback-only binds), with health probes. |
| `jacquard.lib.allocatePorts` | Give each endpoint on a machine a stable loopback port (pure Nix, optionally pinned by a committed lock). |

## What comes next

`jacquard.lib.mkClanService` will turn a manifest into a Clan service, so an
app's flake can export one:

```nix
clan.modules.hello = jacquard.lib.mkClanService self.jacquardApps.hello;
```

An operator then places it with Clan's inventory. Each secret need becomes a
Clan vars generator, `state` becomes `clan.core.state` (backups) and routes
become endpoint exports (Clan's certificates and DNS). Port allocation stays
in Jacquard until Clan's exports can carry ports.

## Use it

```sh
# Check a project's manifests (Linux or macOS, with Nix).
nix run github:vaibhav-gopal/jacquard -- check .

# Run an app locally.
nix run github:vaibhav-gopal/jacquard -- dev hello
```

## Develop

The Rust checks:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The Nix library's tests run with `nix flake check`.

See [DESIGN.md](DESIGN.md) for how it fits together, and
[LICENSE.md](LICENSE.md) for the license.
