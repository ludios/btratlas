//! Looking up, in the filesystem as it is now, which files use an extent.

use crate::disk::{Buffer, Filesystem};
use crate::format::{Block, ExtentItem, FileExtent, Key, Pointer, Reference, RootItem, Uuid, item, tree, u16_at, u64_at};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How many names are looked up for the selected extent. One in a large file with many snapshots can have
/// thousands.
const MOST_NAMES: usize = 20;
/// How many items are read of those that say who uses an extent: there can be one for each reference.
const MOST_ITEMS: usize = 2000;
/// How many extents of a square are looked up, those with the most of it first.
const MOST_EXTENTS: usize = 2000;
/// How often an extent is looked up if something can't be read: while the filesystem changes, blocks that were in use
/// when it was opened can be overwritten.
const ATTEMPTS: usize = 3;
/// How many blocks of btrees are kept in memory.
const MOST_BLOCKS: usize = 16384;
/// How many directories deep a file can be: more would mean that they go in circles.
const DEPTH: usize = 1000;
/// How many bytes a compressed extent can have after decompression.
const COMPRESSED: u64 = 128 * 1024;
/// The first directory of each tree with files.
const FIRST_INODE: u64 = 256;

/// An extent of data that a scan found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DataExtent {
    /// Its logical address.
    pub address: u64,
    pub length: u64,
    /// The transaction that wrote it.
    pub generation: u32,
}

/// The files that use an extent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Users {
    /// The paths of files, from the filesystem's top, as `readable` returns them: first those in the subvolumes that
    /// the extent's references name.
    pub names: Vec<String>,
    /// Whether there may be more.
    pub has_more: bool,
}

/// An item: its key and its data.
type Item = (Key, Vec<u8>);

/// `name` as text that can be shown on a terminal: bytes that aren't UTF-8 are escaped, and so are
/// characters that could control the terminal, change the direction of the text, or not be seen.
fn readable(name: &[u8]) -> String {
    let mut text = String::new();
    for chunk in name.utf8_chunks() {
        for character in chunk.valid().chars() {
            let is_hidden = matches!(character, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}');
            if character.is_control() || is_hidden || character == '\\' {
                text.extend(character.escape_default());
            } else {
                text.push(character);
            }
        }
        for byte in chunk.invalid() {
            text += &format!("\\x{byte:02x}");
        }
    }
    text
}

/// Whether the item with the key `key` and the data `data` is a file's use of `extent`.
fn is_user(extent: DataExtent, key: Key, data: &[u8]) -> bool {
    key.kind == item::EXTENT_DATA && matches!(FileExtent::decode(data), Some(FileExtent::Regular(used)) if used.address == extent.address)
}

/// A filesystem in which things are looked up. As it goes on changing, and what was read is kept, it is only good for
/// a short time.
pub struct Finder {
    filesystem: Filesystem,
    /// The root of each tree.
    roots: BTreeMap<u64, Pointer>,
    /// The blocks of btrees that were read last, up to MOST_BLOCKS.
    blocks: HashMap<Pointer, Rc<Vec<u8>>>,
    buffer: Box<Buffer>,
}

impl Finder {
    /// Open the filesystem on `devices`. Fails if its UUID isn't `fsid`.
    pub fn open(devices: &[PathBuf], fsid: Uuid) -> Result<Finder, String> {
        let filesystem = Filesystem::open(devices)?;
        if filesystem.superblock.fsid != fsid {
            return Err("another filesystem is there now".to_string());
        }
        let roots = BTreeMap::from([(tree::ROOT, filesystem.superblock.root_tree)]);
        let mut finder = Finder { filesystem, roots, blocks: HashMap::new(), buffer: Buffer::new() };
        let mut roots = Vec::new();
        finder.visit(tree::ROOT, Key::default(), Key { object: u64::MAX, kind: u8::MAX, offset: u64::MAX }, &mut |key, data| {
            // A deleted subvolume is there until the kernel has freed its tree.
            let root = (key.kind == item::ROOT).then_some(data).and_then(RootItem::decode);
            roots.extend(root.filter(|root| root.references > 0 || !tree::has_files(key.object)).map(|root| (key.object, root.pointer)));
            true
        })?;
        finder.roots.extend(roots);
        Ok(finder)
    }

    /// The bytes of the block that `pointer` points to, after `Block::check`.
    fn block(&mut self, pointer: Pointer) -> Result<Rc<Vec<u8>>, String> {
        if let Some(bytes) = self.blocks.get(&pointer) {
            return Ok(bytes.clone());
        }
        let superblock = &self.filesystem.superblock;
        let check = |bytes: &[u8]| Block::check(bytes, pointer, superblock).map(|_| bytes.to_vec());
        let bytes = Rc::new(self.filesystem.read(pointer.address, superblock.node_size as usize, &mut self.buffer, check)?);
        if self.blocks.len() >= MOST_BLOCKS {
            self.blocks.clear();
        }
        self.blocks.insert(pointer, bytes.clone());
        Ok(bytes)
    }

    /// Call `each` with the items from the key `from` up to `to` of the tree `tree`, until it returns false.
    fn visit(&mut self, tree: u64, from: Key, to: Key, each: &mut dyn FnMut(Key, &[u8]) -> bool) -> Result<(), String> {
        let root = *self.roots.get(&tree).ok_or_else(|| format!("there is no tree {tree} any more"))?;
        self.visit_below(root, from, to, each).map(|_| ())
    }

    /// Like `visit`, for the part of a tree at `pointer`. Returns whether `each` always returned true.
    fn visit_below(&mut self, pointer: Pointer, from: Key, to: Key, each: &mut dyn FnMut(Key, &[u8]) -> bool) -> Result<bool, String> {
        let bytes = self.block(pointer)?;
        let block = Block::checked(&bytes);
        if pointer.level == 0 {
            return Ok(block.items().filter(|&(key, _)| key >= from && key <= to).all(|(key, data)| each(key, data)));
        }
        let children: Vec<(Key, Pointer)> = block.pointers().collect();
        // A child has the keys from its first one up to the next child's.
        let first = children.partition_point(|&(first, _)| first <= from).saturating_sub(1);
        for &(_, child) in children[first..].iter().take_while(|&&(first, _)| first <= to) {
            if !self.visit_below(child, from, to, each)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The items of the tree `tree` whose keys have the object `object` and one of the types `kinds` (the first and the
    /// last), up to MOST_ITEMS.
    fn items(&mut self, tree: u64, object: u64, kinds: (u8, u8)) -> Result<Vec<Item>, String> {
        let mut found = Vec::new();
        self.visit(tree, Key { object, kind: kinds.0, offset: 0 }, Key { object, kind: kinds.1, offset: u64::MAX }, &mut |key, data| {
            found.push((key, data.to_vec()));
            found.len() < MOST_ITEMS
        })?;
        Ok(found)
    }

    /// The items of the extent tree about the extent at `address`: its own, and those for the references that
    /// didn't fit in there. None if nothing is there now.
    fn extent(&mut self, address: u64) -> Result<Option<Vec<Item>>, String> {
        let items = self.items(tree::EXTENT, address, (item::EXTENT, item::SHARED_DATA_REF))?;
        Ok(items.first().is_some_and(|(key, _)| matches!(key.kind, item::EXTENT | item::METADATA)).then_some(items))
    }

    /// Where files can use `extent` according to `reference`, one of its references: the inode's number, and the first
    /// and the last offset in the file at which there can be an item for it.
    fn places(&mut self, extent: DataExtent, reference: Reference) -> Result<Vec<(u64, u64, u64)>, String> {
        match reference {
            Reference::File { inode, offset, .. } => {
                // Below 0 if the file has only a later part of the extent.
                let first = if (offset as i64) < 0 { 0 } else { offset };
                Ok(vec![(inode, first, offset.wrapping_add(extent.length.max(COMPRESSED) - 1))])
            }
            Reference::SharedFile { parent, .. } => {
                let items = self.extent(parent)?;
                let leaf = items.as_ref().and_then(|items| ExtentItem::decode(items[0].0, &items[0].1)).filter(|item| item.level == Some(0));
                let pointer = Pointer { address: parent, generation: leaf.ok_or("a leaf that used the extent is gone")?.generation, level: 0 };
                let bytes = self.block(pointer)?;
                let users = Block::checked(&bytes).items().filter(|&(key, data)| is_user(extent, key, data));
                Ok(users.map(|(key, _)| (key.object, key.offset, key.offset)).collect())
            }
            Reference::Tree { .. } | Reference::SharedTree { .. } => Ok(Vec::new()),
        }
    }

    /// The names of the inode `inode` of the tree `tree`, each with the directory's inode.
    fn names(&mut self, tree: u64, inode: u64) -> Result<Vec<(u64, Vec<u8>)>, String> {
        let mut names = Vec::new();
        for (key, data) in self.items(tree, inode, (item::INODE_REF, item::INODE_EXTREF))? {
            // The two have the name's length and the name at the end, and the first has the directory's inode in
            // its key.
            let header = if key.kind == item::INODE_REF { 10 } else { 18 };
            let mut rest = &data[..];
            while rest.len() >= header {
                let directory = if key.kind == item::INODE_REF { key.offset } else { u64_at(rest, 0) };
                let length = usize::from(u16_at(rest, header - 2));
                let Some(name) = rest.get(header..header + length) else {
                    break;
                };
                names.push((directory, name.to_vec()));
                rest = &rest[header + length..];
            }
        }
        Ok(names)
    }

    /// The path, from the filesystem's top, of what has the name `name` in the directory with the inode `directory` of
    /// the tree `tree`.
    fn path(&mut self, tree: u64, directory: u64, name: Vec<u8>) -> Result<Vec<u8>, String> {
        let mut tree = tree;
        let mut directory = directory;
        let mut parts = vec![name];
        for _ in 0..DEPTH {
            let next = if directory != FIRST_INODE {
                self.names(tree, directory)?.into_iter().next()
            } else if tree == tree::FS {
                parts.reverse();
                return Ok(parts.join(&b'/'));
            } else {
                // A subvolume is in a directory of another one: struct btrfs_root_ref.
                let items = self.items(tree::ROOT, tree, (item::ROOT_BACKREF, item::ROOT_BACKREF))?;
                items.first().filter(|(_, data)| data.len() >= 18).map(|(key, data)| {
                    tree = key.offset;
                    (u64_at(data, 0), data[18..].iter().copied().take(usize::from(u16_at(data, 16))).collect())
                })
            };
            let (parent, name) = next.ok_or("a directory of the file is gone")?;
            directory = parent;
            parts.push(name);
        }
        Err("the file's directories go in circles".to_string())
    }

    /// The paths, up to `most` of them, of the file in the tree `tree` that uses `extent` at `place`, which `places`
    /// returned; an error instead of each that can't be found. None if that file isn't there, or doesn't use the extent
    /// there.
    fn paths(&mut self, extent: DataExtent, tree: u64, place: (u64, u64, u64), most: usize) -> Result<Option<Vec<Result<String, String>>>, String> {
        let (inode, first, last) = place;
        let key = |offset: u64| Key { object: inode, kind: item::EXTENT_DATA, offset };
        let mut is_there = false;
        self.visit(tree, key(first), key(last), &mut |key, data| {
            is_there = is_user(extent, key, data);
            !is_there
        })?;
        if !is_there {
            return Ok(None);
        }
        // A file that was deleted while it is open has no name.
        let names = self.names(tree, inode)?.into_iter().take(most);
        Ok(Some(names.map(|(directory, name)| self.path(tree, directory, name).map(|path| readable(&path))).collect()))
    }

    /// Find up to `most` names of files that use `extent`, or fewer if `is_wanted` returns false before that. None if the
    /// extent isn't there any more. Fails only if no name was found.
    pub fn users(&mut self, extent: DataExtent, most: usize, is_wanted: &dyn Fn() -> bool) -> Result<Option<Users>, String> {
        let is_same = |items: &Vec<Item>| {
            let (key, data) = &items[0];
            key.kind == item::EXTENT && key.offset == extent.length && ExtentItem::decode(*key, data).is_some_and(|item| item.generation == u64::from(extent.generation))
        };
        let Some(items) = self.extent(extent.address)?.filter(is_same) else {
            return Ok(None);
        };
        let mut references = ExtentItem::decode(items[0].0, &items[0].1).map_or(Vec::new(), |item| item.inline_references());
        references.extend(items[1..].iter().filter_map(|(key, data)| Reference::decode(key.kind, key.offset, data)));
        // In the same order each time, so that the first name is mostly the same one for all extents of a file.
        references.sort_by_key(|reference| match *reference {
            Reference::File { root, inode, offset, .. } => (root, inode, offset),
            Reference::SharedFile { parent, .. } => (u64::MAX, parent, 0),
            Reference::Tree { .. } | Reference::SharedTree { .. } => (u64::MAX, u64::MAX, 0),
        });
        let mut users = Users { names: Vec::new(), has_more: items.len() >= MOST_ITEMS };
        let is_enough = |names: &[String]| names.len() >= most || !is_wanted();
        let mut failure = None;
        let mut seen = HashSet::new();
        let subvolumes: Vec<u64> = self.roots.keys().copied().filter(|&tree| tree::has_files(tree)).collect();
        for reference in references {
            if is_enough(&users.names) {
                break;
            }
            let named = match reference {
                // Balance also uses extents, in a tree without named files.
                Reference::File { root, .. } if !tree::has_files(root) => continue,
                Reference::File { root, .. } => Some(root),
                _ => None,
            };
            // A snapshot has the same inodes, at the same places in their files, but the extent's references only name the
            // tree that the snapshot was made of, or a leaf that all of them share.
            let trees = named.into_iter().chain(subvolumes.iter().copied().filter(|&tree| Some(tree) != named));
            let places = self.places(extent, reference).unwrap_or_else(|error| {
                failure = Some(error);
                Vec::new()
            });
            for (tree, &place) in trees.flat_map(|tree| places.iter().map(move |place| (tree, place))) {
                if is_enough(&users.names) {
                    break;
                }
                if seen.contains(&(tree, place.0)) || !self.roots.contains_key(&tree) {
                    continue;
                }
                match self.paths(extent, tree, place, most - users.names.len()) {
                    Ok(Some(paths)) => {
                        for path in paths {
                            match path {
                                Ok(path) => users.names.push(path),
                                Err(error) => failure = Some(error),
                            }
                        }
                        seen.insert((tree, place.0));
                    }
                    Ok(None) => {}
                    Err(error) => failure = Some(error),
                }
            }
        }
        users.has_more |= is_enough(&users.names) || failure.is_some();
        failure.filter(|_| users.names.is_empty()).map_or(Ok(Some(users)), Err)
    }
}

/// What `Finder::users` found for an extent.
type Found = Result<Option<Users>, String>;

/// Look up `extents` in the filesystem on `devices`, which has the UUID `fsid`, and send what is found for each of them to
/// `found`, until `is_wanted` returns false.
fn look_up(devices: &[PathBuf], fsid: Uuid, extents: &[DataExtent], found: &Sender<Found>, is_wanted: &dyn Fn() -> bool) {
    let mut finder = Finder::open(devices, fsid);
    for (index, &extent) in extents.iter().enumerate() {
        // One more than is shown, to find out whether there are more.
        let most = if index == 0 { MOST_NAMES + 1 } else { 1 };
        let mut users = Err(String::new());
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                finder = Finder::open(devices, fsid);
            }
            users = match &mut finder {
                Ok(finder) => finder.users(extent, most, is_wanted),
                Err(error) => Err(error.clone()),
            };
            if users.is_ok() || !is_wanted() {
                break;
            }
        }
        if let Ok(Some(users)) = &mut users {
            users.names.truncate(MOST_NAMES);
        }
        // If the filesystem can't be opened any more, the other extents would fail like this one.
        if !is_wanted() || found.send(users).is_err() || finder.is_err() {
            return;
        }
    }
}

/// A thread that looks up files.
struct Lookup {
    thread: JoinHandle<()>,
    /// Where the thread sends what it finds.
    found: Receiver<Found>,
    /// The thread stops when this is gone.
    _wanted: Arc<()>,
}

/// The files in a square of the map, as far as they were looked up. A thread does that, because it can take long on a slow
/// disk, or if there are many snapshots.
pub struct Files {
    /// The extents of data in the square, each with how many bytes of it are in there, in the order in which they are
    /// looked up.
    pub extents: Vec<(DataExtent, u64)>,
    /// What was found for the first ones.
    users: Vec<Found>,
    /// The thread, from its start until everything was found.
    lookup: Option<Lookup>,
    /// When something was last taken from the thread.
    received: Option<Instant>,
}

/// What the bytes of a square belong to, if it isn't a file with a name.
#[derive(Debug, Default, PartialEq)]
pub struct Rest {
    /// Files without a name: they were deleted, but something still has them open.
    pub nameless: u64,
    /// Extents that aren't there any more.
    pub gone: u64,
    /// Those that couldn't be looked up, and those that weren't yet.
    pub failed: u64,
    pub unknown: u64,
}

impl Files {
    pub fn new(extents: Vec<(DataExtent, u64)>) -> Files {
        Files { extents, users: Vec::new(), lookup: None, received: None }
    }

    pub fn is_started(&self) -> bool {
        self.lookup.is_some()
    }

    /// Whether something was found.
    pub fn has_begun(&self) -> bool {
        !self.users.is_empty()
    }

    /// How long ago `receive` last took something, if it ever did.
    pub fn age(&self) -> Option<Duration> {
        self.received.map(|time| time.elapsed())
    }

    pub fn is_done(&self) -> bool {
        self.users.len() >= self.extents.len().min(MOST_EXTENTS)
    }

    /// Start to look up the extents in the filesystem on `devices`, which has the UUID `fsid`.
    pub fn start(&mut self, devices: Vec<PathBuf>, fsid: Uuid) {
        let extents: Vec<DataExtent> = self.extents.iter().take(MOST_EXTENTS).map(|&(extent, _)| extent).collect();
        let (sender, found) = channel();
        let wanted = Arc::new(());
        let is_wanted: Weak<()> = Arc::downgrade(&wanted);
        let thread = thread::spawn(move || look_up(&devices, fsid, &extents, &sender, &|| is_wanted.strong_count() > 0));
        self.lookup = Some(Lookup { thread, found, _wanted: wanted });
    }

    /// Take what the thread found since the last time. Returns whether that is something. Panics if the thread did.
    pub fn receive(&mut self) -> bool {
        let Some(lookup) = &self.lookup else {
            return false;
        };
        let before = self.users.len();
        let has_ended = loop {
            match lookup.found.try_recv() {
                Ok(found) => self.users.push(found),
                Err(error) => break error == TryRecvError::Disconnected,
            }
        };
        if has_ended {
            if let Some(Err(panic)) = self.lookup.take().map(|lookup| lookup.thread.join()) {
                std::panic::resume_unwind(panic);
            }
            // It only ends before it has looked everything up if the filesystem can't be opened any more.
            if let Some(Err(error)) = self.users.last().cloned() {
                self.users.resize(self.extents.len().min(MOST_EXTENTS), Err(error));
            }
            assert!(self.is_done(), "the thread looked everything up");
        }
        let has_received = self.users.len() > before;
        if has_received {
            self.received = Some(Instant::now());
        }
        has_received
    }

    /// Which files use `extent`, if that was looked up. Only the first extent has more than one name.
    pub fn of(&self, extent: DataExtent) -> Option<&Found> {
        self.users.get(self.extents.iter().position(|&(other, _)| other == extent)?)
    }

    /// How many bytes of the square each file has, the most first, and what else there is. The extents that several files
    /// use only count for the first one.
    pub fn by_name(&self) -> (Vec<(&str, u64)>, Rest) {
        let mut names: HashMap<&str, u64> = HashMap::new();
        let mut rest = Rest::default();
        for (index, &(_, bytes)) in self.extents.iter().enumerate() {
            let place = match self.users.get(index) {
                Some(Ok(Some(Users { names: found, has_more }))) => match found.first() {
                    Some(name) => names.entry(name).or_default(),
                    None if *has_more => &mut rest.failed,
                    None => &mut rest.nameless,
                },
                Some(Ok(None)) => &mut rest.gone,
                Some(Err(_)) => &mut rest.failed,
                None => &mut rest.unknown,
            };
            *place += bytes;
        }
        let mut names: Vec<(&str, u64)> = names.into_iter().collect();
        names.sort_unstable_by_key(|&(name, bytes)| (std::cmp::Reverse(bytes), name));
        (names, rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_can_not_control_the_terminal() {
        assert_eq!(readable("caf\u{e9} \u{65e5}\u{672c}".as_bytes()), "caf\u{e9} \u{65e5}\u{672c}");
        assert_eq!(readable(b"a\x1b[2J\n\xff\\"), "a\\u{1b}[2J\\n\\xff\\\\");
        assert_eq!(readable("\u{9b}\u{202e}".as_bytes()), "\\u{9b}\\u{202e}");
    }
}
