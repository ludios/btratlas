//! Reading a btrfs filesystem's btrees straight from its devices, whether it is mounted or not.
//!
//! btrfs never overwrites a block of a btree that the last superblock leads to: a change is written
//! to a new block, and the old one is only reused after a later superblock was written. So as long
//! as a filesystem isn't changed much while we read, what we read is the filesystem as it was at
//! one superblock. Each pointer says which generation the block that it points to has, so a block
//! that was reused in the meantime is noticed, and never taken for the one that was there.

use crate::format::{self, Block, Chunk, DeviceItem, Key, MAX_NODE_SIZE, Pointer, SUPERBLOCK_SIZE, SUPERBLOCKS, Superblock, item};
use crate::parallel;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// What reads that go around the page cache have to be aligned to, on any device.
const ALIGNMENT: usize = 4096;

/// Room for what is read at once, aligned as reads around the page cache need it.
#[repr(align(4096))]
pub struct Buffer([u8; MAX_NODE_SIZE]);

impl Buffer {
    pub fn new() -> Box<Buffer> {
        Box::new(Buffer([0; MAX_NODE_SIZE]))
    }
}

/// A device of the filesystem that we can read.
struct Device {
    path: PathBuf,
    file: File,
}

impl Device {
    /// Open the block device or image file `path`. Reads go around the page cache, because the
    /// kernel writes a mounted filesystem's btrees without updating the block device's cache.
    fn open(path: &Path) -> Result<Device, String> {
        let open = |flags| File::options().read(true).custom_flags(flags).open(path);
        let file = open(libc::O_DIRECT).or_else(|error| {
            // Some filesystems can't do that with an image file.
            if error.raw_os_error() == Some(libc::EINVAL) { open(0) } else { Err(error) }
        });
        let file = file.map_err(|error| format!("can't open {}: {error}", path.display()))?;
        Ok(Device { path: path.to_owned(), file })
    }

    /// Read `length` bytes at `address` into the start of `buffer`, and return them.
    fn read<'a>(&self, address: u64, length: usize, buffer: &'a mut Buffer) -> Result<&'a [u8], String> {
        assert!(address.is_multiple_of(ALIGNMENT as u64) && length.is_multiple_of(ALIGNMENT), "{length} bytes at {address} are aligned");
        let bytes = &mut buffer.0[..length];
        self.file.read_exact_at(bytes, address).map_err(|error| format!("can't read {} at {address}: {error}", self.path.display()))?;
        Ok(bytes)
    }

    fn superblock(&self) -> Result<Superblock, String> {
        let mut buffer = Buffer::new();
        let bytes = self.read(SUPERBLOCKS[0], SUPERBLOCK_SIZE, &mut buffer)?;
        Superblock::decode(bytes, SUPERBLOCKS[0]).map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

/// The root of a btree.
#[derive(Clone, Copy, Debug)]
pub struct Root {
    /// The tree's ID.
    pub tree: u64,
    pub pointer: Pointer,
    /// Whether the kernel is freeing the tree, so that it may point to blocks that were reused.
    pub is_dying: bool,
}

/// A block of a btree that a walk found. Of a leaf, nothing was read.
#[derive(Clone, Copy, Debug)]
pub struct Found {
    /// The ID of the tree. If several trees share the block, it is the lowest of those that the kernel isn't freeing.
    pub tree: u64,
    /// The first key in the block, or less.
    pub key: Key,
    pub pointer: Pointer,
    /// How many trees have the block.
    pub sharers: u32,
}

/// What a walk through btrees found.
#[derive(Default)]
pub struct Walk {
    /// In the order of the trees' IDs, and then of the keys.
    pub leaves: Vec<Found>,
    /// The blocks that aren't leaves, in no order.
    pub nodes: Vec<Found>,
}

impl Walk {
    /// The leaves of the tree with this ID.
    pub fn leaves_of(&self, tree: u64) -> &[Found] {
        let start = self.leaves.partition_point(|leaf| leaf.tree < tree);
        let end = self.leaves.partition_point(|leaf| leaf.tree <= tree);
        &self.leaves[start..end]
    }
}

/// Open the block devices or image files `paths`, which have to be of one filesystem. Returns the newest of their
/// superblocks, and the devices by their IDs.
fn open_devices(paths: &[PathBuf]) -> Result<(Superblock, BTreeMap<u64, Device>), String> {
    let mut devices = BTreeMap::new();
    let mut newest: Option<Superblock> = None;
    for path in paths {
        let device = Device::open(path)?;
        let superblock = device.superblock()?;
        if newest.as_ref().is_some_and(|newest| newest.fsid != superblock.fsid) {
            return Err(format!("{} is of another filesystem than {}", path.display(), paths[0].display()));
        }
        devices.insert(superblock.device.id, device);
        if newest.as_ref().is_none_or(|newest| newest.generation < superblock.generation) {
            newest = Some(superblock);
        }
    }
    Ok((newest.ok_or("no devices")?, devices))
}

/// The superblock that `Filesystem::open` would begin with.
pub fn superblock(paths: &[PathBuf]) -> Result<Superblock, String> {
    Ok(open_devices(paths)?.0)
}

/// A filesystem as one of its superblocks has it.
pub struct Filesystem {
    pub superblock: Superblock,
    /// The devices that the filesystem has, in the order of their IDs.
    pub device_items: Vec<DeviceItem>,
    /// The chunks, by the logical addresses at which they begin.
    pub chunks: BTreeMap<u64, Chunk>,
    /// Those of the filesystem's devices that we have, by their IDs.
    devices: BTreeMap<u64, Device>,
}

impl Filesystem {
    /// Open the filesystem that is on the block devices or image files `paths`: all of its devices,
    /// or at least enough of them to read its btrees.
    pub fn open(paths: &[PathBuf]) -> Result<Filesystem, String> {
        let (superblock, devices) = open_devices(paths)?;
        let chunks = superblock.system_chunks.iter().cloned().collect();
        let mut filesystem = Filesystem { superblock, device_items: Vec::new(), chunks, devices };

        // The superblock has the chunks that the chunk tree is in, and that tree has all chunks.
        let walk = filesystem.walk(&[Root { tree: format::tree::CHUNK, pointer: filesystem.superblock.chunk_tree, is_dying: false }])?;
        let leaves: Vec<Pointer> = walk.leaves.iter().map(|leaf| leaf.pointer).collect();
        let items = filesystem.read_all(&leaves, |block| {
            let owned = block.items().map(|(key, data)| (key, data.to_vec()));
            owned.collect::<Vec<_>>()
        })?;
        for (key, data) in items.into_iter().flatten() {
            if key.kind == item::CHUNK {
                let chunk = Chunk::decode(&data).ok_or_else(|| format!("the chunk at {} is damaged, or of a kind that btratlas doesn't know", key.offset))?;
                filesystem.chunks.insert(key.offset, chunk);
            } else if key.kind == item::DEV {
                filesystem.device_items.push(DeviceItem::decode(&data).ok_or("a device's item is damaged")?);
            }
        }
        Ok(filesystem)
    }

    /// The chunk that has the logical address `address`, and where it begins.
    pub fn chunk_at(&self, address: u64) -> Option<(u64, &Chunk)> {
        let (&start, chunk) = self.chunks.range(..=address).next_back()?;
        (address - start < chunk.length).then_some((start, chunk))
    }

    /// Read `length` bytes at the logical address `address`, which are within one stripe, into
    /// `buffer`. Tries each mirror until `accept` returns something for what was read, and fails
    /// with the last one's error.
    pub fn read<T>(&self, address: u64, length: usize, buffer: &mut Buffer, mut accept: impl FnMut(&[u8]) -> Result<T, String>) -> Result<T, String> {
        let (start, chunk) = self.chunk_at(address).ok_or_else(|| format!("no chunk has the address {address}"))?;
        let mut result = Err(format!("the device with the address {address} is missing: the filesystem has {}, and btratlas {}", self.superblock.device_count, self.devices.len()));
        for (id, physical) in chunk.places(address - start) {
            let Some(device) = self.devices.get(&id) else {
                continue;
            };
            result = device.read(physical, length, buffer).and_then(&mut accept);
            if result.is_ok() {
                break;
            }
        }
        result
    }

    /// Read the blocks of btrees that `pointers` point to, in that order, and call `each` with
    /// every one, until `deadline`. Returns what it returned, or why a block couldn't be read;
    /// after the deadline, for the first of `pointers` only.
    pub fn read_blocks<T: Send>(&self, pointers: &[Pointer], deadline: Option<Instant>, each: impl Fn(Block) -> T + Sync) -> Vec<Result<T, String>> {
        parallel::map(pointers.len(), deadline, Buffer::new, |buffer, index| {
            let pointer = pointers[index];
            self.read(pointer.address, self.superblock.node_size as usize, buffer, |bytes| Block::check(bytes, pointer, &self.superblock).map(&each))
        })
    }

    /// Like `read_blocks`, but all of the blocks have to be there.
    pub fn read_all<T: Send>(&self, pointers: &[Pointer], each: impl Fn(Block) -> T + Sync) -> Result<Vec<T>, String> {
        self.read_blocks(pointers, None, each).into_iter().collect()
    }

    /// Find all blocks of the btrees `roots`, by reading those that aren't leaves.
    pub fn walk(&self, roots: &[Root]) -> Result<Walk, String> {
        let mut walk = Walk::default();
        let dying: HashSet<u64> = roots.iter().filter(|root| root.is_dying).map(|root| root.tree).collect();
        // Nearly always there are none.
        let is_dying = |tree: u64| !dying.is_empty() && dying.contains(&tree);
        // What was found and not read yet, by level. Going down one level of all trees at a time
        // keeps every thread busy, and means that all who share a block come to it together.
        let mut found: Vec<Vec<Found>> = vec![Vec::new(); 256];
        for root in roots {
            found[usize::from(root.pointer.level)].push(Found { tree: root.tree, key: Key::default(), pointer: root.pointer, sharers: 1 });
        }
        for level in (0..found.len()).rev() {
            let mut blocks = std::mem::take(&mut found[level]);
            // A tree that is being freed can point to an address where another block is by now, of a later generation.
            // Those are two blocks, of which only the later one can be read.
            blocks.sort_unstable_by_key(|block| (block.pointer.address, Reverse(block.pointer.generation), is_dying(block.tree), block.tree, block.key));
            blocks.dedup_by(|later, first| {
                let is_same = later.pointer == first.pointer;
                if is_same {
                    first.sharers = first.sharers.saturating_add(later.sharers);
                }
                is_same
            });
            if level == 0 {
                walk.leaves = blocks;
                break;
            }
            let pointers: Vec<Pointer> = blocks.iter().map(|block| block.pointer).collect();
            let children = self.read_blocks(&pointers, None, |block| block.pointers().collect::<Vec<_>>());
            for (parent, children) in blocks.iter().zip(children) {
                // The tree is one that isn't being freed, if any such tree has the block.
                if children.is_err() && is_dying(parent.tree) {
                    continue;
                }
                walk.nodes.push(*parent);
                found[level - 1].extend(children?.into_iter().map(|(key, pointer)| Found { key, pointer, ..*parent }));
            }
        }
        walk.leaves.sort_unstable_by_key(|leaf| (leaf.tree, leaf.key));
        Ok(walk)
    }
}

/// Tell the UUID of the mounted btrfs filesystem that the directory `path` is on, or None if it isn't on btrfs.
fn mounted_at(path: &Path) -> io::Result<Option<format::Uuid>> {
    // struct btrfs_ioctl_fs_info_args: max_id, num_devices, fsid, ...
    const FS_INFO: libc::Ioctl = 0x8400941fu32 as libc::Ioctl;
    let file = File::open(path)?;
    let mut answer = [0u8; 1024];
    if unsafe { libc::ioctl(file.as_raw_fd(), FS_INFO, answer.as_mut_ptr()) } != 0 {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL | libc::EOPNOTSUPP)) { Ok(None) } else { Err(error) };
    }
    Ok(Some(format::Uuid(answer[16..32].try_into().unwrap())))
}

/// The devices of the mounted filesystem with this UUID, or None if it isn't mounted.
fn mounted_devices(fsid: format::Uuid) -> Option<Vec<PathBuf>> {
    let names = std::fs::read_dir(format!("/sys/fs/btrfs/{fsid}/devices")).ok()?;
    // The kernel writes / as ! in the names there.
    let mut paths: Vec<PathBuf> = names.filter_map(|name| Some(Path::new("/dev").join(name.ok()?.file_name().to_str()?.replace('!', "/")))).collect();
    paths.sort();
    Some(paths)
}

/// Find all devices of the filesystem that `given` names: a directory on a mounted btrfs filesystem, one device of a
/// mounted one, or all of the devices or image files of one that isn't mounted.
pub fn find_devices(given: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let [path] = given else {
        return Ok(given.to_vec());
    };
    let explain = |error: io::Error| format!("{}: {error}", path.display());
    let kind = std::fs::metadata(path).map_err(explain)?.file_type();
    let is_device = std::os::unix::fs::FileTypeExt::is_block_device(&kind);
    if kind.is_dir() {
        let fsid = mounted_at(path).map_err(explain)?.ok_or_else(|| format!("{} isn't on a btrfs filesystem", path.display()))?;
        return mounted_devices(fsid).ok_or_else(|| format!("can't find the devices of {} in /sys/fs/btrfs", path.display()));
    }
    // An image file may be mounted too, but then the devices are loop devices, which have the
    // same data.
    let mounted = if is_device { mounted_devices(Device::open(path)?.superblock()?.fsid) } else { None };
    Ok(mounted.unwrap_or_else(|| given.to_vec()))
}
