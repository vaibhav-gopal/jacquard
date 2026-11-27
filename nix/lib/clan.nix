# The Clan service (DESIGN.md §6): an app's manifest → a `clan.service`
# module, so the app's own flake exports
#
#   clan.modules.<app> = jacquard.lib.mkClanService { flake = self; app = "<app>"; };
#
# and an operator places it with Clan's inventory (`module.input`), writing
# no module code. One role, `default`; per machine it renders the app's
# systemd units with the systemd renderer and wires in what Clan owns:
#
#   needs.<n>.type = "secret"   a vars generator `jacquard-<app>_<n>`, one
#                               prompt; the unit loads its file through
#                               LoadCredential (an optional one only while
#                               its setting needs.<n>.enable is on)
#   state.backup = true         clan.core.state.jacquard-<app>
#   {cache}                     the units' CacheDirectory, never in
#                               clan.core.state (backups skip it)
#   routes                      the `endpoints.hosts` export (Clan's
#                               certificates and DNS), from the hostnames
#                               the operator sets per placement
#   ports                       allocatePorts over every Jacquard app on the
#                               machine, through the shared NixOS options
#                               below (`jacquard.*`)
#
# Ports: an instance only sees its own service's instances (Clan's `roles`),
# never other apps', so allocation can't happen in perInstance. Instead each
# app's NixOS module adds its endpoints to `jacquard.endpoints`, and one
# module shared by all of them (deduplicated by its `key`) allocates
# `jacquard.ports` over the machine's whole list. Unpinned ports depend on
# the sorted list, so placing a new app may renumber others (all of them
# loopback, all redeployed together); `settings.ports` pins one. Anything
# that reaches a port must therefore read it from the configuration, never
# from a number typed elsewhere: an app need left unset resolves to the
# target's route on this machine (`jacquard.apps.<app>.routes`), and a
# hand-typed loopback URL needs a pin on its target.
#
# One instance of an app per machine: units, state and secrets are named
# after the app, not the instance.
#
# tend: Jacquard / Nix library / Clan service
{
  lib,
  manifest,
  ports,
  systemd,
}:
let
  inherit (lib)
    attrNames
    elem
    filter
    filterAttrs
    genAttrs
    hasSuffix
    listToAttrs
    mapAttrs
    mapAttrs'
    mapAttrsToList
    mkOption
    nameValuePair
    optionalAttrs
    types
    ;

  # A port an app's dynamic user can bind: its CapabilityBoundingSet is
  # empty, so a pin below 1024 would evaluate and then fail at start. Still
  # a port underneath (for Clan's settings schema), with its own message.
  unprivilegedPort = types.addCheck types.port (p: p >= 1024) // {
    description = "port from 1024 to 65535 (an app's dynamic user can't bind below 1024)";
  };

  # The options every Jacquard app on a machine shares. Imported by each
  # app's NixOS module; the module system imports a `key` once, so apps from
  # flakes pinning different Jacquard revisions still share one allocation
  # (the first one imported defines it: keep this interface stable, and bump
  # the key's version if it ever has to change).
  machineModule = {
    key = "jacquard/clan-machine/v1";
    _file = ./clan.nix;
    imports = [
      (
        { config, ... }:
        {
          options.jacquard = {
            endpoints = mkOption {
              type = types.listOf types.str;
              default = [ ];
              internal = true;
              description = "Every endpoint of the Jacquard apps on this machine, as `<app>.<process>.<endpoint>`.";
            };
            portPins = mkOption {
              type = types.attrsOf unprivilegedPort;
              default = { };
              description = "Endpoints (`<app>.<process>.<endpoint>`) pinned to a port; set per placement through the instance's `ports`.";
            };
            portRange = mkOption {
              type = types.submodule {
                options.start = mkOption { type = unprivilegedPort; };
                options.end = mkOption { type = unprivilegedPort; };
              };
              default = ports.defaultRange;
              description = "The loopback ports Jacquard allocates from on this machine.";
            };
            ports = mkOption {
              type = types.attrsOf types.port;
              readOnly = true;
              description = "The port each endpoint got: `<app>.<process>.<endpoint>` → port.";
            };
            apps = mkOption {
              description = "Each Jacquard app on this machine: the instance that placed it, its routes (for a proxy to serve) and the renderer's meta.";
              default = { };
              type = types.attrsOf (
                types.submodule {
                  options = {
                    instance = mkOption {
                      type = types.str;
                      description = "The Clan instance that placed it. An app is placed at most once per machine: two instances conflict here.";
                    };
                    routes = mkOption {
                      default = { };
                      type = types.attrsOf (
                        types.submodule {
                          options = {
                            host = mkOption { type = types.nullOr types.str; };
                            address = mkOption {
                              type = types.str;
                              description = "Where the route's endpoint listens: `127.0.0.1:<port>`.";
                            };
                            url = mkOption { type = types.str; };
                            prefix = mkOption { type = types.enum [ "supported" "root-only" ]; };
                            websockets = mkOption { type = types.bool; };
                          };
                        }
                      );
                    };
                    meta = mkOption {
                      type = types.attrs;
                      description = "The systemd renderer's meta: units, units to start, health checks and probes, graces.";
                    };
                  };
                }
              );
            };
          };
          config.jacquard.ports = ports.allocate {
            inherit (config.jacquard) endpoints;
            lock = config.jacquard.portPins;
            range = { inherit (config.jacquard.portRange) start end; };
          };
        }
      )
    ];
  };

  mkClanService =
    { flake, app }:
    let
      m = manifest.assertValid app (
        flake.jacquardApps.${app} or (throw "jacquard: the flake has no jacquardApps.${app}")
      );
      needsOf = type: attrNames (filterAttrs (_: n: n.type == type) (m.needs or { }));
      secretNeeds = needsOf "secret";
      appNeeds = needsOf "app";
      isOptional = n: m.needs.${n}.optional or false;
      routes = m.routes or { };
      endpoints = manifest.endpoints m;
      backup = (m.state or null) != null && (m.state.backup or false);
      # `_` is in no app or need name, so two apps' generators never meet
      # (with `-`, app a-b's need c and app a's need b-c would).
      generator = n: "jacquard-${app}_${n}";
      key = pe: "${app}.${pe}";
    in
    if !(elem "linux" m.platforms) then
      throw "jacquard: app `${app}` isn't built for linux (platforms), and its Clan service renders systemd units"
    else
      {
        _class = "clan.service";
        manifest = {
          name = app;
          description = m.description or "Jacquard app ${app}";
          categories = [ "Utility" ];
          readme = ''
            ${m.description or "Jacquard app `${app}`"}.

            Rendered by Jacquard from the app's manifest (`jacquardApps.${app}`):
            one hardened systemd service per process, secrets from Clan vars,
            state backed up through `clan.core.state` where the manifest asks,
            and routes exported as `endpoints.hosts`. Place it with the
            `default` role; its settings are the route hostnames, port pins,
            other apps' URLs and the manifest's parameters.
          '';
          exports.out = [ "endpoints" ];
        };

        roles.default = {
          description = "A machine that runs ${app}.";

          # What the operator sets per placement. Generated from the
          # manifest, so a name it doesn't declare is an error.
          interface =
            { ... }:
            {
              options = {
                routes = mapAttrs (r: _: {
                  host = mkOption {
                    type = types.nullOr types.str;
                    default = null;
                    example = "${app}.example.org";
                    description = "The hostname route `${r}` is served at, exported as an endpoint (Clan's certificates and DNS). Unset: the route stays on loopback.";
                  };
                }) routes;
                ports = genAttrs endpoints (
                  pe:
                  mkOption {
                    type = types.nullOr unprivilegedPort;
                    default = null;
                    description = "Pin endpoint `${pe}` to this loopback port (1024 or above) instead of allocating one.";
                  }
                );
                needs =
                  genAttrs appNeeds (n: {
                    url = mkOption {
                      type = types.nullOr types.str;
                      default = null;
                      example = "https://${m.needs.${n}.app}.example.org";
                      description = ''
                        The URL of `${m.needs.${n}.app}`'s route `${m.needs.${n}.endpoint}`, which this app needs as `${n}`.
                        Unset: that route of the app placed on this machine, read from its placement
                        (`jacquard.apps.${m.needs.${n}.app}.routes.${m.needs.${n}.endpoint}.url`), so it follows the
                        app if its port is renumbered; if the app isn't placed here, an evaluation error
                        (an optional need is left empty instead).
                        Set it for an app on another machine. A loopback URL typed here goes stale when
                        ports are renumbered (placing another app may move them): pin the target's port.
                      '';
                    };
                  })
                  # An optional secret: bound unless the operator turns it
                  # off, so leaving it out is a choice, never an oversight.
                  // genAttrs (filter isOptional secretNeeds) (n: {
                    enable = mkOption {
                      type = types.bool;
                      default = true;
                      description = "Whether to provide the optional secret `${n}`. Off: no vars generator, and the app sees `{needs.${n}.path}` and `{needs.${n}.value}` empty.";
                    };
                  });
                params = mapAttrs (
                  n: d:
                  mkOption {
                    type = types.str;
                    inherit (d) default;
                    description = d.description or "The manifest's parameter `${n}`.";
                  }
                ) (m.params or { });
              };
            };

          perInstance =
            {
              settings,
              instanceName,
              mkExports,
              ...
            }:
            let
              hosts = filter (h: h != null) (mapAttrsToList (_: r: r.host) settings.routes);
              # The secrets this placement provides: every required one,
              # and each optional one it leaves enabled.
              boundSecrets = filter (n: !isOptional n || settings.needs.${n}.enable) secretNeeds;
            in
            {
              exports = mkExports { endpoints.hosts = hosts; };

              nixosModule =
                { config, pkgs, ... }:
                let
                  system = pkgs.stdenv.hostPlatform.system;
                  machine = config.networking.hostName;
                  port = pe: config.jacquard.ports.${key pe};
                  address = r: "127.0.0.1:${toString (port routes.${r}.endpoint)}";
                  host = r: settings.routes.${r}.host;
                  routeUrl = r: if host r != null then "https://${host r}" else "http://${address r}";
                  # An app need: the URL the placement gives, else the
                  # route of the app placed on this machine, read from its
                  # own placement so a renumbered port is followed.
                  needUrl =
                    n:
                    let
                      need = m.needs.${n};
                      other =
                        config.jacquard.apps.${need.app} or (throw (
                          "jacquard: app `${app}` needs `${need.app}` (as `${n}`), which isn't placed on `${machine}`:"
                          + " place it here, or set needs.${n}.url to where it runs"
                        ));
                    in
                    if settings.needs.${n}.url != null then
                      settings.needs.${n}.url
                    else
                      (other.routes.${need.endpoint} or (throw "jacquard: app `${app}` needs route `${need.endpoint}` of `${need.app}` (as `${n}`), which it doesn't declare")).url;
                  inst = {
                    inherit app machine;
                    manifest = m;
                    packages =
                      flake.packages.${system}
                        or (throw "jacquard: app `${app}` has no packages for ${system} (the machine `${machine}`)");
                    ctx = {
                      inherit app machine port routeUrl;
                      inherit (settings) params;
                      inherit needUrl;
                      # Clan serves a route at its own hostname's root.
                      routePrefix = _: "";
                      # Only an optional need may be unbound: a secret the
                      # placement turned off, or an app need with no URL
                      # whose app isn't placed on this machine.
                      bound =
                        n:
                        if m.needs.${n}.type == "secret" then
                          elem n boundSecrets
                        else
                          settings.needs.${n}.url != null || config.jacquard.apps ? ${m.needs.${n}.app};
                    };
                    secrets = map (n: {
                      name = n;
                      path = config.clan.core.vars.generators.${generator n}.files.value.path;
                    }) boundSecrets;
                    routes = mapAttrs (r: _: routeUrl r) routes;
                  };
                  rendered = systemd.render { inherit pkgs inst; };
                  # The services of processes without a schedule. A
                  # scheduled one's service is a oneshot its timer starts,
                  # which reads its secrets afresh each run: restarting it
                  # would run the job off-schedule.
                  longRunning = map (pn: "${systemd.unitBase app pn}.service") (
                    filter (pn: (m.processes.${pn}.schedule or null) == null) (attrNames m.processes)
                  );
                  wantedBy =
                    name:
                    if !(elem name rendered.meta.start) then
                      [ ]
                    else if hasSuffix ".timer" name then
                      [ "timers.target" ]
                    else
                      [ "multi-user.target" ];
                in
                {
                  imports = [ machineModule ];

                  jacquard.endpoints = map key endpoints;
                  jacquard.portPins = mapAttrs' (pe: p: nameValuePair (key pe) p) (
                    filterAttrs (_: p: p != null) settings.ports
                  );
                  jacquard.apps.${app} = {
                    instance = instanceName;
                    routes = mapAttrs (r: v: {
                      host = host r;
                      address = address r;
                      url = routeUrl r;
                      prefix = v.prefix or "supported";
                      websockets = v.websockets or false;
                    }) routes;
                    inherit (rendered) meta;
                  };

                  systemd.units = mapAttrs (name: text: {
                    inherit text;
                    wantedBy = wantedBy name;
                  }) rendered.units;

                  # One prompt per secret, asked by `clan vars generate`; the
                  # value never reaches the store or the inventory. A new
                  # value restarts the services, which read it only at start
                  # (LoadCredential).
                  clan.core.vars.generators = listToAttrs (
                    map (
                      n:
                      nameValuePair (generator n) {
                        prompts.value = {
                          description = "The secret `${n}` of the app `${app}`";
                          type = "hidden";
                          persist = false;
                        };
                        files.value.secret = true;
                        files.value.restartUnits = longRunning;
                        script = ''cat "$prompts/value" > "$out/value"'';
                      }
                    ) boundSecrets
                  );

                  # With DynamicUser, StateDirectory= keeps the data under
                  # /var/lib/private (/var/lib/jacquard/<app> is a symlink
                  # to it), so that's what is backed up. {cache}
                  # (/var/cache/private/jacquard/<app>) never is.
                  clan.core.state = optionalAttrs backup {
                    "jacquard-${app}".folders = [ "/var/lib/private/jacquard/${app}" ];
                  };
                };
            };
        };
      };
in
{
  inherit mkClanService machineModule;
}
