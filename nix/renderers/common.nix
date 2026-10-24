# Target-independent pieces shared by the renderers (DESIGN.md §10.3).
#
# An *instance* is one placed app, prepared by mkDeployments (or by
# renderDev):
#   { app; machine; manifest; packages; ctx; secrets = [ { name; src; } ];
#     after = proc → [ unit-name-independent deps: { app; proc; } ];
#     health; routes; ingress; }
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
  # An `image` process has no package: its argv is the command as written
  # (arguments to the image's entrypoint), possibly empty.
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
      image = p.image or null;
      pkg =
        if image != null then
          null
        else
          inst.packages.${p.package}
            or (throw "jacquard: app `${inst.app}`: package `${p.package}` is not in the source's packages");
      command = map (manifest.resolveString tbl) (
        p.command or (if image != null then [ ] else [ (lib.getExe pkg) ])
      );
      exe = head command;
      env = mapAttrs (_: manifest.resolveParts tbl) (p.env or { });
      plain = filterAttrs (_: all isString) env;
    in
    {
      inherit pkg tbl image;
      argv =
        if image != null then
          command
        else
          [ (if lib.hasPrefix "/" exe then exe else "${pkg}/bin/${exe}") ] ++ tail command;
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

  # A wrapper that waits (up to two minutes) until something accepts
  # connections on each of `ports` on 127.0.0.1, then execs its arguments:
  # `after` ordering where the init system has none (launchd).
  waitFor =
    {
      pkgs,
      name,
      ports,
    }:
    pkgs.writeShellScript name ''
      for port in ${lib.concatMapStringsSep " " toString ports}; do
        i=0
        until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
          i=$((i + 1))
          if [ "$i" -ge 120 ]; then
            echo "jacquard: nothing listens on 127.0.0.1:$port; starting anyway" >&2
            break
          fi
          ${pkgs.coreutils}/bin/sleep 1
        done
      done
      exec "$@"
    '';

  # Seconds a process has to become healthy after a start, when its
  # manifest doesn't say.
  defaultGrace = 60;

  # meta.json's `healthGrace` and `healthFirstGrace`: the longest of the
  # app's checks (a first start may download or migrate for longer).
  graces = checks: {
    healthGrace = lib.foldl' lib.max defaultGrace (map (c: c.grace) checks);
    healthFirstGrace = lib.foldl' lib.max defaultGrace (map (c: c.firstGrace) checks);
  };

  # The resolved health check (plan schema: { http | tcp | command }), the
  # probe argv the activator runs for it, and its grace periods.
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

  # Calendar names → launchd StartCalendarInterval.
  calendar = {
    hourly = {
      Minute = 0;
    };
    daily = {
      Hour = 0;
      Minute = 0;
    };
    weekly = {
      Weekday = 0;
      Hour = 0;
      Minute = 0;
    };
    monthly = {
      Day = 1;
      Hour = 0;
      Minute = 0;
    };
  };
}
