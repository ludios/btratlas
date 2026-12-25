aclank is a desktop that is used for builds: btrfs on dm-crypt on one NVMe SSD, 1.9 TB, single data and DUP metadata, mounted with `compress=zstd:3`. Scanned hourly since 2026-12-25. From the scans of 14:00 and 15:00 that day:

- 711 GB used by 10.6 million extents: data 680 of 699 GB in chunks, metadata 31.1 of 44.0 GB (stored twice). 1.12 TB are in no chunk.
- 565 GB aren't compressed, and zstd would save about 96 GB of them, judging by 308,103 samples of 16 KiB. 116 GB are.
- 27.3 GB are copies of other extents (by their checksums), such as builds of the same package in /nix/store. 5.06 GB are parts of extents that no file uses any more. 766 MB are zeros.
- The free 31.7 GB in chunks are in small pieces: 11.9 GB in ranges of up to 128 KiB, 5.84 GB in ranges of over 64 MiB.
- The top-level subvolume's tree has 28.7 GB, in leaves that are 84% full. For 54% of them, the next one is within 1 MiB after it on the disk.
- In the hour, 14.0 GB were freed, and 8.42 GB written, of which 3.68 GB went where something else had been. `-dusage=50` picked 2 chunks before it and 7 after it, `-musage=50` 3 and 8.
- A scan of 5 s read 9.6 GB, took 20 s of CPU time and up to 1.7 GB of memory, and made a file of 22.5 MB. It reached all extents, all checksums, and all files' leaves that weren't known from the scan before.

About btrfs, from these scans and the tests:

- `compress=zstd` leaves much uncompressed that zstd would shrink. `btrfs_run_delalloc_range` asks `btrfs_compress_heuristic` once for a whole range of up to 128 MiB, and that only samples the range's first 128 KiB, and refuses it if the entropy is at least 80% of 8 bits (or if 200 or more byte values make up 90% of the sample). Read in v6.18's `fs/btrfs/{inode,compression}.c`, and seen in a `libstyle-*.rlib` of 549 MB: its first 128 KiB have 87%, and its first 54 MB are one uncompressed extent, though 414 of its 434 pieces of 128 KiB would have passed the same test; all that comes after is compressed. The files that were looked at don't have the flag for files that didn't shrink (`m` in `lsattr`). Of what zstd would save in the sampled extents, 42 GB are in those with an entropy of 80% or more, and 47 GB in those with less. The files that were looked at were build outputs of Rust and Firefox. `compress-force=zstd` would decide for each 128 KiB instead, at the price of shorter extents, and so of more metadata.
- The free space tree lists the places of the superblock's copies as free. The kernel subtracts them when it loads a block group (`exclude_super_stripes`), so everything that reads the tree has to do so too. On RAID5 and RAID6, it leaves out the whole row of stripes. `/sys/fs/btrfs/UUID/allocation/*/bytes_readonly` has the sum, which `tests/loop` compares.
- An extent's references name the subvolume that wrote them, or a leaf that several subvolumes share, but never the snapshots. So finding all files that use an extent means trying the same inode in every subvolume.
- A deleted snapshot stays in the trees until the kernel's cleaner has run, which only happens at a commit: with `commit=300`, `btrfs subvolume sync` waited 5 minutes.
