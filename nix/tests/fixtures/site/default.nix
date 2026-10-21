# The compose app's flake outputs (its source is this directory).
{
  outPath = ./.;
  jacquardApps.site = {
    schema = 1;
    compose = {
      file = "compose.yml";
      env = {
        SITE_STATE = "{state}";
        GREETING = "{needs.greeting.value}";
      };
      listen.web = {
        service = "web";
        port = 8080;
        protocol = "http";
      };
      health = {
        http = "/greeting.txt";
        endpoint = "web";
      };
    };
    needs.greeting.type = "secret";
    state = { };
    routes.web.endpoint = "compose.web";
    platforms = [ "linux" ];
  };
}
