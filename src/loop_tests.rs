//! Tests on filesystems that the kernel mounted, on loop devices. They need root, so tests/loop runs them on a machine
//! that is for testing.

use crate::disk::{Buffer, Filesystem, find_devices};
use crate::format::{Compression, STRIPE};
use crate::image_tests::Directory;
use crate::model::{Checksums, Content, Data, Form, Scan};
use crate::panel::extent_at;
use crate::{lookup, scan};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const SECTOR: usize = 4096;
const MIB: usize = 1 << 20;

/// Run `program` with `arguments`, and return what it prints.
fn run(program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program).args(arguments).output().unwrap_or_else(|error| panic!("{program}: {error}"));
    assert!(output.status.success(), "{program} {arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("it prints text").trim().to_string()
}

/// A mounted filesystem on loop devices. Dropping it takes everything away again.
struct Mounted {
    devices: Vec<String>,
    top: PathBuf,
    _directory: Directory,
}

impl Mounted {
    /// Make a filesystem on `count` devices, with the options `options` for mkfs.btrfs.
    fn new(count: usize, options: &[&str]) -> Mounted {
        let directory = Directory::new();
        let top = directory.0.join("mounted");
        std::fs::create_dir(&top).expect("the directory can be made");
        let mut mounted = Mounted { devices: Vec::new(), top, _directory: directory };
        for index in 0..count {
            let image = mounted._directory.0.join(format!("device {index}"));
            std::fs::File::create(&image).and_then(|file| file.set_len(1 << 30)).expect("the image can be made");
            mounted.devices.push(run("losetup", &["--find", "--show", image.to_str().unwrap()]));
        }
        let mut arguments = vec!["--quiet"];
        arguments.extend(options);
        arguments.extend(mounted.devices.iter().map(String::as_str));
        run("mkfs.btrfs", &arguments);
        run("mount", &[&mounted.devices[0], mounted.top.to_str().unwrap()]);
        mounted
    }

    fn path(&self, name: &str) -> PathBuf {
        self.top.join(name)
    }

    /// Run `btrfs` with `arguments`, of which those that begin with / are paths on the filesystem.
    fn btrfs(&self, arguments: &[&str]) {
        let paths: Vec<String> = arguments.iter().map(|argument| argument.strip_prefix('/').map_or(argument.to_string(), |name| self.path(name).to_str().unwrap().to_string())).collect();
        run("btrfs", &paths.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// Finish the transaction, and scan.
    fn scan(&self, previous: Option<&Scan>) -> Scan {
        self.btrfs(&["filesystem", "sync", "/"]);
        let devices = find_devices(std::slice::from_ref(&self.top)).expect("the devices are found");
        assert_eq!(devices.len(), self.devices.len());
        let scan = scan::scan(&devices, previous, Duration::from_secs(20), &|line| println!("{line}")).expect("the scan works");
        assert_eq!(scan::count_wrong(&scan.groups, scan.sector_size), 0);
        for (name, flag) in [("data", 1), ("system", 2), ("metadata", 4)] {
            let used: u64 = scan.groups.iter().filter(|group| group.chunk.flags.has(flag)).map(|group| group.used).sum();
            let kernel = std::fs::read_to_string(format!("/sys/fs/btrfs/{}/allocation/{name}/bytes_used", scan.fsid)).expect("the kernel tells");
            assert_eq!(kernel.trim().parse(), Ok(used), "{name}");
        }
        scan
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.top).status();
        for device in &self.devices {
            let _ = Command::new("losetup").args(["--detach", device]).status();
        }
    }
}

/// `sectors` sectors that each say which one they are: the file's number `file`, and their own.
fn labelled(file: u32, sectors: u32) -> Vec<u8> {
    (0..sectors).flat_map(|sector| [file, sector, !file, sector.wrapping_mul(0x9e3779b9)].into_iter().flat_map(u32::to_le_bytes).cycle().take(SECTOR)).collect()
}

fn write(path: &Path, data: &[u8]) {
    std::fs::File::create(path).and_then(|mut file| file.write_all(data)).expect("the file can be written");
}

/// Every extent of data of `scan` that has labelled data (see `labelled`) or nothing that is known: its logical address, its
/// length in sectors, the file's number, the number of its first sector, what is known of it, and its references. Checks that
/// all of its sectors are where the scan says, in every copy.
fn extents(mounted: &Mounted, scan: &Scan) -> Vec<(u64, u32, u32, u32, Data, u16)> {
    let devices = find_devices(std::slice::from_ref(&mounted.top)).expect("the devices are found");
    let filesystem = Filesystem::open(&devices).expect("the filesystem can be read");
    // By the devices' IDs, which mkfs.btrfs gives in the order of its arguments.
    let files: Vec<std::fs::File> = mounted.devices.iter().map(|device| std::fs::File::open(device).expect("the device can be read")).collect();
    for file in &files {
        // What this reads must not come from the page cache, which the kernel doesn't write through.
        run("blockdev", &["--flushbufs", mounted.devices[files.iter().position(|other| std::ptr::eq(other, file)).unwrap()].as_str()]);
    }
    let mut buffer = Buffer::new();
    let mut found = Vec::new();
    for group in &scan.groups {
        for extent in &group.extents {
            let Content::Data(data) = extent.content else {
                continue;
            };
            let mut first = None;
            for sector in 0..extent.length {
                let offset = u64::from(extent.start + sector) * SECTOR as u64;
                let expected = filesystem.read(group.start + offset, SECTOR, &mut buffer, |bytes| Ok(bytes.to_vec())).expect("the sector can be read");
                for (device, address) in group.chunk.places(offset) {
                    let mut bytes = vec![0; SECTOR];
                    files[device as usize - 1].read_exact_at(&mut bytes, address).expect("the sector can be read");
                    assert!(bytes == expected, "each copy is the same: {address} on device {device}");
                    // The way back.
                    let part = group.chunk.stripes.iter().position(|&(id, start)| id == device && (start..start + group.chunk.part_length()).contains(&address)).expect("a part has the address");
                    assert_eq!(group.chunk.logical(part, address - group.chunk.stripes[part].1), Some(offset));
                }
                let word = |index: usize| u32::from_le_bytes(expected[index * 4..][..4].try_into().unwrap());
                if word(2) == !word(0) && word(3) == word(1).wrapping_mul(0x9e3779b9) {
                    let (file, number) = *first.get_or_insert((word(0), word(1) - sector));
                    assert_eq!((word(0), word(1)), (file, number + sector), "the sectors of an extent follow each other");
                }
            }
            let (file, number) = first.unwrap_or((u32::MAX, 0));
            found.push((group.start + u64::from(extent.start) * SECTOR as u64, extent.length, file, number, data, extent.references));
        }
    }
    found
}

/// Check all that a scan says of a filesystem on `count` devices with the profiles `data` and `metadata`.
fn check(count: usize, data: &str, metadata: &str) {
    let mounted = Mounted::new(count, &["--data", data, "--metadata", metadata]);
    // More than a row of stripes, on however many devices.
    write(&mounted.path("large"), &labelled(1, 5 * MIB as u32 / SECTOR as u32));
    write(&mounted.path("overwritten"), &labelled(2, 256));
    write(&mounted.path("shared"), &labelled(3, 256));
    write(&mounted.path("copied"), &labelled(4, 100));
    write(&mounted.path("deleted"), &labelled(5, 256));
    write(&mounted.path("zeros"), &vec![0; 40 * SECTOR]);
    std::fs::File::create(mounted.path("no copy on write")).expect("the file can be made");
    run("chattr", &["+C", mounted.path("no copy on write").to_str().unwrap()]);
    std::fs::File::options().write(true).open(mounted.path("no copy on write")).and_then(|mut file| file.write_all(&labelled(6, 50))).expect("the file can be written");
    run("fallocate", &["--length", "1M", mounted.path("allocated").to_str().unwrap()]);
    mounted.btrfs(&["filesystem", "sync", "/"]);
    let first = mounted.scan(None);
    let total = |scan: &Scan, wanted: u32| extents(&mounted, scan).iter().filter(|extent| extent.2 == wanted).map(|extent| extent.1).sum::<u32>();
    assert_eq!((total(&first, 1), total(&first, 2), total(&first, 5)), (1280, 256, 256));

    // The middle of a file is written again, one is deleted, and others are shared in both ways.
    std::fs::File::options().write(true).open(mounted.path("overwritten")).and_then(|file| file.write_all_at(&labelled(7, 16), 100 * SECTOR as u64)).expect("the file can be written");
    std::fs::remove_file(mounted.path("deleted")).expect("the file can be deleted");
    run("cp", &["--reflink=always", mounted.path("shared").to_str().unwrap(), mounted.path("shared too").to_str().unwrap()]);
    mounted.btrfs(&["filesystem", "sync", "/"]);
    run("cp", &["--reflink=never", mounted.path("copied").to_str().unwrap(), mounted.path("copy").to_str().unwrap()]);
    std::fs::File::options().write(true).open(mounted.path("allocated")).and_then(|file| file.write_all_at(&labelled(8, 10), 0)).expect("the file can be written");

    // With and without what the first scan knew, the result is the same.
    for previous in [None, Some(&first)] {
        let scan = mounted.scan(previous);
        let extents = extents(&mounted, &scan);
        let of = |file: u32| extents.iter().filter(move |extent| extent.2 == file);
        assert!(of(5).next().is_none(), "the deleted file's extents are gone");
        assert_eq!(of(1).map(|extent| extent.1).sum::<u32>(), 1280);
        assert_eq!(of(7).map(|extent| extent.1).sum::<u32>(), 16);
        for &(address, length, file, number, data, references) in &extents {
            let facts = data.file.expect("every extent's file was read");
            let users = |expected: &[&str]| {
                let devices = find_devices(std::slice::from_ref(&mounted.top)).expect("the devices are found");
                let group = scan.group_at(address).expect("a group has the extent");
                let generation = extent_at(group, ((address - group.start) / SECTOR as u64) as u32).expect("the extent is there").generation;
                assert_eq!(lookup::users(&devices, address, u64::from(length) * SECTOR as u64, generation).expect("the extent is there").names, expected);
            };
            // The part of the extent, if any, that was written again.
            let dead = if file == 2 { (number + length).min(116).saturating_sub(number.max(100)) } else { 0 };
            let form = if file == 8 || (file == u32::MAX && data.checksums != Checksums::All) { Form::Preallocated } else { Form::Written(Compression::None) };
            assert_eq!((facts.form, facts.dead_sectors), (form, Some(dead as u16)), "file {file}, {number} {length}");
            assert_eq!(references, if dead > 0 && number < 100 && number + length > 116 || file == 3 || file == 8 { 2 } else { 1 }, "file {file}, {number} {length}");
            match file {
                1 => users(&["large"]),
                2 => users(&["overwritten"]),
                3 => users(&["shared", "shared too"]),
                6 => assert_eq!(data.checksums, Checksums::None),
                8 => assert_eq!(data.checksums, Checksums::Some),
                u32::MAX if data.checksums == Checksums::All => assert_eq!((u32::from(data.zero_sectors), length), (length, 40)),
                _ => assert_eq!(data.checksums, Checksums::All),
            }
        }
        let copies: Vec<bool> = of(4).map(|extent| extent.4.is_copy).collect();
        assert!(copies.len() == 2 && copies.contains(&true) && copies.contains(&false), "one of the two is the copy: {copies:?}");
        assert_eq!(extents.iter().filter(|extent| extent.4.is_copy).count(), 1);
    }
    let width = first.groups.iter().map(|group| group.chunk.width() * STRIPE).max();
    println!("{data} on {count} devices: rows of {width:?} bytes");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn data_on_one_device() {
    check(1, "single", "dup");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn data_in_two_copies_on_one_device() {
    check(1, "dup", "single");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn raid0() {
    check(3, "raid0", "raid1");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn raid1() {
    check(3, "raid1", "raid1c3");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn raid1_with_three_or_four_copies() {
    check(4, "raid1c3", "raid1c4");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn raid10() {
    check(4, "raid10", "raid10");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn raid5() {
    check(3, "raid5", "raid5");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn raid6() {
    check(5, "raid6", "raid6");
}

#[test]
#[ignore = "it needs root and loop devices"]
fn snapshots_share_until_they_are_written_to() {
    let mounted = Mounted::new(1, &[]);
    mounted.btrfs(&["subvolume", "create", "/original"]);
    // Enough files that the tree has several leaves and a level above them.
    for index in 0..500 {
        write(&mounted.path(&format!("original/{index}")), &labelled(index, 1));
    }
    for name in ["/first", "/second"] {
        mounted.btrfs(&["subvolume", "snapshot", "/original", name]);
    }
    let scan = mounted.scan(None);
    assert!(extents(&mounted, &scan).iter().all(|extent| extent.5 == 3), "all three have each extent");
    assert_eq!(scan.trees.iter().filter(|tree| tree.id >= 256 && tree.leaves > 5).count(), 1, "the shared leaves count for one tree");

    // Changing one file copies its leaf, but not the others.
    write(&mounted.path("second/7"), &labelled(1000, 1));
    let scan = mounted.scan(Some(&scan));
    let found = extents(&mounted, &scan);
    let references = |file: u32| found.iter().find(|extent| extent.2 == file).expect("the file's extent is there").5;
    assert_eq!((references(7), references(1000)), (2, 1));
    assert!(found.iter().filter(|extent| ![7, 1000].contains(&extent.2)).all(|extent| extent.5 == 3));

    // What only a deleted snapshot had is gone, once the kernel's cleaner is through.
    mounted.btrfs(&["subvolume", "delete", "/original"]);
    mounted.btrfs(&["subvolume", "sync", "/"]);
    let scan = mounted.scan(Some(&scan));
    let found = extents(&mounted, &scan);
    assert_eq!(found.len(), 501);
    let references = |file: u32| found.iter().find(|extent| extent.2 == file).expect("the file's extent is there").5;
    assert_eq!((references(7), references(1000), references(300)), (1, 1, 2));
    // These are in leaves that no longer belong to the tree that wrote them.
    let devices = find_devices(std::slice::from_ref(&mounted.top)).expect("the devices are found");
    for group in &scan.groups {
        for extent in group.extents.iter().filter(|extent| matches!(extent.content, Content::Data(_))) {
            let users = lookup::users(&devices, group.start + u64::from(extent.start) * SECTOR as u64, u64::from(extent.length) * SECTOR as u64, extent.generation).expect("the extent is there");
            assert!(!users.names.is_empty() && users.names.iter().all(|name| name.starts_with("first/") || name.starts_with("second/")), "{:?}", users.names);
        }
    }
}
