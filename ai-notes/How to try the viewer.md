`tests/loop root@HOST` only tests the scanner and the lookup of files. To see the map with sixels, without a terminal that has them, `tools/screenshot` runs any command in xterm on an Xvfb and takes a PNG; on NixOS, `import` is in the package imagemagick, which may not be on the PATH. `tools/demo` makes a filesystem of made-up files that look aged, which README's pictures are of: 146x46 characters, cropped to 1286x880, then `pngquant --speed 1 --strip`. If the layout changes, take them again, and rewrite their alt texts.

- `docs/map.png`: `End`, then a click on an extent with a file.
- `docs/changes.png`: `6`, then a click on an extent of `machine.img`, in the last scan. The file is overwritten at random places in each round, so its extents are used from more or fewer places than before.

Pictures in the repository are never of a real filesystem: even without names, they say much about the machine.

The viewer without sixels: `script -qec 'stty cols 80 rows 40; btrview FILE.scan' /dev/null`, or xterm without `-ti vt340`.

`cargo build --release` takes about a minute because of `lto`. While working on something, this takes a few seconds: `CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_RELEASE_INCREMENTAL=true CARGO_TARGET_DIR=/tmp/btrview-quick cargo build --release`.
