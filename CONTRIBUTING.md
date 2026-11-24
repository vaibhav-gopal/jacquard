# Contributing

Pull requests are welcome: fixes, manifests that don't validate but should,
features the Clan service is missing, documentation. For anything large,
open an issue first so we can agree on the shape before you write it.

## Before you send a change

Run the checks the project runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

If you touched anything under `nix/` or `examples/`, run the Nix tests too
(Linux with Nix, or NixOS-WSL on Windows):

```sh
nix flake check -L                     # manifest, ports, renderers, the Clan service
nix flake check ./nix/tests/clan -L    # the Clan service inside a minimal clan
```

A change comes with tests at the level it touches: the evaluation tests in
`nix/tests/` for the Nix library, Rust unit tests for the CLI. A new manifest
field also needs its validation in `nix/lib/manifest.nix` (unknown fields
are errors) and a line in [DESIGN.md](DESIGN.md).

## Sign-off

Sign off each commit (`git commit -s`) to certify you wrote it or may
submit it ([Developer Certificate of Origin 1.1](https://developercertificate.org/)).
What a contribution is licensed under is in [LICENSE.md](LICENSE.md).

## Where things are

[DESIGN.md](DESIGN.md) explains the manifest, the renderers and the Clan
service, and where each lives in the tree.
