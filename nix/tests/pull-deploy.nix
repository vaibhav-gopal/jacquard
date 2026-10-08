# NixOS VM test: controller + agent (DESIGN.md §13.4–13.7, §16). Two nodes:
#   controller  `jacquard controller` (allowlist identity: no tailnet here)
#               and the signed binary cache (harmonia) serving its store
#   agent       the Jacquard layer pointed at the controller and its cache;
#               its next generations are `extendModules` of its own test
#               configuration (as in push-deploy.nix)
#
# Releases are injected with `jacquard controller release --store-path`
# (prebuilt closures): evaluating a flake inside the VM would need nixpkgs
# offline. Polling + evaluation are unit-tested; delivery is tested here.
#
# 1. The cache is signed: a bogus trusted key fails, the real one works.
# 2. A release converges: realised from the cache, switched, reported healthy.
# 3. A release that cuts the agent off from the controller is rolled back by
#    the connectivity guard, and reported as such once connectivity is back.
# 4. Offline convergence: two releases while the agent is stopped; it
#    applies only the newest.
{
  pkgs,
  jacquard,
  layer,
  controller,
}:
let
  guardWindow = 45;
  # Test-only key pair (the one nixpkgs' harmonia test uses).
  secretKey = pkgs.writeText "cache-key" "cache.example.com-1:9FhO0w+7HjZrhvmzT1VlAZw4OSAlFGTgC24Seg3tmPl4gZBdwZClzTTHr9cVzJpwsRSYLTu7hEAQe3ljy92CWg==";
  publicKey = "cache.example.com-1:eIGQXcGQpc00x6/XFcyacLEUmC07u4RAEHt5Y8vdglo=";
  noNetworkNix = {
    nix.settings.substituters = pkgs.lib.mkForce [ ];
    virtualisation.writableStore = true;
  };
in
pkgs.testers.runNixOSTest {
  name = "jacquard-pull-deploy";

  nodes = {
    agent =
      {
        lib,
        extendModules,
        nodes,
        ...
      }:
      let
        controllerIp = nodes.controller.networking.primaryIPAddress;
        variant =
          text: extra:
          (extendModules {
            modules = [
              { environment.etc."jacquard-test".text = text; }
              extra
            ];
          }).config.system.build.toplevel;
      in
      {
        imports = [
          noNetworkNix
          layer
        ];
        system.switch.enable = true;
        boot.loader.grub.enable = false;
        environment.etc."jacquard-test".text = lib.mkDefault "v1";
        services.jacquard = {
          package = jacquard;
          agent = {
            controllerUrl = "http://controller:7840";
            guardTimeout = guardWindow;
            cache = {
              url = "http://controller:5000";
              inherit publicKey;
            };
          };
        };
        system.build = {
          jacquardV2 = variant "v2" { };
          # Blackholes the route to the controller: the agent can't reach
          # it after the switch. Removing the unit (rollback) restores it.
          jacquardBroken = variant "broken" {
            systemd.services.cut-controller = {
              wantedBy = [ "multi-user.target" ];
              serviceConfig = {
                Type = "oneshot";
                RemainAfterExit = true;
                ExecStart = "${pkgs.iproute2}/bin/ip route add blackhole ${controllerIp}/32";
                ExecStop = "${pkgs.iproute2}/bin/ip route del blackhole ${controllerIp}/32";
              };
            };
          };
          jacquardV3 = variant "v3" { };
          jacquardV4 = variant "v4" { };
        };
      };

    controller =
      { nodes, ... }:
      let
        a = nodes.agent.system.build;
      in
      {
        imports = [
          noNetworkNix
          controller
        ];
        services.jacquard.controller = {
          enable = true;
          package = jacquard;
          openFirewall = true;
          allow.agent = nodes.agent.networking.primaryIPAddress;
          cache.signKeyFile = "${secretKey}";
        };
        environment.systemPackages = [
          pkgs.curl
          pkgs.jq
        ];
        virtualisation.additionalPaths = [
          a.jacquardV2
          a.jacquardBroken
          a.jacquardV3
          a.jacquardV4
          pkgs.hello
        ];
      };
  };

  testScript =
    { nodes, ... }:
    let
      b = nodes.agent.system.build;
    in
    ''
      start_all()
      controller.wait_for_unit("jacquard-controller.service")
      controller.wait_for_open_port(7840)
      agent.wait_for_unit("jacquard-agent.service")
      agent.wait_until_succeeds("curl -sf http://controller:5000/nix-cache-info", timeout=60)

      def current():
          return agent.succeed("readlink -e /run/current-system").strip()

      def release(path):
          out = controller.succeed(f"jacquard controller release --store-path agent={path}")
          return int(out.split()[-1])

      status_cmd = "curl -sf http://127.0.0.1:7840/api/v1/status"

      def wait_report(rel, timeout):
          controller.wait_until_succeeds(
              status_cmd + f" | jq -e '[.events[] | select(.kind == \"report\" and .target == \"{rel}\")] | length > 0'",
              timeout=timeout,
          )
          print(controller.succeed(status_cmd + " | jq '.machines, .events[:6]'"))

      def machine_status():
          return controller.succeed(status_cmd + " | jq -c '.machines[0] | [(.release | tonumber), .healthy]'").strip()

      with subtest("the cache is signed and the signature is checked"):
          agent.fail("nix-store --realise ${pkgs.hello} --option trusted-public-keys 'bogus:8Rgx5Kxv9XmQm8pOmLSyD9PgmSQAFgcj9KLk8tySWJY='")
          agent.succeed("nix-store --realise ${pkgs.hello}")

      with subtest("a release converges and is reported healthy"):
          rel = release("${b.jacquardV2}")
          wait_report(rel, 300)
          assert current() == "${b.jacquardV2}", current()
          agent.succeed("grep -qx v2 /etc/jacquard-test")
          assert machine_status() == f"[{rel},true]", machine_status()
          agent.fail("systemctl list-timers --all --no-legend | grep jacquard-guard")
          # The agent restarted itself from the new generation.
          agent.wait_for_unit("jacquard-agent.service")

      with subtest("a release that cuts off the controller is rolled back"):
          rel = release("${b.jacquardBroken}")
          wait_report(rel, ${toString (guardWindow + 400)})
          assert current() == "${b.jacquardV2}", current()
          agent.succeed("grep -qx v2 /etc/jacquard-test")
          assert machine_status() == f"[{rel},false]", machine_status()
          controller.succeed(
              status_cmd + f" | jq -e '.events[] | select(.kind == \"report\" and .target == \"{rel}\") | select(.detail == \"system=rolled-back\")'"
          )
          agent.succeed("journalctl -b | grep -q 'Jacquard connectivity guard'")
          agent.succeed("curl -sf http://controller:7840/api/v1/ping")

      with subtest("an agent that was offline goes straight to the latest release"):
          agent.succeed("systemctl stop jacquard-agent.service")
          r3 = release("${b.jacquardV3}")
          r4 = release("${b.jacquardV4}")
          agent.succeed("systemctl start jacquard-agent.service")
          wait_report(r4, 300)
          assert current() == "${b.jacquardV4}", current()
          agent.succeed("grep -qx v4 /etc/jacquard-test")
          assert machine_status() == f"[{r4},true]", machine_status()
          controller.fail(
              status_cmd + f" | jq -e '.events[] | select(.kind == \"report\" and .target == \"{r3}\")'"
          )
    '';
}
