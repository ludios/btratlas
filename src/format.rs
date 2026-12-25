//! btrfs's on-disk format: where the fields are in a superblock, in a block of a btree and in the
//! items of its leaves. Every number on the disk is little-endian. The names of constants are
//! those of Linux's include/uapi/linux/btrfs_tree.h, without BTRFS_.

use blake2::{Blake2b256, Digest};
use sha2::Sha256;
use std::fmt;
use std::ops::Range;
use xxhash_rust::xxh64::xxh64;

/// The largest block that a btree can have.
pub const MAX_NODE_SIZE: usize = 65536;
/// How much of a device the superblock takes, at each of SUPERBLOCKS.
pub const SUPERBLOCK_SIZE: usize = 4096;
/// Where a device's superblocks are. The first is what a mount reads, and the others are copies,
/// on devices that are large enough. Nothing else is ever stored in the 64 KiB from each.
pub const SUPERBLOCKS: [u64; 3] = [64 << 10, 64 << 20, 256 << 30];
/// How much of a chunk is on one device before it goes on on the next, in the profiles that stripe.
pub const STRIPE: u64 = 64 << 10;
/// How much at the start of each device btrfs never allocates.
const RESERVED: u64 = 1 << 20;

/// The ranges of each device that btrfs keeps for itself: its start, and the copies of the superblock. A
/// chunk can be where a copy is, but then doesn't use the place.
pub fn kept_ranges() -> impl Iterator<Item = Range<u64>> {
    std::iter::once(0..RESERVED).chain(SUPERBLOCKS[1..].iter().map(|&start| start..start + STRIPE))
}

/// The IDs of the btrees that btrview names. A subvolume's tree has FS_TREE, or an ID from
/// FIRST_FREE to LAST_FREE.
pub mod tree {
    pub const ROOT: u64 = 1;
    pub const EXTENT: u64 = 2;
    pub const CHUNK: u64 = 3;
    pub const DEV: u64 = 4;
    pub const FS: u64 = 5;
    pub const CSUM: u64 = 7;
    pub const QUOTA: u64 = 8;
    pub const UUID: u64 = 9;
    pub const FREE_SPACE: u64 = 10;
    pub const BLOCK_GROUP: u64 = 11;
    pub const LOG: u64 = -6i64 as u64;
    pub const RELOC: u64 = -8i64 as u64;
    pub const DATA_RELOC: u64 = -9i64 as u64;
    pub const FIRST_FREE: u64 = 256;
    pub const LAST_FREE: u64 = -256i64 as u64;

    /// Whether the tree with this ID holds files.
    pub fn has_files(id: u64) -> bool {
        id == FS || (FIRST_FREE..=LAST_FREE).contains(&id)
    }
}

/// The object in the keys of the checksum tree's items: the only one there is.
pub const CHECKSUMS: u64 = -10i64 as u64;

/// The types of items, which are the middle part of their keys.
pub mod item {
    pub const INODE: u8 = 1;
    pub const INODE_REF: u8 = 12;
    pub const INODE_EXTREF: u8 = 13;
    pub const XATTR: u8 = 24;
    pub const VERITY_DESC: u8 = 36;
    pub const VERITY_MERKLE: u8 = 37;
    pub const ORPHAN: u8 = 48;
    pub const DIR_ITEM: u8 = 84;
    pub const DIR_INDEX: u8 = 96;
    pub const EXTENT_DATA: u8 = 108;
    pub const EXTENT_CSUM: u8 = 128;
    pub const ROOT: u8 = 132;
    pub const ROOT_BACKREF: u8 = 144;
    pub const EXTENT: u8 = 168;
    pub const METADATA: u8 = 169;
    pub const TREE_BLOCK_REF: u8 = 176;
    pub const EXTENT_DATA_REF: u8 = 178;
    pub const SHARED_BLOCK_REF: u8 = 182;
    pub const SHARED_DATA_REF: u8 = 184;
    pub const BLOCK_GROUP: u8 = 192;
    pub const FREE_SPACE_INFO: u8 = 198;
    pub const FREE_SPACE_EXTENT: u8 = 199;
    pub const FREE_SPACE_BITMAP: u8 = 200;
    pub const DEV_EXTENT: u8 = 204;
    pub const DEV: u8 = 216;
    pub const CHUNK: u8 = 228;
}

/// The bits of the superblock's `incompat_flags` that btrview knows how to read past. Not among
/// them are ZONED (bit 12), whose superblocks are elsewhere; and EXTENT_TREE_V2 (13),
/// RAID_STRIPE_TREE (14) and REMAP_TREE (17), with which other trees tell where data is.
const KNOWN_INCOMPAT: u64 = 0xfff | 1 << 16;
/// The bits of the superblock's `flags` that say that btrfstune is changing all blocks, or was
/// interrupted: from CHANGING_FSID to CHANGING_META_CSUM.
const CHANGING: u64 = 1 << 35 | 1 << 36 | 1 << 38 | 1 << 39 | 1 << 40;
/// The bits of `compat_ro_flags` that say that the free space tree exists and is up to date.
const FREE_SPACE_TREE_VALID: u64 = 0b11;
/// The bit of `compat_ro_flags` that says that block group items have a tree of their own.
const BLOCK_GROUP_TREE: u64 = 1 << 3;

pub fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

pub fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn uuid_at(bytes: &[u8], at: usize) -> Uuid {
    Uuid(bytes[at..at + 16].try_into().unwrap())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Uuid(pub [u8; 16]);

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            let dash = if matches!(index, 4 | 6 | 8 | 10) { "-" } else { "" };
            write!(f, "{dash}{byte:02x}")?;
        }
        Ok(())
    }
}

/// The CRC-32C of `bytes`, which is btrfs's default checksum.
pub fn crc32c(bytes: &[u8]) -> u32 {
    /// With the CPU's instruction for it, which every x86-64 CPU since 2008 has.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse4.2")]
    fn fast(bytes: &[u8]) -> u32 {
        use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
        let (words, rest) = bytes.as_chunks::<8>();
        let mut crc = u64::from(!0u32);
        for word in words {
            crc = _mm_crc32_u64(crc, u64::from_le_bytes(*word));
        }
        !rest.iter().fold(crc as u32, |crc, &byte| _mm_crc32_u8(crc, byte))
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        return unsafe { fast(bytes) };
    }
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = crc >> 1 ^ if crc & 1 != 0 { 0x82f63b78 } else { 0 };
        }
    }
    !crc
}

/// How many bytes a checksum of the superblock's `csum_type` has, or None if we don't know that type.
pub fn checksum_size(kind: u16) -> Option<usize> {
    [4, 8, 32, 32].get(usize::from(kind)).copied()
}

/// The checksum of `bytes` as btrfs stores it. `kind` is the superblock's `csum_type`, one that `checksum_size` knows.
pub fn checksum(kind: u16, bytes: &[u8]) -> Vec<u8> {
    match kind {
        0 => crc32c(bytes).to_le_bytes().to_vec(),
        1 => xxh64(bytes, 0).to_le_bytes().to_vec(),
        2 => Sha256::digest(bytes).to_vec(),
        3 => Blake2b256::digest(bytes).to_vec(),
        _ => unreachable!("a superblock with the checksum type {kind} is refused"),
    }
}

/// Whether the checksum at the start of `block`, a superblock or a block of a btree, is that of the
/// rest of it. `kind` is as for `checksum`.
fn checksum_matches(block: &[u8], kind: u16) -> bool {
    block.starts_with(&checksum(kind, &block[32..]))
}

/// Where a block of a btree is, and what its parent (or the superblock, or a root item) says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pointer {
    /// The block's logical address.
    pub address: u64,
    /// The transaction that wrote it.
    pub generation: u64,
    /// 0 for a leaf.
    pub level: u8,
}

/// What a device's superblock says.
#[derive(Clone, Debug)]
pub struct Superblock {
    /// The filesystem's UUID, as every tool shows it.
    pub fsid: Uuid,
    /// The UUID in the blocks of the btrees, which differs from `fsid` after `btrfstune -m`.
    pub metadata_uuid: Uuid,
    pub label: String,
    pub generation: u64,
    pub root_tree: Pointer,
    pub chunk_tree: Pointer,
    pub sector_size: u32,
    pub node_size: u32,
    pub device_count: u64,
    pub checksum_type: u16,
    pub has_free_space_tree: bool,
    pub has_block_group_tree: bool,
    /// The device that this superblock is on.
    pub device: DeviceItem,
    /// The system chunks, as items: the start of each, and its chunk item. The chunk tree is in
    /// them, so they are what the search for everything else begins with.
    pub system_chunks: Vec<(u64, Chunk)>,
}

impl Superblock {
    /// Decode the superblock in `bytes`, which was read at `at` on a device.
    pub fn decode(bytes: &[u8], at: u64) -> Result<Superblock, String> {
        assert_eq!(bytes.len(), SUPERBLOCK_SIZE, "a whole superblock");
        if &bytes[64..72] != b"_BHRfS_M" {
            return Err("it has no btrfs superblock".to_string());
        }
        let checksum_type = u16_at(bytes, 196);
        if checksum_size(checksum_type).is_none() {
            return Err(format!("its checksums are of a type that btrview doesn't know (csum_type {checksum_type})"));
        }
        if !checksum_matches(bytes, checksum_type) {
            return Err("its superblock's checksum is wrong".to_string());
        }
        if u64_at(bytes, 48) != at {
            return Err(format!("its superblock is a copy of the one at {}", u64_at(bytes, 48)));
        }
        let incompat = u64_at(bytes, 188);
        if incompat & !KNOWN_INCOMPAT != 0 {
            return Err(format!("it uses features that btrview doesn't know (incompat_flags {:#x})", incompat & !KNOWN_INCOMPAT));
        }
        if u64_at(bytes, 56) & CHANGING != 0 {
            return Err("btrfstune is converting it, or was interrupted".to_string());
        }
        let sector_size = u32_at(bytes, 144);
        let node_size = u32_at(bytes, 148);
        let sizes = 4096..=MAX_NODE_SIZE as u32;
        if !sizes.contains(&sector_size) || !sizes.contains(&node_size) || !sector_size.is_power_of_two() || !node_size.is_power_of_two() {
            return Err(format!("its superblock has impossible sizes (sectors of {sector_size}, nodes of {node_size})"));
        }
        let generation = u64_at(bytes, 72);
        let fsid = uuid_at(bytes, 32);
        let compat_ro = u64_at(bytes, 180);
        let label = &bytes[299..299 + 256];
        let label = &label[..label.iter().position(|&byte| byte == 0).unwrap_or(label.len())];

        let mut system_chunks = Vec::new();
        let mut array = bytes[811..811 + 2048].get(..u32_at(bytes, 160) as usize).ok_or("its superblock has too many system chunks")?;
        while !array.is_empty() {
            let (key, rest) = array.split_at_checked(17).ok_or("its superblock's system chunks are cut short")?;
            let chunk = Chunk::decode(rest).ok_or("its superblock's system chunks are damaged")?;
            array = &rest[48 + 32 * chunk.stripes.len()..];
            system_chunks.push((u64_at(key, 9), chunk));
        }
        Ok(Superblock {
            fsid,
            metadata_uuid: if incompat & 1 << 10 != 0 { uuid_at(bytes, 571) } else { fsid },
            label: String::from_utf8_lossy(label).into_owned(),
            generation,
            root_tree: Pointer { address: u64_at(bytes, 80), generation, level: bytes[198] },
            chunk_tree: Pointer { address: u64_at(bytes, 88), generation: u64_at(bytes, 164), level: bytes[199] },
            sector_size,
            node_size,
            device_count: u64_at(bytes, 136),
            checksum_type,
            has_free_space_tree: compat_ro & FREE_SPACE_TREE_VALID == FREE_SPACE_TREE_VALID,
            has_block_group_tree: compat_ro & BLOCK_GROUP_TREE != 0,
            device: DeviceItem::decode(&bytes[201..]).expect("a superblock has room for a device item"),
            system_chunks,
        })
    }
}

/// A device, as the chunk tree and the superblock have it.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceItem {
    pub id: u64,
    /// How many bytes of the device btrfs may use.
    pub size: u64,
    pub uuid: Uuid,
}

impl DeviceItem {
    pub fn decode(data: &[u8]) -> Option<DeviceItem> {
        (data.len() >= 98).then(|| DeviceItem { id: u64_at(data, 0), size: u64_at(data, 8), uuid: uuid_at(data, 66) })
    }
}

/// What a block group is for, and how it is spread over the devices: the flags that a chunk and
/// its block group share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Flags(pub u64);

impl Flags {
    pub const DATA: u64 = 1;
    pub const SYSTEM: u64 = 1 << 1;
    pub const METADATA: u64 = 1 << 2;

    pub fn has(self, bits: u64) -> bool {
        self.0 & bits == bits
    }

    /// The name of the profile, as `btrfs` has it.
    pub fn profile(self) -> &'static str {
        const NAMES: [&str; 8] = ["RAID0", "RAID1", "DUP", "RAID10", "RAID5", "RAID6", "RAID1C3", "RAID1C4"];
        let bits = self.0 >> 3 & 0xff;
        if bits == 0 { "single" } else { NAMES[bits.trailing_zeros() as usize] }
    }

    /// What it is for, as `btrfs` has it.
    pub fn purpose(self) -> &'static str {
        match self.0 & 7 {
            Flags::DATA => "Data",
            Flags::METADATA => "Metadata",
            Flags::SYSTEM => "System",
            0b101 => "Data+Metadata",
            _ => "Unknown",
        }
    }
}

/// A chunk: which places on the devices hold a range of logical addresses.
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    /// How many logical bytes it has.
    pub length: u64,
    pub flags: Flags,
    /// The device's ID, and where the chunk's part on it begins, for each part.
    pub stripes: Vec<(u64, u64)>,
}

impl Chunk {
    /// Make a chunk, or None if there can't be one with these numbers, which everything that
    /// computes with chunks relies on.
    pub fn new(length: u64, flags: Flags, stripes: Vec<(u64, u64)>) -> Option<Chunk> {
        let chunk = Chunk { length, flags, stripes };
        let count = chunk.stripes.len();
        let is_possible = count > chunk.parities() && count.is_multiple_of(chunk.mirrors());
        let fits = |&(_, start): &(u64, u64)| start.checked_add(length).is_some();
        // Without stripes, a chunk that btrfs-convert made can end anywhere.
        let is_whole = || length.is_multiple_of(if chunk.is_contiguous() { 4096 } else { chunk.width() * STRIPE });
        (is_possible && length > 0 && is_whole() && chunk.stripes.iter().all(fits)).then_some(chunk)
    }

    /// Decode the chunk item that `data` begins with.
    pub fn decode(data: &[u8]) -> Option<Chunk> {
        if data.len() < 48 || u64_at(data, 16) != STRIPE {
            return None;
        }
        let stripes = data[48..].get(..32 * usize::from(u16_at(data, 44)))?;
        let stripes = stripes.chunks(32).map(|stripe| (u64_at(stripe, 0), u64_at(stripe, 8))).collect();
        Chunk::new(u64_at(data, 0), Flags(u64_at(data, 24)), stripes)
    }

    /// How many of the parts have the same data, in a set of parts that mirror each other.
    fn mirrors(&self) -> usize {
        match self.flags.profile() {
            "RAID1" | "RAID10" => 2,
            "DUP" => 2,
            "RAID1C3" => 3,
            "RAID1C4" => 4,
            _ => 1,
        }
    }

    /// How many of the parts have parity in each row of stripes.
    pub fn parities(&self) -> usize {
        match self.flags.profile() {
            "RAID5" => 1,
            "RAID6" => 2,
            _ => 0,
        }
    }

    /// Over how many parts each row of stripes spreads its data: 1 if the chunk isn't striped.
    pub fn width(&self) -> u64 {
        (self.stripes.len() / self.mirrors() - self.parities()) as u64
    }

    /// Whether each part of the chunk on a device has consecutive logical addresses. The others have stripes, or parity
    /// among the data.
    pub fn is_contiguous(&self) -> bool {
        self.width() == 1 && self.parities() == 0
    }

    /// How many bytes the chunk has on each of its devices.
    pub fn part_length(&self) -> u64 {
        self.length / self.width()
    }

    /// The places on the disk of the logical byte `offset` bytes into the chunk: a device's ID and
    /// an address on it, for each mirror. The bytes after it are there too up to the end of
    /// its 64 KiB stripe.
    pub fn places(&self, offset: u64) -> Vec<(u64, u64)> {
        assert!(offset < self.length, "the byte {offset} is in a chunk of {}", self.length);
        let stripe = offset / STRIPE;
        let row = stripe / self.width();
        let column = (stripe % self.width()) as usize;
        let first = if self.parities() > 0 { (row as usize + column) % self.stripes.len() } else { column * self.mirrors() };
        self.stripes[first..first + self.mirrors()].iter().map(|(device, start)| (*device, start + row * STRIPE + offset % STRIPE)).collect()
    }

    /// The logical ranges, counted from the chunk's start, that it can't use because of `kept_ranges`, in order and
    /// apart from each other.
    pub fn kept(&self) -> Vec<Range<u64>> {
        // Old versions of mkfs.btrfs made a chunk at the very start of a device, and there only the first superblock and what
        // is before it aren't used.
        let start_of_device = 0..SUPERBLOCKS[0] + STRIPE;
        let ranges: Vec<Range<u64>> = std::iter::once(start_of_device).chain(kept_ranges().skip(1)).collect();
        let mut found: Vec<Range<u64>> = Vec::new();
        for (part, &(_, start)) in self.stripes.iter().enumerate() {
            for kept in &ranges {
                let end = kept.end.min(start + self.part_length());
                let mut address = kept.start.max(start);
                while address < end {
                    let next = end.min(start + (address - start + 1).next_multiple_of(STRIPE));
                    if self.parities() > 0 {
                        // The whole row of stripes, whichever of them is there, as btrfs_rmap_block() has it.
                        let row = (address - start) / STRIPE * self.width() * STRIPE;
                        found.push(row..row + self.width() * STRIPE);
                    } else {
                        found.extend(self.logical(part, address - start).map(|logical| logical..logical + next - address));
                    }
                    address = next;
                }
            }
        }
        found.sort_unstable_by_key(|range| range.start);
        // Those of two mirrors can overlap.
        let mut merged: Vec<Range<u64>> = Vec::new();
        for range in found {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        merged
    }

    /// The reverse of `places`: which logical byte, counted from the chunk's start, is `offset`
    /// bytes into the chunk's part number `part`; None if parity is there.
    pub fn logical(&self, part: usize, offset: u64) -> Option<u64> {
        let row = offset / STRIPE;
        let count = self.stripes.len();
        let column = if self.parities() > 0 { (part + count - (row % count as u64) as usize) % count } else { part / self.mirrors() } as u64;
        (column < self.width()).then(|| (row * self.width() + column) * STRIPE + offset % STRIPE)
    }
}

/// A key of a btree, in the order of the tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// What the item is about: an inode's number or an address, for example.
    pub object: u64,
    /// One of `item`.
    pub kind: u8,
    pub offset: u64,
}

impl Key {
    fn at(bytes: &[u8], at: usize) -> Key {
        Key { object: u64_at(bytes, at), kind: bytes[at + 8], offset: u64_at(bytes, at + 9) }
    }
}

/// How many bytes the header of a btree's block takes, and an item's or pointer's place after it.
const HEADER: usize = 101;
const ITEM: usize = 25;
const POINTER: usize = 33;

/// A block of a btree that passed `Block::check`.
#[derive(Clone, Copy)]
pub struct Block<'a>(&'a [u8]);

impl<'a> Block<'a> {
    /// Take `bytes` for the block that `pointer` points to. Fails if that isn't what they are:
    /// because the block was freed and overwritten since the pointer was read, or because of
    /// damage. `superblock` is the filesystem's.
    pub fn check(bytes: &'a [u8], pointer: Pointer, superblock: &Superblock) -> Result<Block<'a>, String> {
        assert_eq!(bytes.len(), superblock.node_size as usize, "a whole block");
        let Pointer { address, generation, level } = pointer;
        if u64_at(bytes, 48) != address || uuid_at(bytes, 32) != superblock.metadata_uuid {
            return Err(format!("no block of a btree is at {address}"));
        }
        if u64_at(bytes, 80) != generation || bytes[100] != level {
            return Err(format!("another block of a btree is at {address}: of generation {} and level {}, not {generation} and {level}", u64_at(bytes, 80), bytes[100]));
        }
        if !checksum_matches(bytes, superblock.checksum_type) {
            return Err(format!("the checksum of the btree's block at {address} is wrong"));
        }
        let block = Block(bytes);
        let count = block.count();
        let fits = if level > 0 {
            count <= (bytes.len() - HEADER) / POINTER
        } else {
            count <= (bytes.len() - HEADER) / ITEM && (0..count).all(|index| {
                let (start, length) = block.data_range(index);
                start.checked_add(length).is_some_and(|end| end <= bytes.len() - HEADER)
            })
        };
        if fits { Ok(block) } else { Err(format!("the btree's block at {address} is damaged")) }
    }

    /// Take `bytes` for a block that `check` accepted before.
    pub fn checked(bytes: &'a [u8]) -> Block<'a> {
        Block(bytes)
    }

    /// How many items or pointers it has.
    pub fn count(self) -> usize {
        u32_at(self.0, 96) as usize
    }

    /// How many of its bytes are used.
    pub fn used(self) -> usize {
        if self.0[100] > 0 {
            return HEADER + self.count() * POINTER;
        }
        HEADER + (0..self.count()).map(|index| ITEM + self.data_range(index).1).sum::<usize>()
    }

    /// Where the data of a leaf's item number `index` begins, from the end of the header, and its
    /// length.
    fn data_range(self, index: usize) -> (usize, usize) {
        let at = HEADER + index * ITEM + 17;
        (u32_at(self.0, at) as usize, u32_at(self.0, at + 4) as usize)
    }

    /// The items of a leaf, in the order of their keys.
    pub fn items(self) -> impl Iterator<Item = (Key, &'a [u8])> {
        assert_eq!(self.0[100], 0, "only leaves have items");
        (0..self.count()).map(move |index| {
            let (start, length) = self.data_range(index);
            (Key::at(self.0, HEADER + index * ITEM), &self.0[HEADER + start..][..length])
        })
    }

    /// The blocks that a node (a block that isn't a leaf) points to, each with the first key in it.
    pub fn pointers(self) -> impl Iterator<Item = (Key, Pointer)> {
        let level = self.0[100].checked_sub(1).expect("leaves have no pointers");
        (0..self.count()).map(move |index| {
            let at = HEADER + index * POINTER;
            (Key::at(self.0, at), Pointer { address: u64_at(self.0, at + 17), generation: u64_at(self.0, at + 25), level })
        })
    }
}

/// An item that says where a tree's root is.
#[derive(Clone, Debug)]
pub struct RootItem {
    pub pointer: Pointer,
    /// How many directory entries point to the subvolume: 0 if it was deleted, and the kernel is
    /// still freeing its tree.
    pub references: u32,
    /// Generations, each with the time at which the tree's item says it was: when the subvolume last
    /// changed, and when it was created.
    pub times: [(u64, u64); 2],
}

impl RootItem {
    pub fn decode(data: &[u8]) -> Option<RootItem> {
        if data.len() < 239 {
            return None;
        }
        // Old kernels wrote an item that ends before the times.
        let times = if data.len() >= 351 { [(u64_at(data, 295), u64_at(data, 327)), (u64_at(data, 303), u64_at(data, 339))] } else { [(0, 0); 2] };
        Some(RootItem {
            pointer: Pointer { address: u64_at(data, 176), generation: u64_at(data, 160), level: data[238] },
            references: u32_at(data, 216),
            times,
        })
    }
}

/// One of the references in an extent's item: who uses the extent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reference {
    /// A block of the tree `root`.
    Tree { root: u64 },
    /// `count` file extents of the inode `inode` in the tree `root`. `offset` is where in the file
    /// the extent's first byte would be, which can wrap around below 0.
    File { root: u64, inode: u64, offset: u64, count: u32 },
    /// The block at `parent` of a btree, which more than one tree may have.
    SharedTree { parent: u64 },
    /// `count` file extents in the leaf at `parent`, which more than one tree may have.
    SharedFile { parent: u64, count: u32 },
}

impl Reference {
    /// Decode the reference of type `kind` whose data `data` begins with, as an item of its own
    /// has it. `offset` is the offset in that item's key.
    pub fn decode(kind: u8, offset: u64, data: &[u8]) -> Option<Reference> {
        match kind {
            item::TREE_BLOCK_REF => Some(Reference::Tree { root: offset }),
            item::SHARED_BLOCK_REF => Some(Reference::SharedTree { parent: offset }),
            item::SHARED_DATA_REF if data.len() >= 4 => Some(Reference::SharedFile { parent: offset, count: u32_at(data, 0) }),
            item::EXTENT_DATA_REF if data.len() >= 28 => Some(Reference::File { root: u64_at(data, 0), inode: u64_at(data, 8), offset: u64_at(data, 16), count: u32_at(data, 24) }),
            _ => None,
        }
    }
}

/// An extent of data or a block of a btree, as the extent tree has it.
#[derive(Clone, Debug)]
pub struct ExtentItem<'a> {
    pub references: u64,
    pub generation: u64,
    /// The level of a block of a btree, or None for data.
    pub level: Option<u8>,
    /// The references that are in the item itself. An extent with many has the others in items
    /// of their own.
    inline: &'a [u8],
}

impl<'a> ExtentItem<'a> {
    /// Decode the item with this key and data, of type EXTENT or METADATA.
    pub fn decode(key: Key, data: &'a [u8]) -> Option<ExtentItem<'a>> {
        const TREE_BLOCK: u64 = 2;
        if data.len() < 24 {
            return None;
        }
        let mut inline = &data[24..];
        let mut level = None;
        if key.kind == item::METADATA {
            level = Some(u8::try_from(key.offset).ok()?);
        } else if u64_at(data, 16) & TREE_BLOCK != 0 {
            // Without the feature "skinny metadata", the level is after the first key of the block.
            level = Some(*inline.get(17)?);
            inline = &inline[18..];
        }
        Some(ExtentItem { references: u64_at(data, 0), generation: u64_at(data, 8), level, inline })
    }

    /// The references that are in the item itself, without EXTENT_OWNER_REF (type 172), which isn't one.
    pub fn inline_references(&self) -> Vec<Reference> {
        let mut found = Vec::new();
        let mut rest = self.inline;
        while rest.len() >= 9 {
            let kind = rest[0];
            // EXTENT_DATA_REF is the only one whose data begins where the others have the offset.
            let (offset, data, length) = match kind {
                item::EXTENT_DATA_REF => (0, &rest[1..], 29),
                item::SHARED_DATA_REF => (u64_at(rest, 1), &rest[9..], 13),
                _ => (u64_at(rest, 1), &rest[9..], 9),
            };
            found.extend(Reference::decode(kind, offset, data));
            rest = rest.get(length..).unwrap_or(&[]);
        }
        found
    }
}

/// How the data of a file extent is compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Zlib,
    Lzo,
    Zstd,
}

impl Compression {
    pub const ALL: [Compression; 4] = [Compression::None, Compression::Zlib, Compression::Lzo, Compression::Zstd];

    pub fn name(self) -> &'static str {
        ["not compressed", "zlib", "lzo", "zstd"][self as usize]
    }
}

/// Part of a file, as an EXTENT_DATA item has it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FileExtent {
    /// Its data is in the item itself: `size` bytes, which are `ram_size` when not compressed.
    Inline { size: u64, ram_size: u64 },
    /// A hole.
    Hole,
    /// It is part of an extent of data.
    Regular(RegularExtent),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegularExtent {
    /// The extent's logical address and length on the disk.
    pub address: u64,
    pub length: u64,
    /// How many bytes the extent has when not compressed.
    pub ram_size: u64,
    pub compression: Compression,
    /// Whether the space was only allocated, and nothing was written to it yet.
    pub preallocated: bool,
    /// The generation in which the file got the extent.
    pub generation: u64,
    /// Which part of the extent, when not compressed, the file has here: its start and length.
    pub offset: u64,
    pub used: u64,
}

impl FileExtent {
    pub fn decode(data: &[u8]) -> Option<FileExtent> {
        const HEADER: usize = 21;
        if data.len() < HEADER {
            return None;
        }
        let ram_size = u64_at(data, 8);
        if data[20] == 0 {
            return Some(FileExtent::Inline { size: (data.len() - HEADER) as u64, ram_size });
        }
        if data.len() < 53 {
            return None;
        }
        let address = u64_at(data, 21);
        if address == 0 {
            return Some(FileExtent::Hole);
        }
        Some(FileExtent::Regular(RegularExtent {
            address,
            length: u64_at(data, 29),
            ram_size,
            compression: *Compression::ALL.get(usize::from(data[16]))?,
            preallocated: data[20] == 2,
            generation: u64_at(data, 0),
            offset: u64_at(data, 37),
            used: u64_at(data, 45),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_is_the_known_one() {
        // The check value of CRC-32C, and enough bytes for both of the loops.
        assert_eq!(crc32c(b"123456789"), 0xe3069283);
        assert_eq!(crc32c(&[0; 32]), 0x8a9136aa);
    }

    fn chunk(profile: u64, parts: u64) -> Chunk {
        let mut chunk = Chunk { length: 0, flags: Flags(Flags::DATA | profile), stripes: (0..parts).map(|part| (part + 1, (part + 1) << 30)).collect() };
        chunk.length = chunk.width() * 32 * STRIPE;
        chunk
    }

    #[test]
    fn places_and_logical_are_each_others_reverse() {
        let raid = |bit: u64| 1 << bit;
        for (profile, parts, copies) in [(0, 1, 1), (raid(3), 3, 1), (raid(4), 2, 2), (raid(5), 2, 2), (raid(6), 6, 2), (raid(7), 4, 1), (raid(8), 5, 1), (raid(9), 3, 3), (raid(10), 4, 4)] {
            let chunk = chunk(profile, parts);
            let name = chunk.flags.profile();
            let mut found = 0;
            for offset in (0..chunk.length).step_by(4096) {
                let places = chunk.places(offset);
                assert_eq!(places.len(), copies, "{name}");
                for (device, address) in places {
                    let part = device as usize - 1;
                    assert_eq!(chunk.logical(part, address - chunk.stripes[part].1), Some(offset), "{name}");
                    found += 1;
                }
            }
            // The rest of the places have parity.
            let all: u64 = (0..parts as usize).map(|part| (0..chunk.part_length()).step_by(4096).filter(|&offset| chunk.logical(part, offset).is_some()).count() as u64).sum();
            assert_eq!(found, all, "{name}");
        }
    }

    #[test]
    fn chunks_do_not_use_what_is_kept_for_superblocks() {
        let kept = |start: u64| Chunk::new(128 << 20, Flags(Flags::DATA), vec![(1, start)]).expect("the chunk is valid").kept();
        assert_eq!(kept(0), [0..128 << 10, 64 << 20..(64 << 20) + STRIPE]);
        assert_eq!(kept(65 << 20), []);
        assert_eq!(kept((64 << 20) - STRIPE), vec![STRIPE..2 * STRIPE]);
    }

    #[test]
    fn raid5_rotates_as_the_kernel_does() {
        let chunk = chunk(1 << 7, 3);
        // In the second row, the data begins on the second device, and the first has the parity
        // after the third device's data.
        let devices: Vec<u64> = (0..6).map(|stripe| chunk.places(stripe * STRIPE)[0].0).collect();
        assert_eq!(devices, [1, 2, 2, 3, 3, 1]);
        assert_eq!(chunk.logical(2, 0), None);
        assert_eq!(chunk.logical(0, STRIPE), None);
    }
}
