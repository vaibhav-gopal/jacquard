# The app manifest (DESIGN.md §5.2): plain data, no Jacquard library.
{
  schema = 1;
  description = "A tiny greeter: state, a secret, a health check and a route";

  processes.web = {
    package = "hello-server";
    command = [
      "hello-server"
      "--listen"
      "{listen.http.addr}"
    ];
    env = {
      HELLO_STATE = "{state}";
      HELLO_GREETING_FILE = "{needs.greeting.path}";
      HELLO_NAME = "{app.name}@{machine.name}";
      HELLO_URL = "{route.web.url}";
    };
    listen.http.protocol = "http";
    health = {
      http = "/healthz";
      endpoint = "http";
    };
  };

  needs.greeting.type = "secret";

  state.backup = false;

  routes.web = {
    endpoint = "web.http";
    prefix = "supported";
  };

  platforms = [
    "linux"
    "darwin"
  ];
}
