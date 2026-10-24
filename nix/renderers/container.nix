# Container pieces (DESIGN.md §7, §8): a process's OCI image and the engine
# invocation that runs it. Used by the systemd renderer (`container` and
# `image` runtimes) and by `jacquard dev --container`.
#
# - `container`: a layered image streamed from the package's own closure
#   (dockerTools.streamLayeredImage, no Dockerfile) with the process's
#   command and env baked in.
# - `image`: the pinned image fetched by digest with dockerTools.pullImage,
#   so it is built (and cached, and signed) like any other store path.
#
# Containers run as root inside, with every capability dropped, a read-only
# root (Nix images) and no new privileges. The state directory appears at
# the same path inside, secrets under /run/secrets (read-only), and ports
# are published on 127.0.0.1 only.
#
# tend: Jacquard / Nix library / Renderers / container
{ lib, common }:
let
  inherit (lib)
    concatStrings
    escapeShellArg
    escapeShellArgs
    mapAttrsToList
    optional
    optionalAttrs
    optionals
    ;
in
rec {
  # Where secrets appear inside a container.
  secretsDir = "/run/secrets";

  # The engine binary from the target's nixpkgs (`engine`: podman | docker).
  engineBin =
    { pkgs, engine }: "${if engine == "docker" then pkgs.docker else pkgs.podman}/bin/${engine}";

  devicePaths = {
    kvm = [ "/dev/kvm" ];
    gpu = [ "/dev/dri" ];
  };

  # The image of one process (`proc` from common.process) and how the
  # engine gets it: { ref; nixImage; envFile; args; loader; drvs; }.
  # `loader` removes a stale container `name` and loads the image unless
  # the engine already has it.
  image =
    {
      pkgs,
      engine,
      enginePath,
      name,
      app,
      procName,
      proc,
      stateDir ? null,
    }:
    let
      loader =
        ref: load:
        pkgs.writeShellScript "${name}-load" ''
          ${escapeShellArgs [ enginePath "rm" "--force" name ]} >/dev/null 2>&1 || true
          if ! ${escapeShellArgs [ enginePath "image" "inspect" ref ]} >/dev/null 2>&1; then
            ${load}
          fi
        '';
    in
    if proc.image != null then
      let
        tag = "jacquard-${lib.substring 7 12 proc.image.digest}";
        pulled = pkgs.dockerTools.pullImage {
          imageName = proc.image.ref;
          imageDigest = proc.image.digest;
          hash = proc.image.hash or lib.fakeHash;
          finalImageName = proc.image.ref;
          finalImageTag = tag;
        };
        ref = "${proc.image.ref}:${tag}";
        envFile = pkgs.writeText "${name}.env" (
          concatStrings (mapAttrsToList (k: v: "${k}=${v}\n") proc.env)
        );
        load = loader ref (escapeShellArgs [ enginePath "load" "--input" pulled ]);
      in
      {
        inherit ref envFile;
        nixImage = false;
        args = proc.argv;
        loader = load;
        drvs = [
          load
          pulled
          envFile
        ];
      }
    else
      let
        wrap = optional (proc.secretEnv != { }) (common.wrapper {
          inherit pkgs;
          name = "${name}-env";
          inherit (proc) secretEnv;
          secretsDir = secretsDir;
        });
        img = pkgs.dockerTools.streamLayeredImage {
          name = "jacquard-${app}-${procName}";
          config = {
            Entrypoint = map toString wrap ++ proc.argv;
            Env = mapAttrsToList (k: v: "${k}=${v}") proc.env;
          }
          // optionalAttrs (stateDir != null) { WorkingDir = stateDir; };
        };
        # podman stores local images under localhost/.
        ref = (if engine == "podman" then "localhost/" else "") + "${img.imageName}:${img.imageTag}";
        load = loader ref "${img} | ${escapeShellArgs [ enginePath "load" ]}";
      in
      {
        inherit ref;
        envFile = null;
        nixImage = true;
        args = [ ];
        loader = load;
        drvs = [
          load
          img
        ];
      };

  # `<engine> run …` for an image from `image`. `network` = "bridge"
  # (ports published on 127.0.0.1), "host" (the process binds 127.0.0.1
  # itself; for needs on the host's loopback) or null (the engine's
  # default, for `jacquard dev`).
  runArgs =
    {
      enginePath,
      name,
      img,
      network,
      ports,
      stateDir ? null,
      credentials ? null,
      devices ? [ ],
    }:
    [
      enginePath
      "run"
      "--rm"
      "--name=${name}"
      "--pull=never"
    ]
    ++ optionals img.nixImage [
      "--read-only"
      "--tmpfs=/tmp"
      "--cap-drop=all"
    ]
    ++ [ "--security-opt=no-new-privileges" ]
    ++ optional (network != null) "--network=${network}"
    ++ optionals (network != "host") (
      map (p: "--publish=127.0.0.1:${toString p}:${toString p}") ports
    )
    ++ optional (stateDir != null) "--volume=${stateDir}:${stateDir}"
    ++ optional (credentials != null) "--volume=${credentials}:${secretsDir}:ro"
    ++ lib.concatMap (d: map (p: "--device=${p}") devicePaths.${d}) devices
    ++ optionals (!img.nixImage) (
      [ "--env-file=${img.envFile}" ] ++ optional (stateDir != null) "--workdir=${stateDir}"
    )
    ++ [ img.ref ]
    ++ img.args;

  # Shell for "K=V" lines of an env file: plain values literally, secret
  # parts read from `secretsDir` (a shell expression) at start.
  envLines =
    { env, secretEnv, secretsDir }:
    concatStrings (mapAttrsToList (k: v: "printf '%s\\n' ${escapeShellArg "${k}=${v}"}\n") env)
    + concatStrings (
      mapAttrsToList (
        k: parts:
        "printf '%s\\n' ${escapeShellArg "${k}="}${
          concatStrings (
            map (
              x: if builtins.isString x then escapeShellArg x else ''"$(< "${secretsDir}/${x.secret}")"''
            ) parts
          )
        }\n"
      ) secretEnv
    );
}
