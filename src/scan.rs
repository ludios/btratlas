//! Scanning: reading as much of a filesystem's btrees, and of its data, as fits in a time limit.

use crate::disk::{self, Buffer, Filesystem, Found, Root, Walk};
use crate::format::{self, Block, Chunk, Compression, ExtentItem, FileExtent, Key, Pointer, Reference, RegularExtent, RootItem, STRIPE, item, tree, u64_at};
use crate::model::{Anatomy, Checksums, Content, Data, Extent, FileFacts, Form, Group, Sample, Scan, Tree};
use crate::parallel;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh64::Xxh64;

/// How often to try, each time with a newer superblock, when the filesystem changes so quickly that a
/// block which everything else depends on is reused before we read it.
const ATTEMPTS: usize = 5;
/// How many leaves of all trees are read to tell what leaves are made of. The share of a type of
/// item that takes half of the bytes is then right to within 3 percentage points or so.
const ANATOMY_LEAVES: usize = 2000;
/// How much of an extent is read to tell what its data is like. More would tell more, but an SSD
/// reads the first 16 KiB in about the time that it takes for 4 KiB.
const SAMPLE_SIZE: usize = 16 << 10;
/// How many points `Scan::clock` has at most.
const CLOCK_POINTS: usize = 512;

/// Numbers that look random, but are the same each time (SplitMix64).
struct Random(u64);

impl Random {
    /// A number from 0 to `limit`, without `limit`.
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ mixed >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d049bb133111eb);
        ((u128::from(mixed ^ mixed >> 31) * limit as u128) >> 64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for end in (1..items.len()).rev() {
            items.swap(end, self.below(end + 1));
        }
    }
}

/// An extent, and what the rest of the scan needs to find out more about it.
#[derive(Clone, Copy)]
struct Draft {
    extent: Extent,
    /// The index in `Walk::leaves` of the leaf of a file's tree that refers to it, or NO_LEAF.
    leaf: u32,
    /// How many references the extent tree counts; u16::MAX for at least so many.
    counted: u16,
}

/// In place of the index of a leaf: there is none, or we don't know which it is.
const NO_LEAF: u32 = u32::MAX;

/// Where the threads that read leaves look up what an extent belongs to.
struct Places<'a> {
    filesystem: &'a Filesystem,
    walk: &'a Walk,
    /// The logical address at which each block group begins.
    starts: Vec<u64>,
    /// `Scan::owners`: 0 for an owner that isn't known, and then the trees, in the order of their IDs.
    owners: Vec<u64>,
    /// The addresses of all leaves, in their order, each with its index in `walk.leaves`.
    addresses: Vec<(u64, u32)>,
    /// The blocks that aren't leaves, by their addresses.
    nodes: HashMap<u64, Found>,
}

impl<'a> Places<'a> {
    fn new(filesystem: &'a Filesystem, walk: &'a Walk, trees: &[Tree]) -> Places<'a> {
        let mut addresses: Vec<(u64, u32)> = walk.leaves.iter().enumerate().map(|(index, leaf)| (leaf.pointer.address, index as u32)).collect();
        // Of two leaves at an address, the later one is there (see `Filesystem::walk`).
        addresses.sort_unstable_by_key(|&(address, index)| (address, Reverse(walk.leaves[index as usize].pointer.generation)));
        addresses.dedup_by_key(|&mut (address, _)| address);
        let starts = filesystem.chunks.keys().copied().collect();
        // `Extent::owner` has room for no more. Whatever is beyond that isn't told apart.
        let owners = std::iter::once(0).chain(trees.iter().map(|tree| tree.id)).take(usize::from(u16::MAX) + 1).collect();
        let nodes = walk.nodes.iter().map(|node| (node.pointer.address, *node)).collect();
        Places { filesystem, walk, starts, owners, addresses, nodes }
    }

    /// The number of the block group with the logical address `address`, and how many sectors
    /// after the group's start the address is.
    fn group_of(&self, address: u64) -> Option<(usize, u32)> {
        let index = self.starts.partition_point(|&start| start <= address).checked_sub(1)?;
        let (start, _) = self.filesystem.chunk_at(address)?;
        Some((index, ((address - start) / u64::from(self.filesystem.superblock.sector_size)) as u32))
    }

    fn owner(&self, tree: u64) -> u16 {
        self.owners[1..].binary_search(&tree).map_or(0, |index| index as u16 + 1)
    }

    /// The leaf of the tree `tree` that has the item with the key `key`, if any has it.
    fn leaf_with(&self, tree: u64, key: Key) -> Option<u32> {
        let first = self.walk.leaves.partition_point(|leaf| leaf.tree < tree);
        let after = self.walk.leaves.partition_point(|leaf| (leaf.tree, leaf.key) <= (tree, key));
        (after > first).then(|| after as u32 - 1)
    }

    /// The leaf at the address `address`.
    fn leaf_at(&self, address: u64) -> Option<u32> {
        let index = self.addresses.binary_search_by_key(&address, |&(address, _)| address).ok()?;
        Some(self.addresses[index].1)
    }

    /// The leaf that has the item of a file that refers to an extent of data with this reference.
    fn user(&self, reference: Reference) -> Option<u32> {
        match reference {
            Reference::File { root, inode, offset, .. } => {
                // The offset is that of the extent's start, and is below 0 if the file begins with a
                // later part of the extent. The file's item comes later than that too, but
                // seldom in another leaf.
                let offset = if offset > i64::MAX as u64 { 0 } else { offset };
                self.leaf_with(root, Key { object: inode, kind: item::EXTENT_DATA, offset })
            }
            Reference::SharedFile { parent, .. } => self.leaf_at(parent),
            Reference::Tree { .. } | Reference::SharedTree { .. } => None,
        }
    }

    /// Make a draft of the extent that the item `found` with the key `key` is about, `start` sectors
    /// into its block group. References in items of their own have to be added with `add`.
    fn draft(&self, key: Key, found: &ExtentItem, start: u32) -> Draft {
        let superblock = &self.filesystem.superblock;
        let counted = found.references.try_into().unwrap_or(u16::MAX);
        let extent = Extent {
            start,
            length: ((if found.level.is_some() { u64::from(superblock.node_size) } else { key.offset }) / u64::from(superblock.sector_size)) as u32,
            generation: found.generation.try_into().unwrap_or(u32::MAX),
            references: counted,
            owner: 0,
            content: Content::Data(Data::default()),
        };
        let mut draft = Draft { extent, leaf: NO_LEAF, counted };
        let references = found.inline_references();
        let Some(level) = found.level else {
            references.into_iter().for_each(|reference| self.add(&mut draft, reference));
            return draft;
        };
        let index = self.leaf_at(key.object);
        let mut place = 0;
        if let Some(block) = index.map(|index| &self.walk.leaves[index as usize]).or_else(|| self.nodes.get(&key.object)) {
            draft.extent.owner = self.owner(block.tree);
            draft.extent.references = block.sharers.try_into().unwrap_or(u16::MAX);
        } else if let Some(&Reference::Tree { root }) = references.first() {
            draft.extent.owner = self.owner(root);
        }
        if let Some(index) = index {
            let tree = self.walk.leaves[index as usize].tree;
            let first = self.walk.leaves.partition_point(|leaf| leaf.tree < tree);
            place = ((index as usize - first) * 255 / self.walk.leaves_of(tree).len()) as u8;
        }
        draft.extent.content = Content::Tree { level, place };
        draft
    }

    /// Add to `draft`, of an extent of data, what `reference`, one of those to it, tells: its owner and the leaf that
    /// refers to it, unless an earlier one did, and how many trees share that leaf.
    fn add(&self, draft: &mut Draft, reference: Reference) {
        let user = self.user(reference);
        if draft.extent.owner == 0 {
            draft.extent.owner = match reference {
                Reference::File { root, .. } => self.owner(root),
                _ => user.map_or(0, |user| self.owner(self.walk.leaves[user as usize].tree)),
            };
        }
        if draft.leaf == NO_LEAF {
            draft.leaf = user.unwrap_or(NO_LEAF);
        }
        if let (Some(user), Reference::File { count, .. } | Reference::SharedFile { count, .. }) = (user, reference) {
            // The extent tree counts each reference once, though the snapshots that share the leaf all have it.
            let more = u64::from(count) * u64::from(self.walk.leaves[user as usize].sharers - 1);
            draft.extent.references = draft.extent.references.saturating_add(more.try_into().unwrap_or(u16::MAX));
        }
    }
}

/// Put `leaves` in an order in which to read them so that wherever a deadline ends it, what was read is nearly a random
/// sample; but in which the leaves of each part are in the order of their addresses, which is faster. The parts get
/// longer, so that the last one, of which only the lowest addresses may be read, has little of the whole.
fn spread(leaves: &mut [Pointer], random: &mut Random) {
    random.shuffle(leaves);
    let mut start = 0;
    while start < leaves.len() {
        let end = leaves.len().min(start + (start / 8).max(64));
        leaves[start..end].sort_unstable_by_key(|pointer| pointer.address);
        start = end;
    }
}

/// Read the item of each block group. Returns how many bytes of each are used, in the order of
/// `places.starts`.
fn read_used(places: &Places) -> Result<Vec<u64>, String> {
    let superblock = &places.filesystem.superblock;
    let tree = if superblock.has_block_group_tree { tree::BLOCK_GROUP } else { tree::EXTENT };
    let mut leaves: Vec<u32> = places.filesystem.chunks.iter().filter_map(|(&start, chunk)| places.leaf_with(tree, Key { object: start, kind: item::BLOCK_GROUP, offset: chunk.length })).collect();
    leaves.dedup();
    let pointers: Vec<Pointer> = leaves.iter().map(|&leaf| places.walk.leaves[leaf as usize].pointer).collect();
    let items = places.filesystem.read_all(&pointers, |block| {
        let groups = block.items().filter(|(key, data)| key.kind == item::BLOCK_GROUP && data.len() >= 24);
        groups.map(|(key, data)| (key.object, u64_at(data, 0))).collect::<Vec<_>>()
    })?;
    let used: HashMap<u64, u64> = items.into_iter().flatten().collect();
    Ok(places.starts.iter().map(|start| used.get(start).copied().unwrap_or(0)).collect())
}

/// Read the free space tree. Returns the free ranges of each block group, as `Group::free` has them.
fn read_free(places: &Places) -> Result<Vec<Vec<(u32, u32)>>, String> {
    let sector = u64::from(places.filesystem.superblock.sector_size);
    let pointers: Vec<Pointer> = places.walk.leaves_of(tree::FREE_SPACE).iter().map(|leaf| leaf.pointer).collect();
    // The start and the length of each free range, in bytes.
    let ranges = places.filesystem.read_all(&pointers, |block| {
        let mut ranges = Vec::new();
        for (key, data) in block.items() {
            if key.kind == item::FREE_SPACE_EXTENT {
                ranges.push((key.object, key.offset));
            } else if key.kind == item::FREE_SPACE_BITMAP {
                // A bit for each sector, from the lowest of each byte, which is 1 if it is free.
                let mut bit = 0;
                let is_free = |bit: usize| data[bit / 8] >> (bit % 8) & 1 == 1;
                while bit < data.len() * 8 {
                    let first = bit;
                    while bit < data.len() * 8 && is_free(bit) == is_free(first) {
                        bit += 1;
                    }
                    if is_free(first) {
                        ranges.push((key.object + first as u64 * sector, (bit - first) as u64 * sector));
                    }
                }
            }
        }
        ranges
    })?;
    let mut free: Vec<Vec<(u32, u32)>> = vec![Vec::new(); places.starts.len()];
    for (address, length) in ranges.into_iter().flatten() {
        // Versions of mkfs.btrfs before 6.16.1 delete temporary chunks, but leave the free space of those in the tree.
        // Such free space can also be between chunks that still exist.
        let Some((group, start)) = places.group_of(address) else {
            continue;
        };
        let last = address.saturating_add(length).saturating_sub(1);
        if places.group_of(last).is_none_or(|(group_of_last, _)| group_of_last != group) {
            return Err(format!("the free space at {address} goes beyond the end of its chunk"));
        }
        let length = (length / sector) as u32;
        // A range that goes on from one bitmap to the next was cut in two.
        match free[group].last_mut() {
            Some(last) if last.0 + last.1 == start => last.1 += length,
            _ => free[group].push((start, length)),
        }
    }
    Ok(free)
}

/// The gaps between `extents`, which are all extents of a block group with `sectors` sectors: the first sector of each,
/// and how many it has.
fn gaps(extents: &[Draft], sectors: u32) -> Vec<(u32, u32)> {
    let mut taken: Vec<(u32, u32)> = extents.iter().map(|draft| (draft.extent.start, draft.extent.start + draft.extent.length)).collect();
    taken.sort_unstable();
    taken.push((sectors, sectors));
    let mut free = Vec::new();
    let mut end = 0;
    for (start, after) in taken {
        if start > end {
            free.push((end, start - end));
        }
        end = end.max(after);
    }
    free
}

/// What `free`, the ranges of the chunk `chunk` that no extent has, leaves if btrfs can't use some of it because of the
/// superblocks. The free space tree doesn't know of those. `sector` is how many bytes a sector has.
fn without_kept(free: Vec<(u32, u32)>, chunk: &Chunk, sector: u64) -> Vec<(u32, u32)> {
    let kept: Vec<(u32, u32)> = chunk.kept().iter().map(|range| ((range.start / sector) as u32, (range.end / sector) as u32)).collect();
    let parts = free.into_iter().flat_map(|(start, length)| {
        let end = start + length;
        let mut parts = Vec::new();
        let mut start = start;
        for &(kept_start, kept_end) in &kept {
            if kept_start < end && kept_end > start {
                parts.push((start, kept_start.saturating_sub(start)));
                start = kept_end.min(end);
            }
        }
        parts.push((start, end - start));
        parts
    });
    parts.filter(|&(_, length)| length > 0).collect()
}

/// Read the leaves of the extent tree, until `deadline`. Returns the extents of each block group, in
/// the order of their addresses, and how many leaves were read.
fn read_extents(places: &Places, random: &mut Random, deadline: Option<Instant>) -> (Vec<Vec<Draft>>, usize) {
    let mut pointers: Vec<Pointer> = places.walk.leaves_of(tree::EXTENT).iter().map(|leaf| leaf.pointer).collect();
    spread(&mut pointers, random);
    let leaves = places.filesystem.read_blocks(&pointers, deadline, |block| {
        let mut drafts = Vec::new();
        // References that have items of their own, which can be in the leaf after that of their extent.
        let mut references = Vec::new();
        for (key, data) in block.items() {
            let Some((group, start)) = places.group_of(key.object) else {
                continue;
            };
            if matches!(key.kind, item::EXTENT | item::METADATA) {
                drafts.extend(ExtentItem::decode(key, data).map(|found| (group as u32, places.draft(key, &found, start))));
            } else if let Some(reference) = Reference::decode(key.kind, key.offset, data) {
                references.push((group as u32, start, reference));
            }
        }
        (drafts, references)
    });
    let mut read: Vec<_> = leaves.into_iter().flatten().collect();
    let count = read.len();
    read.sort_unstable_by_key(|(drafts, _)| drafts.first().map(|(group, draft)| (*group, draft.extent.start)));
    let mut groups = vec![Vec::new(); places.starts.len()];
    let mut others = vec![Vec::new(); places.starts.len()];
    for (drafts, references) in read {
        drafts.into_iter().for_each(|(group, draft)| groups[group as usize].push(draft));
        references.into_iter().for_each(|(group, start, reference)| others[group as usize].push((start, reference)));
    }
    let shared = share(&mut groups);
    parallel::map(shared.len(), None, || (), |_, index| {
        let mut drafts = shared[index].lock().unwrap();
        for &(start, reference) in &others[index] {
            if let Ok(index) = drafts.binary_search_by_key(&start, |draft| draft.extent.start) && matches!(drafts[index].extent.content, Content::Data(_)) {
                places.add(&mut drafts[index], reference);
            }
        }
    });
    drop(shared);
    (groups, count)
}

/// The block groups' extents, each group for one thread at a time.
type Shared<'a> = Vec<Mutex<&'a mut Vec<Draft>>>;

fn share(groups: &mut [Vec<Draft>]) -> Shared<'_> {
    groups.iter_mut().map(Mutex::new).collect()
}

/// A checksum of a sector that is shorter than this matches that of another sector too often among the
/// millions that a disk has, so copies of extents with fewer bytes of checksums aren't looked for.
const ENOUGH: usize = 8;

/// What the checksums of an extent's sectors tell.
struct Sums {
    /// How many sectors have a checksum, and how many of those have that of a sector of zeros.
    count: u32,
    zeros: u32,
    hash: Xxh64,
}

impl Sums {
    fn new() -> Sums {
        Sums { count: 0, zeros: 0, hash: Xxh64::new(0) }
    }

    /// Add the checksums `sums` of the next sectors. `zero` is that of a sector of zeros.
    fn add(&mut self, sums: &[u8], zero: &[u8]) {
        self.count += (sums.len() / zero.len()) as u32;
        self.zeros += sums.chunks_exact(zero.len()).filter(|&sum| sum == zero).count() as u32;
        self.hash.update(sums);
    }

    /// Give `extent` what was found. Returns the hash of its checksums if there are enough to look for copies. `size` is
    /// how many bytes a checksum has.
    fn finish(self, extent: &mut Extent, size: usize) -> Option<u64> {
        let Content::Data(data) = &mut extent.content else {
            return None;
        };
        data.checksums = match self.count {
            0 => Checksums::None,
            count if count == extent.length => Checksums::All,
            _ => Checksums::Some,
        };
        data.zero_sectors = self.zeros.try_into().unwrap_or(u16::MAX);
        (data.checksums == Checksums::All && self.count as usize * size >= ENOUGH).then(|| self.hash.digest())
    }
}

/// Read the checksum tree, for one block group on each thread, until `deadline`, for what checksums tell
/// of data without reading it. Returns how many block groups with data there are, and how many
/// it got to.
fn read_checksums(places: &Places, groups: &mut [Vec<Draft>], random: &mut Random, deadline: Instant) -> (usize, usize) {
    let superblock = &places.filesystem.superblock;
    let sector = u64::from(superblock.sector_size);
    let zero = format::checksum(superblock.checksum_type, &vec![0; sector as usize]);
    let size = zero.len();
    let chunks: Vec<_> = places.filesystem.chunks.iter().collect();
    let mut order: Vec<usize> = (0..chunks.len()).filter(|&index| chunks[index].1.flags.has(format::Flags::DATA)).collect();
    random.shuffle(&mut order);
    let shared = share(groups);
    let sum_key = |offset: u64| Key { object: format::CHECKSUMS, kind: item::EXTENT_CSUM, offset };
    // For each group, the hashes of its extents' checksums, each with the index of the extent.
    let hashes = parallel::map(order.len(), Some(deadline), Buffer::new, |buffer, index| {
        let group = order[index];
        let (&start, chunk) = chunks[group];
        let mut drafts = shared[group].lock().unwrap();
        let mut hashes = Vec::new();
        // The extent that the next checksum may be of, and what those before it told.
        let mut next = 0;
        let mut sums = Sums::new();
        let mut is_complete = true;
        let leaves = places.walk.leaves_of(tree::CSUM);
        // The first leaf of the tree may begin after the chunk.
        let first = leaves.partition_point(|leaf| leaf.key <= sum_key(start)).saturating_sub(1);
        for leaf in leaves[first..].iter().take_while(|leaf| leaf.key < sum_key(start + chunk.length)) {
            let result = places.filesystem.read(leaf.pointer.address, superblock.node_size as usize, buffer, |bytes| {
                let block = Block::check(bytes, leaf.pointer, superblock)?;
                for (key, data) in block.items().filter(|(key, _)| key.kind == item::EXTENT_CSUM) {
                    // In sectors: what the item has checksums of.
                    let from = key.offset / sector;
                    let to = from + (data.len() / size) as u64;
                    while let Some(Draft { extent, .. }) = drafts.get_mut(next) {
                        let begin = start / sector + u64::from(extent.start);
                        let end = begin + u64::from(extent.length);
                        let both = (begin.max(from) - from) as usize..(end.min(to).max(from) - from) as usize;
                        if !both.is_empty() {
                            sums.add(&data[both.start * size..both.end * size], &zero);
                        }
                        if end > to {
                            break;
                        }
                        let hash = std::mem::replace(&mut sums, Sums::new()).finish(extent, size);
                        hashes.extend(hash.map(|hash| (hash, group as u32, next as u32)));
                        next += 1;
                    }
                }
                Ok(())
            });
            if result.is_err() || Instant::now() >= deadline {
                is_complete = false;
                break;
            }
        }
        if !is_complete {
            // As if it hadn't begun.
            for Draft { extent, .. } in &mut drafts[..next] {
                if let Content::Data(data) = &mut extent.content {
                    data.checksums = Checksums::Unknown;
                    data.zero_sectors = 0;
                }
            }
            return None;
        }
        for (index, Draft { extent, .. }) in drafts.iter_mut().enumerate().skip(next) {
            let hash = std::mem::replace(&mut sums, Sums::new()).finish(extent, size);
            hashes.extend(hash.map(|hash| (hash, group as u32, index as u32)));
        }
        Some(hashes)
    });
    let read = hashes.iter().flatten().count();
    // Extents with the same bytes have the same hash, so they are in the same part.
    const PARTS: usize = 256;
    let mut parts: Vec<Vec<(u64, u32, u32)>> = vec![Vec::new(); PARTS];
    for hash in hashes.into_iter().flatten().flatten() {
        parts[(hash.0 >> 56) as usize].push(hash);
    }
    let parts: Vec<_> = parts.into_iter().map(Mutex::new).collect();
    let copies = parallel::map(PARTS, None, || (), |_, index| {
        let mut part = parts[index].lock().unwrap();
        part.sort_unstable();
        let copies = part.chunk_by(|left, right| left.0 == right.0).flat_map(|same| &same[1..]);
        copies.map(|&(_, group, index)| (group, index)).collect::<Vec<_>>()
    });
    for (group, index) in copies.into_iter().flatten() {
        if let Content::Data(data) = &mut shared[group as usize].lock().unwrap()[index as usize].extent.content {
            data.is_copy = true;
        }
    }
    (order.len(), read)
}

/// What one leaf of a file's tree tells of an extent.
struct Seen {
    group: u32,
    /// As in `Extent`.
    start: u32,
    length: u32,
    /// `dead_sectors` is what would be dead if the extent had no other references than those in the leaf, which
    /// are how many `counted` is.
    facts: FileFacts,
}

/// The generation in which one of the inodes in `leaf` was created, and when: the last one's, as
/// those of the files made last have the highest numbers.
fn created(leaf: Block) -> Option<(u64, u64)> {
    let (_, data) = leaf.items().filter(|(key, data)| key.kind == item::INODE && data.len() >= 160).last()?;
    Some((u64_at(data, 0), u64_at(data, 148)))
}

/// Tell what the leaf `block` of a file's tree says of the extents that its files use.
fn seen_in(block: Block, places: &Places) -> Vec<Seen> {
    let sector = u64::from(places.filesystem.superblock.sector_size);
    let mut parts: Vec<RegularExtent> = Vec::new();
    for (_, data) in block.items().filter(|(key, _)| key.kind == item::EXTENT_DATA) {
        if let Some(FileExtent::Regular(extent)) = FileExtent::decode(data) {
            parts.push(extent);
        }
    }
    parts.sort_unstable_by_key(|part| (part.address, part.offset));
    let mut seen = Vec::new();
    for parts in parts.chunk_by(|left, right| left.address == right.address) {
        let first = parts[0];
        let Some((group, start)) = places.group_of(first.address) else {
            continue;
        };
        let mut used = 0;
        let mut end = 0;
        for part in parts {
            let after = part.offset.saturating_add(part.used);
            used += after.saturating_sub(end.max(part.offset));
            end = end.max(after);
        }
        // Part of a preallocated extent that was written to is a part that says so.
        let form = if parts.iter().any(|part| part.preallocated) { Form::Preallocated } else { Form::Written(first.compression) };
        let facts = FileFacts {
            form,
            ram_sectors: (first.ram_size / sector) as u32,
            dead_sectors: Some((first.ram_size.saturating_sub(used) / sector).try_into().unwrap_or(u16::MAX)),
            counted: parts.len().try_into().unwrap_or(u16::MAX),
        };
        seen.push(Seen { group: group as u32, start, length: (first.length / sector) as u32, facts });
    }
    seen
}

/// Read the leaves of files' trees that refer to the extents of `groups`, until `deadline`, for
/// `Data::file`. Adds the times that it finds to `clock`. `previous` is the generation of the scan
/// that `recall` took facts from. Returns how many leaves had to be read, and how many were.
fn read_files(places: &Places, groups: &mut [Vec<Draft>], previous: u64, clock: &mut Vec<(u64, u64)>, random: &mut Random, deadline: Instant) -> (usize, usize) {
    let mut wanted = vec![false; places.walk.leaves.len()];
    for draft in groups.iter_mut().flatten().filter(|draft| draft.leaf != NO_LEAF) {
        let Content::Data(data) = &mut draft.extent.content else {
            continue;
        };
        let has_changed = places.walk.leaves[draft.leaf as usize].pointer.generation > previous;
        if let Some(facts) = &mut data.file && has_changed {
            // The file may have stopped using a part of the extent.
            facts.dead_sectors = None;
            facts.counted = 0;
        }
        wanted[draft.leaf as usize] |= data.file.is_none_or(|facts| facts.counted != draft.counted);
    }
    let mut pointers: Vec<Pointer> = places.walk.leaves.iter().zip(wanted).filter(|(_, wanted)| *wanted).map(|(leaf, _)| leaf.pointer).collect();
    spread(&mut pointers, random);
    let leaves = places.filesystem.read_blocks(&pointers, Some(deadline), |block| (seen_in(block, places), created(block)));
    let mut by_group: Vec<Vec<Seen>> = groups.iter().map(|_| Vec::new()).collect();
    let mut read = 0;
    for (seen, created) in leaves.into_iter().flatten() {
        read += 1;
        clock.extend(created);
        for seen in seen {
            by_group[seen.group as usize].push(seen);
        }
    }
    let shared = share(groups);
    parallel::map(shared.len(), None, || (), |_, index| {
        let mut drafts = shared[index].lock().unwrap();
        for seen in &by_group[index] {
            let Ok(index) = drafts.binary_search_by_key(&seen.start, |draft| draft.extent.start) else {
                continue;
            };
            let draft = &mut drafts[index];
            if let Content::Data(data) = &mut draft.extent.content && draft.extent.length == seen.length {
                // A leaf that has all references, or uses all of the extent, tells how much is dead. Otherwise, what
                // another leaf told is still right.
                let is_known = seen.facts.counted == draft.counted || seen.facts.dead_sectors == Some(0);
                let dead_sectors = if is_known { seen.facts.dead_sectors } else { data.file.and_then(|facts| facts.dead_sectors) };
                // One leaf can have a part that was written to, and another a part that wasn't. (Nothing that was
                // preallocated is taken over from an earlier scan.)
                let form = if data.file.is_some_and(|facts| facts.form == Form::Preallocated) { Form::Preallocated } else { seen.facts.form };
                data.file = Some(FileFacts { form, dead_sectors, counted: draft.counted, ..seen.facts });
            }
        }
    });
    (pointers.len(), read)
}

/// Take over from `previous` what it knows of extents that are still there. An extent with the same
/// place, length and generation still has the same content: data is only written to new extents,
/// except where it has no checksums.
fn recall(groups: &mut [Vec<Draft>], places: &Places, previous: &Scan) {
    let shared = share(groups);
    parallel::map(shared.len(), None, || (), |_, index| {
        let start = places.starts[index];
        let Some(old) = previous.group_at(start).filter(|old| old.start == start) else {
            return;
        };
        let mut old = old.extents.iter().peekable();
        for Draft { extent, counted, .. } in shared[index].lock().unwrap().iter_mut() {
            while old.next_if(|old| old.start < extent.start).is_some() {}
            let Some(old) = old.peek().filter(|old| (old.start, old.length, old.generation) == (extent.start, extent.length, extent.generation)) else {
                continue;
            };
            if let (Content::Data(data), Content::Data(old_data)) = (&mut extent.content, old.content) {
                // Preallocated space may have been written to.
                data.file = old_data.file.filter(|facts| facts.form != Form::Preallocated);
                if let Some(facts) = &mut data.file && facts.counted != *counted {
                    facts.dead_sectors = None;
                }
                data.sample = old_data.sample.filter(|_| old_data.checksums == Checksums::All);
            }
        }
    });
}

/// Tell what `bytes`, a piece of an extent as it is on the disk, are like.
fn sample(bytes: &[u8]) -> Sample {
    let mut counts = [0u32; 256];
    for &byte in bytes {
        counts[usize::from(byte)] += 1;
    }
    let length = bytes.len() as f64;
    let entropy: f64 = counts.iter().filter(|&&count| count > 0).map(|&count| f64::from(count) / length).map(|share| -share * share.log2()).sum();
    let squeezed = zstd::bulk::compress(bytes, 3).map_or(bytes.len(), |small| small.len().min(bytes.len()));
    Sample { entropy: (entropy / 8.0 * 255.0).round() as u8, squeezed: (squeezed as f64 / length * 255.0).round() as u8 }
}

/// Read a piece of extents that aren't compressed, until `deadline`, to learn what their data is
/// like. An extent twice as long is twice as likely to be next. Returns how many had to be read,
/// and how many were.
fn read_samples(places: &Places, groups: &mut [Vec<Draft>], random: &mut Random, deadline: Instant) -> (usize, usize) {
    /// More than any disk gives in the time that a scan has, and few enough to sort quickly.
    const MOST: usize = 1 << 20;
    /// An extent to read: its group and its index there, and a rank, of which the lowest comes first.
    struct Candidate {
        group: u32,
        index: u32,
        rank: f32,
    }
    let mut candidates = Vec::new();
    for (group, extents) in groups.iter().enumerate() {
        for (index, Draft { extent, .. }) in extents.iter().enumerate() {
            if let Content::Data(Data { file: Some(FileFacts { form: Form::Written(Compression::None), .. }), sample: None, .. }) = extent.content {
                // Taking the lowest of such ranks draws without replacement, by weight (Efraimidis
                // and Spirakis, 2006).
                let uniform = (random.below(1 << 24) as f32 + 1.0) / (1 << 24) as f32;
                candidates.push(Candidate { group: group as u32, index: index as u32, rank: -uniform.ln() / extent.length as f32 });
            }
        }
    }
    let count = candidates.len();
    if count > MOST {
        candidates.select_nth_unstable_by(MOST, |left, right| left.rank.total_cmp(&right.rank));
        candidates.truncate(MOST);
    }
    candidates.sort_unstable_by(|left, right| left.rank.total_cmp(&right.rank));
    let sector = u64::from(places.filesystem.superblock.sector_size);
    let positions: Vec<f64> = candidates.iter().map(|_| random.below(1 << 24) as f64 / (1 << 24) as f64).collect();
    let samples = parallel::map(candidates.len(), Some(deadline), Buffer::new, |buffer, index| {
        let candidate = &candidates[index];
        let extent = &groups[candidate.group as usize][candidate.index as usize].extent;
        // A piece from anywhere in the extent, that is in one stripe.
        let skipped = (positions[index] * f64::from(extent.length)) as u64 * sector / SAMPLE_SIZE as u64 * SAMPLE_SIZE as u64;
        let address = places.starts[candidate.group as usize] + u64::from(extent.start) * sector + skipped;
        let length = (u64::from(extent.length) * sector - skipped).min(SAMPLE_SIZE as u64).min(STRIPE - address % STRIPE);
        places.filesystem.read(address, length as usize, buffer, |bytes| Ok(sample(bytes)))
    });
    let mut read = 0;
    for (candidate, found) in candidates.iter().zip(samples) {
        if let (Content::Data(data), Ok(found)) = (&mut groups[candidate.group as usize][candidate.index as usize].extent.content, found) {
            data.sample = Some(found);
            read += 1;
        }
    }
    (count, read)
}

/// How many items there are of each type, and how many bytes they have.
type Items = BTreeMap<u8, (u64, u64)>;

/// Read a random sample of all trees' leaves, until `deadline`, to tell what they are made of, and add the times
/// that it finds to `clock`.
fn read_anatomy(filesystem: &Filesystem, walk: &Walk, clock: &mut Vec<(u64, u64)>, random: &mut Random, deadline: Instant) -> Vec<Anatomy> {
    let mut chosen: Vec<usize> = (0..walk.leaves.len()).collect();
    random.shuffle(&mut chosen);
    chosen.truncate(ANATOMY_LEAVES);
    let pointers: Vec<Pointer> = chosen.iter().map(|&index| walk.leaves[index].pointer).collect();
    let leaves = filesystem.read_blocks(&pointers, Some(deadline), |block| {
        let mut items = Items::new();
        for (key, data) in block.items() {
            let entry = items.entry(key.kind).or_default();
            entry.0 += 1;
            entry.1 += (format::ITEM + data.len()) as u64;
        }
        (block.used() as u64, items, created(block))
    });
    let mut trees: BTreeMap<u64, (u64, u64, Items)> = BTreeMap::new();
    for (index, leaf) in chosen.into_iter().zip(leaves) {
        let Ok((used, items, created)) = leaf else {
            continue;
        };
        let tree = trees.entry(walk.leaves[index].tree).or_default();
        tree.0 += 1;
        tree.1 += used;
        for (kind, (count, bytes)) in items {
            let entry = tree.2.entry(kind).or_default();
            entry.0 += count;
            entry.1 += bytes;
        }
        if tree::has_files(walk.leaves[index].tree) {
            clock.extend(created);
        }
    }
    trees.into_iter().map(|(tree, (leaves, used, items))| Anatomy { tree, leaves, used, items: items.into_iter().map(|(kind, (count, bytes))| (kind, count, bytes)).collect() }).collect()
}

/// Make `Scan::clock` of `pairs`, which are generations and times in no order, some of them wrong
/// (from before a clock was set). `now` is the scan's generation, and when it was written at the latest.
fn make_clock(mut pairs: Vec<(u64, u64)>, now: (u64, u64)) -> Vec<(u64, u64)> {
    pairs.retain(|&(generation, time)| generation > 0 && generation < now.0 && time > 0 && time <= now.1);
    pairs.sort_unstable();
    let mut clock: Vec<(u64, u64)> = Vec::new();
    let size = pairs.len().div_ceil(CLOCK_POINTS).max(1);
    for part in pairs.chunks_mut(size) {
        let generation = part[part.len() / 2].0;
        // The median, so that a few wrong times don't matter.
        let middle = part.len() / 2;
        let time = part.select_nth_unstable_by_key(middle, |&(_, time)| time).1.1;
        if clock.last().is_none_or(|&last| last.0 < generation && last.1 <= time) {
            clock.push((generation, time));
        }
    }
    clock.push(now);
    clock
}

/// How many of `groups` don't add up: the extents to the used bytes, or the extents and the free space to
/// the whole chunk. `sector_size` is the filesystem's.
pub fn count_wrong(groups: &[Group], sector_size: u32) -> usize {
    let is_wrong = |group: &&Group| {
        let used: u64 = group.extents.iter().map(|extent| u64::from(extent.length)).sum();
        let free: u64 = group.free.iter().map(|&(_, length)| u64::from(length)).sum();
        // What is kept for superblocks is neither.
        let kept: u64 = group.chunk.kept().iter().map(|range| range.end - range.start).sum();
        used * u64::from(sector_size) != group.used || (used + free) * u64::from(sector_size) + kept != group.chunk.length
    };
    groups.iter().filter(is_wrong).count()
}

/// Scan the filesystem once, as its superblock has it now. Fails if it changed too quickly. See
/// `scan` for the arguments.
fn attempt(paths: &[PathBuf], previous: Option<&Scan>, limit: Duration, tell: &dyn Fn(String)) -> Result<Scan, String> {
    let begun = Instant::now();
    let tell = |text: String| tell(format!("{:5.2} s  {text}", begun.elapsed().as_secs_f64()));
    let time = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "the clock is before 1970")?.as_secs();
    let mut random = Random(time);
    let filesystem = Filesystem::open(paths)?;
    let superblock = &filesystem.superblock;
    let previous = previous.filter(|previous| previous.fsid == superblock.fsid && previous.generation <= superblock.generation);

    // What everything else depends on: this fails if any of it can't be read.
    let mut roots = vec![
        Root { tree: tree::ROOT, pointer: superblock.root_tree, is_dying: false },
        Root { tree: tree::CHUNK, pointer: superblock.chunk_tree, is_dying: false },
    ];
    let mut clock = Vec::new();
    let walk = filesystem.walk(&roots[..1])?;
    let pointers: Vec<Pointer> = walk.leaves.iter().map(|leaf| leaf.pointer).collect();
    let items = filesystem.read_all(&pointers, |block| {
        let roots = block.items().filter(|(key, _)| key.kind == item::ROOT);
        roots.filter_map(|(key, data)| Some((key.object, RootItem::decode(data)?))).collect::<Vec<_>>()
    })?;
    // The trees that relocation makes share an ID, and are gone when it ends.
    for (tree, root) in items.into_iter().flatten().filter(|(tree, _)| *tree != tree::RELOC) {
        clock.extend(root.times);
        roots.push(Root { tree, pointer: root.pointer, is_dying: tree::has_files(tree) && root.references == 0 });
    }
    roots.sort_unstable_by_key(|root| root.tree);
    let walk = filesystem.walk(&roots)?;
    let mut nodes: HashMap<u64, u64> = HashMap::new();
    for node in &walk.nodes {
        *nodes.entry(node.tree).or_default() += 1;
    }
    let mut trees = Vec::new();
    for root in &roots {
        let leaves = walk.leaves_of(root.tree);
        let is_next = |pair: &&[Found]| (1..=1 << 20).contains(&pair[1].pointer.address.wrapping_sub(pair[0].pointer.address));
        trees.push(Tree {
            id: root.tree,
            level: root.pointer.level,
            generation: root.pointer.generation,
            nodes: nodes.get(&root.tree).copied().unwrap_or(0),
            leaves: leaves.len() as u64,
            followed: leaves.windows(2).filter(is_next).count() as u64,
        });
    }
    let places = Places::new(&filesystem, &walk, &trees);
    let used = read_used(&places)?;
    let mut free = if superblock.has_free_space_tree { Some(read_free(&places)?) } else { None };
    tell(format!("{} chunks, and {} trees of {} blocks", used.len(), trees.len(), walk.leaves.len() + walk.nodes.len()));

    // The rest is as much as there is time for. Without a free space tree, though, only the whole
    // extent tree tells what is free.
    let (mut groups, read) = read_extents(&places, &mut random, free.is_some().then_some(begun + limit * 4 / 10));
    let leaves = walk.leaves_of(tree::EXTENT).len();
    let all_extents = read == leaves;
    if free.is_none() {
        if !all_extents {
            return Err("the extent tree changed while it was read, and without a free space tree all of it is needed".to_string());
        }
        free = Some(groups.iter().zip(filesystem.chunks.values()).map(|(extents, chunk)| gaps(extents, (chunk.length / u64::from(superblock.sector_size)) as u32)).collect());
    }
    tell(format!("{} extents, in {read} of {leaves} leaves of the extent tree", groups.iter().map(Vec::len).sum::<usize>()));
    if let Some(previous) = previous {
        recall(&mut groups, &places, previous);
    }
    let (wanted, read) = read_checksums(&places, &mut groups, &mut random, begun + limit * 6 / 10);
    tell(format!("the checksums of {read} of {wanted} chunks with data"));
    let known = previous.map_or(0, |previous| previous.generation);
    let (wanted, read) = read_files(&places, &mut groups, known, &mut clock, &mut random, begun + limit * 3 / 4);
    tell(format!("compression, in {read} of {wanted} leaves of files' trees"));
    let anatomy = read_anatomy(&filesystem, &walk, &mut clock, &mut random, begun + limit * 8 / 10);
    let (wanted, read) = read_samples(&places, &mut groups, &mut random, begun + limit);
    tell(format!("a piece of the data of {read} of {wanted} extents that aren't compressed"));

    let mut result = Vec::new();
    let facts = used.into_iter().zip(groups).zip(free.expect("set above"));
    for ((&start, chunk), ((used, drafts), free)) in filesystem.chunks.iter().zip(facts) {
        let free = without_kept(free, chunk, u64::from(superblock.sector_size));
        result.push(Group { start, chunk: chunk.clone(), used, extents: drafts.into_iter().map(|draft| draft.extent).collect(), free });
    }
    let wrong = count_wrong(&result, superblock.sector_size);
    if all_extents && wrong > 0 {
        tell(format!("in {wrong} chunks, the extents and the free space don't add up: please report this as a bug, or check the filesystem"));
    }
    let owners = places.owners;
    // If nothing was written since the last scan, its generation is as old as that scan knew.
    let written = previous.filter(|previous| previous.generation == superblock.generation).and_then(|previous| previous.clock.last()).map_or(time, |&(_, written)| written.min(time));
    Ok(Scan {
        time,
        fsid: superblock.fsid,
        label: superblock.label.clone(),
        generation: superblock.generation,
        sector_size: superblock.sector_size,
        node_size: superblock.node_size,
        checksum_type: superblock.checksum_type,
        devices: filesystem.device_items.clone(),
        groups: result,
        owners,
        trees,
        anatomy,
        clock: make_clock(clock, (superblock.generation, written)),
    })
}

/// Scan the filesystem on the devices `paths` (see `find_devices`) in about `limit`, or in what it
/// takes to read what is always read, if that is longer. `previous` is an earlier scan, from which
/// it takes what can't have changed. Calls `tell` with a line about each step.
pub fn scan(paths: &[PathBuf], previous: Option<&Scan>, limit: Duration, tell: &dyn Fn(String)) -> Result<Scan, String> {
    let mut generation = disk::superblock(paths)?.generation;
    let mut attempts = 1;
    loop {
        let result = attempt(paths, previous, limit, tell);
        let Err(error) = &result else {
            return result;
        };
        // A block is only reused after a newer superblock was written. Without one, trying again would end the same.
        let newer = disk::superblock(paths)?.generation;
        if newer == generation || attempts == ATTEMPTS {
            return result;
        }
        tell(format!("starting again, because the filesystem changed: {error}"));
        generation = newer;
        attempts += 1;
    }
}
