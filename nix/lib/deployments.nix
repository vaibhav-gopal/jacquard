# mkDeployments (DESIGN.md §6, §7, §9): the deployments repo → per-machine
# app units.
#
#   jacquard.lib.mkDeployments { inherit inputs; root = ./.; }
#
# reads from `root`:
#   placement.toml   [tailnet] domain; [containers] engine (podman | docker);
#                    [backup] repository, password (secret stem);
#                    [apps.<key>] source, app, machine, runtime, policy,
#                    routes.<r> = { expose, host, via },
#                    needs.<n> = { secret } | { app }
#   machines.toml    optional: [machines.<m>] system, hostKey (and, until
#                    gpu needs move too, capabilities for gpu needs only:
#                    a machine's capabilities are the machine source's);
#                    [builders] "<system>" = "<builder>" (e.g. "local",
#                    "ssh-ng://vgkraken"): when present, every placed app's
#                    machine system needs an entry (DESIGN.md §4.2, §13.4)
#   apps/<name>.nix  third-party manifests (packages from inputs.nixpkgs)
#   secrets/*.age    secrets encrypted to the machines' host keys
#   jacquard.lock    assigned ports (written by `jacquard check --fix-lock`;
#                    only read here)
# and returns
#   errors     every problem found from the deployments repo alone; `jacquard
#              check`. [] is deployable only once the machine-source checks
#              below also pass: a device need's failures (a kvm need on a
#              machine that doesn't state kvm) are in capabilityErrors only
#   machineErrors names, capabilityErrors caps
#              the checks that need the machine source (its machine names,
#              its estate.<host>.capabilities), run by whoever evaluates
#              placement with it at hand (`jacquard check --machines`, the
#              controller's release evaluation); nobody else runs them
#   endpoints  { <machine> = [ "<key>.<proc>.<endpoint>" ]; } needing ports
#   generate   [ { file; recipients; } ] Postgres passwords to generate
#              (`jacquard check --fix-lock`)
#   apps.<key> { machine; package (the rendered store path); meta; units; unit; }
#   postgres.<machine>  the same, for the machine's built-in Postgres
#   machines.<m>.units  plan units (`app:<key>`, drvPaths only)
#
# tend: Jacquard / Nix library / Deployments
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
    any
    attrNames
    attrValues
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
    length
    mapAttrs
    mapAttrsToList
    optional
    optionals
    replaceStrings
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

  # The container engine (DESIGN.md §8, open question 3): one option.
  containersCfg = placement.containers or { };
  engine = containersCfg.engine or "podman";
  # Backups (DESIGN.md §9): restic, one repository for the fleet.
  backupCfg = placement.backup or null;
  backupSecret = if isAttrs backupCfg then backupCfg.password or "backup-password" else null;

  nixpkgs = inputs.nixpkgs or (throw "jacquard: the deployments flake needs a `nixpkgs` input");
  facts = m: (machinesToml.machines or { }).${m} or { };
  systemOf = m: (facts m).system or "x86_64-linux";
  builders = machinesToml.builders or null;

  pkgsOf = m: nixpkgs.legacyPackages.${systemOf m};

  # Needs of one type (tolerates invalid manifests).
  needsIn =
    type: m:
    attrNames (
      filterAttrs (_: n: isAttrs n && (n.type or null) == type) (
        if isAttrs m && isAttrs (m.needs or { }) then m.needs or { } else { }
      )
    );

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
      m =
        if source == null then
          import thirdParty
        else if flake == null then
          null
        else
          (flake.jacquardApps or { }).${name} or null;
      valid = isAttrs m && manifest.validate name m == [ ];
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
        valid
        ;
      manifest = m;
      machine = p.machine or null;
      os = if hasSuffix "-darwin" system then "darwin" else "linux";
      packages = if source == null then pkgs else (flake.packages or { }).${system} or { };
      # Where a compose file is resolved from.
      src = if source == null then root + "/apps" else flake.outPath or flake;
      # The effective runtime (DESIGN.md §6: image/compose apps are always
      # containers).
      runtime =
        if !valid then
          p.runtime or "native"
        else if m ? compose then
          "compose"
        else if any (q: q ? image) (attrValues m.processes) then
          "image"
        else
          p.runtime or "native";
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

  needsOf = type: key: needsIn type insts.${key}.manifest;
  needTarget =
    key: n:
    let
      need = insts.${key}.manifest.needs.${n};
    in
    {
      key = (insts.${key}.needCfg n).app or need.app;
      route = need.endpoint;
    };
  sameMachine = key: n: (insts.${(needTarget key n).key} or { }).machine or null == insts.${key}.machine;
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
  secretFile = key: n: root + "/secrets/${secretName key n}.age";
  # Whether the app reaches something on the host's loopback (Postgres, an
  # app on the same machine): a container then shares the host network.
  hostLoopback =
    key: needsOf "postgres" key != [ ] || any (sameMachine key) (needsOf "app" key);

  # The built-in Postgres (DESIGN.md §9): one per machine that has a
  # postgres need, itself an app unit, with one role and database per app.
  pgKey = "jacquard-postgres";
  pgEndpoint = "server.pg";
  pgName = key: replaceStrings [ "-" ] [ "_" ] key;
  pgUsers = filter (
    k: insts.${k}.valid && isString insts.${k}.machine && needsOf "postgres" k != [ ]
  ) keys;
  pgMachines = unique (map (k: insts.${k}.machine) pgUsers);
  pgPort =
    m:
    (lockPorts.${m} or { })."${pgKey}.${pgEndpoint}"
      or (throw "jacquard.lock has no port for `${pgKey}.${pgEndpoint}` on ${m}; run `jacquard check --fix-lock`");
  pgCtx = key: _: {
    host = "127.0.0.1";
    port = pgPort insts.${key}.machine;
    database = pgName key;
    user = pgName key;
  };

  # Placement's values for the manifest's declared params (strings only;
  # a name the manifest doesn't declare is an error, not ignored).
  paramsOf = key: if isAttrs (insts.${key}.p.params or null) then insts.${key}.p.params else { };
  paramErrors =
    key:
    let
      i = insts.${key};
      at = "placement apps.${key}.params";
      declared = if isAttrs i.manifest then i.manifest.params or { } else { };
      given = i.p.params or { };
    in
    if !(isAttrs given) then
      [ "${at}: expected a table" ]
    else
      concatLists (
        mapAttrsToList (
          n: v:
          optional (
            !(declared ? ${n})
          ) "${at}.${n}: the manifest declares no param `${n}` (declared: ${concatStringsSep ", " (attrNames declared)})"
          ++ optional (!isString v) "${at}.${n}: expected a string"
        ) given
      );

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
        "params"
      ] i.p
      ++ paramErrors key
      ++ optional (
        !manifest.validName key || builtins.stringLength key > 22
      ) "${at}: invalid key (expected [a-z][a-z0-9-]*, at most 22 characters)"
      ++ optional (key == pgKey) "${at}: `${pgKey}` is reserved for the built-in Postgres"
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

  runtimeErrors =
    key:
    let
      i = insts.${key};
      m = i.manifest;
      at = "placement apps.${key}.runtime";
      allowed =
        if m ? compose then
          [ "compose" ]
        else if i.runtime == "image" then
          [
            "image"
            "container"
          ]
        else
          [
            "native"
            "container"
          ];
      envPlaceholders = p: concatMap manifest.placeholdersIn (attrValues (p.env or { }));
      # {needs.<n>.value} of a secret, {needs.<n>.url} of a Postgres need.
      secretPlaceholder =
        ph:
        let
          parts = splitString "." ph;
          type = (m.needs.${lib.elemAt parts 1} or { }).type or null;
        in
        length parts == 3
        && head parts == "needs"
        && (
          (type == "secret" && lib.elemAt parts 2 == "value")
          || (type == "postgres" && lib.elemAt parts 2 == "url")
        );
    in
    if !(elem (i.p.runtime or i.runtime) [ "native" "container" "image" "compose" ]) then
      [ "${at}: expected native, container, image or compose" ]
    else if i.p ? runtime && !(elem i.p.runtime allowed) then
      [ "${at}: ${i.name} can only run as ${showList allowed}" ]
    else if i.runtime != "native" && i.os == "darwin" then
      [ "${at}: the ${i.runtime} runtime needs Linux (a container engine); ${i.machine} is darwin" ]
    else
      optional (
        i.runtime == "compose" && hostLoopback key
      ) "${at}: a compose app can't reach Postgres or same-machine apps on the host's loopback (Jacquard doesn't touch compose networks)"
      ++ optional (
        i.runtime == "image" && any secretPlaceholder (concatMap envPlaceholders (attrValues m.processes))
      ) "${at}: an image can't take secret values in env (no wrapper in a foreign image); use {needs.<n>.path} / .passwordFile";

  placedErrors =
    key:
    let
      i = insts.${key};
      m = i.manifest;
      at = "placement apps.${key}";
      processes = attrNames (m.processes or { });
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
            !builtins.pathExists (secretFile key n)
          ) "${nat}: secrets/${secretName key n}.age doesn't exist"
        else if need.type == "postgres" then
          unknownKeys nat [ "secret" ] c
          ++ optional (i.os == "darwin") "${nat}: the built-in Postgres runs on Linux only (for now)"
          ++ optional (
            !builtins.pathExists (secretFile key n)
          ) "${nat}: secrets/${secretName key n}.age (its generated password) doesn't exist; run `jacquard check --fix-lock`"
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
          # kvm is checked against the machine source's capabilities
          # (capabilityErrors); gpu against machines.toml until the Devices
          # fork on what a gpu need asks is decided.
          unknownKeys nat [ ] c
          ++ optional (
            need.device == "gpu" && !(elem need.device ((facts i.machine).capabilities or [ ]))
          ) "${nat}: ${i.machine} doesn't report device `${need.device}` (machines.toml capabilities)"
        else
          [ ];
    in
    runtimeErrors key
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
        optional (
          (p.image.hash or "") == ""
        ) "${at}: process ${pn}: image.hash is needed to fetch the image through Nix (nix-prefetch-docker prints it)"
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
    ++ optional (length (needsOf "postgres" key) > 1) "${at}: one postgres need per app (each app gets one role and database)"
    ++ optionals ((m.state or { }).backup or false) (
      if backupCfg == null then
        [ "${at}: state.backup needs [backup] repository in placement.toml" ]
      else
        optional (i.os == "darwin") "${at}: backups run on Linux only (for now)"
    )
    ++ map (
      pe: "jacquard.lock: no port for `${key}.${pe}` on ${i.machine}; run `jacquard check --fix-lock`"
    ) (filter (pe: !((lockPorts.${i.machine} or { }) ? "${key}.${pe}")) (manifest.endpoints m));

  globalErrors =
    unknownKeys "placement" [ "tailnet" "containers" "backup" "apps" ] placement
    ++ unknownKeys "placement.containers" [ "engine" ] containersCfg
    ++ optional (!(elem engine [ "podman" "docker" ])) "placement.containers.engine: expected podman or docker"
    ++ optionals (backupCfg != null) (
      if !(isAttrs backupCfg) then
        [ "placement.backup: expected a table" ]
      else
        unknownKeys "placement.backup" [ "repository" "password" ] backupCfg
        ++ optional (!isString (backupCfg.repository or null)) "placement.backup.repository: expected a restic repository"
        ++ optional (
          !builtins.pathExists (root + "/secrets/${backupSecret}.age")
        ) "placement.backup.password: secrets/${backupSecret}.age doesn't exist"
    )
    ++ map (
      m: "jacquard.lock: no port for `${pgKey}.${pgEndpoint}` on ${m}; run `jacquard check --fix-lock`"
    ) (filter (m: !((lockPorts.${m} or { }) ? "${pgKey}.${pgEndpoint}")) pgMachines);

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

  errors = globalErrors ++ concatMap appErrors keys ++ lockErrors;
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

  procPorts =
    key: proc:
    map (e: port key "${proc}.${e}") (
      attrNames ((manifest.procsOf insts.${key}.manifest).${proc}.listen or { })
    );

  render =
    key:
    let
      i = insts.${key};
      m = i.manifest;
      appDeps = concatMap (
        n:
        let
          t = needTarget key n;
          proc = head (splitString "." (routeEndpoint t.key t.route));
        in
        optional (insts.${t.key}.machine == i.machine) {
          app = t.key;
          inherit proc;
          ports = procPorts t.key proc;
        }
      ) (needsOf "app" key);
      deps =
        appDeps
        ++ optional (needsOf "postgres" key != [ ]) {
          app = pgKey;
          proc = "server";
          ports = [ (pgPort i.machine) ];
        };
    in
    (if i.os == "darwin" then renderers.launchd else renderers.systemd).render {
      inherit (i) pkgs;
      inst = {
        app = key;
        inherit (i)
          machine
          packages
          runtime
          src
          ;
        inherit engine;
        network = if hostLoopback key then "host" else "bridge";
        manifest = m;
        ctx = {
          app = key;
          inherit (i) machine;
          port = port key;
          needUrl = needUrl key;
          postgres = pgCtx key;
          routeUrl = routeUrl key;
          routePrefix = routePrefix key;
          params = paramsOf key;
        };
        secrets = map (n: {
          name = n;
          src = secretFile key n;
        }) (needsOf "secret" key ++ needsOf "postgres" key);
        after = genAttrs (attrNames (manifest.procsOf m)) (_: deps);
        devices = map (n: m.needs.${n}.device) (needsOf "device" key);
        backup =
          if (m.state or { }).backup or false then
            {
              inherit (backupCfg) repository;
              secret = {
                # Not a valid need name, so it can't collide with one.
                name = "_backup";
                src = root + "/secrets/${backupSecret}.age";
              };
            }
          else
            null;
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

  # The built-in Postgres of machine `mach`, rendered like any native app
  # from a manifest Jacquard owns. initdb runs before the first start;
  # after every start, each app's role (with its generated password, read
  # from the app's encrypted secret) and database are created or updated.
  renderPostgres =
    mach:
    let
      pkgs = pkgsOf mach;
      pg = pkgs.postgresql_17;
      pgPortN = pgPort mach;
      users = filter (k: insts.${k}.machine == mach) pgUsers;
      socketDir = "/run/${pgKey}";
      dataDir = "/var/lib/jacquard/${pgKey}/data";
      secretOf = k: "${k}-${head (needsOf "postgres" k)}";
      initdb = pkgs.writeShellScript "${pgKey}-init" ''
        set -euo pipefail
        if [ ! -e ${dataDir}/PG_VERSION ]; then
          ${pg}/bin/initdb -D ${dataDir} -U postgres --auth-local=trust \
            --auth-host=scram-sha-256 --encoding=UTF8 --no-instructions
        fi
      '';
      setup = pkgs.writeShellScript "${pgKey}-setup" ''
        set -euo pipefail
        psql=(${pg}/bin/psql -h ${socketDir} -p ${toString pgPortN} -U postgres -d postgres -v ON_ERROR_STOP=1 -q)
        ${concatMapStrings' (
          k:
          let
            n = pgName k;
          in
          ''
            "''${psql[@]}" <<'SQL'
            SELECT 'CREATE ROLE "${n}" LOGIN' WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '${n}')\gexec
            \set pw `tr -d '\n' < "$CREDENTIALS_DIRECTORY/${secretOf k}"`
            ALTER ROLE "${n}" PASSWORD :'pw';
            SELECT 'CREATE DATABASE "${n}" OWNER "${n}"' WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = '${n}')\gexec
            SQL
          ''
        ) users}
      '';
    in
    renderers.systemd.render {
      inherit pkgs;
      inst = {
        app = pgKey;
        machine = mach;
        runtime = "native";
        packages.postgresql = pg;
        manifest = {
          schema = 1;
          processes.server = {
            package = "postgresql";
            command = [
              "postgres"
              "-D"
              "{state}/data"
              "-c"
              "listen_addresses={listen.pg.host}"
              "-c"
              "port={listen.pg.port}"
              "-c"
              "unix_socket_directories=${socketDir}"
            ];
            listen.pg.protocol = "tcp";
            health.tcp = "pg";
          };
          state = { };
          platforms = [ "linux" ];
        };
        ctx = {
          app = pgKey;
          machine = mach;
          port = pe: if pe == pgEndpoint then pgPortN else throw pe;
          needUrl = throw "postgres has no needs";
          postgres = throw "postgres has no needs";
          routeUrl = throw "postgres has no routes";
          routePrefix = throw "postgres has no routes";
        };
        secrets = map (k: {
          name = secretOf k;
          src = secretFile k (head (needsOf "postgres" k));
        }) users;
        after = { };
        extra.server = {
          type = "notify";
          pre = [ initdb ];
          post = [ setup ];
          lines = [
            "RuntimeDirectory=${pgKey}"
            "RuntimeDirectoryMode=0700"
          ];
        };
        routes = [ ];
        ingress = [ ];
      };
    };
  concatMapStrings' = f: l: lib.concatStrings (map f l);

  unitOf =
    {
      key,
      r,
      runtime,
      attr,
      routes,
    }:
    {
      id = "app:${key}";
      kind = "app";
      inherit runtime attr routes;
      drvPath = r.drv.drvPath;
      inherit (r.meta) health;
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
      unit = unitOf {
        inherit key r;
        inherit (insts.${key}) runtime;
        attr = "jacquard.apps.${key}.package";
        routes = map (routeFacts key) (exposed key);
      };
    }
  );

  postgres = genAttrs pgMachines (
    mach:
    let
      r = renderPostgres mach;
    in
    {
      machine = mach;
      package = r.drv;
      inherit (r) meta units;
      unit = unitOf {
        key = pgKey;
        inherit r;
        runtime = "native";
        attr = "jacquard.postgres.${mach}.package";
        routes = [ ];
      };
    }
  );
in
{
  inherit placement errors;

  endpoints = mapAttrs (
    mach: ks:
    optional (elem mach pgMachines) "${pgKey}.${pgEndpoint}"
    ++ concatMap (
      k: if insts.${k}.valid then map (pe: "${k}.${pe}") (manifest.endpoints insts.${k}.manifest) else [ ]
    ) ks
  ) byMachine;

  # Errors for machine names the machine source doesn't define (`names`,
  # from jacquard.lib.machineNames): machine names are the machine source's
  # (vg-paradigms' graft 01a16a18-44a6), placement only refers to them.
  # Checked: placement's apps.<key>.machine and jacquard.toml's overrides.
  machineErrors =
    names:
    let
      toml = readToml (root + "/jacquard.toml");
      named = unique (
        map (k: {
          name = insts.${k}.machine;
          at = "placement apps.${k}.machine";
        }) (filter (k: isString insts.${k}.machine) keys)
        ++ map (m: {
          name = m;
          at = "jacquard.toml machines.${m}";
        }) (attrNames (toml.machines or { }))
      );
    in
    map (x: "${x.at}: the machine source defines no machine `${x.name}` (it has ${showList names})") (
      filter (x: !(elem x.name names)) named
    );

  # Errors for device needs the machine doesn't state as a capability
  # (`caps`, { <machine> = [ ids ]; } from jacquard.lib.machineCapabilities
  # applied to the machine source: its estate.<host>.capabilities). Only
  # whoever evaluates placement with the machine source at hand can check
  # these: `jacquard check --machines` and the controller's release
  # evaluation. A `kvm` need needs the capability `kvm`; a missing id fails
  # whether the vocabulary lacks it or only the machine does (the vocabulary
  # is checked where it lives, by thalam). gpu needs are still checked
  # against machines.toml in `errors`.
  capabilityErrors =
    caps:
    concatMap (
      k:
      let
        i = insts.${k};
        stated = caps.${i.machine} or [ ];
        shown = if stated == [ ] then "none" else showList stated;
        unmet = n: i.manifest.needs.${n}.device == "kvm" && !(elem "kvm" stated);
      in
      map (
        n:
        "placement apps.${k}.needs.${n}: ${i.machine} doesn't state the capability `kvm` in the machine source (estate.${i.machine}.capabilities: ${shown})"
      ) (filter unmet (needsOf "device" k))
    ) (filter (k: insts.${k}.valid && isString insts.${k}.machine) keys);

  # Postgres passwords `jacquard check --fix-lock` generates: encrypted to
  # the machine's host key, committed like any secret.
  generate = map (
    k:
    let
      n = head (needsOf "postgres" k);
    in
    {
      file = "secrets/${secretName k n}.age";
      recipients = optional ((facts insts.${k}.machine) ? hostKey) (facts insts.${k}.machine).hostKey;
    }
  ) (filter (k: !builtins.pathExists (secretFile k (head (needsOf "postgres" k)))) pgUsers);

  apps = mapAttrs (_: checked) apps;
  postgres = mapAttrs (_: checked) postgres;

  machines = checked (
    mapAttrs (mach: ks: {
      units = optional (elem mach pgMachines) postgres.${mach}.unit ++ map (k: apps.${k}.unit) ks;
    }) byMachine
  );
}
