# App manifest schema v1 (DESIGN.md §3.1) and placeholders (§3.2).
#
# A manifest is plain data. `validate name manifest` returns a list of
# error strings ([] = valid); everything else assumes a valid manifest.
#
# Placeholders: `table { manifest; procName; ctx; }` maps every placeholder
# a process may use to its value under `ctx` (a target's facts: ports,
# state dir, secret paths, URLs). Validation builds the same table with a
# context whose values are never forced, so the set of valid placeholders
# has exactly one definition.
#
# tend: Jacquard / Nix library / App manifest
{ lib }:
let
  inherit (lib)
    all
    any
    attrNames
    concatLists
    concatMap
    concatMapAttrs
    concatStrings
    concatStringsSep
    elem
    filter
    head
    isAttrs
    isBool
    isList
    isString
    mapAttrsToList
    optional
    optionalAttrs
    optionals
    subtractLists
    ;

  schemaVersion = 1;

  # App, process, endpoint, need and route names: safe in unit names,
  # paths and placeholders.
  validName = n: isString n && builtins.match "[a-z][a-z0-9-]*" n != null;
  validEnvName = n: builtins.match "[A-Za-z_][A-Za-z0-9_]*" n != null;
  # `jacquard-<app>` must fit systemd's 31-character user names.
  maxAppName = 22;

  protocols = [
    "http"
    "tcp"
  ];
  schedules = [
    "hourly"
    "daily"
    "weekly"
    "monthly"
  ];
  platformNames = [
    "linux"
    "darwin"
  ];

  isStrList = v: isList v && all isString v;
  showList = concatStringsSep ", ";

  unknownKeys =
    path: allowed: v:
    map (k: "${path}.${k}: unknown field (expected ${showList allowed})") (
      subtractLists allowed (attrNames v)
    );

  # `{name}` placeholders. builtins.split yields strings and, for each
  # match, the list of its capture groups.
  placeholderRe = "[{]([A-Za-z0-9_.-]+)[}]";
  parse = s: builtins.split placeholderRe s;
  placeholdersIn = s: map head (filter isList (parse s));

  procsOf = m: if isAttrs (m.processes or null) then m.processes else { };

  # Every placeholder a process may use, mapped to its value in `ctx`.
  # `ctx` = { app; machine; host; stateDir; cacheDir;
  #           port = "<proc>.<endpoint>" → int;
  #           secretPath = need → path; needUrl = need → url;
  #           routeUrl = route → url; routePrefix = route → prefix;
  #           bound? = need → bool (default: every need is bound); }
  # `{cache}` is every app's: a directory that outlives restarts and
  # deploys but is never backed up (re-downloadable data), unlike `{state}`,
  # which only a stateful manifest has.
  # `{needs.<n>.value}` maps to { secret = n; }: a marker the renderer turns
  # into a wrapper that reads the file at process start. A value may also be
  # a list of strings and markers.
  table =
    {
      manifest,
      procName,
      ctx,
    }:
    let
      p = (procsOf manifest).${procName};
      endpoint =
        e:
        let
          port = toString (ctx.port "${procName}.${e}");
        in
        {
          "listen.${e}.port" = port;
          "listen.${e}.host" = ctx.host;
          "listen.${e}.addr" = "${ctx.host}:${port}";
        };
      # An optional need the placement leaves unbound: its placeholders
      # are empty. A required one is always bound (its caller fails first).
      unbound = n: v: (v.optional or false) && !((ctx.bound or (_: true)) n);
      need =
        n: v:
        if (v.type or null) == "secret" then
          if unbound n v then
            {
              "needs.${n}.path" = "";
              "needs.${n}.value" = "";
            }
          else
            {
              "needs.${n}.path" = ctx.secretPath n;
              "needs.${n}.value" = {
                secret = n;
              };
            }
        else if (v.type or null) == "app" then
          { "needs.${n}.url" = if unbound n v then "" else ctx.needUrl n; }
        else
          { };
    in
    {
      "app.name" = ctx.app;
      "machine.name" = ctx.machine;
      cache = ctx.cacheDir;
    }
    # Declared parameters: the placement's value, else the default.
    // lib.mapAttrs' (
      n: d: lib.nameValuePair "param.${n}" ((ctx.params or { }).${n} or d.default)
    ) (manifest.params or { })
    // optionalAttrs ((manifest.state or null) != null) { state = ctx.stateDir; }
    // concatMapAttrs (e: _: endpoint e) (p.listen or { })
    // concatMapAttrs need (manifest.needs or { })
    // concatMapAttrs (r: _: {
      "route.${r}.url" = ctx.routeUrl r;
      "route.${r}.prefix" = ctx.routePrefix r;
    }) (manifest.routes or { });

  # `s` with placeholders replaced: a list of strings and secret markers.
  resolveParts =
    tbl: s:
    concatMap (
      x:
      if isList x then
        let
          v = tbl.${head x} or (throw "jacquard: unknown placeholder {${head x}}");
        in
        if isList v then v else [ v ]
      else
        optional (x != "") x
    ) (parse s);

  # Whether a table value holds a secret marker (only allowed in env).
  secretful = v: isAttrs v || (isList v && any isAttrs v);

  # `s` resolved to a plain string (no secret values).
  resolveString =
    tbl: s:
    let
      parts = resolveParts tbl s;
    in
    if all isString parts then
      concatStrings parts
    else
      throw "jacquard: secret values ({needs.<n>.value}) are only allowed in env (in ${builtins.toJSON s})";

  # Every string of a process that may hold placeholders, with where it is.
  processStrings =
    at: p:
    lib.imap0 (i: s: {
      where = "${at}.command[${toString i}]";
      inherit s;
      env = false;
    }) (p.command or [ ])
    ++ mapAttrsToList (k: s: {
      where = "${at}.env.${k}";
      inherit s;
      env = true;
    }) (p.env or { })
    ++ lib.imap0 (i: s: {
      where = "${at}.health.command[${toString i}]";
      inherit s;
      env = false;
    }) ((if isAttrs (p.health or null) then p.health else { }).command or [ ]);

  # Placeholder values only matter for their kind (secret or not).
  namesOnly = {
    app = "";
    machine = "";
    host = "";
    stateDir = "";
    cacheDir = "";
    port = _: 0;
    secretPath = _: "";
    needUrl = _: "";
    routeUrl = _: "";
    routePrefix = _: "";
  };

  placeholderErrors =
    manifest: pn: p:
    let
      tbl = table {
        inherit manifest;
        procName = pn;
        ctx = namesOnly;
      };
      known = attrNames tbl;
      check =
        { where, s, env }:
        concatMap (
          ph:
          if !(elem ph known) then
            [ "${where}: unknown placeholder {${ph}} (available: ${showList (map (k: "{${k}}") known)})" ]
          else if !env && secretful tbl.${ph} then
            [
              "${where}: {${ph}} holds a secret, so it is only allowed in env; use {${lib.removeSuffix ".value" ph}.path} in commands"
            ]
          else
            [ ]
        ) (placeholdersIn s);
    in
    concatMap check (processStrings "processes.${pn}" p);

  healthErrors =
    path: listen: h:
    let
      endpointOk =
        e: wantHttp:
        if !(isString e) then
          [ "${path}: expected an endpoint name" ]
        else if !(listen ? ${e}) then
          [ "${path}: endpoint `${e}` is not in listen (${showList (attrNames listen)})" ]
        else if wantHttp && (listen.${e}.protocol or null) != "http" then
          [ "${path}: endpoint `${e}` is not an http endpoint" ]
        else
          [ ];
      # Seconds to become healthy after a start, and after the first start
      # on a machine (a download or a migration may take longer).
      timing = [
        "grace"
        "firstGrace"
      ];
      graceErrors = concatMap (
        k:
        optional (
          h ? ${k} && !(builtins.isInt h.${k} && h.${k} > 0)
        ) "${path}.${k}: expected a positive number of seconds"
      ) timing;
    in
    if h == null then
      [ ]
    else if !(isAttrs h) then
      [ "${path}: expected { http; endpoint; }, { tcp; } or { command; }" ]
    else if h ? http then
      unknownKeys path ([ "http" "endpoint" ] ++ timing) h
      ++ optional (!(isString h.http && lib.hasPrefix "/" h.http)) "${path}.http: expected a path starting with /"
      ++ endpointOk (h.endpoint or null) true
      ++ graceErrors
    else if h ? tcp then
      unknownKeys path ([ "tcp" ] ++ timing) h ++ endpointOk h.tcp false ++ graceErrors
    else if h ? command then
      unknownKeys path ([ "command" ] ++ timing) h
      ++ optional (!(isStrList h.command && h.command != [ ])) "${path}.command: expected a non-empty list of strings"
      ++ graceErrors
    else
      [ "${path}: expected { http; endpoint; }, { tcp; } or { command; }" ];

  envErrors =
    path: env:
    if !(isAttrs env) then
      [ "${path}: expected an attribute set of strings" ]
    else
      concatLists (
        mapAttrsToList (
          k: v:
          optional (!validEnvName k) "${path}.${k}: invalid variable name"
          ++ optional (!isString v) "${path}.${k}: expected a string"
        ) env
      );

  processErrors =
    names: pn: p:
    let
      path = "processes.${pn}";
      listen = if isAttrs (p.listen or { }) then p.listen or { } else { };
      scheduled = (p.schedule or null) != null;
    in
    if !(isAttrs p) then
      [ "${path}: expected an attribute set" ]
    else
      optional (!validName pn) "${path}: invalid process name (expected [a-z][a-z0-9-]*)"
      ++ unknownKeys path [
        "package"
        "command"
        "env"
        "listen"
        "health"
        "schedule"
        "after"
      ] p
      ++ optional (!isString (p.package or null)) "${path}.package: expected a package name (one of the project's packages)"
      ++ optional (
        p ? command && !(isStrList p.command && p.command != [ ])
      ) "${path}.command: expected a non-empty list of strings"
      ++ envErrors "${path}.env" (p.env or { })
      ++ (
        if !(isAttrs (p.listen or { })) then
          [ "${path}.listen: expected an attribute set of endpoints" ]
        else
          concatLists (
            mapAttrsToList (
              e: v:
              let
                ep = "${path}.listen.${e}";
              in
              optional (!validName e) "${ep}: invalid endpoint name"
              ++ (
                if !(isAttrs v) then
                  [ "${ep}: expected { protocol; }" ]
                else
                  unknownKeys ep [ "protocol" ] v
                  ++ optional (
                    !(elem (v.protocol or null) protocols)
                  ) "${ep}.protocol: expected ${showList protocols} (ports are assigned by Jacquard)"
              )
            ) listen
          )
      )
      ++ healthErrors "${path}.health" listen (p.health or null)
      ++ optional (
        scheduled && !(elem p.schedule schedules)
      ) "${path}.schedule: expected null or one of ${showList schedules}"
      ++ optional (scheduled && listen != { }) "${path}: a scheduled process can't listen"
      ++ optional (scheduled && (p.health or null) != null) "${path}: a scheduled process has no health check"
      ++ (
        let
          after = p.after or [ ];
        in
        if !(isStrList after) then
          [ "${path}.after: expected a list of process names" ]
        else
          map (a: "${path}.after: unknown process `${a}`") (subtractLists names after)
          ++ optional (elem pn after) "${path}.after: a process can't start after itself"
      );

  needErrors =
    n: v:
    let
      path = "needs.${n}";
      type = v.type or null;
    in
    if !(isAttrs v) then
      [ "${path}: expected an attribute set" ]
    else
      optional (!validName n) "${path}: invalid need name"
      # `optional = true`: the placement may leave it unbound, and its
      # placeholders are then empty (Alfred's graft 01a20667).
      ++ optional (!isBool (v.optional or false)) "${path}.optional: expected a boolean"
      ++ (
        if type == "secret" then
          unknownKeys path [ "type" "optional" ] v
        else if type == "app" then
          unknownKeys path [ "type" "app" "endpoint" "optional" ] v
          ++ optional (!validName (v.app or null)) "${path}.app: expected the other app's name"
          ++ optional (!validName (v.endpoint or null)) "${path}.endpoint: expected one of the other app's routes"
        else
          [ "${path}.type: expected secret or app (an app sets up its own database)" ]
      );

  routeErrors =
    processes: r: v:
    let
      path = "routes.${r}";
      parts = lib.splitString "." (v.endpoint or "");
      proc = processes.${head parts} or null;
      ep = if builtins.length parts == 2 then (proc.listen or { }).${builtins.elemAt parts 1} or null else null;
    in
    if !(isAttrs v) then
      [ "${path}: expected an attribute set" ]
    else
      optional (!validName r) "${path}: invalid route name"
      ++ unknownKeys path [ "endpoint" "prefix" "websockets" ] v
      ++ (
        if ep == null then
          [ "${path}.endpoint: expected \"<process>.<endpoint>\" naming a declared endpoint" ]
        else
          optional ((ep.protocol or null) != "http") "${path}.endpoint: routes need an http endpoint"
      )
      ++ optional (
        !(elem (v.prefix or "supported") [ "supported" "root-only" ])
      ) "${path}.prefix: expected \"supported\" or \"root-only\""
      ++ optional (!isBool (v.websockets or false)) "${path}.websockets: expected a boolean";

  # `params.<n> = { default; description?; }`: what placement may set per
  # machine (manyhands' graft 01a10e59-e49c), used as {param.<n>}. The
  # manifest owns which values vary; placement only picks them.
  paramErrors =
    params:
    if !(isAttrs params) then
      [ "params: expected an attribute set" ]
    else
      concatLists (
        mapAttrsToList (
          n: d:
          let
            path = "params.${n}";
          in
          optional (!validEnvName n) "${path}: invalid name (expected [A-Za-z_][A-Za-z0-9_]*)"
          ++ (
            if !(isAttrs d) then
              [ "${path}: expected { default; description?; }" ]
            else
              unknownKeys path [ "default" "description" ] d
              ++ optional (!isString (d.default or null)) "${path}.default: expected a string"
              ++ optional (d ? description && !isString d.description) "${path}.description: expected a string"
          )
        ) params
      );

  validate =
    name: m:
    let
      processes = if isAttrs m then procsOf m else { };
      procNames = attrNames processes;
      needs = if isAttrs (m.needs or { }) then m.needs or { } else { };
      routes = if isAttrs (m.routes or { }) then m.routes or { } else { };
      state = m.state or null;
      platforms = m.platforms or null;
      structural =
        optional (!validName name) "invalid app name `${name}` (expected [a-z][a-z0-9-]*)"
        ++ optional (
          builtins.stringLength name > maxAppName
        ) "app name `${name}` is longer than ${toString maxAppName} characters"
        ++ unknownKeys "manifest" [
          "schema"
          "description"
          "processes"
          "needs"
          "params"
          "state"
          "routes"
          "platforms"
        ] m
        ++ paramErrors (m.params or { })
        ++ optional ((m.schema or null) != schemaVersion) "schema: expected ${toString schemaVersion}"
        ++ optional (m ? description && !isString m.description) "description: expected a string"
        ++ optional (
          !(isAttrs (m.processes or null)) || processes == { }
        ) "processes: expected at least one process"
        ++ concatLists (mapAttrsToList (processErrors procNames) processes)
        ++ (
          let
            sorted = lib.toposort (a: b: elem a (processes.${b}.after or [ ])) procNames;
          in
          optional (
            all (pn: isStrList (processes.${pn}.after or [ ])) procNames && sorted ? cycle
          ) "processes: `after` has a cycle (${showList sorted.cycle})"
        )
        ++ optional (!(isAttrs (m.needs or { }))) "needs: expected an attribute set"
        ++ concatLists (mapAttrsToList needErrors needs)
        ++ optional (
          state != null && !(isAttrs state && all (k: k == "backup") (attrNames state) && isBool (state.backup or false))
        ) "state: expected null or { backup = <bool>; }"
        ++ optional (!(isAttrs (m.routes or { }))) "routes: expected an attribute set"
        ++ concatLists (mapAttrsToList (routeErrors processes) routes)
        ++ optional (
          !(isStrList platforms && platforms != [ ] && all (p: elem p platformNames) platforms)
        ) "platforms: expected a non-empty list of ${showList platformNames}";
    in
    if !(isAttrs m) then
      [ "manifest: expected an attribute set" ]
    else if structural != [ ] then
      structural
    else
      concatLists (mapAttrsToList (placeholderErrors m) processes);

  # Processes in `after` order (dependencies first).
  startOrder =
    m: (lib.toposort (a: b: elem a (m.processes.${b}.after or [ ])) (attrNames m.processes)).result;

  # Every endpoint, as "<process>.<endpoint>".
  endpoints =
    m:
    concatLists (
      mapAttrsToList (pn: p: map (e: "${pn}.${e}") (attrNames (p.listen or { }))) (procsOf m)
    );
in
{
  inherit
    schemaVersion
    validate
    table
    resolveParts
    resolveString
    placeholdersIn
    secretful
    startOrder
    endpoints
    procsOf
    validName
    ;

  # { <app> = [ errors ]; } for a flake's jacquardApps.
  checkApps = builtins.mapAttrs validate;

  # Throws with every error; otherwise the manifest.
  assertValid =
    name: m:
    let
      errors = validate name m;
    in
    if errors == [ ] then
      m
    else
      throw "jacquard: app `${name}`:\n  ${concatStringsSep "\n  " errors}";
}
