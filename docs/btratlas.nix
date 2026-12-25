# NixOS module: installs btratlas, and scans the filesystem at / every hour. Usage: imports = [ ./btratlas/docs/btratlas.nix ];
{ pkgs, lib, ... }:
let
  btratlas = pkgs.rustPlatform.buildRustPackage {
    pname = "btratlas";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [ ../src ../Cargo.toml ../Cargo.lock ];
    };
    cargoLock.lockFile = ../Cargo.lock;
    # nixpkgs has the crate zstd-sys use this zstd instead of compiling its own.
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.zstd ];
    # The tests make images with mkfs.btrfs.
    nativeCheckInputs = [ pkgs.btrfs-progs ];
    meta.license = lib.licenses.cc0;
    meta.mainProgram = "btratlas";
  };
in
{
  environment.systemPackages = [ btratlas ];

  systemd.services.btratlas = {
    description = "Scan a btrfs filesystem for btratlas";
    startAt = "hourly";
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${lib.getExe btratlas} scan /";
      Nice = 10;
      IOSchedulingClass = "idle";
    };
  };
  systemd.timers.btratlas.timerConfig.RandomizedDelaySec = "5min";
}
