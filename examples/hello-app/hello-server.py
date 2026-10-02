"""A tiny HTTP greeter for the Jacquard example app.

GET /healthz -> "ok"; GET / -> the greeting (from a secret file) and a visit
counter kept in the state directory.
"""

import http.server
import os
import sys


def main():
    args = sys.argv[1:]
    listen = args[args.index("--listen") + 1] if "--listen" in args else "127.0.0.1:8080"
    host, port = listen.rsplit(":", 1)
    state = os.environ["HELLO_STATE"]
    greeting_file = os.environ["HELLO_GREETING_FILE"]
    name = os.environ.get("HELLO_NAME", "hello")
    version = os.environ.get("HELLO_VERSION", "1")
    counter = os.path.join(state, "visits")

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/healthz":
                self.reply(200, "ok\n")
            elif self.path == "/":
                visits = 1
                if os.path.exists(counter):
                    with open(counter) as f:
                        visits = int(f.read() or "0") + 1
                with open(counter, "w") as f:
                    f.write(str(visits))
                with open(greeting_file) as f:
                    greeting = f.read().strip()
                self.reply(200, f"{greeting} from {name} v{version} (visit {visits})\n")
            else:
                self.reply(404, "not found\n")

        def reply(self, code, body):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = http.server.HTTPServer((host, int(port)), Handler)
    print(f"hello-server {version} listening on {listen}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
