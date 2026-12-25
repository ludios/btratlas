//! Looking up, in the filesystem as it is now, which files use an extent.

use crate::disk::{Buffer, Filesystem};
use crate::format::{Block, ExtentItem, FileExtent, Key, Pointer, Reference, RootItem, item, tree, u16_at, u64_at};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

/// How many names are looked up for an extent. One that all snapshots of a large file use can have
/// thousands.
const MOST_NAMES: usize = 20;
/// How many items are read to find them. Each reference can be an item.
const MOST_ITEMS: usize = 2000;
/// How many directories deep a file can be, and how many blocks of a btree are asked for the one above
/// them: more would mean that they go in circles.
const DEPTH: usize = 1000;

/// The files that use an extent.
#[derive(Debug, Default, PartialEq)]
pub struct Users {
    /// The paths of files, from the filesystem's top, as `readable` returns them.
    pub names: Vec<String>,
    /// Whether there are more.
    pub has_more: bool,
}

/// The first directory of each tree with files.
const FIRST_INODE: u64 = 256;

/// An item: its key and its data.
type Item = (Key, Vec<u8>);

/// A filesystem in which things are looked up.
struct Finder {
    filesystem: Filesystem,
    /// The root of each tree that was needed so far.
    roots: HashMap<u64, Pointer>,
    buffer: Box<Buffer>,
}

impl Finder {
    /// Add the items from the key `from` up to `to` in the part of a tree at `pointer` to `found`, until it has
    /// `most`.
    fn collect(&mut self, pointer: Pointer, from: Key, to: Key, most: usize, found: &mut Vec<Item>) -> Result<(), String> {
        let superblock = &self.filesystem.superblock;
        let children = self.filesystem.read(pointer.address, superblock.node_size as usize, &mut self.buffer, |bytes| {
            let block = Block::check(bytes, pointer, superblock)?;
            if pointer.level > 0 {
                return Ok(block.pointers().collect::<Vec<_>>());
            }
            let items = block.items().filter(|&(key, _)| key >= from && key <= to);
            found.extend(items.take(most - found.len()).map(|(key, data)| (key, data.to_vec())));
            Ok(Vec::new())
        })?;
        for (index, &(first, child)) in children.iter().enumerate() {
            // A child has the keys up to the next one's first.
            let is_before = children.get(index + 1).is_some_and(|&(next, _)| next <= from);
            if !is_before && first <= to && found.len() < most {
                self.collect(child, from, to, most, found)?;
            }
        }
        Ok(())
    }

    /// The items of the tree with the ID `tree` whose keys have the object `object` and one of the types
    /// `kinds` (the first and the last), up to MOST_ITEMS.
    fn items(&mut self, tree: u64, object: u64, kinds: (u8, u8)) -> Result<Vec<Item>, String> {
        let root = self.root(tree)?;
        let mut found = Vec::new();
        self.collect(root, Key { object, kind: kinds.0, offset: 0 }, Key { object, kind: kinds.1, offset: u64::MAX }, MOST_ITEMS, &mut found)?;
        Ok(found)
    }

    fn root(&mut self, tree: u64) -> Result<Pointer, String> {
        if tree == tree::ROOT {
            return Ok(self.filesystem.superblock.root_tree);
        }
        if let Some(&root) = self.roots.get(&tree) {
            return Ok(root);
        }
        let items = self.items(tree::ROOT, tree, (item::ROOT, item::ROOT))?;
        let root = items.last().and_then(|(_, data)| RootItem::decode(data)).ok_or_else(|| format!("there is no tree {tree} any more"))?.pointer;
        self.roots.insert(tree, root);
        Ok(root)
    }

    /// What the extent tree says of the extent at `address`: its item's key and data, and the items for the
    /// references that didn't fit in there. None if nothing is there now.
    fn extent(&mut self, address: u64) -> Result<Option<Vec<Item>>, String> {
        let items = self.items(tree::EXTENT, address, (item::EXTENT, item::SHARED_DATA_REF))?;
        Ok(items.first().is_some_and(|(key, _)| matches!(key.kind, item::EXTENT | item::METADATA)).then_some(items))
    }

    /// The references that `items`, from `extent`, have.
    fn references(items: &[Item]) -> Vec<Reference> {
        let mut references = ExtentItem::decode(items[0].0, &items[0].1).map_or(Vec::new(), |item| item.inline_references());
        references.extend(items[1..].iter().filter_map(|(key, data)| Reference::decode(key.kind, key.offset, data)));
        references
    }

    /// A pointer to the block of a btree at `address`, and one of the trees that have it now.
    fn block(&mut self, address: u64) -> Result<(Pointer, u64), String> {
        let gone = || format!("the btree's block at {address} is gone");
        let mut pointer = None;
        let mut next = address;
        for _ in 0..DEPTH {
            let items = self.extent(next)?.ok_or_else(gone)?;
            let found = ExtentItem::decode(items[0].0, &items[0].1).ok_or_else(gone)?;
            pointer = pointer.or(Some(Pointer { address, generation: found.generation, level: found.level.ok_or_else(gone)? }));
            let references = Finder::references(&items);
            if let Some(root) = references.iter().find_map(|reference| if let Reference::Tree { root } = reference { Some(*root) } else { None }) {
                return Ok((pointer.expect("set above"), root));
            }
            // It belongs to whichever trees have the block above it.
            next = references.iter().find_map(|reference| if let Reference::SharedTree { parent } = reference { Some(*parent) } else { None }).ok_or_else(gone)?;
        }
        Err(gone())
    }

    /// The inodes that `reference`, one to the extent at `address`, is from: each with its tree's ID.
    fn inodes(&mut self, address: u64, reference: Reference) -> Result<Vec<(u64, u64)>, String> {
        match reference {
            Reference::File { root, inode, .. } => Ok(vec![(root, inode)]),
            Reference::SharedFile { parent, .. } => {
                let (pointer, root) = self.block(parent)?;
                let mut items = Vec::new();
                self.collect(pointer, Key::default(), Key { object: u64::MAX, kind: u8::MAX, offset: u64::MAX }, usize::MAX, &mut items)?;
                let is_user = |key: &Key, data: &[u8]| key.kind == item::EXTENT_DATA && matches!(FileExtent::decode(data), Some(FileExtent::Regular(extent)) if extent.address == address);
                Ok(items.iter().filter(|(key, data)| is_user(key, data)).map(|(key, _)| (root, key.object)).collect())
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

    /// The path of the inode `inode` of the tree `tree` from the filesystem's top, as it is with the name
    /// `name` in the directory `directory` of that tree.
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
}

/// Find the files that use the extent of data at the logical address `address` with `length` bytes, which
/// the transaction `generation` wrote, on the filesystem on `devices`. Fails if the extent isn't there
/// any more.
pub fn users(devices: &[PathBuf], address: u64, length: u64, generation: u32) -> Result<Users, String> {
    let mut finder = Finder { filesystem: Filesystem::open(devices)?, roots: HashMap::new(), buffer: Buffer::new() };
    let items = finder.extent(address)?.filter(|items| {
        let (key, data) = &items[0];
        key.kind == item::EXTENT && key.offset == length && ExtentItem::decode(*key, data).is_some_and(|item| item.generation == u64::from(generation))
    });
    let items = items.ok_or("the extent isn't there any more")?;
    let mut inodes = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut has_more = items.len() >= MOST_ITEMS;
    let mut problem = None;
    for reference in Finder::references(&items) {
        for (tree, inode) in finder.inodes(address, reference)? {
            if names.len() >= MOST_NAMES {
                has_more = true;
                break;
            }
            if !inodes.insert((tree, inode)) {
                continue;
            }
            // A file that was deleted while it is open has no name.
            for (directory, name) in finder.names(tree, inode).unwrap_or_default() {
                match finder.path(tree, directory, name) {
                    Ok(path) => {
                        names.insert(readable(&path));
                    }
                    Err(error) => problem = Some(error),
                }
            }
        }
    }
    if let Some(problem) = problem.filter(|_| names.is_empty()) {
        return Err(problem);
    }
    Ok(Users { names: names.into_iter().collect(), has_more })
}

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
