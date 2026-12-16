# TODO: Use a flake with flake-compat, add rust toolchain once 1.93 is in nixpkgs
{pkgs ? import <nixpkgs> {}}:
pkgs.mkShell {
  nativeBuildInputs = [
    pkgs.pkg-config
    pkgs.rustPlatform.bindgenHook
  ];

  buildInputs = [
    pkgs.wlr-randr

    pkgs.pulseaudio
    pkgs.libpulseaudio
  ];
}
