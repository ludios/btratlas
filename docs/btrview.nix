# NixOS module: installs btrview, and scans the filesystem at / every hour. Usage: imports = [ ./btrview/docs/btrview.nix ];
{ pkgs, lib, ... }:
let
  btrview = pkgs.rustPlatform.buildRustPackage {
    pname = "btrview";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [ ../src ../Cargo.toml ../Cargo.lock ];
    };
    cargoLock.lockFile = ../Cargo.lock;
    # The tests make images with mkfs.btrfs.
    nativeCheckInputs = [ pkgs.btrfs-progs ];
    meta.license = lib.licenses.cc0;
    meta.mainProgram = "btrview";
  };
in
{
  environment.systemPackages = [ btrview ];

  systemd.services.btrview = {
    description = "Scan a btrfs filesystem for btrview";
    startAt = "hourly";
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${lib.getExe btrview} scan /";
      Nice = 10;
      IOSchedulingClass = "idle";
    };
  };
  systemd.timers.btrview.timerConfig.RandomizedDelaySec = "5min";
}
