//! What a scan knows about a filesystem.

use crate::format::{Chunk, Compression, DeviceItem, Uuid};

/// A filesystem as it was at one of its generations.
#[derive(Clone, Debug, PartialEq)]
pub struct Scan {
    /// When the scan began, in seconds since 1970.
    pub time: u64,
    pub fsid: Uuid,
    pub label: String,
    pub generation: u64,
    pub sector_size: u32,
    pub node_size: u32,
    /// The superblock's `csum_type`: which checksums the data has.
    pub checksum_type: u16,
    /// In the order of their IDs.
    pub devices: Vec<DeviceItem>,
    /// In the order of their logical addresses.
    pub groups: Vec<Group>,
    /// The IDs of the trees that `Extent::owner` has the numbers of.
    pub owners: Vec<u64>,
    /// In the order of their IDs.
    pub trees: Vec<Tree>,
    /// What the leaves are made of, by a random sample of them.
    pub anatomy: Vec<Anatomy>,
    /// Generations and when they were written, both rising: what turns a generation into a time.
    pub clock: Vec<(u64, u64)>,
}

/// A block group: a range of logical addresses, and what is allocated in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// The logical address at which it begins.
    pub start: u64,
    pub chunk: Chunk,
    /// How many of its bytes are allocated, by the kernel's count.
    pub used: u64,
    /// The extents that the scan got to, in the order of their addresses. They don't overlap.
    pub extents: Vec<Extent>,
    /// The free ranges, each with its start (from the group's) and its length in sectors, in the
    /// order of their addresses, and apart from each other.
    pub free: Vec<(u32, u32)>,
}

impl Group {
    /// How full it is, from 0 to 1.
    pub fn fullness(&self) -> f64 {
        self.used as f64 / self.chunk.length as f64
    }
}

/// An extent of data, or a block of a btree. There are millions, so it is small.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Extent {
    /// Where it begins, in sectors from its block group's start.
    pub start: u32,
    /// How many sectors it takes on the disk (in one copy).
    pub length: u32,
    /// The transaction that wrote it.
    pub generation: u32,
    /// From how many places it is used, or u16::MAX for at least so many. A leaf that several
    /// snapshots share counts once for each of them, though the extent tree counts it once. So for
    /// a block of a btree, that is how many trees have it.
    pub references: u16,
    /// Which of `Scan::owners` is the first tree that refers to it.
    pub owner: u16,
    pub content: Content,
}

/// What an extent has inside.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Content {
    /// It is a block of a btree.
    Tree {
        /// 0 for a leaf.
        level: u8,
        /// How far into its tree it comes in the order of the keys, in 255ths; 0 if it isn't a leaf.
        place: u8,
    },
    Data(Data),
}

/// What the scan found out of an extent of data.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Data {
    /// What the tree of a file that has the extent says of it. None if the scan didn't get to it.
    pub file: Option<FileFacts>,
    /// What its bytes are like. None unless some were read, which is only done if they aren't
    /// compressed.
    pub sample: Option<Sample>,
    pub checksums: Checksums,
    /// How many of its sectors are all zeros on the disk, by their checksums; u16::MAX for at least
    /// so many.
    pub zero_sectors: u16,
    /// Whether an extent at a lower address has the same bytes on the disk, by their checksums.
    pub is_copy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FileFacts {
    pub form: Form,
    /// How many sectors the data has when not compressed.
    pub ram_sectors: u32,
    /// How many of `ram_sectors` no file refers to any more, though they take space as long as a
    /// file refers to any other part of the extent; u16::MAX for at least so many. None if not
    /// every reference was found.
    pub dead_sectors: Option<u16>,
    /// How many references the extent tree counted when `dead_sectors` was looked for, so that the next scan can tell
    /// whether it has to do that again; 0 if it has to in any case.
    pub counted: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// It was allocated by fallocate, and nothing has been written to it, or not to all of it.
    Preallocated,
    Written(Compression),
}

/// Which of an extent's sectors have a checksum in the checksum tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Checksums {
    /// The scan didn't get to that part of the checksum tree.
    #[default]
    Unknown,
    /// None: it is a file's with the attribute "no copy on write", or was only allocated.
    None,
    Some,
    All,
}

/// What a piece of an extent's data was found to be like, as it is on the disk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Its Shannon entropy, in 255ths of 8 bits per byte.
    pub entropy: u8,
    /// How small zstd makes it, in 255ths of its size.
    pub squeezed: u8,
}

/// The size of a btree.
#[derive(Clone, Debug, PartialEq)]
pub struct Tree {
    pub id: u64,
    /// The level of its root.
    pub level: u8,
    pub generation: u64,
    /// How many of its blocks aren't leaves, and how many are; without those that a tree with a
    /// lower ID shares with it.
    pub nodes: u64,
    pub leaves: u64,
    /// How many of the leaves have the next one, in the order of the keys, in the MiB after them on
    /// the disk.
    pub followed: u64,
}

/// What a random sample of a tree's leaves is made of.
#[derive(Clone, Debug, PartialEq)]
pub struct Anatomy {
    pub tree: u64,
    /// How many leaves were read, and how many of their bytes are used.
    pub leaves: u64,
    pub used: u64,
    /// The types of the items, each with the number of items, and how many bytes they take
    /// together with their headers.
    pub items: Vec<(u8, u64, u64)>,
}

impl Scan {
    /// When the transaction `generation` was written, in seconds since 1970, as far as `clock`
    /// tells: a time between those of the generations around it.
    pub fn time_of(&self, generation: u64) -> Option<u64> {
        let after = self.clock.partition_point(|&(known, _)| known < generation);
        let &(later, later_time) = self.clock.get(after)?;
        let Some(&(earlier, earlier_time)) = after.checked_sub(1).and_then(|before| self.clock.get(before)) else {
            return (later == generation).then_some(later_time);
        };
        let share = (generation - earlier) as f64 / (later - earlier) as f64;
        Some(earlier_time + ((later_time - earlier_time) as f64 * share) as u64)
    }

    /// The first generation that isn't from before `time`, as far as `clock` tells: the reverse of
    /// `time_of`. None if `time` is before all that `clock` knows.
    pub fn generation_at(&self, time: u64) -> Option<u64> {
        let after = self.clock.partition_point(|&(_, known)| known < time);
        let Some(&(later, later_time)) = self.clock.get(after) else {
            return Some(self.generation + 1);
        };
        let Some(&(earlier, earlier_time)) = after.checked_sub(1).and_then(|before| self.clock.get(before)) else {
            return (later_time == time).then_some(later);
        };
        // `later_time` isn't before `time`, and `earlier_time` is.
        let share = (time - earlier_time) as f64 / (later_time - earlier_time) as f64;
        Some(earlier + ((later - earlier) as f64 * share).ceil() as u64)
    }

    /// The block group that has the logical address `address`.
    pub fn group_at(&self, address: u64) -> Option<&Group> {
        let group = &self.groups[self.groups.partition_point(|group| group.start <= address).checked_sub(1)?];
        (address - group.start < group.chunk.length).then_some(group)
    }
}
