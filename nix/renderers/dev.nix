# dev renderer (DESIGN.md §4.2): a manifest → the process list
# `jacquard dev` runs. The binary only picks free ports and directories
# and spawns what this returns; all wiring is resolved here.
#
# tend: Jacquard / Nix library / Renderers / dev
{
  lib,
  manifest,
  common,
}:
let
  inherit (lib) attrNames filterAttrs mapAttrs;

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
      # {cache}: ./.jacquard/cache/<app>, beside the state.
      cacheDir,
      secretsDir,
      # need → URL (`--with need=url`)
      bindings ? { },
    }:
    let
      m = manifest.assertValid app appManifest;
      port = pe: ports.${pe} or (throw "jacquard dev: no port for endpoint `${pe}`");
      routePort =
        r:
        let
          parts = lib.splitString "." m.routes.${r}.endpoint;
        in
        port "${builtins.elemAt parts 0}.${builtins.elemAt parts 1}";
      ctx = {
        inherit
          app
          stateDir
          cacheDir
          port
          ;
        machine = "dev";
        host = "127.0.0.1";
        secretPath = n: "${secretsDir}/${n}";
        needUrl =
          n: bindings.${n} or (throw "jacquard dev: `${n}` is another app; pass --with ${n}=<url>");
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
        in
        {
          name = pn;
          argv = map toString wrap ++ p.argv;
          inherit (p) env schedule;
          # What to realise before starting.
          build = [ p.pkg.drvPath ] ++ map (w: w.drvPath) wrap;
        };
    in
    {
      processes = map process (manifest.startOrder m);
      routes = mapAttrs (r: _: ctx.routeUrl r) (m.routes or { });
    };
}
