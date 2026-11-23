# Target-independent pieces shared by the renderers (DESIGN.md §10.3).
#
# An *instance* is one placed app, prepared by the renderer's caller
# (renderDev, or phase 2's Clan service):
#   { app; machine; manifest; packages; ctx; secrets = [ { name; path; } ];
#     after = proc → [ { app; proc; } ]; routes; }
# `ctx` is the placeholder context minus `host` and `secretPath`, which
# each target supplies.
#
# tend: Jacquard / Nix library / Renderers
{ lib, manifest }:
let
  inherit (lib)
    all
    concatMapStrings
    concatStrings
    escapeShellArg
    filterAttrs
    head
    isString
    mapAttrs
    mapAttrsToList
    tail
    ;
in
rec {
  # One process resolved for a target: argv (the executable made absolute
  # in its package), plain env, and env that needs secrets read at start.
  process =
    {
      inst,
      procName,
      ctx,
    }:
    let
      p = (manifest.procsOf inst.manifest).${procName};
      tbl = manifest.table {
        inherit (inst) manifest;
        inherit procName ctx;
      };
      pkg =
        inst.packages.${p.package}
          or (throw "jacquard: app `${inst.app}`: package `${p.package}` is not in the source's packages");
      command = map (manifest.resolveString tbl) (p.command or [ (lib.getExe pkg) ]);
      exe = head command;
      env = mapAttrs (_: manifest.resolveParts tbl) (p.env or { });
      plain = filterAttrs (_: all isString) env;
    in
    {
      inherit pkg tbl;
      argv = [ (if lib.hasPrefix "/" exe then exe else "${pkg}/bin/${exe}") ] ++ tail command;
      env = mapAttrs (_: concatStrings) plain;
      secretEnv = removeAttrs env (builtins.attrNames plain);
      health = p.health or null;
      schedule = p.schedule or null;
    };

  # A wrapper that exports env holding `{needs.<n>.value}` (read from
  # `<secretsDir>/<n>` at start; `secretsDir` is a shell expression) and
  # execs its arguments. Secret values never reach the store.
  wrapper =
    {
      pkgs,
      name,
      secretEnv,
      secretsDir,
    }:
    pkgs.writeShellScript name ''
      ${concatStrings (
        mapAttrsToList (
          k: parts:
          "export ${k}=${
            concatMapStrings (
              x: if isString x then escapeShellArg x else ''"$(< "${secretsDir}/${x.secret}")"''
            ) parts
          }\n"
        ) secretEnv
      )}exec "$@"
    '';

  # Seconds a process has to become healthy after a start, when its
  # manifest doesn't say.
  defaultGrace = 60;

  # meta's `healthGrace` and `healthFirstGrace`: the longest of the app's
  # checks (a first start may download or migrate for longer).
  graces = checks: {
    healthGrace = lib.foldl' lib.max defaultGrace (map (c: c.grace) checks);
    healthFirstGrace = lib.foldl' lib.max defaultGrace (map (c: c.firstGrace) checks);
  };

  # The resolved health check ({ http | tcp | command }), the probe argv
  # that runs it, and its grace periods.
  health =
    {
      pkgs,
      proc,
      host,
      port,
      commandPrefix ? [ ],
    }:
    let
      h = proc.health;
      grace = h.grace or defaultGrace;
      timing = {
        inherit grace;
        firstGrace = h.firstGrace or grace;
      };
    in
    if h == null then
      null
    else
      timing
      // (
        if h ? http then
          rec {
            check.http = "http://${host}:${toString (port h.endpoint)}${h.http}";
            probe = [
              "${pkgs.curl}/bin/curl"
              "-fsS"
              "--max-time"
              "5"
              "-o"
              "/dev/null"
              check.http
            ];
          }
        else if h ? tcp then
          {
            check.tcp = "${host}:${toString (port h.tcp)}";
            probe = [
              "${pkgs.netcat}/bin/nc"
              "-z"
              "-w"
              "5"
              host
              (toString (port h.tcp))
            ];
          }
        else
          rec {
            check.command = map (manifest.resolveString proc.tbl) h.command;
            probe = commandPrefix ++ check.command;
          }
      );
}
