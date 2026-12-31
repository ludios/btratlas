//! Tests of whole scans, of images that mkfs.btrfs fills without root.

use crate::format::{Compression, Flags, HEADER, ITEM, SUPERBLOCKS, Uuid, crc32c, item, tree};
use crate::model::{Checksums, Content, Data, Form, Scan};
use crate::lookup::{DataExtent, Files, Finder, Rest};
use crate::panel::data_extent;
use crate::{scan, store};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const MIB: usize = 1 << 20;

/// A directory that is deleted at the end of a test.
pub struct Directory(pub PathBuf);

impl Directory {
    pub fn new() -> Directory {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!("btratlas-test.{}.{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).expect("the directory can be made");
        Directory(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `length` bytes that don't compress, different for each `seed`.
fn noise(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed;
    let words = std::iter::repeat_with(|| {
        // SplitMix64.
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = state;
        value = (value ^ value >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ value >> 27).wrapping_mul(0x94d049bb133111eb);
        (value ^ value >> 31).to_le_bytes()
    });
    words.flatten().take(length).collect()
}

/// Make an image with mkfs.btrfs and `options` in `directory`, that has: 2 files of 1 MiB with the same
/// noise, one with 3 MiB of text, no line of which is there twice, one with 1 MiB of zeros, and 1000
/// small ones.
fn make_image(directory: &Path, options: &[&str]) -> PathBuf {
    let root = directory.join("root");
    std::fs::create_dir(&root).expect("the directory can be made");
    let write = |name: String, data: &[u8]| std::fs::write(root.join(name), data).expect("the file can be written");
    write("noise".to_string(), &noise(1, MIB));
    write("same noise".to_string(), &noise(1, MIB));
    write("zeros".to_string(), &vec![0; MIB]);
    let text: String = (0..).map(|line| format!("line {line} has the square {}\n", line as u64 * line as u64)).take(200_000).collect();
    write("text".to_string(), &text.as_bytes()[..3 * MIB]);
    for index in 0..1000 {
        write(format!("small {index}"), &noise(index, 100));
    }
    let image = directory.join("image");
    std::fs::File::create(&image).and_then(|file| file.set_len(300 << 20)).expect("the image can be made");
    let output = Command::new("mkfs.btrfs").args(options).arg("--quiet").arg("--rootdir").arg(&root).arg(&image).output().expect("mkfs.btrfs is installed");
    assert!(output.status.success(), "mkfs.btrfs {options:?}: {}", String::from_utf8_lossy(&output.stderr));
    image
}

/// Every extent of data in `scan`: its length in bytes, and what is known of it.
fn data(scan: &Scan) -> Vec<(u64, Data)> {
    let extents = scan.groups.iter().flat_map(|group| &group.extents);
    extents.filter_map(|extent| if let Content::Data(data) = extent.content { Some((u64::from(extent.length) * u64::from(scan.sector_size), data)) } else { None }).collect()
}

/// Scan an image made with `options`, and check all that the scan says. `compression` is what the
/// options ask for.
fn check(options: &[&str], compression: Compression) {
    let directory = Directory::new();
    let image = make_image(&directory.0, options);
    let scan = scan::scan(std::slice::from_ref(&image), None, Duration::from_secs(20), &|line| println!("{line}")).expect("the scan works");
    assert_eq!(scan::count_wrong(&scan.groups, scan.sector_size), 0, "{options:?}");
    assert!(scan.groups.iter().any(|group| group.chunk.flags.has(Flags::METADATA) && !group.extents.is_empty()));

    let extents = data(&scan);
    let facts = |data: &Data| data.file.expect("every extent's file was read");
    let sector = u64::from(scan.sector_size);
    let round = |bytes: usize| (bytes as u64).next_multiple_of(sector);
    // Whether mkfs stores zeros at all, or leaves a hole, is its choice.
    let zeros: u64 = extents.iter().map(|(_, data)| u64::from(data.zero_sectors) * sector).sum();
    let noise: Vec<&(u64, Data)> = extents.iter().filter(|(_, data)| data.sample.is_some_and(|sample| sample.entropy > 250)).collect();
    if compression == Compression::None {
        assert_eq!(extents.iter().map(|extent| extent.0).sum::<u64>(), round(MIB) * 2 + round(3 * MIB) + zeros, "{options:?}");
        assert!([0, MIB as u64].contains(&zeros), "{options:?}: {zeros}");
        assert!(extents.iter().all(|(_, data)| data.sample.is_some() && facts(data).form == Form::Written(Compression::None)));
    } else {
        let compressed: Vec<_> = extents.iter().filter(|(_, data)| facts(data).form == Form::Written(compression)).collect();
        let originals: u64 = compressed.iter().map(|(_, data)| u64::from(facts(data).ram_sectors) * sector).sum();
        assert!(originals >= 3 * MIB as u64, "{options:?}: {originals}");
        assert!(compressed.iter().map(|extent| extent.0).sum::<u64>() * 2 < originals, "{options:?}");
        assert!(compressed.iter().all(|(_, data)| data.sample.is_none()));
    }
    assert_eq!(noise.iter().map(|extent| extent.0).sum::<u64>(), 2 * MIB as u64, "{options:?}");
    let copies: u64 = noise.iter().filter(|(_, data)| data.is_copy).map(|extent| extent.0).sum();
    assert_eq!(copies, MIB as u64, "{options:?}");
    assert!(extents.iter().all(|(_, data)| data.checksums == Checksums::All && facts(data).dead_sectors == Some(0)), "{options:?}");

    let mut finder = Finder::open(std::slice::from_ref(&image), scan.fsid).expect("the image can be read");
    for group in &scan.groups {
        for extent in group.extents.iter().filter(|extent| matches!(extent.content, Content::Data(_))) {
            let wanted = data_extent(&scan, group, extent).expect("it has data");
            let users = finder.users(wanted, 20, &|| true).expect("the image can be read").expect("the extent is there");
            assert!(users.names.len() == 1 && !users.has_more && ["noise", "same noise", "text", "zeros"].contains(&users.names[0].as_str()), "{options:?}: {users:?}");
            assert_eq!(finder.users(DataExtent { generation: wanted.generation + 1, ..wanted }, 20, &|| true), Ok(None));
        }
    }

    let wanted = scan.groups.iter().flat_map(|group| group.extents.iter().filter_map(|extent| data_extent(&scan, group, extent)));
    let mut files = Files::new(wanted.map(|extent| (extent, extent.length)).collect());
    files.start(vec![image], scan.fsid);
    while !files.is_done() {
        files.receive();
        std::thread::sleep(Duration::from_millis(1));
    }
    let (names, rest) = files.by_name();
    let length_of = |file: &str| names.iter().find(|(name, _)| *name == file).map(|&(_, bytes)| bytes);
    assert_eq!((length_of("noise"), length_of("same noise"), rest), (Some(MIB as u64), Some(MIB as u64), Rest::default()), "{options:?}: {names:?}");
    assert_eq!(names.iter().map(|&(_, bytes)| bytes).sum::<u64>(), extents.iter().map(|&(bytes, _)| bytes).sum::<u64>(), "{options:?}");

    let file = directory.0.join("1.scan");
    store::write(&scan, &file).expect("the scan can be written");
    assert!(store::read(&file).expect("the scan can be read") == scan);
}

#[test]
fn a_lookup_ends_if_the_filesystem_is_gone() {
    let extents = [1, 2, 3].map(|number| (DataExtent { address: number << 20, length: 4096, generation: 7 }, 4096));
    let mut files = Files::new(extents.to_vec());
    files.start(vec!["/nonexistent".into()], Uuid::default());
    while !files.is_done() {
        files.receive();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(matches!(files.of(extents[2].0), Some(Err(_))));
    assert_eq!(files.by_name(), (Vec::new(), Rest { failed: 3 * 4096, ..Rest::default() }));
}

#[test]
fn images_with_each_type_of_checksum() {
    for checksum in ["crc32c", "xxhash", "sha256", "blake2"] {
        check(&["--csum", checksum], Compression::None);
    }
}

#[test]
fn images_with_other_sizes_of_nodes_and_sectors() {
    for (node, sector) in [("4k", "4k"), ("64k", "4k"), ("16k", "16k"), ("64k", "64k")] {
        check(&["--nodesize", node, "--sectorsize", sector], Compression::None);
    }
}

#[test]
fn images_with_compression() {
    for (name, compression) in [("zlib", Compression::Zlib), ("lzo", Compression::Lzo), ("zstd", Compression::Zstd)] {
        check(&["--compress", name], compression);
    }
}

#[test]
fn images_without_the_newer_trees() {
    check(&["--features", "^free-space-tree,^block-group-tree"], Compression::None);
    check(&["--features", "^free-space-tree"], Compression::None);
    check(&["--features", "^block-group-tree"], Compression::None);
}

/// The options for an image that `add_free_space` can change.
const PLAIN: [&str; 6] = ["--nodesize", "16k", "--csum", "crc32c", "--metadata", "dup"];

/// Add an item to the free space tree on the image `path`, made with the options PLAIN, that says that the `length`
/// bytes at the logical address `address` are free. `scan` is a scan of the image as it is.
fn add_free_space(path: &Path, scan: &Scan, address: u64, length: u64) {
    let tree = scan.trees.iter().find(|tree| tree.id == tree::FREE_SPACE).expect("the image has a free space tree");
    assert_eq!(tree.level, 0, "the tree is a single leaf");
    let image = std::fs::File::options().read(true).write(true).open(path).expect("the image can be opened");
    let mut block = [0; 16 << 10];
    let mut edited = 0;
    for start in (0..image.metadata().expect("the image is there").len()).step_by(block.len()) {
        image.read_exact_at(&mut block, start).expect("the image can be read");
        // Earlier generations of the leaf are still on the image too.
        if block[32..48] != scan.fsid.0 || block[80..88] != tree.generation.to_le_bytes() || block[88..96] != tree::FREE_SPACE.to_le_bytes() {
            continue;
        }
        let count = u32::from_le_bytes(block[96..100].try_into().unwrap());
        // The new item comes first, whatever its address is: btratlas doesn't need the items to be in order.
        block.copy_within(HEADER..HEADER + count as usize * ITEM, HEADER + ITEM);
        // The item is only a key, so the place of its data is the end of the block, and the length of its data is 0.
        let place = (block.len() - HEADER) as u32;
        let item = [&address.to_le_bytes()[..], &[item::FREE_SPACE_EXTENT], &length.to_le_bytes(), &place.to_le_bytes(), &[0; 4]].concat();
        block[HEADER..][..ITEM].copy_from_slice(&item);
        block[96..100].copy_from_slice(&(count + 1).to_le_bytes());
        let checksum = crc32c(&block[32..]).to_le_bytes();
        block[..4].copy_from_slice(&checksum);
        image.write_all_at(&block, start).expect("the image can be written");
        edited += 1;
    }
    assert_eq!(edited, 2, "both copies of the leaf were changed");
}

#[test]
fn free_space_that_is_not_in_a_chunk_is_left_out() {
    let directory = Directory::new();
    let path = make_image(&directory.0, &PLAIN);
    let scan = || scan::scan(std::slice::from_ref(&path), None, Duration::from_secs(20), &|_| ()).expect("the scan works");
    let before = scan();
    // As versions of mkfs.btrfs before 6.16.1 leave it there.
    let (address, length) = (1 << 20, 4 << 20);
    assert!(before.group_at(address).is_none(), "no chunk is there");
    add_free_space(&path, &before, address, length);
    let after = scan();
    assert_eq!(scan::count_wrong(&after.groups, after.sector_size), 0);
    let free = |scan: &Scan| scan.groups.iter().map(|group| group.free.clone()).collect::<Vec<_>>();
    assert_eq!(free(&after), free(&before));
}

#[test]
fn free_space_beyond_the_end_of_its_chunk_is_an_error() {
    let directory = Directory::new();
    let path = make_image(&directory.0, &PLAIN);
    let scan = || scan::scan(std::slice::from_ref(&path), None, Duration::from_secs(20), &|_| ());
    let before = scan().expect("the scan works");
    let last = before.groups.last().expect("there are chunks");
    let sector = u64::from(before.sector_size);
    let address = last.start + last.chunk.length - sector;
    add_free_space(&path, &before, address, 2 * sector);
    assert_eq!(scan().expect_err("the scan fails"), format!("the free space at {address} goes beyond the end of its chunk"));
}

#[test]
fn a_filesystem_that_is_too_new_is_refused() {
    let directory = Directory::new();
    let path = make_image(&directory.0, &[]);
    let image = std::fs::File::options().read(true).write(true).open(&path).expect("the image can be opened");
    for start in &SUPERBLOCKS[..2] {
        let mut superblock = [0; 4096];
        image.read_exact_at(&mut superblock, *start).expect("the image can be read");
        // The RAID stripe tree is bit 14 of the features that a reader has to know.
        superblock[0xbc + 1] |= 1 << 6;
        let checksum = crc32c(&superblock[32..]).to_le_bytes();
        superblock[..4].copy_from_slice(&checksum);
        image.write_all_at(&superblock, *start).expect("the image can be written");
    }
    let error = scan::scan(&[path], None, Duration::from_secs(5), &|_| ()).expect_err("the scan fails");
    assert!(error.contains("0x4000"), "{error}");
}
