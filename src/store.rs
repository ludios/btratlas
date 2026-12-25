//! Scan files: a scan with every extent, in a few bytes each.
//!
//! A file begins with MAGIC and the length of the outline, which is everything but the extents and
//! free ranges. Then come the outline and the extents and free ranges of each block group, each
//! compressed by itself, so that the outline can be read alone, and the groups on many threads.

use crate::format::{Chunk, Compression, DeviceItem, Flags, Uuid};
use crate::model::{Anatomy, Checksums, Content, Data, Extent, FileFacts, Form, Group, Sample, Scan, Tree};
use crate::parallel;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a scan file begins with. The last byte is the version of the format.
const MAGIC: [u8; 9] = *b"btratlas\x02";
/// Where the outline begins: after MAGIC and the length of the outline.
const OUTLINE: usize = MAGIC.len() + size_of::<u64>();
/// The most that a compressed part can have when not compressed, so that a damaged file can't take
/// all memory. A block group of 10 GiB in extents of 4 KiB has less.
const MOST: usize = 256 << 20;
const DAY: u64 = 24 * 60 * 60;

/// Bytes with numbers in them, of which small ones are short.
#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    /// Add `number` in groups of 7 bits, the lowest first; each byte but the last has its high bit set.
    fn number(&mut self, number: impl Into<u64>) {
        let mut number = number.into();
        while number >= 0x80 {
            self.0.push(number as u8 | 0x80);
            number >>= 7;
        }
        self.0.push(number as u8);
    }

    /// Add how much larger `number` is than `last`, which can be less than 0.
    fn change(&mut self, number: u64, last: u64) {
        let change = number.wrapping_sub(last) as i64;
        self.number((change << 1 ^ change >> 63) as u64);
    }

    /// Add `bytes` and how many there are.
    fn bytes(&mut self, bytes: &[u8]) {
        self.number(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }

    fn compress(&self) -> Vec<u8> {
        zstd::bulk::compress(&self.0, 3).expect("zstd compresses anything")
    }
}

/// Reads what a Writer wrote, or fails if the bytes can't be that.
struct Reader<'a>(&'a [u8]);

type Damaged<T> = Result<T, &'static str>;

impl<'a> Reader<'a> {
    fn number(&mut self) -> Damaged<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.0.split_first().ok_or("it is cut short")?;
            self.0 = rest;
            if shift == 63 && byte > 1 {
                break;
            }
            number |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(number);
            }
        }
        Err("a number is too large")
    }

    /// Read a number that has to fit in the type that it is for.
    fn small<T: TryFrom<u64>>(&mut self) -> Damaged<T> {
        self.number()?.try_into().map_err(|_| "a number is too large")
    }

    fn change(&mut self, last: u64) -> Damaged<u64> {
        let number = self.number()?;
        Ok(last.wrapping_add((number >> 1) ^ (number & 1).wrapping_neg()))
    }

    fn bytes(&mut self) -> Damaged<&'a [u8]> {
        let length = self.small()?;
        let (bytes, rest) = self.0.split_at_checked(length).ok_or("it is cut short")?;
        self.0 = rest;
        Ok(bytes)
    }

    /// Read how many things come next, and each with `read`. Each takes a byte or more.
    fn list<T>(&mut self, mut read: impl FnMut(&mut Reader<'a>) -> Damaged<T>) -> Damaged<Vec<T>> {
        let count: usize = self.small()?;
        if count > self.0.len() {
            return Err("it is cut short");
        }
        (0..count).map(|_| read(self)).collect()
    }
}

fn decompress(bytes: &[u8]) -> Damaged<Vec<u8>> {
    let size = zstd::zstd_safe::get_frame_content_size(bytes).ok().flatten().ok_or("a part of it isn't zstd's")?;
    if size > MOST as u64 {
        return Err("a part of it is too large");
    }
    zstd::bulk::decompress(bytes, size as usize).map_err(|_| "a part of it can't be decompressed")
}

/// The columns of a block group's extents. Each has one number for each extent that it applies to.
#[derive(Default)]
struct Columns {
    /// How far after the end of the last extent it begins.
    gap: Writer,
    length: Writer,
    /// The change from the last extent's.
    generation: Writer,
    references: Writer,
    owner: Writer,
    /// What `flags_of` makes of its content.
    flags: Writer,
    /// The level and place of blocks of btrees.
    level: Writer,
    place: Writer,
    /// Of data that has them.
    ram: Writer,
    dead: Writer,
    counted: Writer,
    entropy: Writer,
    squeezed: Writer,
    zeros: Writer,
}

impl Columns {
    fn all(&self) -> [&Writer; 14] {
        [&self.gap, &self.length, &self.generation, &self.references, &self.owner, &self.flags, &self.level, &self.place, &self.ram, &self.dead, &self.counted, &self.entropy, &self.squeezed, &self.zeros]
    }
}

/// The bits of `Columns::flags`, which is 0 for a block of a btree.
const IS_DATA: u16 = 1;
const HAS_FILE: u16 = 1 << 1;
/// The data has another size when not compressed than on the disk.
const HAS_RAM: u16 = 1 << 2;
const HAS_DEAD: u16 = 1 << 3;
const HAS_SAMPLE: u16 = 1 << 4;
const HAS_ZEROS: u16 = 1 << 5;
const IS_COPY: u16 = 1 << 6;
/// `FileFacts::counted` isn't the same as `Extent::references`.
const HAS_COUNTED: u16 = 1 << 7;
/// Where the `Checksums` begin, which take 2 bits, and the form above them.
const CHECKSUMS: u16 = 8;
const FORM: u16 = 10;

const ALL_CHECKSUMS: [Checksums; 4] = [Checksums::Unknown, Checksums::None, Checksums::Some, Checksums::All];

/// Encode the extents and free ranges of `group`.
fn encode_group(group: &Group) -> Vec<u8> {
    let mut columns = Columns::default();
    let mut end = 0;
    let mut generation = 0;
    for extent in &group.extents {
        columns.gap.number(extent.start - end);
        end = extent.start + extent.length;
        columns.length.number(extent.length);
        columns.generation.change(u64::from(extent.generation), generation);
        generation = u64::from(extent.generation);
        columns.references.number(extent.references);
        columns.owner.number(extent.owner);
        let mut flags = 0;
        match extent.content {
            Content::Tree { level, place } => {
                columns.level.number(level);
                columns.place.number(place);
            }
            Content::Data(data) => {
                flags |= IS_DATA | (data.checksums as u16) << CHECKSUMS;
                if let Some(file) = data.file {
                    let form = match file.form {
                        Form::Preallocated => 0,
                        Form::Written(compression) => 1 + compression as u16,
                    };
                    flags |= HAS_FILE | form << FORM;
                    if file.ram_sectors != extent.length {
                        flags |= HAS_RAM;
                        columns.ram.number(file.ram_sectors);
                    }
                    if let Some(dead) = file.dead_sectors {
                        flags |= HAS_DEAD;
                        columns.dead.number(dead);
                    }
                    if file.counted != extent.references {
                        flags |= HAS_COUNTED;
                        columns.counted.number(file.counted);
                    }
                }
                if let Some(sample) = data.sample {
                    flags |= HAS_SAMPLE;
                    columns.entropy.number(sample.entropy);
                    columns.squeezed.number(sample.squeezed);
                }
                if data.zero_sectors > 0 {
                    flags |= HAS_ZEROS;
                    columns.zeros.number(data.zero_sectors);
                }
                if data.is_copy {
                    flags |= IS_COPY;
                }
            }
        }
        columns.flags.number(flags);
    }
    let mut all = Writer::default();
    all.number(group.extents.len() as u64);
    for column in columns.all() {
        all.bytes(&column.0);
    }
    all.number(group.free.len() as u64);
    let mut end = 0;
    for &(start, length) in &group.free {
        all.number(start - end);
        all.number(length);
        end = start + length;
    }
    all.compress()
}

/// The start and the end of a range that begins `gap` sectors after `end` and is `length` long.
/// Fails if it is empty or goes beyond `sectors`, how many the block group has.
fn range(end: u32, gap: u32, length: u32, sectors: u32) -> Damaged<(u32, u32)> {
    let start = end.checked_add(gap).ok_or("an extent is beyond its chunk")?;
    let end = start.checked_add(length).filter(|&end| end > start && end <= sectors).ok_or("an extent is beyond its chunk")?;
    Ok((start, end))
}

/// Decode what `encode_group` made of a block group into `group`, which has the rest. `owners` is
/// how many `Scan::owners` there are.
fn decode_group(bytes: &[u8], group: &mut Group, sector_size: u32, owners: usize) -> Damaged<()> {
    let sectors = u32::try_from(group.chunk.length / u64::from(sector_size)).map_err(|_| "a chunk is too large")?;
    let bytes = decompress(bytes)?;
    let mut all = Reader(&bytes);
    let count: usize = all.small()?;
    let mut columns = Vec::new();
    for _ in Columns::default().all() {
        columns.push(Reader(all.bytes()?));
    }
    let [gaps, lengths, generations, references, tree_owners, flags, levels, places, ram, dead, counted, entropy, squeezed, zeros] = &mut columns[..] else {
        unreachable!("there are as many columns as in Columns::all");
    };
    if count > gaps.0.len() {
        return Err("it is cut short");
    }
    group.extents.reserve_exact(count);
    let mut end = 0;
    let mut generation = 0;
    for _ in 0..count {
        let (start, after) = range(end, gaps.small()?, lengths.small()?, sectors)?;
        end = after;
        generation = generations.change(generation)?;
        let flags: u16 = flags.small()?;
        let references = references.small()?;
        let content = if flags & IS_DATA == 0 {
            Content::Tree { level: levels.small()?, place: places.small()? }
        } else {
            let file = if flags & HAS_FILE != 0 {
                let form = match usize::from(flags >> FORM).checked_sub(1) {
                    None => Form::Preallocated,
                    Some(compression) => Form::Written(*Compression::ALL.get(compression).ok_or("a compression is unknown")?),
                };
                let ram_sectors = if flags & HAS_RAM != 0 { ram.small()? } else { after - start };
                let dead_sectors = if flags & HAS_DEAD != 0 { Some(dead.small()?) } else { None };
                let counted = if flags & HAS_COUNTED != 0 { counted.small()? } else { references };
                Some(FileFacts { form, ram_sectors, dead_sectors, counted })
            } else {
                None
            };
            Content::Data(Data {
                file,
                sample: if flags & HAS_SAMPLE != 0 { Some(Sample { entropy: entropy.small()?, squeezed: squeezed.small()? }) } else { None },
                checksums: ALL_CHECKSUMS[usize::from(flags >> CHECKSUMS & 3)],
                zero_sectors: if flags & HAS_ZEROS != 0 { zeros.small()? } else { 0 },
                is_copy: flags & IS_COPY != 0,
            })
        };
        let owner: u16 = tree_owners.small()?;
        if usize::from(owner) >= owners {
            return Err("an extent is of an unknown tree");
        }
        let generation = generation.try_into().map_err(|_| "a generation is too large")?;
        group.extents.push(Extent { start, length: after - start, generation, references, owner, content });
    }
    let mut end = 0;
    group.free = all.list(|all| {
        let (start, after) = range(end, all.small()?, all.small()?, sectors)?;
        end = after;
        Ok((start, after - start))
    })?;
    Ok(())
}

/// Encode the outline of `scan`: all but the extents and free ranges. `lengths` is how many bytes
/// those of each block group take in the file.
fn encode_outline(scan: &Scan, lengths: &[usize]) -> Vec<u8> {
    let mut all = Writer::default();
    all.number(scan.time);
    all.bytes(&scan.fsid.0);
    all.bytes(scan.label.as_bytes());
    all.number(scan.generation);
    all.number(scan.sector_size);
    all.number(scan.node_size);
    all.number(scan.checksum_type);
    all.number(scan.devices.len() as u64);
    for device in &scan.devices {
        all.number(device.id);
        all.number(device.size);
        all.bytes(&device.uuid.0);
    }
    all.number(scan.owners.len() as u64);
    scan.owners.iter().for_each(|&owner| all.number(owner));
    all.number(scan.trees.len() as u64);
    for tree in &scan.trees {
        for number in [tree.id, u64::from(tree.level), tree.generation, tree.nodes, tree.leaves, tree.followed] {
            all.number(number);
        }
    }
    all.number(scan.anatomy.len() as u64);
    for anatomy in &scan.anatomy {
        for number in [anatomy.tree, anatomy.leaves, anatomy.used, anatomy.items.len() as u64] {
            all.number(number);
        }
        for &(kind, count, bytes) in &anatomy.items {
            all.number(kind);
            all.number(count);
            all.number(bytes);
        }
    }
    all.number(scan.clock.len() as u64);
    for &(generation, time) in &scan.clock {
        all.number(generation);
        all.number(time);
    }
    all.number(scan.groups.len() as u64);
    for (group, &length) in scan.groups.iter().zip(lengths) {
        for number in [length as u64, group.start, group.used, group.chunk.length, group.chunk.flags.0, group.chunk.stripes.len() as u64] {
            all.number(number);
        }
        for &(device, start) in &group.chunk.stripes {
            all.number(device);
            all.number(start);
        }
    }
    all.compress()
}

/// Decode an outline into a scan whose block groups have neither extents nor free ranges, and
/// how many bytes those of each take in the file.
fn decode_outline(bytes: &[u8]) -> Damaged<(Scan, Vec<usize>)> {
    let bytes = decompress(bytes)?;
    let mut all = Reader(&bytes);
    let uuid = |all: &mut Reader| Ok(Uuid(all.bytes()?.try_into().map_err(|_| "a UUID has the wrong length")?));
    let time = all.number()?;
    let fsid = uuid(&mut all)?;
    let label = String::from_utf8_lossy(all.bytes()?).into_owned();
    let generation = all.number()?;
    let sector_size: u32 = all.small()?;
    let node_size = all.small()?;
    let checksum_type = all.small()?;
    if !sector_size.is_power_of_two() || !(4096..=65536).contains(&sector_size) {
        return Err("its sectors have an impossible size");
    }
    let devices = all.list(|all| Ok(DeviceItem { id: all.number()?, size: all.number()?, uuid: uuid(all)? }))?;
    if devices.iter().try_fold(0u64, |sum, device| sum.checked_add(device.size)).is_none_or(|sum| sum > 1 << 60) {
        return Err("its devices have an impossible size");
    }
    let owners = all.list(Reader::number)?;
    let trees = all.list(|all| Ok(Tree { id: all.number()?, level: all.small()?, generation: all.number()?, nodes: all.number()?, leaves: all.number()?, followed: all.number()? }))?;
    let anatomy = all.list(|all| {
        Ok(Anatomy { tree: all.number()?, leaves: all.number()?, used: all.number()?, items: all.list(|all| Ok((all.small()?, all.number()?, all.number()?)))? })
    })?;
    let clock = all.list(|all| Ok((all.number()?, all.number()?)))?;
    if !clock.is_sorted_by(|earlier, later| earlier.0 < later.0 && earlier.1 <= later.1) {
        return Err("its times don't rise");
    }
    let mut lengths = Vec::new();
    let mut end = 0;
    let groups = all.list(|all| {
        lengths.push(all.small()?);
        let start = all.number()?;
        let used = all.number()?;
        let length = all.number()?;
        let flags = Flags(all.number()?);
        let stripes = all.list(|all| Ok((all.number()?, all.number()?)))?;
        let chunk = Chunk::new(length, flags, stripes).ok_or("a chunk is impossible")?;
        if start < end || start.checked_add(length).is_none() {
            return Err("its chunks overlap");
        }
        if length / u64::from(sector_size) > u64::from(u32::MAX) {
            return Err("a chunk is too large");
        }
        end = start + length;
        Ok(Group { start, chunk, used, extents: Vec::new(), free: Vec::new() })
    })?;
    Ok((Scan { time, fsid, label, generation, sector_size, node_size, checksum_type, devices, groups, owners, trees, anatomy, clock }, lengths))
}

/// Encode `scan` as a scan file.
fn encode(scan: &Scan) -> Vec<u8> {
    let groups = parallel::map(scan.groups.len(), None, || (), |_, index| encode_group(&scan.groups[index]));
    let outline = encode_outline(scan, &groups.iter().map(Vec::len).collect::<Vec<_>>());
    let mut file = MAGIC.to_vec();
    file.extend_from_slice(&(outline.len() as u64).to_le_bytes());
    file.extend_from_slice(&outline);
    file.extend(groups.into_iter().flatten());
    file
}

/// How many bytes the outline of the scan file that begins with `file` has, compressed.
fn outline_length(file: &[u8]) -> Damaged<u64> {
    let (magic, rest) = file.split_at_checked(MAGIC.len()).ok_or("it is too short")?;
    if magic != MAGIC {
        return Err("it isn't a scan file of this version of btratlas");
    }
    rest.first_chunk().map(|length| u64::from_le_bytes(*length)).ok_or("it is too short")
}

/// The compressed outline of the scan file that begins with `file`, and what comes after it.
fn split_outline(file: &[u8]) -> Damaged<(&[u8], &[u8])> {
    let length = outline_length(file)?;
    usize::try_from(length).ok().and_then(|length| file[OUTLINE..].split_at_checked(length)).ok_or("it is cut short")
}

/// Decode a whole scan file.
fn decode(file: &[u8]) -> Damaged<Scan> {
    let (outline, mut rest) = split_outline(file)?;
    let (mut scan, lengths) = decode_outline(outline)?;
    let mut parts = Vec::new();
    for length in lengths {
        let (part, after) = rest.split_at_checked(length).ok_or("it is cut short")?;
        parts.push(part);
        rest = after;
    }
    let groups: Vec<_> = scan.groups.iter_mut().map(std::sync::Mutex::new).collect();
    let results = parallel::map(groups.len(), None, || (), |_, index| decode_group(parts[index], &mut groups[index].lock().unwrap(), scan.sector_size, scan.owners.len()));
    results.into_iter().collect::<Damaged<()>>()?;
    Ok(scan)
}

/// Whether `path` is a scan file, of any version of btratlas.
pub fn is_scan(path: &Path) -> bool {
    let mut start = [0; MAGIC.len() - 1];
    let is_read = std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) && File::open(path).and_then(|mut file| file.read_exact(&mut start)).is_ok();
    is_read && MAGIC.starts_with(&start)
}

/// Read the scan file `path`.
pub fn read(path: &Path) -> Result<Scan, String> {
    let file = std::fs::read(path).map_err(|error| format!("can't read {}: {error}", path.display()))?;
    decode(&file).map_err(|error| format!("{}: {error}", path.display()))
}

/// Read only the outline of the scan file `path`: a scan whose block groups have neither extents nor
/// free ranges.
pub fn read_outline(path: &Path) -> Result<Scan, String> {
    let explain = |error| format!("can't read {}: {error}", path.display());
    let damaged = |error| format!("{}: {error}", path.display());
    let mut file = File::open(path).map_err(explain)?;
    let mut bytes = Vec::new();
    Read::take(&mut file, OUTLINE as u64).read_to_end(&mut bytes).map_err(explain)?;
    let length = outline_length(&bytes).map_err(damaged)?;
    file.take(length).read_to_end(&mut bytes).map_err(explain)?;
    let (scan, _) = split_outline(&bytes).and_then(|(outline, _)| decode_outline(outline)).map_err(damaged)?;
    Ok(scan)
}

/// Fails if a scan can't be written to `path` without destroying what is there: a device, or a file that isn't a scan.
pub fn check_output(path: &Path) -> Result<(), String> {
    let is_in_the_way = std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir() || metadata.file_type().is_block_device() || metadata.len() > 0 && !is_scan(path));
    if is_in_the_way { Err(format!("{} is there already, and isn't a scan", path.display())) } else { Ok(()) }
}

/// Write `scan` to the file `path`, which only its owner can read. A reader never sees a part of it, unless `path` is
/// something else than a file, such as a pipe.
pub fn write(scan: &Scan, path: &Path) -> Result<(), String> {
    let explain = |error| format!("can't write {}: {error}", path.display());
    let bytes = encode(scan);
    if std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return std::fs::write(path, bytes).map_err(explain);
    }
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".{}.partial", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial).map_err(explain)?;
    let result = file.write_all(&bytes).and_then(|()| file.sync_all()).and_then(|()| std::fs::rename(&partial, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result.map_err(explain)
}

/// The scan files in `directory`, the oldest first, each with its scan's time. There are none if
/// the directory doesn't exist.
pub fn list(directory: &Path) -> Vec<(u64, PathBuf)> {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let mut scans: Vec<(u64, PathBuf)> = entries.filter_map(|entry| {
        let path = entry.path();
        let time = path.file_name()?.to_str()?.strip_suffix(".scan")?.parse().ok()?;
        Some((time, path))
    }).collect();
    scans.sort();
    scans
}

/// Which of the scans made at `times`, which rise, aren't kept at the time `now`: all are for 2 days,
/// then the first of each day for 60 days, and then the first of each week.
fn expired(times: &[u64], now: u64) -> Vec<bool> {
    let mut last = None;
    times.iter().map(|&time| {
        let age = now.saturating_sub(time);
        let period = if age <= 2 * DAY { 1 } else if age <= 60 * DAY { DAY } else { 7 * DAY };
        let is_first = last.is_none_or(|last: u64| last / period != time / period);
        if is_first {
            last = Some(time);
        }
        !is_first
    }).collect()
}

/// Delete the scans in `directory` that aren't kept any longer (see `expired`). `now` is in seconds
/// since 1970. Returns how many it deleted.
pub fn thin(directory: &Path, now: Duration) -> Result<usize, String> {
    let scans = list(directory);
    let times: Vec<u64> = scans.iter().map(|&(time, _)| time).collect();
    let mut count = 0;
    for ((_, path), is_expired) in scans.iter().zip(expired(&times, now.as_secs())) {
        if is_expired {
            std::fs::remove_file(path).map_err(|error| format!("can't delete {}: {error}", path.display()))?;
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::image_tests::Directory;

    /// A scan with every kind of extent, and numbers of many sizes.
    pub fn example() -> Scan {
        let data = |file, sample, checksums, zero_sectors, is_copy| Content::Data(Data { file, sample, checksums, zero_sectors, is_copy });
        let contents = [
            data(None, None, Checksums::Unknown, 0, false),
            data(Some(FileFacts { form: Form::Preallocated, ram_sectors: 8, dead_sectors: None, counted: 0 }), None, Checksums::None, 0, false),
            data(Some(FileFacts { form: Form::Written(Compression::Zstd), ram_sectors: 32, dead_sectors: Some(3), counted: 26_000 }), None, Checksums::All, 0, true),
            data(Some(FileFacts { form: Form::Written(Compression::None), ram_sectors: 8, dead_sectors: Some(0), counted: 7 }), Some(Sample { entropy: 255, squeezed: 0 }), Checksums::Some, 300, false),
            Content::Tree { level: 0, place: 255 },
            Content::Tree { level: 7, place: 0 },
        ];
        let extents = contents.iter().enumerate().map(|(index, &content)| {
            let index = index as u32;
            Extent { start: index * 1000 + index % 2, length: 8, generation: 5_000_000 - index * 987_654, references: index as u16 * 13_000, owner: index as u16 % 2, content }
        });
        let chunk = |length, flags, stripes| Chunk::new(length, Flags(flags), stripes).unwrap();
        Scan {
            time: 1_800_000_000,
            fsid: Uuid([7; 16]),
            label: "müsli".to_string(),
            generation: 5_000_000,
            sector_size: 4096,
            node_size: 16384,
            checksum_type: 0,
            devices: vec![DeviceItem { id: 1, size: 1 << 40, uuid: Uuid([1; 16]) }],
            groups: vec![
                Group { start: 1 << 20, chunk: chunk(1 << 30, Flags::DATA, vec![(1, 1 << 20)]), used: 12345 << 12, extents: extents.collect(), free: vec![(0, 5), (100, 1), (262_143, 1)] },
                Group { start: 1 << 45, chunk: chunk(1 << 28, Flags::METADATA | 1 << 5, vec![(1, 1 << 31), (1, 1 << 32)]), used: 0, extents: Vec::new(), free: vec![(0, 65536)] },
            ],
            owners: vec![0, 5],
            trees: vec![Tree { id: 5, level: 2, generation: 77, nodes: 3, leaves: 1000, followed: 400 }],
            anatomy: vec![Anatomy { tree: 5, leaves: 10, used: 99999, items: vec![(1, 2, 3), (108, 4, 5)] }],
            clock: vec![(1, 1_700_000_000), (5_000_000, 1_800_000_000)],
        }
    }

    #[test]
    fn a_scan_file_has_all_of_the_scan() {
        let scan = example();
        let file = encode(&scan);
        assert_eq!(decode(&file), Ok(scan));
    }

    #[test]
    fn an_outline_can_be_read_alone() {
        let directory = Directory::new();
        let path = directory.0.join("1.scan");
        let mut scan = example();
        let file = encode(&scan);
        let (outline, groups) = split_outline(&file).expect("the file is whole");
        assert!(!groups.is_empty());
        std::fs::write(&path, &file[..OUTLINE + outline.len()]).expect("the file can be written");
        for group in &mut scan.groups {
            group.extents.clear();
            group.free.clear();
        }
        assert_eq!(read_outline(&path), Ok(scan));
        std::fs::write(&path, &file[..OUTLINE + outline.len() - 1]).expect("the file can be written");
        assert!(read_outline(&path).is_err_and(|error| error.ends_with("it is cut short")));
    }

    #[test]
    fn a_scan_only_replaces_a_scan() {
        let directory = Directory::new();
        let path = directory.0.join("1.scan");
        assert_eq!(check_output(&path), Ok(()));
        std::fs::write(&path, "").expect("the file can be written");
        assert_eq!(check_output(&path), Ok(()));
        std::fs::write(&path, "an image").expect("the file can be written");
        assert!(check_output(&path).is_err());
        write(&example(), &path).expect("the scan can be written");
        assert_eq!(check_output(&path), Ok(()));
        assert!(check_output(&directory.0).is_err());
        assert_eq!(check_output(Path::new("/dev/null")), Ok(()));
    }

    #[test]
    fn impossible_sizes_are_an_error() {
        let mut scan = example();
        scan.devices = (1..=3).map(|id| DeviceItem { id, size: 1 << 63, uuid: Uuid::default() }).collect();
        assert_eq!(decode(&encode(&scan)), Err("its devices have an impossible size"));
        let mut scan = example();
        let chunk = Chunk::new(1 << 45, Flags(Flags::DATA), vec![(1, 1 << 20)]).expect("the chunk is valid");
        scan.groups = vec![Group { start: 1 << 20, chunk, used: 0, extents: Vec::new(), free: Vec::new() }];
        assert_eq!(decode(&encode(&scan)), Err("a chunk is too large"));
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        let file = encode(&example());
        for length in 0..file.len() {
            assert!(decode(&file[..length]).is_err(), "cut off after {length} bytes");
        }
        // Whatever a changed byte does, it doesn't panic.
        for at in 0..file.len() {
            for change in [1, 0x80, 0xff] {
                let mut file = file.clone();
                file[at] ^= change;
                let _ = decode(&file);
            }
        }
    }

    #[test]
    fn a_damaged_part_does_not_panic() {
        // Changes inside of what is compressed, which zstd would notice only by chance.
        let scan = example();
        let part = decompress(&encode_group(&scan.groups[0])).unwrap();
        let outline = decompress(&encode_outline(&scan, &[1, 1])).unwrap();
        for at in 0..part.len().max(outline.len()) {
            for value in [0, 1, 0x7f, 0x80, 0xff] {
                let changed = |bytes: &[u8]| {
                    let mut bytes = bytes.to_vec();
                    if let Some(byte) = bytes.get_mut(at) {
                        *byte = value;
                    }
                    Writer(bytes).compress()
                };
                let mut group = Group { extents: Vec::new(), free: Vec::new(), ..scan.groups[0].clone() };
                let _ = decode_group(&changed(&part), &mut group, scan.sector_size, scan.owners.len());
                let _ = decode_outline(&changed(&outline));
            }
        }
    }

    #[test]
    fn old_scans_are_thinned_out() {
        let now = 1000 * DAY;
        let hours = |from: u64, to: u64| (from * 24..to * 24).map(|hour| hour * 3600).collect::<Vec<_>>();
        let kept_at = |now: u64, times: &[u64]| times.iter().zip(expired(times, now)).filter(|(_, expired)| !expired).map(|(&time, _)| time).collect::<Vec<_>>();
        let kept = |times: &[u64]| kept_at(now, times);
        assert_eq!(kept(&hours(998, 1000)).len(), 48);
        assert_eq!(kept(&hours(950, 960)), (950..960).map(|day| day * DAY).collect::<Vec<_>>());
        assert_eq!(kept(&hours(700, 721)), [700 * DAY, 707 * DAY, 714 * DAY]);
        // Doing it after each scan leaves the same ones.
        let mut scans = Vec::new();
        for time in hours(600, 1000) {
            scans.push(time);
            scans = kept_at(time, &scans);
        }
        assert_eq!(kept(&scans), kept(&hours(600, 1000)));
    }
}
