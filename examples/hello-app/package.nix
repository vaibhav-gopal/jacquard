{ writeTextFile, python3Minimal }:
writeTextFile {
  name = "hello-server";
  destination = "/bin/hello-server";
  executable = true;
  text = "#!${python3Minimal.interpreter}\n" + builtins.readFile ./hello-server.py;
  meta.mainProgram = "hello-server";
}
