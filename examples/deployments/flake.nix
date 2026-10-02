{
  description = "Jacquard example deployments repo";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    # A real deployments repo uses github: URLs here.
    jacquard = {
      url = "path:../..";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    hello = {
      url = "path:../hello-app";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = inputs: {
    jacquard = inputs.jacquard.lib.mkDeployments {
      inherit inputs;
      root = ./.;
    };
  };
}
