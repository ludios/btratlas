# btratlas

btratlas shows a whole btrfs filesystem as a map in the terminal: which places on the disk hold metadata, data or nothing, and what the data there is like. It keeps its scans, so that `<` and `>` step through what the filesystem was like before.

This is the design. README.md is the documentation for users.

## Goals

- A scan is fast: it takes seconds. It reads the metadata, as much of it as there is time for, and hardly any data.
- The map teaches how btrfs works: chunks, trees, copy on write, shared extents.
- The map shows things about a real filesystem that no other tool shows.
- Scans are kept, and going from one to the next keeps the place on the map.

Decided by the user on 2026-12-25: the map is in the terminal, with a mouse, and not in a browser; scans never hold file names or paths. The viewer shows them only for the newest scan, by looking them up in the filesystem as it is now.

## Words

btrfs's own: a *chunk* is a range of logical addresses, usually 1 GiB, that btrfs placed on one or more devices. A chunk and its *block group* are the same range: the chunk says where it is on the devices, and the block group how much of it is used. An *extent* is a range within a chunk that was allocated at once: a piece of a file's data, or one block of a btree. A *generation* is the number of the transaction that wrote something.

btratlas's own: a *square* is the smallest thing on the map. A *tile* is a larger square made of them, which usually has one chunk.

## What a scan reads

btratlas reads the btrees straight from the devices, around the page cache, instead of asking the kernel through ioctls. That works on a mounted filesystem, on one that isn't mounted, and on an image file. What it sees is the last transaction that btrfs finished: up to 30 s old, and without what was only synced to the log trees since. Measured on a desktop's busy NVMe SSD with dm-crypt (1.9 TB, 685 GB of data in 8.7 million extents, 33 million files):

| What | Tells | Size | Time |
|---|---|---|---|
| Superblock, chunk tree, root tree | where chunks are on the devices; the trees | 0.2 MB | 4 ms |
| Every block of every tree that isn't a leaf | each leaf's place, tree, generation and first key; how many snapshots share it | 0.1 GB | 0.3 s |
| Block group tree, free space tree | how much of each chunk is used, and exactly which parts are free | 4 MB | 3 ms |
| Extent tree | every extent: its place, length, generation and references | 1.4 GB | 0.9 s |
| Checksum tree | data without checksums, sectors that are all zeros, extents with the same contents (as far as their checksums tell) | 0.8 GB | 0.5 s |
| Leaves of files' trees that refer to data | how each extent is compressed, and the parts of it that no file uses any more | 9.8 GB | 5 s |
| 2000 leaves at random | which types of items the metadata consists of | 32 MB | 20 ms |
| 16 KiB of extents that aren't compressed | entropy, and how much zstd would save | as time allows | 37,000 a second at best |

The first three rows are always read whole, even if that takes longer than the time limit (`--seconds`, 5 by default). The others are read in this order, each in random order, until a part of the limit is over: the extent tree until 40%, the checksum tree until 60%, the files' leaves until 75%, the random leaves until 80%, and the samples until the end. So what a first scan read is a fair sample of the tree's leaves. What wasn't reached is shown as unknown, never as zero; that includes places that are neither free nor in an extent that was read.

Older filesystems can lack two of the trees. Without a block group tree, the block groups are in the extent tree, and btratlas reads the leaves that have them. Without a free space tree, what is free is what no extent has, so then the extent tree is read whole too.

mkfs.btrfs makes temporary chunks at 1 MiB, 5 MiB and 13 MiB, and then deletes those that don't have the profile that the user wants. Versions before 6.16.1 leave the free space of the deleted chunks in the free space tree. The kernel doesn't notice, because it looks up the free space of each block group that exists. (Linux 7.0 and later delete what is left from before the first chunk, when they mount the filesystem for writing.) btratlas reads the whole tree, and leaves out free space that is in no chunk, also if it is between chunks: with `-m single -d dup`, only the chunk at 13 MiB is deleted.

**Reading a filesystem that changes.** btrfs never overwrites a tree block that the last superblock leads to; it reuses a freed one only after a later superblock was written. Each pointer in a tree has the generation of the block that it points to. btratlas compares it, the block's address, level, UUID and checksum, so it notices a reused block. If a copy of a block is wrong or can't be read, btratlas reads the other copies. If all are wrong, and the block belongs to the first three rows, the scan starts again if there is a newer superblock by then, up to four times; otherwise the filesystem is damaged, and the scan fails. If the block is a leaf of the others, what it would have told is unknown. So is what lies below a block of a subvolume that is being deleted, because btrfs frees those blocks bit by bit.

Samples of data can't be checked like that. If an extent is freed during a scan, and its place is written again within the same seconds, its sample is of the wrong data.

**Taking over from the last scan.** Data with checksums is only ever written to new extents, so an extent with the same address, length and generation as in the last scan has the same contents. The scan takes over how such an extent is compressed and what its sample showed, and spends its time on what is unknown. So later scans usually know more: on the desktop above, all compression was known after two scans of 5 s. Some things can change under an extent, and aren't taken over:

- which parts of it files use, unless the extent tree counts as many references as when that was last read, and the leaf that has them wasn't written since (if several leaves refer to an extent, its unused parts stay unknown);
- the contents of data without checksums, which can be written in place;
- whether preallocated space was written to.

If a filesystem was copied or rolled back, and both histories were scanned on the same machine, an extent of one can be taken for an extent of the other. btratlas doesn't notice that.

**Refused**, with an error that says why: zoned filesystems, and those with the extent tree v2, the RAID stripe tree, the remap tree, or any feature that btratlas doesn't know; and those that `btrfstune` is converting.

## Scan files

A scan is one file, `/var/lib/btratlas/FSID/TIME.scan`, or `~/.local/state/btratlas/FSID/TIME.scan` if the user isn't root (or in `$XDG_STATE_HOME`), readable by that user only. It has every free range and every extent that the scan read, not a summary of them, so an old scan can be zoomed like a new one. The numbers of each chunk's extents are in columns, which are compressed together with zstd. The file begins with an outline (devices, chunks with how much of each is used, trees), which can be read alone; the extents of each chunk follow. It also has the version of its format, and is written under another name until it is complete. For the desktop above that is about 20 MB per scan.

Each file stands alone: deleting one never harms another. (Rejected: storing each chunk once under its hash, shared by the scans in which it is the same. In an hour, a third of the desktop's chunks change, so that would save about two thirds, but it needs a garbage collector, and copying a scan elsewhere is no longer copying a file.)

After a scan, `btratlas scan` deletes the scans that it no longer needs: it keeps all of the last 2 days, then the first of each day for 60 days, then the first of each week. `--output` writes the scan to that file only, and doesn't delete any others; it refuses to replace a device, or a file that isn't a scan.

## Commands

	btratlas scan [--seconds N] [--output FILE] [PATH...]
	btratlas [PATH...]

PATH is a directory on a mounted btrfs filesystem (`/` by default), or a device, or all devices or image files of a filesystem that isn't mounted. `btratlas` opens the viewer on the filesystem's scans; it makes one first if there are none. PATH can also be files that `btratlas scan` wrote, for a look at scans from another machine.

`docs/btratlas.service` and `docs/btratlas.timer` scan once an hour, and so does the NixOS module `docs/btratlas.nix`.

## The map

The map has one of two address spaces, and `v` switches:

- **Devices**: each device from its first byte to its last, one after the other. A chunk with the profile DUP or RAID1 is there twice.
- **Logical**: the chunks in the order of their logical addresses, each once. That is the order in which they were allocated, because btrfs puts each new chunk after the last one. (If the last chunk is deleted, the next one gets its address. So the same address in two scans can be of two chunks.)

The space is cut into tiles, which fill the map in rows. A tile is 1 GiB on most filesystems. On devices, the tiles begin where most chunks do, so nearly every chunk has a tile of its own (on the desktop above, 684 of 733). All scans that are there decide together where tiles begin and how large they are, so going to another scan moves nothing. If there are more tiles than pixels, the tiles of the devices are four times as large, or more. In the logical space, each chunk begins a new tile, and a longer one continues in the next. The end of a tile that has no addresses is empty.

Inside a tile, the addresses follow a Hilbert curve: it goes through all squares of the tile without a jump, so extents that are neighbors on the disk are neighbors on the map. It has another property that makes zooming work: with twice the squares in each direction, each square is replaced by four that share its addresses. So zooming in enlarges the picture and adds detail, and nothing moves elsewhere. The closest zoom has a square for each of the filesystem's sectors, which have 4 KiB on nearly all filesystems.

(Rejected: rows of addresses, as `dimmscrub watch` has. Astra 6.3 and Gemini 4 Neon, two models that were asked for ideas, both preferred them, at least for a map that is zoomed in, because one can read addresses and lengths off them. But there, each zoom puts every address elsewhere on the screen, and one chunk of a large disk is a line one pixel high. The panel tells addresses and lengths.)

A square has the average color of its sectors, as an average of light and not of the numbers that sRGB has for it. So one rule covers every zoom: a zoomed-out map is a blurred zoomed-in one. A tile is rarely a power of two of pixels wide, so there can be up to twice as many squares as pixels in each direction, and then a pixel is the average of the squares that it covers.

The map is drawn with sixels where the terminal has them, with pixels that are 1, 2, 3, 4 or 6 of the terminal's wide, and otherwise with half blocks: two pixels of the map to a character. `p` goes through these and is remembered, in `~/.config/btratlas/pixels`. The map keeps its place, and about its size, when they change or the terminal does.

## Colorings

A coloring puts each sector in one of about ten classes. The legend in the panel lists the classes, with how many bytes each has, so it is also a histogram.

| Key | Coloring | Classes |
|---|---|---|
| `1` | Kind | data, data without checksums, preallocated, metadata by tree; free space in chunks, space in no chunk, superblocks, parity |
| `2` | Fullness | the chunk's fullness, in tenths; and the chunks that `btrfs balance start -dusage=N -musage=N` would pick, where `[` and `]` change N. The panel says for each N how many chunks that is and how many bytes they hold, which a balance would have to write again (twice, for chunks with two copies) |
| `3` | Free space | free ranges by length: a chunk that only has short ones can only take small extents. Also small extents between two free ranges that would be a long one without them |
| `4` | Extent size | by length, with limits at 128 KiB and 8 MiB, where btrfs's size classes for block groups have them |
| `5` | Age | by the time since the extent was written |
| `6` | Changes | since the previous scan: written where space was free, written where another extent was, freed, used from more places than before or from fewer, unchanged. A write in place, to data without checksums, doesn't show |
| `7` | Compression | the compressed size as a share of the original; and for what isn't compressed, how much zstd would save |
| `8` | Entropy | bits per byte of the extent's sample |
| `9` | Sharing | from how many places the extent is used: each reference to it, times the number of snapshots that share the tree block with the reference |
| `0` | Waste | copies of another extent, parts of extents that no file uses any more, sectors of zeros. Where in the extent these are isn't stored, only how much there is, so they are drawn at its end and its start |
| `o` | Owner | the subvolume or tree that the extent's first reference is from |
| `t` | Tree order | metadata by its place in its tree: smooth where neighbors in the tree are neighbors on the disk, and noise where reading the tree in order means seeking |

The panel says "about" with a time that comes from a generation. A generation becomes a time through the inodes in the leaves that were read: each has the generation and the time at which it was created.

## Pointing at things

On a terminal with 100 columns or more, the panel is to the left of the map, and otherwise under it.

A click selects a place in the square under the mouse: the first one of the extent that has the most of the square. The panel shows which classes the square's sectors have, as its color is only their average; its device and logical address; its chunk (profile, fullness, number of extents, longest free range); and its extent: length, age, references, compression, samples, dead parts, tree and level. The other copies of the place (DUP, RAID1, RAID10) are marked on the map too. What a place doesn't have, such as an extent where it is free, the panel leaves out.

If the newest scan is shown, and btratlas can read the devices, the panel also names files, which it looks up in the trees once the user has done nothing for 0.2 s:

- All files that use the extent, up to 20. The extent's references name the subvolume that wrote them, or a leaf that several subvolumes share, but not the snapshots that have the same leaf. So btratlas tries each file's inode in every subvolume.
- A table of the files that have the most of the square, if it has more than one extent. A thread looks the extents up one after the other, those with the most of the square first, up to 2000, and stops when the user selects another square. If something can't be read, it opens the filesystem again, up to twice: blocks that were in use when it opened the filesystem can be overwritten while it changes. An extent that several files share counts for one of them.

Files can be renamed later, so Ctrl-L looks them up again. An extent that isn't there any more, by its length and generation, is listed as gone since the scan. Control characters in names are escaped.

The arrow keys move the selection by a square, and the map with it when it reaches the edge. The wheel zooms at the mouse, `+` and `-` at the selection, dragging moves the map, and `Home` shows all of it. Everything that the mouse does has a key, except choosing any place at once.

## Scans over time

`<` and `>` go to the previous and the next scan. The part of the map that is shown, the selection and the coloring stay the same. The first line has a bar for each scan, between the least and the most that was used in the scans that it shows, which it also tells as numbers; a click on it goes there. If there are more scans than there is room for, it shows those around the current one. The viewer finds new scans within 10 s, and goes to them if it was showing the newest one.

In the logical space, chunks that only other scans have keep an empty tile, so that the other tiles don't move.

## Other pages

- `i`: the trees: size, levels, how full their leaves are, how often the next leaf in key order is close on the disk, and which items they consist of.
- `?`: for the coloring that is shown, what it means and what btrfs does there; and the keys.

## Tests

- Unit tests for the on-disk format, the Hilbert curve, the scan file and the colorings.
- Tests on images that `mkfs.btrfs --rootdir` makes, without root: with each checksum type, node size, sector size and compression, without the trees that older filesystems lack, and with free space added that is in no chunk, as older versions of mkfs.btrfs left it.
- `tests/loop HOST`, as root on a machine for testing: makes filesystems on loop devices with every RAID profile, snapshots, reflinks, overwrites and deletions. Each sector of the files says which one it is, so the tests know what has to be where, in every copy. They also compare the used bytes, and those kept for superblocks, with what the kernel says in `/sys/fs/btrfs`.
- In a scan that read the whole extent tree, extents, free space and superblocks must fill each chunk exactly, and the extents must add up to the used bytes in its block group item. If they don't, the scan says so.

## Not planned

- A per-block map of what was discarded: btrfs doesn't store it.
- Changing anything on the filesystem, such as starting a balance.
- Saying how much space a balance would free: that depends on where the kernel puts what it moves.
- Reading what is missing on RAID5 and RAID6 from the parity.
- Another color for places that didn't exist yet in an older scan, because a device was added or made larger since: they have the color of space in no chunk.
- A map of the logical addresses for more chunks than the terminal has pixels: it doesn't show the last ones until it is zoomed in.

## Ideas for later

They are in `ai-notes/Ideas for later.md`.
