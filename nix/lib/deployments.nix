# mkDeployments (DESIGN.md §6, §7, §9): the deployments repo → per-machine
# app units.
#
#   jacquard.lib.mkDeployments { inherit inputs; root = ./.; }
#
# reads from `root`:
#   placement.toml   [tailnet] domain; [apps.<key>] source, app, machine,
#                    runtime, policy, routes.<r> = { expose, host, via },
#                    needs.<n> = { secret } | { app }
#   machines.toml    optional: [machines.<m>] system, hostKey, capabilities;
#                    [builders] "<system>" = "<builder>" (e.g. "local",
#                    "ssh-ng://vgkraken"): when present, every placed app's
#                    machine system needs an entry (DESIGN.md §4.2, §13.4)
#   apps/<name>.nix  third-party manifests (packages from inputs.nixpkgs)
#   secrets/*.age    secrets encrypted to the machines' host keys
#   jacquard.lock    assigned ports (written by `jacquard check --fix-lock`;
#                    only read here)
# and returns
#   errors     every problem found ([] = deployable); `jacquard check`
#   endpoints  { <machine> = [ "<key>.<proc>.<endpoint>" ]; } needing ports
#   apps.<key> { machine; package (the rendered store path); meta; units; unit; }
#   machines.<m>.units  plan units (`app:<key>`, drvPaths only)
{
  lib,
  manifest,
  renderers,
}:
{
  inputs,
  root,
  # Replaces the parsed files (tests): { placement?; machines?; lock?; }
  overrides ? { },
}:
let
  inherit (lib)
    attrNames
    concatLists
    concatMap
    concatStringsSep
    elem
    filter
    filterAttrs
    genAttrs
    hasSuffix
    head
    isAttrs
    isString
    mapAttrs
    mapAttrsToList
    optional
    optionals
    splitString
    subtractLists
    unique
    ;

  showList = concatStringsSep ", ";
  unknownKeys =
    path: allowed: v:
    map (k: "${path}.${k}: unknown field (expected ${showList allowed})") (
      subtractLists allowed (attrNames v)
    );

  readToml =
    f: if builtins.pathExists f then builtins.fromTOML (builtins.readFile f) else { };
  placement = overrides.placement or (readToml (root + "/placement.toml"));
  machinesToml = overrides.machines or (readToml (root + "/machines.toml"));
  lockFile = root + "/jacquard.lock";
  lock =
    overrides.lock or (
      if builtins.pathExists lockFile then builtins.fromJSON (builtins.readFile lockFile) else { }
    );
  lockPorts = lock.ports or { };

  tailnetDomain = (placement.tailnet or { }).domain or null;
  appsTable = placement.apps or { };
  keys = attrNames appsTable;

  nixpkgs = inputs.nixpkgs or (throw "jacquard: the deployments flake needs a `nixpkgs` input");
  facts = m: (machinesToml.machines or { }).${m} or { };
  systemOf = m: (facts m).system or "x86_64-linux";
  builders = machinesToml.builders or null;

  instance =
    key:
    let
      p = appsTable.${key};
      name = p.app or key;
      thirdParty = root + "/apps/${name}.nix";
      source = p.source or (if builtins.pathExists thirdParty then null else key);
      flake = if source == null then null else inputs.${source} or null;
      system = systemOf (p.machine or "");
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      inherit
        key
        p
        name
        source
        flake
        system
        pkgs
        ;
      machine = p.machine or null;
      os = if hasSuffix "-darwin" system then "darwin" else "linux";
      manifest =
        if source == null then
          import thirdParty
        else if flake == null then
          null
        else
          (flake.jacquardApps or { }).${name} or null;
      packages = if source == null then pkgs else (flake.packages or { }).${system} or { };
      routeCfg =
        r:
        {
          expose = "local";
          host = key;
          via = "service";
        }
        // ((p.routes or { }).${r} or { });
      needCfg = n: (p.needs or { }).${n} or { };
    };
  insts = genAttrs keys instance;

  # Wiring (DESIGN.md §7).
  port =
    key: pe:
    let
      m = insts.${key}.machine;
    in
    (lockPorts.${m} or { })."${key}.${pe}"
      or (throw "jacquard.lock has no port for `${key}.${pe}` on ${m}; run `jacquard check --fix-lock`");
  routeEndpoint = key: r: insts.${key}.manifest.routes.${r}.endpoint;
  routePort = key: r: port key (routeEndpoint key r);
  viaPath = c: c.expose != "local" && c.via == "path";
  routeUrl =
    key: r:
    let
      c = insts.${key}.routeCfg r;
    in
    if c.expose == "local" then
      "http://127.0.0.1:${toString (routePort key r)}"
    else if viaPath c then
      "https://${insts.${key}.machine}.${tailnetDomain}/${c.host}"
    else
      "https://${c.host}.${tailnetDomain}";
  routePrefix = key: r: if viaPath (insts.${key}.routeCfg r) then "/${(insts.${key}.routeCfg r).host}" else "";

  needsOf =
    type: key:
    attrNames (filterAttrs (_: n: n.type == type) (insts.${key}.manifest.needs or { }));
  needTarget =
    key: n:
    let
      need = insts.${key}.manifest.needs.${n};
    in
    {
      key = (insts.${key}.needCfg n).app or need.app;
      route = need.endpoint;
    };
  needUrl =
    key: n:
    let
      t = needTarget key n;
    in
    if insts.${t.key}.machine == insts.${key}.machine then
      "http://127.0.0.1:${toString (routePort t.key t.route)}"
    else
      routeUrl t.key t.route;
  secretName = key: n: (insts.${key}.needCfg n).secret or "${key}-${n}";

  # Errors (DESIGN.md §4.2, §6, §9).
  appErrors =
    key:
    let
      i = insts.${key};
      at = "placement apps.${key}";
    in
    if !(isAttrs i.p) then
      [ "${at}: expected a table" ]
    else
      unknownKeys at [
        "source"
        "app"
        "machine"
        "runtime"
        "policy"
        "routes"
        "needs"
      ] i.p
      ++ optional (
        !manifest.validName key || builtins.stringLength key > 22
      ) "${at}: invalid key (expected [a-z][a-z0-9-]*, at most 22 characters)"
      ++ optional (!isString i.machine) "${at}.machine: expected a machine name"
      ++ (
        if i.source != null && i.flake == null then
          [ "${at}.source: the deployments flake has no input `${i.source}`" ]
        else if i.manifest == null then
          [ "${at}: input `${i.source}` has no jacquardApps.${i.name}" ]
        else
          let
            errs = manifest.validate i.name i.manifest;
          in
          if errs != [ ] then
            map (e: "${at} (manifest ${i.name}): ${e}") errs
          else if !isString i.machine then
            [ ]
          else
            placedErrors key
      );

  placedErrors =
    key:
    let
      i = insts.${key};
      m = i.manifest;
      at = "placement apps.${key}";
      runtime = i.p.runtime or "native";
      processes = attrNames m.processes;
      cfgRoutes = i.p.routes or { };
      cfgNeeds = i.p.needs or { };
      routeErrors =
        r:
        let
          c = i.routeCfg r;
          rat = "${at}.routes.${r}";
        in
        unknownKeys rat [
          "expose"
          "host"
          "via"
        ] (cfgRoutes.${r} or { })
        ++ (
          if c.expose == "public" then
            [ "${rat}.expose: public routes (Funnel) arrive in M7" ]
          else if !(elem c.expose [ "local" "tailnet" ]) then
            [ "${rat}.expose: expected local, tailnet or public" ]
          else
            [ ]
        )
        ++ optionals (c.expose == "tailnet") (
          optional (tailnetDomain == null) "${rat}: tailnet routes need [tailnet] domain in placement.toml"
          ++ optional (!manifest.validName c.host) "${rat}.host: expected a DNS label"
          ++ optional (!(elem c.via [ "service" "path" ])) "${rat}.via: expected service or path"
          ++ optional (
            c.via == "path" && (m.routes.${r}.prefix or "supported") != "supported"
          ) "${rat}.via: the route is root-only, so it can't live under /${c.host}"
        );
      needErrors =
        n:
        let
          need = m.needs.${n};
          c = i.needCfg n;
          nat = "${at}.needs.${n}";
        in
        if need.type == "secret" then
          unknownKeys nat [ "secret" ] c
          ++ optional (
            !builtins.pathExists (root + "/secrets/${secretName key n}.age")
          ) "${nat}: secrets/${secretName key n}.age doesn't exist"
        else if need.type == "app" then
          let
            t = needTarget key n;
            ti = insts.${t.key} or null;
          in
          unknownKeys nat [ "app" ] c
          ++ (
            if ti == null then
              [ "${nat}: no placed app `${t.key}` (set needs.${n}.app to its placement key)" ]
            else if ti.name != need.app then
              [ "${nat}: `${t.key}` runs ${ti.name}, not ${need.app}" ]
            else if !((ti.manifest.routes or { }) ? ${t.route}) then
              [ "${nat}: ${t.key} has no route `${t.route}`" ]
            else if ti.machine != i.machine && (ti.routeCfg t.route).expose != "tailnet" then
              [ "${nat}: ${t.key}.${t.route} runs on ${ti.machine} and isn't exposed to the tailnet" ]
            else
              [ ]
          )
        else if need.type == "device" then
          unknownKeys nat [ ] c
          ++ optional (
            !(elem need.device ((facts i.machine).capabilities or [ ]))
          ) "${nat}: ${i.machine} doesn't report device `${need.device}` (machines.toml capabilities)"
        else
          [ ];
    in
    (
      if elem runtime [ "container" "image" "compose" ] then
        [ "${at}.runtime: the ${runtime} runtime arrives in M5" ]
      else if runtime != "native" then
        [ "${at}.runtime: expected native, container, image or compose" ]
      else
        [ ]
    )
    ++ optional (
      !(elem (i.p.policy or "auto") [ "auto" "approve" "manual" ])
    ) "${at}.policy: expected auto, approve or manual"
    ++ optional (!(elem i.os m.platforms)) "${at}: ${i.name} doesn't support ${i.os} (platforms: ${showList m.platforms})"
    ++ optional (
      builders != null && !(builders ? ${i.system})
    ) "${at}: ${i.machine} is ${i.system}, and machines.toml [builders] has no builder for it (builders: ${showList (attrNames builders)})"
    ++ concatMap (
      pn:
      let
        p = m.processes.${pn};
      in
      if p ? image then
        [ "${at}: process ${pn} is an image, which needs the container runtime (M5)" ]
      else
        optional (
          !(i.packages ? ${p.package})
        ) "${at}: process ${pn}: package `${p.package}` isn't in ${if i.source == null then "nixpkgs" else i.source}'s packages.${i.system}"
    ) processes
    ++ map (r: "${at}.routes.${r}: ${i.name} has no such route") (
      subtractLists (attrNames (m.routes or { })) (attrNames cfgRoutes)
    )
    ++ concatMap routeErrors (attrNames (m.routes or { }))
    ++ map (n: "${at}.needs.${n}: ${i.name} has no such need") (
      subtractLists (attrNames (m.needs or { })) (attrNames cfgNeeds)
    )
    ++ concatMap needErrors (attrNames (m.needs or { }))
    ++ map (
      pe: "jacquard.lock: no port for `${key}.${pe}` on ${i.machine}; run `jacquard check --fix-lock`"
    ) (filter (pe: !((lockPorts.${i.machine} or { }) ? "${key}.${pe}")) (manifest.endpoints m));

  lockErrors = concatLists (
    mapAttrsToList (
      mach: ports:
      let
        vals = attrNames ports;
        nums = map (k: ports.${k}) vals;
      in
      optional (unique nums != nums) "jacquard.lock: ${mach} has duplicate ports"
    ) lockPorts
  );

  errors =
    unknownKeys "placement" [ "tailnet" "apps" ] placement
    ++ concatMap appErrors keys
    ++ lockErrors;
  checked =
    x: if errors == [ ] then x else throw "jacquard: deployments:\n  ${concatStringsSep "\n  " errors}";

  byMachine = lib.groupBy (k: insts.${k}.machine) (filter (k: isString insts.${k}.machine) keys);

  # Ingress (DESIGN.md §7, §15): only non-local routes.
  exposed =
    key:
    filter (r: (insts.${key}.routeCfg r).expose != "local") (
      attrNames (insts.${key}.manifest.routes or { })
    );
  routeFacts =
    key: r:
    let
      c = insts.${key}.routeCfg r;
    in
    {
      inherit (c) expose;
      target = "127.0.0.1:${toString (routePort key r)}";
    }
    // (if viaPath c then { path = "/${c.host}"; } else { service = "svc:${c.host}"; });

  render =
    key:
    let
      i = insts.${key};
      m = i.manifest;
      deps = concatMap (
        n:
        let
          t = needTarget key n;
        in
        optional (insts.${t.key}.machine == i.machine) {
          app = t.key;
          proc = head (splitString "." (routeEndpoint t.key t.route));
        }
      ) (needsOf "app" key);
    in
    (if i.os == "darwin" then renderers.launchd else renderers.systemd).render {
      inherit (i) pkgs;
      inst = {
        app = key;
        inherit (i) machine packages;
        manifest = m;
        ctx = {
          app = key;
          inherit (i) machine;
          port = port key;
          needUrl = needUrl key;
          routeUrl = routeUrl key;
          routePrefix = routePrefix key;
        };
        secrets = map (n: {
          name = n;
          src = root + "/secrets/${secretName key n}.age";
        }) (needsOf "secret" key);
        after = genAttrs (attrNames m.processes) (_: deps);
        devices = map (n: m.needs.${n}.device) (needsOf "device" key);
        routes = map (routeFacts key) (exposed key);
        ingress = map (
          r:
          let
            f = routeFacts key r;
          in
          removeAttrs f [ "expose" ]
          // {
            route = r;
            target = "http://${f.target}";
          }
        ) (exposed key);
      };
    };

  apps = genAttrs keys (
    key:
    let
      r = render key;
    in
    {
      inherit (insts.${key}) machine;
      package = r.drv;
      inherit (r) meta units;
      unit = {
        id = "app:${key}";
        kind = "app";
        runtime = "native";
        attr = "jacquard.apps.${key}.package";
        drvPath = r.drv.drvPath;
        inherit (r.meta) health;
        routes = map (routeFacts key) (exposed key);
      };
    }
  );
in
{
  inherit placement errors;

  endpoints = mapAttrs (
    _: ks:
    concatMap (
      k:
      if isAttrs insts.${k}.manifest then
        map (pe: "${k}.${pe}") (manifest.endpoints insts.${k}.manifest)
      else
        [ ]
    ) ks
  ) byMachine;

  apps = mapAttrs (_: checked) apps;

  machines = checked (mapAttrs (_: ks: { units = map (k: apps.${k}.unit) ks; }) byMachine);
}
