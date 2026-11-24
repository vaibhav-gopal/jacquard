# A real app's manifest as a fixture: Alfred's `jacquardApps.alfred`
# (a personal hub: one process, two secret values, a parameter, state with
# backup, a root-only route). Kept as the app wrote it, so the Clan
# service is tested against a manifest nobody shaped for these tests.
{
  schema = 1;
  description = "Personal hub: notes, files, duties";
  processes.server = {
    package = "alfred-server";
    command = [
      "alfred"
      "serve"
      "--mode"
      "hub"
      "--bind"
      "{listen.http.host}"
      "--auth"
      "{param.auth}"
    ];
    env = {
      ALFRED_PORT = "{listen.http.port}";
      ALFRED_DATA = "{state}";
      ALFRED_KEY = "{needs.key.value}";
      ALFRED_ALLOW_LOGIN = "{needs.owner.value}";
      XDG_CACHE_HOME = "{state}/cache";
    };
    listen.http.protocol = "http";
    health = {
      http = "/api/health";
      endpoint = "http";
    };
  };
  params.auth = {
    default = "tailnet";
    description = "How the hub decides who is calling: tailnet (a loopback peer's Tailscale login) or pairing";
  };
  needs.key.type = "secret";
  needs.owner.type = "secret";
  state.backup = true;
  routes.web = {
    endpoint = "server.http";
    prefix = "root-only";
    websockets = true;
  };
  platforms = [ "linux" ];
}
