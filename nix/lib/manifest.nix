# App manifest schema v1 (DESIGN.md §5.2) and placeholders (§5.3).
#
# A manifest is plain data. `validate name manifest` returns a list of
# error strings ([] = valid); everything else assumes a valid manifest.
#
# Placeholders: `table { manifest; procName; ctx; }` maps every placeholder
# a process may use to its value under `ctx` (a target's facts: ports,
# state dir, secret paths, URLs). Validation builds the same table with a
# context whose values are never forced, so the set of valid placeholders
# has exactly one definition.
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
  devices = [
    "gpu"
    "kvm"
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

  # Every placeholder a process may use, mapped to its value in `ctx`.
  # `ctx` = { app; machine; host; stateDir; port = "<proc>.<endpoint>" → int;
  #           secretPath = need → path; needUrl = need → url;
  #           routeUrl = route → url; routePrefix = route → prefix; }
  # `{needs.<n>.value}` maps to { secret = n; }: a marker the renderer turns
  # into a wrapper that reads the file at process start.
  table =
    {
      manifest,
      procName,
      ctx,
    }:
    let
      p = manifest.processes.${procName};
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
      need =
        n: v:
        if (v.type or null) == "secret" then
          {
            "needs.${n}.path" = ctx.secretPath n;
            "needs.${n}.value" = {
              secret = n;
            };
          }
        else if (v.type or null) == "app" then
          { "needs.${n}.url" = ctx.needUrl n; }
        else
          { };
    in
    {
      "app.name" = ctx.app;
      "machine.name" = ctx.machine;
    }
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
        [ (tbl.${head x} or (throw "jacquard: unknown placeholder {${head x}}")) ]
      else
        optional (x != "") x
    ) (parse s);

  # `s` resolved to a plain string (no `{needs.<n>.value}`).
  resolveString =
    tbl: s:
    let
      parts = resolveParts tbl s;
    in
    if all isString parts then
      concatStrings parts
    else
      throw "jacquard: {needs.<n>.value} is only allowed in env (in ${builtins.toJSON s})";

  # Every string of a process that may hold placeholders, with where it is.
  processStrings =
    pn: p:
    lib.imap0 (i: s: {
      where = "processes.${pn}.command[${toString i}]";
      inherit s;
      env = false;
    }) (p.command or [ ])
    ++ mapAttrsToList (k: s: {
      where = "processes.${pn}.env.${k}";
      inherit s;
      env = true;
    }) (p.env or { })
    ++ lib.imap0 (i: s: {
      where = "processes.${pn}.health.command[${toString i}]";
      inherit s;
      env = false;
    }) ((p.health or { }).command or [ ]);

  # Values are never forced: only the table's names matter here.
  namesOnly = {
    app = null;
    machine = null;
    host = null;
    stateDir = null;
    port = _: 0;
    secretPath = _: null;
    needUrl = _: null;
    routeUrl = _: null;
    routePrefix = _: null;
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
          else if !env && lib.hasSuffix ".value" ph then
            [ "${where}: {${ph}} is only allowed in env; use {${lib.removeSuffix ".value" ph}.path} in commands" ]
          else
            [ ]
        ) (placeholdersIn s);
    in
    concatMap check (processStrings pn p);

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
    in
    if h == null then
      [ ]
    else if !(isAttrs h) then
      [ "${path}: expected { http; endpoint; }, { tcp; } or { command; }" ]
    else if h ? http then
      unknownKeys path [ "http" "endpoint" ] h
      ++ optional (!(isString h.http && lib.hasPrefix "/" h.http)) "${path}.http: expected a path starting with /"
      ++ endpointOk (h.endpoint or null) true
    else if h ? tcp then
      unknownKeys path [ "tcp" ] h ++ endpointOk h.tcp false
    else if h ? command then
      unknownKeys path [ "command" ] h
      ++ optional (!(isStrList h.command && h.command != [ ])) "${path}.command: expected a non-empty list of strings"
    else
      [ "${path}: expected { http; endpoint; }, { tcp; } or { command; }" ];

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
        "image"
        "command"
        "env"
        "listen"
        "health"
        "schedule"
        "after"
      ] p
      ++ (
        if p ? package && p ? image then
          [ "${path}: set either package or image, not both" ]
        else if p ? package then
          optional (!isString p.package) "${path}.package: expected a package name"
        else if p ? image then
          optional (
            !(
              isAttrs p.image
              && isString (p.image.ref or null)
              && lib.hasPrefix "sha256:" (p.image.digest or "")
            )
          ) "${path}.image: expected { ref; digest = \"sha256:…\"; }"
        else
          [ "${path}: set package (a name in the project's packages) or image" ]
      )
      ++ optional (
        p ? command && !(isStrList p.command && p.command != [ ])
      ) "${path}.command: expected a non-empty list of strings"
      ++ (
        if !(isAttrs (p.env or { })) then
          [ "${path}.env: expected an attribute set of strings" ]
        else
          concatLists (
            mapAttrsToList (
              k: v:
              optional (!validEnvName k) "${path}.env.${k}: invalid variable name"
              ++ optional (!isString v) "${path}.env.${k}: expected a string"
            ) (p.env or { })
          )
      )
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
      ++ (
        if type == "postgres" then
          [ "${path}: postgres needs arrive in M5" ]
        else if type == "secret" then
          unknownKeys path [ "type" ] v
        else if type == "app" then
          unknownKeys path [ "type" "app" "endpoint" ] v
          ++ optional (!validName (v.app or null)) "${path}.app: expected the other app's name"
          ++ optional (!validName (v.endpoint or null)) "${path}.endpoint: expected one of the other app's routes"
        else if type == "device" then
          unknownKeys path [ "type" "device" ] v
          ++ optional (!(elem (v.device or null) devices)) "${path}.device: expected ${showList devices}"
        else
          [ "${path}.type: expected secret, app, device or postgres" ]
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

  validate =
    name: m:
    let
      processes = if isAttrs (m.processes or null) then m.processes else { };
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
          "state"
          "routes"
          "platforms"
          "compose"
        ] m
        ++ optional ((m.schema or null) != schemaVersion) "schema: expected ${toString schemaVersion}"
        ++ optional (m ? description && !isString m.description) "description: expected a string"
        ++ optional (m ? compose) "compose: the compose runtime arrives in M5"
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
    m:
    (lib.toposort (a: b: elem a (m.processes.${b}.after or [ ])) (attrNames m.processes)).result;

  # Every endpoint, as "<process>.<endpoint>".
  endpoints =
    m:
    concatLists (
      mapAttrsToList (pn: p: map (e: "${pn}.${e}") (attrNames (p.listen or { }))) (m.processes or { })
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
    startOrder
    endpoints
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
