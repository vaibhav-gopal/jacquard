# Port allocation: which loopback port each endpoint of the apps on one
# machine gets. Pure and deterministic: the same apps (and lock) always give
# the same ports, so the renderers can be evaluated anywhere.
#
# PENDING: this module stays only while Clan has no way to carry ports. Its
# exports (`endpoints.hosts`) have no port today; if an optional `port`
# lands there (a todo of phase 2), allocation may move to Clan and this
# module goes.
#
#   allocate { endpoints; lock ? { }; range ? { start; end; }; }
#     endpoints  "<app>.<process>.<endpoint>" keys on one machine
#                (appEndpoints lists them for a set of manifests)
#     lock       an optional committed pin, endpoint → port: a pinned
#                endpoint keeps its port, so adding an app never renumbers
#                the ones already running
#   → endpoint → port. New endpoints take the lowest free ports of the
#     range, in sorted order; pins for endpoints that are gone are dropped.
#
# tend: Jacquard / Nix library / Ports
{ lib, manifest }:
let
  inherit (lib)
    attrNames
    attrValues
    concatLists
    elem
    filter
    filterAttrs
    findFirst
    foldl'
    mapAttrsToList
    sort
    unique
    ;

  defaultRange = {
    start = 41000;
    end = 41999;
  };

  validPort = p: builtins.isInt p && p > 0 && p < 65536;
in
{
  inherit defaultRange;

  # Every endpoint of `apps` (app name → manifest), as allocate keys.
  appEndpoints =
    apps:
    concatLists (mapAttrsToList (app: m: map (e: "${app}.${e}") (manifest.endpoints m)) apps);

  allocate =
    {
      endpoints,
      lock ? { },
      range ? defaultRange,
    }:
    let
      wanted = sort (a: b: a < b) (unique endpoints);
      kept = filterAttrs (e: _: elem e wanted) lock;
      keptPorts = attrValues kept;
      badPin = findFirst (e: !(validPort kept.${e})) null (attrNames kept);
      dupPin = findFirst (
        e: builtins.length (filter (p: p == kept.${e}) keptPorts) > 1
      ) null (attrNames kept);
      fresh = filter (e: !(kept ? ${e})) wanted;
      candidates = lib.range range.start range.end;
      step =
        acc: e:
        let
          used = attrValues acc;
          free = findFirst (p: !(elem p used)) null candidates;
        in
        if free == null then
          throw "jacquard: no free port left in ${toString range.start}-${toString range.end} for `${e}`"
        else
          acc // { ${e} = free; };
    in
    if !(validPort range.start && validPort range.end && range.start <= range.end) then
      throw "jacquard: invalid port range ${toString range.start}-${toString range.end}"
    else if badPin != null then
      throw "jacquard: the lock pins `${badPin}` to ${builtins.toJSON kept.${badPin}}, not a port"
    else if dupPin != null then
      throw "jacquard: the lock pins port ${toString kept.${dupPin}} to more than one endpoint"
    else
      foldl' step kept fresh;
}
