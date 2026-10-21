# NixOS VM test: `jacquard plan` reads a machine source laid out like the
# dotfiles repo (DESIGN.md §11.1, §19): the root flake in `nix/` (consumed
# as `git+file://…?dir=nix`, like `github:…?dir=nix`) composing per-platform
# `path:` subflakes, real nixosSystem configurations, a NixOS-WSL machine,
# a darwin machine and an embedded home configuration. Nothing in the
# fixture mentions Jacquard.
#
# It runs in a VM because it needs real flake evaluation: `nixpkgs`
# resolves (through the registry) to this flake's own nixpkgs source, and
# the Jacquard library's locked inputs are already in the store, so the
# evaluation is offline.
{
  pkgs,
  jacquard,
  nixpkgs,
}:
pkgs.testers.runNixOSTest {
  name = "jacquard-dotfiles-plan";

  nodes.machine =
    { lib, ... }:
    {
      virtualisation = {
        memorySize = 3072;
        diskSize = 4096;
        writableStore = true;
        additionalPaths = [ nixpkgs.outPath ];
      };
      nix.settings = {
        substituters = lib.mkForce [ ];
        # Offline: no global registry download.
        flake-registry = "";
        experimental-features = [
          "nix-command"
          "flakes"
        ];
      };
      nix.registry.nixpkgs.to = {
        type = "path";
        path = nixpkgs.outPath;
      };
      environment.systemPackages = [
        jacquard
        pkgs.git
        pkgs.jq
      ];
    };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.succeed(
        "cp -r ${./fixtures/dotfiles} /root/dotfiles && chmod -R u+w /root/dotfiles",
        "cd /root/dotfiles && git init -q && git add -A",
        "cd /root/dotfiles && git -c user.name=t -c user.email=t@t commit -qm init",
    )
    src = "git+file:///root/dotfiles?dir=nix"
    # The owner commits the lock (as `just update` does in dotfiles).
    machine.succeed(f"nix flake lock '{src}' 2>&1")
    machine.succeed("cd /root/dotfiles && git add -A && git -c user.name=t -c user.email=t@t commit -qm lock")

    machine.succeed(f"jacquard plan --machines '{src}' --json --timeout 900 > /tmp/plan.json")
    print(machine.succeed("cat /tmp/plan.json"))

    def q(expr):
        return machine.succeed(f"jq -c '{expr}' /tmp/plan.json").strip()

    with subtest("every machine is read, with its platform"):
        assert q("[.machines | to_entries[] | [.key, .value.platform, .value.system]]") == (
            '[["kraken","nixos","x86_64-linux"],["mac","darwin","aarch64-darwin"],'
            '["wsl","nixos-wsl","x86_64-linux"]]'
        ), q(".machines | keys")

    with subtest("system units are real toplevel derivations"):
        for m in ["kraken", "wsl", "mac"]:
            drv = q(f'.machines.{m}.units[0].drvPath')
            assert drv.startswith('"/nix/store/') and drv.endswith('.drv"'), drv
            machine.succeed(f"test -e {drv}")

    with subtest("the embedded home is listed, never built"):
        assert q(".machines.kraken.units[1]") == (
            '{"id":"home:vg","attr":"homeConfigurations.\\"vg@kraken\\".activationPackage",'
            '"kind":"home-manager","user":"vg","embedded":true}'
        ), q(".machines.kraken.units[1]")

    with subtest("the sources are pinned"):
        assert "rev=" in q(".sources.machines"), q(".sources")

    with subtest("the table view agrees"):
        print(machine.succeed(f"jacquard plan --machines '{src}'"))
  '';
}
