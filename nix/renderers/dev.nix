# dev renderer (DESIGN.md §5.5, §10.3): a manifest → the process list
# `jacquard dev` runs. The binary only picks free ports and directories
# and spawns what this returns; all wiring is resolved here.
#
# `container = true` (`jacquard dev --container`, Linux): each process runs
# in its container image (container.nix) under the `podman` on PATH, with
# its ports published on 127.0.0.1 and the dev state and secrets mounted.
#
# tend: Jacquard / Nix library / Renderers / dev
{
  lib,
  manifest,
  common,
  container,
}:
let
  inherit (lib) attrNames filterAttrs mapAttrs;
  # `render`'s `container` flag shadows the module.
  containerLib = container;

  needsOf = type: m: attrNames (filterAttrs (_: n: n.type == type) (m.needs or { }));
in
{
  # What the binary must provide before rendering.
  info = app: m0: {
    endpoints = manifest.endpoints (manifest.assertValid app m0);
    secrets = needsOf "secret" m0;
    apps = needsOf "app" m0;
  };

  render =
    {
      pkgs,
      app,
      appManifest,
      packages,
      # "<proc>.<endpoint>" → port
      ports,
      stateDir,
      secretsDir,
      # need → URL (`--with need=url`)
      bindings ? { },
      container ? false,
    }:
    let
      containers = container;
      m = manifest.assertValid app appManifest;
      port = pe: ports.${pe} or (throw "jacquard dev: no port for endpoint `${pe}`");
      routePort =
        r:
        let
          parts = lib.splitString "." m.routes.${r}.endpoint;
        in
        port "${builtins.elemAt parts 0}.${builtins.elemAt parts 1}";
      ctx = {
        inherit app stateDir port;
        machine = "dev";
        host = if containers then "0.0.0.0" else "127.0.0.1";
        secretPath = n: "${if containers then containerLib.secretsDir else secretsDir}/${n}";
        needUrl =
          n: bindings.${n} or (throw "jacquard dev: `${n}` is another app; pass --with ${n}=<url>");
        postgres = n: throw "jacquard dev: postgres needs (`${n}`) aren't supported by `jacquard dev` yet";
        routeUrl = r: "http://127.0.0.1:${toString (routePort r)}";
        routePrefix = _: "";
      };
      inst = {
        inherit app packages;
        manifest = m;
      };
      process =
        pn:
        let
          p = common.process {
            inherit inst ctx;
            procName = pn;
          };
          wrap = lib.optional (p.secretEnv != { }) (common.wrapper {
            inherit pkgs;
            name = "jacquard-dev-${app}-${pn}-env";
            inherit (p) secretEnv;
            inherit secretsDir;
          });
          name = "jacquard-dev-${app}-${pn}";
          img = containerLib.image {
            inherit pkgs app name;
            engine = "podman";
            enginePath = "podman";
            procName = pn;
            proc = p;
            inherit stateDir;
          };
        in
        if containers then
          {
            name = pn;
            argv = containerLib.runArgs {
              enginePath = "podman";
              inherit name img stateDir;
              network = null;
              ports = map (e: port "${pn}.${e}") (attrNames (m.processes.${pn}.listen or { }));
              credentials = secretsDir;
            };
            env = { };
            inherit (p) schedule;
            load = [ "${img.loader}" ];
            cleanup = [
              "podman"
              "rm"
              "--force"
              name
            ];
            build = map (d: d.drvPath) img.drvs;
          }
        else
          {
            name = pn;
            argv = map toString wrap ++ p.argv;
            inherit (p) env schedule;
            load = null;
            cleanup = null;
            # What to realise before starting.
            build =
              if p.pkg == null then
                throw "jacquard dev: process `${pn}` is an image; run it with --container"
              else
                [ p.pkg.drvPath ] ++ map (w: w.drvPath) wrap;
          };
    in
    {
      processes = map process (manifest.startOrder m);
      routes = mapAttrs (r: _: ctx.routeUrl r) (m.routes or { });
    };
}
