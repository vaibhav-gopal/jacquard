# NixOS VM test: the controller serves the embedded dashboard and its API
# denies by default (DESIGN.md §16, §17). One node, no tailnet: requests
# come from loopback, where the controller trusts the
# `Tailscale-User-Login` header that `tailscale serve` would set.
#
# 1. `/` and `/app.js` are the embedded SPA.
# 2. A forged identity of a non-admin may read but not act (403, audited).
# 3. The admin's typed action (a rollback) creates a release.
# 4. The event stream delivers audit events as SSE.
{
  pkgs,
  jacquard,
  controller,
}:
pkgs.testers.runNixOSTest {
  name = "jacquard-dashboard";

  nodes.controller = {
    imports = [ controller ];
    services.jacquard.controller = {
      enable = true;
      package = jacquard;
      cache.enable = false;
      allow.box = "192.0.2.10";
      admins = [ "alice@example.com" ];
    };
    environment.systemPackages = [
      pkgs.curl
      pkgs.jq
    ];
    virtualisation.additionalPaths = [ pkgs.hello ];
  };

  testScript = ''
    api = "http://127.0.0.1:7840"

    def post(path, body, login=None):
        header = f"-H 'Tailscale-User-Login: {login}' " if login else ""
        return controller.succeed(
            f"curl -s -o /tmp/out -w '%{{http_code}}' -X POST {header}"
            f"-H 'Content-Type: application/json' -d '{body}' {api}{path}"
        ).strip()

    controller.wait_for_unit("jacquard-controller.service")
    controller.wait_for_open_port(7840)
    controller.succeed("jacquard controller release --store-path box=${pkgs.hello}")

    with subtest("the embedded dashboard is served"):
        controller.succeed(f"curl -sf {api}/ | grep -q '<title>Jacquard</title>'")
        controller.succeed(f"curl -sf {api}/app.js | grep -q 'api/v1/events'")
        controller.succeed(f"curl -sf {api}/style.css >/dev/null")

    with subtest("a forged non-admin identity reads but may not act"):
        assert post("/api/v1/whoami", "{}", "mallory@example.com") == "200"
        controller.succeed("jq -e '.login == \"mallory@example.com\" and .admin == false' /tmp/out")
        assert post("/api/v1/fleet", "{}", "mallory@example.com") == "200"
        assert post("/api/v1/actions/rollback", '{"release":"1"}', "mallory@example.com") == "403"
        assert post("/api/v1/actions/rollback", '{"release":"1"}') == "403"
        controller.succeed(
            f"curl -sf {api}/api/v1/status | jq -e "
            "'[.events[] | select(.kind == \"denied\" and .actor == \"mallory@example.com\")] | length == 1'"
        )

    with subtest("the admin's typed action runs"):
        assert post("/api/v1/actions/rollback", '{"release":"1"}', "alice@example.com") == "200"
        controller.succeed("jq -e '.ok and .release == \"2\"' /tmp/out")
        controller.succeed(f"curl -sf {api}/api/v1/status | jq -e '.releases[0].trigger == \"rollback\"'")

    with subtest("audit events stream as SSE"):
        out = controller.succeed(f"timeout 3 curl -sN '{api}/api/v1/events?after=0' || true")
        assert "event: api.v1.event" in out, out
        assert "alice@example.com" in out, out
  '';
}
