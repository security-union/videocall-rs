# videocall-rs — native Nix entry point (no flakes).
#
#   nix-shell                                 -> default dev shell
#   nix-build -A packages.websocket-server    -> one service binary (static Linux musl,
#                                                also on macOS: a cross build)
#   nix-build release.nix -A images.…         -> Docker images (see release.nix)
#   imports = [ ./module.nix ];               -> NixOS module services.videocall
#
# Inputs are pinned by nixtamal (nix/tamal/); see docs/nix-architecture.md.
{ inputs ? import ./nix/tamal { }
, system ? builtins.currentSystem
, gitSha ? "unknown"
, gitBranch ? "nix"
, buildTimestamp ? "unknown"
}:
let
  p = import ./nix/pkgs.nix { inherit inputs system; };
  rust = import ./nix/rust.nix { inherit p; };
  packages = import ./nix/packages.nix {
    inherit p rust inputs gitSha gitBranch buildTimestamp;
  };
  images = import ./nix/images { inherit p packages; };
  stacks = import ./nix/dev-stack.nix { inherit p packages; };
  inherit (stacks) devStack e2eStack;
  shells = import ./nix/shells.nix { inherit p rust devStack e2eStack packages; };
  # NixOS VM tests (Linux only, need KVM): nix-build release.nix -A tests.<name>
  tests = {
    cli-device-enrollment = import ./nix/tests/cli-device-enrollment.nix { inherit p packages; };
    single-box = import ./nix/tests/single-box.nix { inherit p; };
  };
in
{
  inherit shells packages images tests devStack e2eStack;
  # NixOS module: services.videocall (docs/SELF_HOSTING_NIXOS.md)
  nixosModules.default = ./nix/module.nix;
  inherit (p) pkgs pkgsLinux pkgsLinuxStatic muslTarget;
}
