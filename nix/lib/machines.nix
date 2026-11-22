# Machine-source default derivation (DESIGN.md §11.1).
#
# Maps a machine source flake (e.g. the dotfiles repo) to plan machines:
#
#   nixosConfigurations.<m>   → platform "nixos", or "nixos-wsl" when
#                               config.wsl.enable is true; a `system` unit
#   darwinConfigurations.<m>  → platform "darwin"; a `system` unit
#   homeConfigurations.<n>    → <n> is "<m>" or "<user>@<m>". For a machine
#                               that also has a system config the entry is
#                               *embedded* (listed, never activated, never
#                               evaluated); otherwise the machine is
#                               "standalone" with an activatable home unit.
#
# Everything is lazy: listing the machines (builtins.attrNames) touches no
# configuration, and a machine's fields only evaluate its configuration
# when forced. drvPaths are instantiated, never built.
#
# tend: Jacquard / Nix library / Machine source
{ lib }:
let
  inherit (lib)
    attrNames
    concatStringsSep
    filter
    filterAttrs
    head
    length
    optional
    listToAttrs
    mapAttrsToList
    nameValuePair
    optionalAttrs
    showAttrPath
    splitString
    subtractLists
    unique
    ;

  hostSystem = cfg: cfg.pkgs.stdenv.hostPlatform.system;

  # "user@host" → { user; host; }, "host" → { user = null; host; }
  parseHomeName =
    name:
    let
      parts = splitString "@" name;
    in
    if length parts == 2 then
      {
        user = builtins.elemAt parts 0;
        host = builtins.elemAt parts 1;
      }
    else
      {
        user = null;
        host = name;
      };

  homeUnitId = h: if h.user == null then "home" else "home:${h.user}";

  # The machine names a machine source defines, without evaluating any
  # configuration: its system configurations and the hosts of its home
  # configurations (`jacquard check --machines`).
  machineNames =
    flake:
    unique (
      attrNames (flake.nixosConfigurations or { })
      ++ attrNames (flake.darwinConfigurations or { })
      ++ map (n: (parseHomeName n).host) (attrNames (flake.homeConfigurations or { }))
    );

  # The capabilities a machine source states for its machines, where thalam
  # reads them: its `estate.<host>.capabilities` export, ids in the estate's
  # capability vocabulary. { <host> = [ ids ]; }; no `estate` output, or no
  # entry for a host, states none. Placement's device needs are checked
  # against it (mkDeployments' capabilityErrors).
  #
  # Jacquard itself evaluates no configuration here, but the source's export
  # may: vg-dotfiles' `estate.<host>` is that host's `config.estate.export`,
  # so reading a host's capabilities evaluates its module config, and a host
  # whose config fails to evaluate fails the check. Only NixOS and nix-darwin
  # hosts have `estate` entries there, so a home-manager-only (standalone)
  # machine states no capabilities, and a device need placed on one can't
  # pass.
  machineCapabilities =
    flake: builtins.mapAttrs (_: e: e.capabilities or [ ]) (flake.estate or { });

  overrideKeys = [
    "address"
    "exclude"
    "policy"
  ];

  machinesFromFlake =
    {
      # The machine source's outputs (e.g. `builtins.getFlake "…"`).
      flake,
      # { machines.<m> = { address?; exclude? = bool; policy? = { … }; }; }
      # The deployments repo's jacquard.toml feeds this (DESIGN.md §6).
      overrides ? { },
      # A NixOS module (normally jacquard.nixosModules.layer) composed onto
      # every nixos system unit with extendModules (DESIGN.md §10.2); the
      # unit is then `layered = true`. null leaves configurations as they are.
      layer ? null,
      # Jacquard's packages by system ({ <system>.default = drv; }). Given,
      # darwin and standalone machines get an `agent` unit (the agent as its
      # own profile, DESIGN.md §11.2); NixOS carries it in the layer.
      agentPackages ? null,
    }:
    let
      nixos = flake.nixosConfigurations or { };
      darwin = flake.darwinConfigurations or { };
      homes = flake.homeConfigurations or { };
      machineOverrides = overrides.machines or { };

      homeEntries = mapAttrsToList (name: hc: parseHomeName name // { inherit name hc; }) homes;
      homesFor = host: filter (h: h.host == host) homeEntries;

      systemNames = attrNames nixos ++ attrNames darwin;
      standaloneNames = subtractLists systemNames (unique (map (h: h.host) homeEntries));
      allNames = systemNames ++ standaloneNames;

      clashes = attrNames (builtins.intersectAttrs nixos darwin);
      unknownOverrides = subtractLists allNames (attrNames machineOverrides);
      badOverrideKeys = lib.concatLists (
        mapAttrsToList (
          m: o: map (k: "${m}.${k}") (subtractLists overrideKeys (attrNames o))
        ) machineOverrides
      );

      mkMachine =
        name: platform: system: units:
        let
          o = machineOverrides.${name} or { };
        in
        {
          inherit platform system units;
          address = o.address or name;
          policy = o.policy or { };
        };

      layered = kind: layer != null && kind == "nixos";

      agentUnit =
        system:
        optional (agentPackages != null && (agentPackages.${system} or { }) ? default) {
          id = "agent";
          kind = "agent";
          attr = showAttrPath [
            "packages"
            system
            "default"
          ];
          drvPath = agentPackages.${system}.default.drvPath;
        };

      systemUnit =
        output: kind: name: cfg0:
        let
          cfg = if layered kind then cfg0.extendModules { modules = [ layer ]; } else cfg0;
        in
        {
          id = "system";
          inherit kind;
          attr = showAttrPath [
            output
            name
            "config"
            "system"
            "build"
            "toplevel"
          ];
          drvPath = cfg.config.system.build.toplevel.drvPath;
        }
        // optionalAttrs (kind == "nixos") { layered = layered kind; };

      homeAttr =
        h:
        showAttrPath [
          "homeConfigurations"
          h.name
          "activationPackage"
        ];

      # Never touches h.hc: an embedded home costs nothing to list.
      embeddedHome =
        h:
        {
          id = homeUnitId h;
          kind = "home-manager";
          attr = homeAttr h;
          embedded = true;
        }
        // optionalAttrs (h.user != null) { inherit (h) user; };

      standaloneHome = h: {
        id = homeUnitId h;
        kind = "home-manager";
        attr = homeAttr h;
        user = h.hc.config.home.username;
        drvPath = h.hc.activationPackage.drvPath;
      };

      nixosMachine =
        name: cfg:
        mkMachine name (if cfg.config.wsl.enable or false then "nixos-wsl" else "nixos") (hostSystem cfg) (
          [ (systemUnit "nixosConfigurations" "nixos" name cfg) ] ++ map embeddedHome (homesFor name)
        );

      darwinMachine =
        name: cfg:
        mkMachine name "darwin" (hostSystem cfg) (
          [ (systemUnit "darwinConfigurations" "darwin" name cfg) ]
          ++ map embeddedHome (homesFor name)
          ++ agentUnit (hostSystem cfg)
        );

      standaloneMachine =
        name:
        let
          hs = homesFor name;
        in
        mkMachine name "standalone" (hostSystem (head hs).hc) (
          map standaloneHome hs ++ agentUnit (hostSystem (head hs).hc)
        );

      all =
        builtins.mapAttrs nixosMachine nixos
        // builtins.mapAttrs darwinMachine darwin
        // listToAttrs (map (n: nameValuePair n (standaloneMachine n)) standaloneNames);

      excluded = n: machineOverrides.${n}.exclude or false;
    in
    if clashes != [ ] then
      throw "jacquard: machines defined in both nixosConfigurations and darwinConfigurations: ${concatStringsSep ", " clashes}"
    else if unknownOverrides != [ ] then
      throw "jacquard: overrides for unknown machines: ${concatStringsSep ", " unknownOverrides}"
    else if badOverrideKeys != [ ] then
      throw "jacquard: unknown override keys (expected ${concatStringsSep ", " overrideKeys}): ${concatStringsSep ", " badOverrideKeys}"
    else
      filterAttrs (n: _: !(excluded n)) all;
in
{
  inherit
    machinesFromFlake
    machineNames
    machineCapabilities
    parseHomeName
    ;
}
