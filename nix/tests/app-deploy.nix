# NixOS VM test: the example app as an `app` unit (DESIGN.md §8–§10, §11.2).
#   deployer  has jacquard and three prebuilt generations of the hello app
#             (rendered by mkDeployments from examples/deployments)
#   target    runs the Jacquard layer (app host), sshd, and its SSH host
#             key is the public NixOS test key the example secret is
#             encrypted to; a fake `tailscale` records ingress commands
#
# 1. Push v1: the service runs hardened as its dynamic user, the secret is
#    readable only by it, health passes, ingress is reconciled.
# 2. Push v2: the state directory persists across generations.
# 3. Push a generation whose health check fails: rolled back to v2.
# 4. `--rollback`: back to the previous generation (v1), state intact.
{
  pkgs,
  jacquard,
  layer,
  jacquardLib,
}:
let
  inherit (pkgs) lib;
  keys = import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs;

  nixpkgs = {
    inherit lib;
    legacyPackages.x86_64-linux = pkgs;
  };
  helloFlake = (import ../../examples/hello-app/flake.nix).outputs { inherit nixpkgs; };
  # The example deployments repo, with the manifest edited per generation.
  generation =
    edit:
    (jacquardLib.mkDeployments {
      inputs = {
        inherit nixpkgs;
        hello = helloFlake // {
          jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello edit;
        };
      };
      root = ../../examples/deployments;
    }).apps.hello.package;
  v1 = generation { };
  v2 = generation { processes.web.env.HELLO_VERSION = "2"; };
  broken = generation {
    processes.web.env.HELLO_VERSION = "3";
    processes.web.health.http = "/broken";
  };

  fakeTailscale = pkgs.writeShellScriptBin "tailscale" ''
    echo "$*" >> /var/log/fake-tailscale.log
  '';

  noNetworkNix = {
    nix.settings.substituters = lib.mkForce [ ];
    virtualisation.writableStore = true;
  };
  unit = "jacquard-app-hello-web.service";
in
pkgs.testers.runNixOSTest {
  name = "jacquard-app-deploy";

  nodes = {
    target = {
      imports = [
        noNetworkNix
        layer
      ];
      services.jacquard.package = jacquard;
      # Copied closures and profiles must survive the reboot subtest.
      virtualisation.writableStoreUseTmpfs = false;
      services.openssh = {
        enable = true;
        hostKeys = [
          {
            type = "ed25519";
            path = "/etc/ssh/ssh_host_ed25519_key";
          }
        ];
      };
      environment.etc."ssh/ssh_host_ed25519_key" = {
        source = keys.snakeOilEd25519PrivateKey;
        mode = "0600";
      };
      users.users.root.openssh.authorizedKeys.keys = [ keys.snakeOilPublicKey ];
      environment.systemPackages = [
        fakeTailscale
        pkgs.curl
      ];
    };

    deployer = {
      imports = [ noNetworkNix ];
      environment.systemPackages = [ jacquard ];
      virtualisation.additionalPaths = [
        v1
        v2
        broken
      ];
      programs.ssh.extraConfig = ''
        Host target
          IdentityFile /root/.ssh/id_snakeoil
          StrictHostKeyChecking no
          UserKnownHostsFile /dev/null
      '';
    };
  };

  testScript = ''
    start_all()
    target.wait_for_unit("sshd.service")
    target.wait_for_unit("jacquard-apphost.service")
    deployer.wait_for_unit("multi-user.target")
    deployer.succeed("install -Dm600 ${keys.snakeOilPrivateKey} /root/.ssh/id_snakeoil")
    deployer.wait_until_succeeds("ssh target true", timeout=60)

    PROFILE = "/nix/var/nix/profiles/jacquard/apps/hello"

    def deploy(path):
        return deployer.succeed(
            f"jacquard deploy target --push --unit app:hello --store-path {path} 2>&1"
        )

    def active():
        return target.succeed(f"readlink -e {PROFILE}").strip()

    def get(path="/"):
        return target.succeed(f"curl -fsS http://127.0.0.1:41000{path}").strip()

    with subtest("v1 deploys and is healthy"):
        out = deploy("${v1}")
        print(out)
        assert "health    ok" in out, out
        assert active() == "${v1}", active()
        target.wait_for_unit("${unit}")
        assert get("/healthz") == "ok"
        assert get() == "Hello from hello@demo v1 (visit 1)", get()

    with subtest("the service runs hardened as its dynamic user"):
        props = target.succeed(
            "systemctl show ${unit} -p DynamicUser -p User -p ProtectSystem "
            "-p PrivateTmp -p NoNewPrivileges -p StateDirectory"
        )
        print(props)
        for want in [
            "DynamicUser=yes", "User=jacquard-hello", "ProtectSystem=strict",
            "PrivateTmp=yes", "NoNewPrivileges=yes", "StateDirectory=jacquard/hello",
        ]:
            assert want in props, want
        pid = target.succeed("systemctl show -p MainPID --value ${unit}").strip()
        assert target.succeed(f"ps -o user= -p {pid}").strip() == "jacquard-hello"
        # Loopback only.
        listeners = target.succeed("ss -tlnH 'sport = :41000'").strip().splitlines()
        assert [l.split()[3] for l in listeners] == ["127.0.0.1:41000"], listeners

    with subtest("the secret is readable only by the service"):
        assert target.succeed("stat -c '%a %U' /run/jacquard/secrets/hello").strip() == "700 root"
        assert target.succeed(
            "stat -c '%a %U' /run/jacquard/secrets/hello/greeting"
        ).strip() == "400 root"
        cred = "/run/credentials/${unit}/greeting"
        target.succeed(f"test -e {cred}")
        target.fail(f"runuser -u nobody -- cat {cred}")
        target.fail("runuser -u nobody -- cat /run/jacquard/secrets/hello/greeting")
        # The service read it ("Hello" above), and nothing else of it is in the store.
        target.fail("grep -rl --include=meta.json Hello ${v1}")

    with subtest("ingress is reconciled"):
        served = target.succeed("cat /var/log/fake-tailscale.log")
        print(served)
        assert "serve --bg --service=svc:hello --https=443 http://127.0.0.1:41000" in served, served

    with subtest("v2: state persists across generations"):
        print(deploy("${v2}"))
        assert active() == "${v2}"
        target.wait_until_succeeds("curl -fsS http://127.0.0.1:41000/healthz")
        assert get() == "Hello from hello@demo v2 (visit 2)", get()

    with subtest("an unhealthy generation rolls back"):
        out = deployer.fail(
            "jacquard deploy target --push --unit app:hello --store-path ${broken} 2>&1"
        )
        print(out)
        assert "ROLLED BACK" in out, out
        assert active() == "${v2}", active()
        target.wait_until_succeeds("curl -fsS http://127.0.0.1:41000/healthz")
        assert get() == "Hello from hello@demo v2 (visit 3)", get()

    with subtest("--rollback returns to the previous generation"):
        out = deployer.succeed("jacquard deploy target --push --unit app:hello --rollback 2>&1")
        print(out)
        assert "health    ok" in out, out
        assert active() == "${v1}", active()
        assert get() == "Hello from hello@demo v1 (visit 4)", get()
        print(target.succeed(f"nix-env -p {PROFILE} --list-generations"))

    with subtest("the app comes back after a reboot"):
        target.shutdown()
        target.start()
        target.wait_for_unit("${unit}")
        target.wait_until_succeeds("curl -fsS http://127.0.0.1:41000/healthz", timeout=60)
        assert get() == "Hello from hello@demo v1 (visit 5)", get()
  '';
}
