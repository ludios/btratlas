# Ideas for later

Astra 6.3 and Gemini 4 Neon were asked for ideas on 2026-12-25, before there was any code. These are the ones that btratlas doesn't have; what it has, and what was rejected, is in SPEC.md. (A) and (N) say whose idea it was.

## Over time

- Turnover: color each place by how often its occupant changed over all scans, and each extent by the first scan that has it (A). An old population that hardly moves, between places that change all the time, would show well. Between two scans a place can be used more than once, so the number is the least that it can be.
- Pin a scan, so that Changes compares with that one and not with the one before (A, N). Also good for before and after a balance.
- When the selected place has another extent in this scan, say so, and what was there before (A).
- The history of chunks: outline those that are new, gone or moved since the last scan, and draw how much space each profile had over time (A). That would tell whether btrfs allocates new chunks while old ones have room, and how long a new chunk stays nearly empty.
- How much metadata is written again for how much data (A): compare the turnover of the two between scans.
- Which blocks of trees change between scans, by tree and level (A). It doesn't need any leaves, only what every scan reads first. It says how much a scan can take over from the last one, which on aclank differs a lot: 13,683 leaves of files' trees had to be read at 15:00, and 597,075 at 16:00.

## Snapshots and sharing

- Which space only a chosen set of snapshots holds on to: the blocks of trees that no other root reaches, and the extents that only leaves among them refer to (A). That needs all leaves of files' trees. It isn't exactly what deleting them would free.
- Color metadata by two chosen subvolumes: only in the first, in both, only in the second; or a subvolume against all of its snapshots (A). It doesn't need any leaves: pass two bits down from the roots.
- A class for the blocks of subvolumes that are being deleted, to see whether the kernel's cleaner is stuck (N). A root item with 0 references has `drop_progress` and `drop_level`, which say how far the kernel is; what lies before that can be freed already, so don't go there.
- Parts of extents with the same contents: look for the same 16 checksums in a row (A). Waste only finds whole extents. The checksums are of what is stored, so compressed data only matches where the whole stream is the same; and with CRC32C, equal checksums aren't proof.
- Mark extents with so many references that they are stored outside of the extent's own item, and warn about chunks with many of them in Fullness: a balance has to change every reference, so such a chunk is few bytes but much work (N).

## Space

- Choose a length S, and see how much of the free space can take extents of that length: `sum(floor(range / S)) * S` for each chunk (A). Free space only has classes by length.
- The mix of size classes (up to 128 KiB, up to 8 MiB, longer) in each chunk, and how many chunks are mostly of one class, next to how many the kernel has in each class according to `size_classes` in sysfs, which doesn't say which chunks those are (A, N). Do extents of 128 KiB, which compression makes, end up apart from long ones?
- On several devices: the space in no chunk that can't become one, because the profile needs room on another device too (A, N).
- How scattered each file is: the jumps between its extents (A).

## Metadata

- Color leaves by how full they are, by which type of item takes the most space in each, and by how much of each is the contents of small files (A, N). The page of trees only has the average of 2000 random leaves. On aclank there are 20.6 million files whose contents are in the metadata, which is stored twice there.
- Color each leaf by the distance to the next one in key order (A, N). Tree order colors it by its place in the tree instead. For a selected leaf, mark the ones before and after it, and its parent (A).
- The log trees, which have what was synced since the last transaction (A, N). Their generation is the superblock's + 1, and the extent tree doesn't count their blocks.

## The kernel's counters

- From `/sys/fs/btrfs/UUID`, stored with each scan: queued discards, automatic reclaim, reservations (A, N). They are for the whole filesystem, so they belong in the panel and not on the map.

## The viewer

- Few but interesting sectors are lost in a square's average color, such as 1% that is used from a thousand places. Mark such squares (A).
- Go to an address that the user types; jump to the next extent; double-click to fit an extent or chunk to the map (A); go back to the last zoom (N).
- For a place with parity, mark the data that it is made of, and the other way round (A, N).
- `btratlas scan --json`: a summary for other programs (N).

## The scanner

- Read the leaves that tell most first (N): the extent tree says in which file and where in it an extent is used, and the blocks above the leaves, which are in memory, say which leaf has that place. So the scan could begin with the largest extents of each chunk. Now the leaves are read at random, so an extent that several leaves refer to is more likely to be known than others, and what isn't known yet can differ from what is (A). It matters whenever a scan can't read all that it wants to.
- Hard disks: read leaves in the order of their places, one part of the disk in each scan, and with fewer reads at once (A, N). Reading at random is made for SSDs; nobody has tried btratlas on a hard disk.
- Notice that a filesystem was copied or rolled back, and begin another series of scans (A).
- Keep what each block of a tree said, and not only what is known of each extent (A). Most leaves are the same in the next scan, so everything about files could be exact in each one, also the dead parts of extents that several leaves refer to. It would be another format and much more code; Astra's own argument against it is that the viewer always asks by place, which the present format is good at.

## Filesystems that are refused now

- Zoned (N): the superblocks are in a log in zones of their own, and what is at 64 KiB can be old. What was freed can't be used again before its zone is reset.
- The RAID stripe tree (N): the tree with the ID 12 has the devices' addresses of data in chunks of some profiles (`RAID_STRIPE_KEY`, 230), instead of the chunk's arithmetic.
- The remap tree, experimental since Linux 7.0 (A, N): the superblock has its root; `REMAP_KEY` (235) and `IDENTITY_REMAP_KEY` (234) translate logical addresses before the chunk tree does, and one range can become several. Block group items are longer (36 bytes).
