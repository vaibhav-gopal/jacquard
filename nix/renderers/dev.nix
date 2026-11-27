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
  inherit (lib)
    attrNames
    filter
    filterAttrs
    mapAttrs
    ;

  needsOf = type: m: attrNames (filterAttrs (_: n: n.type == type) (m.needs or { }));
  isOptional = m: n: m.needs.${n}.optional or false;
in
{
  # What the binary must provide before rendering: every required secret's
  # file; an optional one's only if it has it.
  info =
    app: m0:
    let
      secrets = needsOf "secret" m0;
    in
    {
      endpoints = manifest.endpoints (manifest.assertValid app m0);
      secrets = filter (n: !isOptional m0 n) secrets;
      optionalSecrets = filter (isOptional m0) secrets;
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
      # Optional secrets with no file in secretsDir: left empty.
      unbound ? [ ],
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
        # An app need is bound by --with; a secret unless the binary found
        # no file for it. Only an optional need may stay unbound.
        bound = n: if m.needs.${n}.type == "app" then bindings ? ${n} else !(lib.elem n unbound);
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
