# btratlas

btratlas shows a whole [btrfs](https://btrfs.readthedocs.io/en/latest/Introduction.html) filesystem as a map in the terminal: where on the disk its metadata, its data and its free space are, and what is at any place that you click. A scan takes about 5 seconds, also on a disk of several terabytes, because it reads metadata and hardly any data. btratlas keeps the scans, so that you can step through what the filesystem was like before.

These pictures are of a filesystem that was made up for them:

![A map of a 15 GB filesystem, with a panel to the left of it. The map is a grid of large squares, which are chunks. Most are blue, which is data, with dark gray holes, which is free space in chunks. One has the orange, yellow and green of metadata. The last row is nearly black, because no chunk is there. The panel has a legend with the size of each kind, and says of the selected place that it has an extent of 4.9 MiB, written about 9 seconds before the scan, whose data can't be compressed, and which the file home/photos/2022/0053.jpg uses.](docs/map.png)

What changed since the scan before:

![The same map in other colors: green is where something was written since the scan before, red where something was freed, and purple where an extent is used from fewer places than before. The panel says that 1.57 GB were written or replaced, and 1.75 GB freed.](docs/changes.png)

## Words

These are btrfs's own; the pages behind `?` in btratlas explain more of them.

- btrfs gives out the space of its devices in *chunks*, which usually have 1 GiB. A chunk is for data or for metadata, and is stored once, or in several copies on one device or on several.
- In a chunk, btrfs allocates *extents*. An extent is a piece of a file's data, or a block of metadata. Files and snapshots can share an extent.
- btrfs doesn't write over data in place, unless a file has the attribute "no copy on write". It writes what changed to a new extent, and frees an old one once nothing uses any part of it.

## Requirements

- Linux, and root, because btratlas reads the filesystem's devices directly. It never writes to them.
- A terminal with 24-bit color. The map is sharper in one that can show [sixels](https://en.wikipedia.org/wiki/Sixel), such as foot, Konsole, or `xterm -ti vt340`.
- Memory for a scan and for the viewer: a scan of a filesystem with 10 million extents took 1.7 GB.

btratlas refuses filesystems with a feature that it doesn't know, and those that are on zoned devices.

## Running

	cargo build --release
	sudo cp target/release/btratlas /usr/local/bin/
	sudo btratlas /

`btratlas` takes a directory on a mounted btrfs filesystem, `/` if you don't name one. If there are no scans of the filesystem yet, it makes one, and then it shows the newest. `sudo btratlas scan /` makes another one, and an open viewer shows it about 10 seconds later. For a filesystem that isn't mounted, name all of its devices or image files instead of a directory.

To scan every hour, install the timer, after setting the path of your filesystem in the service:

	sudo cp docs/btratlas.service docs/btratlas.timer /etc/systemd/system/
	sudo systemctl daemon-reload
	sudo systemctl enable --now btratlas.timer

On NixOS, import [docs/btratlas.nix](docs/btratlas.nix) instead.

## Reading the map

Each large square is a *tile*, which usually has one chunk. Inside a tile, places that are neighbors on the disk are neighbors on the map, but they don't go from left to right: they follow a [curve](https://en.wikipedia.org/wiki/Hilbert_curve) that folds a line into a square, so one long extent is a compact patch. Where a pixel has several kinds of things, it has the average of their colors.

Click a place to see what is there: its chunk, its extent, and the files that use the extent. The wheel zooms, and dragging moves the map. The file names come from the filesystem as it is now, so only the newest scan has them.

The number keys, `o` and `t` switch between *colorings*, or click on their names:

| Key | Coloring | What it shows |
|---|---|---|
| `1` | Kind | data, metadata by what it is for, free space in chunks, and space in no chunk |
| `2` | Fullness | how full each chunk is, and what `btrfs balance` would move with `-dusage=N -musage=N` |
| `3` | Free space | whether free space is in long pieces or in short ones |
| `4` | Extent size | how long the extents are |
| `5` | Age | when each extent was written |
| `6` | Changes | what was written and freed since the scan before |
| `7` | Compression | how well data is compressed, or what zstd would save if it isn't |
| `8` | Entropy | how random the data is |
| `9` | Sharing | how many files and snapshots use each extent |
| `0` | Waste | copies of the same data, parts of extents that no file uses any more, and zeros |
| `o` | Owner | which subvolume an extent is from |
| `t` | Tree order | whether reading the metadata in order would mean seeking |

`?` explains the coloring that is shown, and what btrfs does there. It also lists all keys; the most useful others are:

- `<` and `>` go to the scan before and the scan after. The map stays in place.
- `v` switches between the map of the devices and that of btrfs's logical addresses, which has each chunk only once.
- `i` lists the btrees that the metadata consists of.
- `p` changes the size of the map's pixels.

## What a scan knows

A scan takes about as long as `--seconds` says, 5 by default. It always finds where chunks and free space are. On a large filesystem, the time may not be enough to read about all extents, so what the scan didn't get to is shown as "not read by the scan". Entropy, and what zstd would save, are estimates from 16 KiB at a random place in each extent. A later scan takes over what the last one found out about extents that are still there, so the scans know more over time.

Scans are in `/var/lib/btratlas` (or in `~/.local/state/btratlas`, if you aren't root), in files that only you can read, of about 2 bytes for each extent. They don't have any names of files. btratlas keeps all scans of the last 2 days, then one for each day, and after 60 days one for each week.

Copies of data are found by their checksums, so btratlas doesn't find those that are compressed differently, or that have no checksums.

## Development

[SPEC.md](SPEC.md) has the design. `cargo test` runs the tests that don't need root, which make images with `mkfs.btrfs`. `tests/loop root@HOST` runs those on filesystems that the kernel of another machine mounts.
