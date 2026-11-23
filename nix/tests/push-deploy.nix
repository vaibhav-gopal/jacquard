# NixOS VM test: `jacquard deploy --push` and the connectivity guard
# (DESIGN.md §13.6, §13.8). Two nodes:
#   deployer  has jacquard, an SSH key, and the target's new closures
#   target    runs sshd; its new configurations are `extendModules` of its
#             own test configuration, so they keep the VM's hardware setup
#
# 1. Push a layered config (adds /etc/jacquard-test and the Jacquard
#    layer): the switch happens and jacquard-agent.service exists.
# 2. Push a config whose firewall drops new SSH connections: the deployer
#    can't reconnect, and the target rolls itself back within the window.
# 3. Push a config whose service fails just after the switch: it switches
#    and reconnects, but the system is degraded, so the deployer rolls it
#    back (§13.6 step 5).
#
# Closures are prebuilt (`--store-path`): evaluating a flake inside the VM
# would need nixpkgs offline. Evaluation and build are covered elsewhere.
{
  pkgs,
  jacquard,
  layer,
}:
let
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;
  guardWindow = 30;

  noNetworkNix = {
    nix.settings.substituters = pkgs.lib.mkForce [ ];
    virtualisation.writableStore = true;
  };
in
pkgs.testers.runNixOSTest {
  name = "jacquard-push-deploy";

  nodes = {
    target =
      { lib, extendModules, ... }:
      {
        imports = [ noNetworkNix ];
        # Test VMs are built without switch-to-configuration by default.
        system.switch.enable = true;
        # Nothing to install a boot loader onto: the VM boots its kernel directly.
        boot.loader.grub.enable = false;
        services.openssh.enable = true;
        users.users.root.openssh.authorizedKeys.keys = [ keys.snakeOilPublicKey ];

        system.build = {
          # The next generation: the Jacquard layer plus a marker file.
          jacquardV2 =
            (extendModules {
              modules = [
                layer
                {
                  services.jacquard.package = jacquard;
                  environment.etc."jacquard-test".text = "v2";
                }
              ];
            }).config.system.build.toplevel;
          # A generation that cuts the deployer off: the firewall no longer
          # admits new SSH connections (established ones survive).
          jacquardBroken =
            (extendModules {
              modules = [
                {
                  services.openssh.openFirewall = lib.mkForce false;
                  environment.etc."jacquard-test".text = "broken";
                }
              ];
            }).config.system.build.toplevel;
          # A generation that switches fine, then a unit fails a second
          # later (after the switch's own failed-unit check, within the
          # deployer's health settle time). AccuracySec pins "a second":
          # systemd's default (1min) lets the timer fire anywhere from 1s to
          # 61s after the switch, so the failure raced the settle.
          jacquardUnhealthy =
            (extendModules {
              modules = [
                {
                  environment.etc."jacquard-test".text = "unhealthy";
                  systemd.services.jacquard-fails.serviceConfig = {
                    Type = "oneshot";
                    ExecStart = "/run/current-system/sw/bin/false";
                  };
                  systemd.timers.jacquard-fails = {
                    wantedBy = [ "timers.target" ];
                    timerConfig = {
                      OnActiveSec = "1s";
                      AccuracySec = "100ms";
                    };
                  };
                }
              ];
            }).config.system.build.toplevel;
        };
      };

    deployer =
      { nodes, ... }:
      {
        imports = [ noNetworkNix ];
        environment.systemPackages = [ jacquard ];
        virtualisation.additionalPaths = [
          nodes.target.system.build.jacquardV2
          nodes.target.system.build.jacquardBroken
          nodes.target.system.build.jacquardUnhealthy
        ];
        programs.ssh.extraConfig = ''
          Host target
            IdentityFile /root/.ssh/id_snakeoil
            StrictHostKeyChecking no
            UserKnownHostsFile /dev/null
        '';
      };
  };

  testScript =
    { nodes, ... }:
    let
      v2 = nodes.target.system.build.jacquardV2;
      broken = nodes.target.system.build.jacquardBroken;
      unhealthy = nodes.target.system.build.jacquardUnhealthy;
      deploy =
        path: "jacquard deploy target --push --store-path ${path} --guard-timeout ${toString guardWindow}";
    in
    ''
      start_all()
      target.wait_for_unit("sshd.service")
      deployer.wait_for_unit("multi-user.target")
      deployer.succeed("install -Dm600 ${keys.snakeOilPrivateKey} /root/.ssh/id_snakeoil")
      deployer.wait_until_succeeds("ssh target true", timeout=60)

      def current():
          return target.succeed("readlink -e /run/current-system").strip()

      with subtest("dry run touches nothing"):
          before = current()
          print(deployer.succeed("${deploy v2} --dry-run"))
          assert current() == before

      with subtest("push deploy switches to the layered generation"):
          out = deployer.succeed("${deploy v2} 2>&1")
          print(out)
          assert "health    running" in out, out
          assert current() == "${v2}", current()
          target.succeed('test "$(readlink -e /nix/var/nix/profiles/system)" = ${v2}')
          target.succeed("grep -qx v2 /etc/jacquard-test")
          target.succeed("systemctl cat jacquard-agent.service")
          target.wait_for_unit("jacquard-agent.service")
          target.succeed("systemctl is-active jacquard-apphost.service")
          # The guard was disarmed: no timer left to roll back.
          target.fail("systemctl list-timers --all --no-legend | grep jacquard-guard")

      with subtest("a generation that breaks SSH rolls itself back"):
          status, _ = deployer.execute("${deploy broken} > /tmp/deploy.log 2>&1")
          print(deployer.succeed("cat /tmp/deploy.log"))
          assert status != 0, f"the deploy succeeded (exit {status})"
          # Either the deployer gave up first (UNREACHABLE), or a last
          # reconnect attempt (ssh ConnectTimeout) outlived the window and got
          # through once the guard had restored SSH (ROLLED BACK by the guard).
          deployer.succeed("grep -Eq 'UNREACHABLE|ROLLED BACK by the guard' /tmp/deploy.log")
          # Rolled back by the target itself, within the window (+ slack).
          target.wait_until_succeeds(
              'test "$(readlink -e /run/current-system)" = ${v2}', timeout=${toString (guardWindow + 90)}
          )
          target.succeed('test "$(readlink -e /nix/var/nix/profiles/system)" = ${v2}')
          target.succeed("grep -qx v2 /etc/jacquard-test")
          target.succeed("journalctl -b | grep -q 'Jacquard connectivity guard'")
          deployer.wait_until_succeeds("ssh target true", timeout=60)

      with subtest("an unhealthy generation is rolled back"):
          # execute, not fail: the output is printed even when the deploy
          # wrongly succeeds, so the log says what it saw.
          status, out = deployer.execute("${deploy unhealthy} 2>&1")
          print(out)
          print(target.succeed("systemctl list-units --failed --no-legend; systemctl is-system-running || true"))
          assert status != 0, f"the deploy succeeded (exit {status})"
          assert "health    FAILED" in out and "jacquard-fails.service" in out, out
          assert "rollback  ROLLED BACK to ${v2} (unhealthy)" in out, out
          assert current() == "${v2}", current()
          target.succeed('test "$(readlink -e /nix/var/nix/profiles/system)" = ${v2}')
          target.succeed("grep -qx v2 /etc/jacquard-test")
          # Both guards were stopped: the first before the rollback, the
          # fresh one after it. None is left to restore v2 once more.
          assert "left      " not in out, out
          target.fail("systemctl list-timers --all --no-legend | grep jacquard-guard")
    '';
}
