//! Colorings: into which classes the sectors of a filesystem fall, for each thing that the map can
//! show of them.

use crate::format::{Compression, Flags, kept_ranges, tree};
use crate::model::{Checksums, Content, Data, Extent, FileFacts, Form, Group, Sample, Scan};
use crate::parallel;
use std::cmp::Ordering;
use std::collections::HashMap;

/// Red, green and blue, from 0 to 255.
pub type Color = [u8; 3];

/// A set of sectors that a coloring doesn't tell apart.
#[derive(Clone, Debug, PartialEq)]
pub struct Class {
    pub name: String,
    pub color: Color,
}

// The classes that every coloring has, by their numbers. The colors in this file are from
// tools/colors.py.
pub const NO_CHUNK: u8 = 0;
pub const FREE: u8 = 1;
pub const NOT_READ: u8 = 2;
pub const PARITY: u8 = 3;
pub const SUPERBLOCK: u8 = 4;
const COMMON: [(&str, Color); 5] = [
    ("in no chunk", rgb(0x181818)),
    ("free in chunks", rgb(0x32424f)),
    ("not read by the scan", rgb(0x969995)),
    ("parity", rgb(0x17007b)),
    ("superblocks, reserved", rgb(0xfcfbed)),
];
/// The number of the first class that is a coloring's own.
pub const OWN: u8 = COMMON.len() as u8;

/// Sectors that are used, but that the coloring isn't about.
const PLAIN: u32 = 0x5f6786;

const fn rgb(hex: u32) -> Color {
    [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8]
}

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

/// What the map shows by its colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coloring {
    Kind,
    Fullness,
    FreeSpace,
    Size,
    Age,
    Changes,
    Compression,
    Entropy,
    Sharing,
    Waste,
    Owner,
    Order,
}

impl Coloring {
    pub const ALL: [Coloring; 12] = [
        Coloring::Kind,
        Coloring::Fullness,
        Coloring::FreeSpace,
        Coloring::Size,
        Coloring::Age,
        Coloring::Changes,
        Coloring::Compression,
        Coloring::Entropy,
        Coloring::Sharing,
        Coloring::Waste,
        Coloring::Owner,
        Coloring::Order,
    ];

    /// The key that chooses it, and its name.
    pub fn label(self) -> (char, &'static str) {
        match self {
            Coloring::Kind => ('1', "Kind"),
            Coloring::Fullness => ('2', "Fullness"),
            Coloring::FreeSpace => ('3', "Free space"),
            Coloring::Size => ('4', "Extent size"),
            Coloring::Age => ('5', "Age"),
            Coloring::Changes => ('6', "Changes"),
            Coloring::Compression => ('7', "Compression"),
            Coloring::Entropy => ('8', "Entropy"),
            Coloring::Sharing => ('9', "Sharing"),
            Coloring::Waste => ('0', "Waste"),
            Coloring::Owner => ('o', "Owner"),
            Coloring::Order => ('t', "Tree order"),
        }
    }

    /// What it shows and what btrfs does there, in paragraphs.
    pub fn about(self) -> &'static [&'static str] {
        match self {
            Coloring::Kind => &[
                "btrfs gives out the space of its devices in two steps. First it makes a chunk, usually 1 GiB on one device or on several, which is for data, for metadata, or for system data. Then it allocates extents in the chunk. So space can be free in two ways: in no chunk yet, and free inside a chunk, where it can only be used for what the chunk is for.",
                "Metadata is made of btrees: one for each subvolume, which has its files' names, inodes and small files, and others for the whole filesystem. The extent tree lists everything that is allocated. The checksum tree has a checksum for each sector of data. The chunk tree says where chunks are, and is what the system chunks are for.",
                "By default, metadata is stored twice (DUP on one device, RAID1 on several), so the map of the devices shows each metadata chunk in two places.",
                "Data has no checksums if its file has the attribute \"no copy on write\" (chattr +C), or if it was written while the filesystem was mounted with nodatasum. Preallocated space was reserved by fallocate and not written to yet.",
            ],
            Coloring::Fullness => &[
                "A chunk that is mostly empty still takes its full size from the devices. If no unallocated space is left, btrfs can't make a chunk for metadata, and writes can fail with \"No space left on device\" while df shows free space.",
                "btrfs balance start -dusage=N picks the data chunks of which less than N percent is used (or nothing, if N is 0), and writes all that is in them to other chunks, so that it can delete them. -musage=N does so for metadata, and for system chunks too. The chunks that it would pick have the color of picks here; [ and ] change N.",
                "The table in the panel has, for each N, how many chunks that is, and how much is in them. Balance has to write that much again, in as many copies as the profile has. How many chunks are gone at the end depends on how much the other chunks have room for.",
            ],
            Coloring::FreeSpace => &[
                "btrfs writes data in extents that are each in one piece. A file that is written into short free ranges gets many short extents. So 10 GB free in ranges of 16 KiB is worth less than the same in ranges of 100 MB.",
                "Also shown are places where 128 KiB or less keep two long free ranges apart. If that were gone, there would be one much longer range.",
                "Balancing a chunk writes its extents next to each other in another one, which joins up the free space.",
            ],
            Coloring::Size => &[
                "An extent is allocated at once, in one piece, and is only freed as a whole. The longest that data can have is 128 MiB, and 128 KiB if it is compressed, because btrfs compresses at most so much at a time.",
                "Since Linux 6.3, btrfs tries to keep extents of like size together: up to 128 KiB, up to 8 MiB, and longer ones each go to chunks of their own, as long as there are any. Then what small files leave behind doesn't break up the space for large ones. The limits between the colors include these two.",
            ],
            Coloring::Age => &[
                "Each extent has the number of the transaction that wrote it, its generation. btrfs ends a transaction after 30 seconds (unless it is mounted with another commit interval), or sooner. The times here are estimates: btratlas finds out when a generation was from inodes, which have both the generation and the time at which they were created.",
                "This is the age of the extent and not of the file. Balance and defragmentation write the same data to new extents, and deduplication can make an old file use a new one.",
                "btrfs doesn't write over data in place, except in files with the attribute \"no copy on write\". A changed block goes somewhere else, so new extents show where btrfs is allocating now.",
            ],
            Coloring::Changes => &[
                "This compares the scan with the one before it. If a place was written to more than once in between, only the last time shows.",
                "Replaced means that another extent was at that place before. That space was freed and then used again, which btrfs does only after the transaction that freed it has ended.",
                "An extent gets used from more places when a file is copied with a reflink, when a snapshot shares it, or when a program such as bees finds a second copy and merges the two.",
            ],
            Coloring::Compression => &[
                "btrfs compresses data in pieces of up to 128 KiB, and keeps the result only if it is at least one sector (usually 4 KiB) shorter. Each piece is an extent of its own.",
                "With a mount option such as compress=zstd, btrfs first counts how often each byte value occurs in the first 128 KiB of what it is going to write as one piece, which can have up to 128 MiB. If they are nearly equally common (about 6.4 bits of entropy per byte or more), it writes the whole piece uncompressed, even if the rest would shrink. If btrfs does try, but a part doesn't shrink, it marks the file, and never tries again for that file. compress-force always tries, for each 128 KiB.",
                "For extents that aren't compressed, btratlas reads a piece of up to 16 KiB and compresses it with zstd, level 3. Such a small piece shrinks less than the 128 KiB that btrfs would compress, so the saving is more likely higher than shown. Each scan samples more extents, as far as its time allows.",
            ],
            Coloring::Entropy => &[
                "Entropy is how many bits of information each byte has, if one only counts how often each byte value occurs. Text has 4 to 5, machine code about 6, and data that is compressed or encrypted almost 8.",
                "It is measured on a piece of up to 16 KiB of extents that aren't compressed. Extents that btrfs compressed have almost 8, so they aren't read.",
                "Low entropy means that the data would shrink. High entropy doesn't mean that it wouldn't: data that repeats itself can have a high entropy and still shrink a lot. For that, see the coloring Compression.",
            ],
            Coloring::Sharing => &[
                "Several files, or several places in one file, can use the same extent: after a copy with a reflink, or after deduplication. The extent tree counts these references.",
                "Snapshots share more than that: at first, a snapshot has only a root of its own, and shares all blocks below it. The extent tree counts an extent once if its reference is in a leaf that ten snapshots share. btratlas counts how many trees lead to the leaf, and so counts it ten times.",
                "An extent takes up its space until the last reference is gone. Extents with very many references make balance slow, because it has to update each of them.",
            ],
            Coloring::Waste => &[
                "A copy is an extent whose bytes are the same as those of another extent, by their checksums. A deduplicating program could compare the two and merge them. This finds only whole extents that are the same, and doesn't look at extents with less than 8 bytes of checksums (with CRC-32C, those of one sector).",
                "Extents never shrink. If a part of a file is overwritten, the new data goes to a new extent, and the old one stays whole as long as any part of it is used. The part that nothing uses is dead: it can't be read or allocated. btrfs filesystem defragment frees it by writing the file again, which also undoes sharing with snapshots and reflinks.",
                "Sectors that are all zeros take up space that a hole in the file wouldn't. fallocate --dig-holes makes holes of them. Dead parts and zeros are drawn at the end and the start of their extent, wherever in it they are.",
            ],
            Coloring::Owner => &[
                "Each extent is drawn as belonging to the first subvolume that refers to it, though others may share it. Subvolumes have the numbers that btrfs subvolume list shows; 5 is the top level of the filesystem.",
                "The subvolumes to which most of the space belongs have colors of their own.",
            ],
            Coloring::Order => &[
                "The blocks of a btree can be anywhere in the metadata chunks. Here, a leaf is the brighter, the later its keys come in its tree. Where neighbors in the tree are neighbors on the disk, the color changes smoothly, and reading the tree in order (as find and btrfs send do) reads the disk in order. Where it looks like noise, each leaf is somewhere else.",
                "Copy on write causes the noise: whenever a leaf changes, it moves to a new place, and so do all blocks above it, up to the root. i shows for each tree how many leaves are followed closely by the next.",
                "Balancing the metadata moves blocks in the order of their addresses, so it doesn't sort them.",
            ],
        }
    }
}

/// How each sector of a scan is colored.
pub struct Painting {
    /// The common classes, and then the coloring's own.
    pub classes: Vec<Class>,
    /// For each of the scan's block groups, its sectors: runs of one class, each as the sector at
    /// which it ends and the number of the class.
    pub runs: Vec<Vec<(u32, u8)>>,
    /// How many bytes each class has. What is stored in several copies counts once; space in no
    /// chunk and parity count as they are on the devices.
    pub totals: Vec<u64>,
    /// What the whole of it says, in a sentence, if there is something to say.
    pub summary: Option<String>,
}

/// What a painting is of.
#[derive(Clone, Copy)]
pub struct Subject<'a> {
    pub scan: &'a Scan,
    /// The scan before it, for `Coloring::Changes`.
    pub previous: Option<&'a Scan>,
    /// The N of `btrfs balance start -dusage=N -musage=N`.
    pub usage: u32,
}

/// The sectors of a block group from its start, as `Painting::runs` has them.
#[derive(Default)]
struct Runs(Vec<(u32, u8)>);

impl Runs {
    /// Where the next run begins.
    fn end(&self) -> u32 {
        self.0.last().map_or(0, |&(end, _)| end)
    }

    /// Add `length` sectors of the class `class`.
    fn add(&mut self, length: u32, class: u8) {
        let end = self.end() + length;
        match self.0.last_mut() {
            _ if length == 0 => {}
            Some(last) if last.1 == class => last.0 = end,
            _ => self.0.push((end, class)),
        }
    }

    /// Add sectors that the scan knows nothing of, up to the sector `start`.
    fn skip_to(&mut self, start: u32) {
        self.add(start.saturating_sub(self.end()), NOT_READ);
    }
}

/// Part of a block group.
enum Part<'a> {
    Extent(&'a Extent),
    /// A free range: its start and length.
    Free(u32, u32),
}

/// Make the runs of `group`. `add` is called with each extent and free range in the order of their
/// addresses, and has to add as many sectors as it has. `sector_size` is the scan's.
fn paint_parts(group: &Group, sector_size: u32, mut add: impl FnMut(Part, &mut Runs)) -> Vec<(u32, u8)> {
    let mut runs = Runs::default();
    let mut free = group.free.iter().copied().peekable();
    let mut add_free_before = |start: u32, runs: &mut Runs, add: &mut dyn FnMut(Part, &mut Runs)| {
        while let Some((free_start, length)) = free.next_if(|&(free_start, _)| free_start < start) {
            if free_start >= runs.end() {
                runs.skip_to(free_start);
                add(Part::Free(free_start, length), runs);
            }
        }
    };
    for extent in &group.extents {
        add_free_before(extent.start, &mut runs, &mut add);
        // Only a scan file that isn't btratlas's has extents where space is free.
        if extent.start >= runs.end() {
            runs.skip_to(extent.start);
            add(Part::Extent(extent), &mut runs);
        }
    }
    add_free_before(u32::MAX, &mut runs, &mut add);
    runs.skip_to((group.chunk.length / u64::from(sector_size)) as u32);
    runs.0
}

/// The limits of classes of lengths, in bytes, each with its name.
const LENGTHS: [(u64, &str); 9] = [
    (4 << 10, "4 KiB"),
    (16 << 10, "16 KiB"),
    (128 << 10, "128 KiB"),
    (1 << 20, "1 MiB"),
    (8 << 20, "8 MiB"),
    (32 << 20, "32 MiB"),
    (64 << 20, "64 MiB"),
    (128 << 20, "128 MiB"),
    (256 << 20, "256 MiB"),
];

/// Classes with a limit each, beyond which one more class begins.
struct Scale {
    /// The highest value of each class but the last.
    limits: Vec<u64>,
    /// The number of the first class.
    first: u8,
}

impl Scale {
    fn class_of(&self, value: u64) -> u8 {
        self.first + self.limits.partition_point(|&limit| limit < value) as u8
    }
}

/// Collects the classes of a painting.
struct Classes(Vec<Class>);

impl Classes {
    fn new() -> Classes {
        Classes(COMMON.iter().map(|&(name, color)| Class { name: name.to_string(), color }).collect())
    }

    /// Add a class. Returns its number.
    fn add(&mut self, name: impl Into<String>, color: u32) -> u8 {
        self.0.push(Class { name: name.into(), color: rgb(color) });
        self.0.len() as u8 - 1
    }

    /// Add classes for lengths up to each of `limits`, which are in LENGTHS, and one for longer
    /// ones; each with one of `colors`.
    fn add_lengths(&mut self, limits: &[&str], colors: &[u32]) -> Scale {
        assert_eq!(colors.len(), limits.len() + 1, "a color for each class");
        let first = self.0.len() as u8;
        for (index, &color) in colors.iter().enumerate() {
            let name = if let Some(limit) = limits.get(index) { format!("up to {limit}") } else { "longer".to_string() };
            self.add(name, color);
        }
        let limits = limits.iter().map(|&name| LENGTHS.iter().find(|length| length.1 == name).expect("the limit is in LENGTHS").0).collect();
        Scale { limits, first }
    }

    /// Add a class for each of `names`, with one of `colors`. Returns the number of the first.
    fn add_all(&mut self, names: &[&str], colors: &[u32]) -> u8 {
        assert_eq!(names.len(), colors.len(), "a color for each class");
        let first = self.0.len() as u8;
        for (&name, &color) in names.iter().zip(colors) {
            self.add(name, color);
        }
        first
    }
}

/// How many sectors fewer an uncompressed extent of `length` sectors would take if btrfs had
/// compressed it, judging by `sample`. btrfs compresses up to 128 KiB at a time, and each piece
/// takes whole sectors, of `sector_size` bytes.
fn saving(length: u32, sample: Sample, sector_size: u32) -> u32 {
    let piece = (128 << 10) / sector_size;
    let saved = |sectors: u32| sectors.saturating_sub((sectors * u32::from(sample.squeezed)).div_ceil(255).max(1));
    length / piece * saved(piece) + saved(length % piece)
}

/// What compressing everything that isn't compressed would save.
#[derive(Debug, PartialEq)]
struct Saving {
    /// How many sectors aren't compressed.
    sectors: f64,
    /// About how many fewer they would be.
    saved: f64,
    /// Of how many extents that is known.
    samples: u64,
}

/// Estimate what compression would save, from the extents that were sampled.
///
/// `scan::read_samples` gives each extent a random rank that is the lower, the longer the extent is,
/// and samples those with the lowest. So an extent of length L was sampled with the
/// probability 1 - exp(-L * r), where r is the same for all, and follows from how many were
/// sampled. Dividing what each sampled extent has and would save by its probability makes up for those that
/// weren't sampled (Horvitz and Thompson, 1952). What is left of the error is mostly the same in both, so their ratio
/// is closer to the truth than either (Hájek, 1971).
fn estimate_saving(scan: &Scan) -> Saving {
    // For each length: how many extents have it, how many of them were sampled, and what those save.
    let mut lengths: HashMap<u32, (f64, f64, f64)> = HashMap::new();
    for extent in scan.groups.iter().flat_map(|group| &group.extents) {
        if let Content::Data(Data { file: Some(FileFacts { form: Form::Written(Compression::None), .. }), sample, .. }) = extent.content {
            let entry = lengths.entry(extent.length).or_default();
            entry.0 += 1.0;
            if let Some(sample) = sample {
                entry.1 += 1.0;
                entry.2 += f64::from(saving(extent.length, sample, scan.sector_size));
            }
        }
    }
    let sampled: f64 = lengths.values().map(|length| length.1).sum();
    let expected = |rate: f64| lengths.iter().map(|(&length, &(count, ..))| count * -(-f64::from(length) * rate).exp_m1()).sum::<f64>();
    // By bisection: `expected` rises with the rate. Above the upper end, every extent is sampled.
    let mut low = 0.0;
    let mut high = 64.0;
    for _ in 0..100 {
        let middle = (low + high) / 2.0;
        if expected(middle) < sampled {
            low = middle;
        } else {
            high = middle;
        }
    }
    let sectors: f64 = lengths.iter().map(|(&length, &(count, ..))| f64::from(length) * count).sum();
    let mut sampled_sectors = 0.0;
    let mut saved = 0.0;
    for (&length, &(_, sampled, length_saved)) in &lengths {
        let probability = -(-f64::from(length) * high).exp_m1();
        sampled_sectors += f64::from(length) * sampled / probability;
        saved += length_saved / probability;
    }
    Saving { sectors, saved: if sampled > 0.0 { saved / sampled_sectors * sectors } else { 0.0 }, samples: sampled as u64 }
}

/// Whether balance picks `group` with -dusage or -musage=`usage`, as chunk_usage_filter in Linux's
/// fs/btrfs/volumes.c does it.
fn is_picked(group: &Group, usage: u32) -> bool {
    let limit = if usage == 0 { 1 } else { group.chunk.length * u64::from(usage) / 100 };
    group.used < limit
}

/// How many chunks `btrfs balance start` picks with -dusage=`usage` (if `is_data`) or
/// -musage=`usage`, and how many bytes are used in them.
pub fn balance(scan: &Scan, is_data: bool, usage: u32) -> (usize, u64) {
    let picked = scan.groups.iter().filter(|group| group.chunk.flags.has(Flags::DATA) == is_data && is_picked(group, usage));
    picked.fold((0, 0), |(count, used), group| (count + 1, used + group.used))
}

/// `bytes` as people read it: 1.23 GB.
pub fn amount(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for larger in ["kB", "MB", "GB", "TB", "PB"] {
        // What would be rounded to 1000 has the next unit.
        if value < 999.5 {
            break;
        }
        value /= 1000.0;
        unit = larger;
    }
    let digits = if unit == "B" || value >= 99.95 { 0 } else if value >= 9.995 { 1 } else { 2 };
    format!("{value:.digits$} {unit}")
}

/// Give the class SUPERBLOCK to the sectors of `runs` in the ranges `kept` (each its first sector and its end), which are
/// in order and apart from each other.
fn paint_kept(runs: Vec<(u32, u8)>, kept: &[(u32, u32)]) -> Vec<(u32, u8)> {
    if kept.is_empty() {
        return runs;
    }
    let mut result = Runs::default();
    for (end, class) in runs {
        for &(kept_start, kept_end) in kept.iter().filter(|kept| kept.0 < end) {
            result.add(kept_start.saturating_sub(result.end()), class);
            result.add(kept_end.min(end).saturating_sub(result.end()), SUPERBLOCK);
        }
        result.add(end - result.end(), class);
    }
    result.0
}

/// Makes the runs of a block group.
type Painter<'a> = Box<dyn Fn(&Group) -> Vec<(u32, u8)> + Sync + 'a>;

/// A painter that gives each extent the class that `class_of` says, and free space the class FREE.
fn by_extent<'a>(scan: &'a Scan, class_of: impl Fn(&Extent) -> u8 + Sync + 'a) -> Painter<'a> {
    Box::new(move |group| {
        paint_parts(group, scan.sector_size, |part, runs| match part {
            Part::Extent(extent) => runs.add(extent.length, class_of(extent)),
            Part::Free(_, length) => runs.add(length, FREE),
        })
    })
}

/// A painter like `by_extent`, for colorings that are only about data: blocks of btrees have a class
/// that this adds to `classes`.
fn by_data<'a>(scan: &'a Scan, classes: &mut Classes, class_of: impl Fn(&Extent, Data) -> u8 + Sync + 'a) -> Painter<'a> {
    let trees = classes.add("metadata", PLAIN);
    by_extent(scan, move |extent| match extent.content {
        Content::Tree { .. } => trees,
        Content::Data(data) => class_of(extent, data),
    })
}

fn paint_kind<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let data = classes.add("data", 0x1671d9);
    let no_checksums = classes.add("data without checksums", 0xd87aec);
    let preallocated = classes.add("preallocated", 0x61dbf5);
    let files = classes.add("files' trees", 0xff8d0f);
    let extents = classes.add("extent tree", 0xf1dd05);
    let checksums = classes.add("checksum tree", 0x34730c);
    let others = classes.add("other trees", 0xc84761);
    let trees: Vec<u8> = scan.owners.iter().map(|&owner| match owner {
        tree::EXTENT => extents,
        tree::CSUM => checksums,
        // 0 is for blocks of trees that are being deleted, or that relocation made.
        0 => others,
        owner if tree::has_files(owner) => files,
        _ => others,
    }).collect();
    by_extent(scan, move |extent| match extent.content {
        Content::Tree { .. } => trees[usize::from(extent.owner)],
        Content::Data(Data { file: Some(FileFacts { form: Form::Preallocated, .. }), .. }) => preallocated,
        // It can be either.
        Content::Data(Data { checksums: Checksums::None, file: None, .. }) => NOT_READ,
        Content::Data(Data { checksums: Checksums::None, .. }) => no_checksums,
        Content::Data(_) => data,
    })
}

fn paint_fullness<'a>(scan: &'a Scan, usage: u32, classes: &mut Classes) -> Painter<'a> {
    let names = ["under 10%", "10 to 20%", "20 to 30%", "30 to 40%", "40 to 50%", "50 to 60%", "60 to 70%", "70 to 80%", "80 to 90%", "90% and more"];
    let first = classes.add_all(&names, &[0x2c5c97, 0x326aaf, 0x3879c8, 0x3f88e1, 0x4597fb, 0x65a9fe, 0x83b9ff, 0xa1cafe, 0xbddafe, 0xd9eaff]);
    let picked = classes.add(if usage == 0 { "balance picks: empty".to_string() } else { format!("balance picks: under {usage}%") }, 0xf58427);
    Box::new(move |group| {
        let tenth = ((group.fullness() * 10.0) as u8).min(9);
        let class = if is_picked(group, usage) { picked } else { first + tenth };
        vec![((group.chunk.length / u64::from(scan.sector_size)) as u32, class)]
    })
}

fn paint_free_space<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let used = classes.add("used", PLAIN);
    let splits = classes.add("splits a long free range", 0x4597fb);
    let lengths = classes.add_lengths(&["16 KiB", "128 KiB", "1 MiB", "8 MiB", "64 MiB"], &[0x7a6002, 0x977803, 0xb69109, 0xd3ac33, 0xe9c96f, 0xffe6a3]);
    let sector = u64::from(scan.sector_size);
    Box::new(move |group| {
        let mut runs = Runs::default();
        let mut before = 0;
        for &(start, length) in &group.free {
            let between = start - runs.end();
            // Without it, there would be a free range of 1 MiB or more, and neither part is short.
            let is_split = u64::from(between) * sector <= 128 << 10 && u64::from(before + length) * sector >= 1 << 20 && before.min(length) >= 8 * between;
            runs.add(between, if is_split { splits } else { used });
            runs.add(length, lengths.class_of(u64::from(length) * sector));
            before = length;
        }
        runs.add((group.chunk.length / sector) as u32 - runs.end(), used);
        runs.0
    })
}

fn paint_size<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let lengths = classes.add_lengths(&["4 KiB", "16 KiB", "128 KiB", "1 MiB", "8 MiB", "32 MiB"], &[0x1c8742, 0x1d9e4c, 0x1cb457, 0x50c672, 0x75d88d, 0x96eaa8, 0xb6fcc3]);
    by_data(scan, classes, move |extent, _| lengths.class_of(u64::from(extent.length) * u64::from(scan.sector_size)))
}

fn paint_age<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    // The newest are the brightest.
    let first = classes.add_all(
        &["last hour", "last day", "last week", "last 30 days", "last 90 days", "last year", "older"],
        &[0xffe1ce, 0xfec29a, 0xff9f59, 0xf1811b, 0xd46d02, 0xb55c00, 0x974c00],
    );
    // The first generation of each class but the last, as far as it is known.
    let limits: Vec<Option<u64>> = [HOUR, DAY, 7 * DAY, 30 * DAY, 90 * DAY, 365 * DAY].iter().map(|&age| scan.generation_at(scan.time.saturating_sub(age))).collect();
    let oldest = scan.clock.first().map_or(0, |&(generation, _)| generation);
    by_extent(scan, move |extent| {
        let generation = u64::from(extent.generation);
        let class = limits.iter().take_while(|limit| limit.is_some_and(|limit| generation < limit)).count();
        // Older than all that is known, so it can be of this class or of any after it.
        if limits.get(class) == Some(&None) && generation < oldest { NOT_READ } else { first + class as u8 }
    })
}

/// The block group of `scan` that is the same one as `group`, which is of another scan.
fn same_group<'a>(scan: &'a Scan, group: &Group) -> Option<&'a Group> {
    scan.group_at(group.start).filter(|same| same.start == group.start && same.chunk == group.chunk)
}

fn paint_changes<'a>(scan: &'a Scan, previous: Option<&'a Scan>, classes: &mut Classes) -> Painter<'a> {
    let same = classes.add("unchanged", PLAIN);
    let written = classes.add("written", 0x5ccb4c);
    let replaced = classes.add("replaced", 0xfbdd58);
    let freed = classes.add("freed", 0xda4e30);
    let more = classes.add("used from more places", 0x6698f8);
    let fewer = classes.add("used from fewer places", 0xb667b3);
    let Some(previous) = previous else {
        return by_extent(scan, |_| NOT_READ);
    };
    Box::new(move |group| {
        let old_group = same_group(previous, group);
        let old = old_group.map_or(&[][..], |old| &old.extents);
        // What was at a place where the last scan has no extent: nothing, if it had time to read all of them.
        let is_complete = old_group.is_none_or(|old| old.used == old.extents.iter().map(|extent| u64::from(extent.length) * u64::from(scan.sector_size)).sum::<u64>());
        let elsewhere = if is_complete { written } else { NOT_READ };
        // The old extents before this one end before the part that is painted.
        let mut next = 0;
        paint_parts(group, scan.sector_size, |part, runs| {
            let start = runs.end();
            let ends_before = |extent: &Extent| extent.start + extent.length <= start;
            while old.get(next).is_some_and(ends_before) {
                next += 1;
            }
            match part {
                Part::Extent(extent) => {
                    if let Some(old) = old.get(next).filter(|old| (old.start, old.length, old.generation) == (extent.start, extent.length, extent.generation)) {
                        let class = match extent.references.cmp(&old.references) {
                            Ordering::Equal => same,
                            Ordering::Greater => more,
                            Ordering::Less => fewer,
                        };
                        return runs.add(extent.length, class);
                    }
                    if u64::from(extent.generation) <= previous.generation {
                        // It was there before, so it is the last scan that didn't get to it.
                        return runs.add(extent.length, NOT_READ);
                    }
                    let end = extent.start + extent.length;
                    for old in old[next..].iter().take_while(|old| old.start < end) {
                        runs.add(old.start.saturating_sub(runs.end()), elsewhere);
                        runs.add(end.min(old.start + old.length) - runs.end(), replaced);
                    }
                    runs.add(end - runs.end(), elsewhere);
                }
                Part::Free(start, length) => {
                    let end = start + length;
                    for old in old[next..].iter().take_while(|old| old.start < end) {
                        runs.add(old.start.saturating_sub(runs.end()), FREE);
                        runs.add(end.min(old.start + old.length) - runs.end(), freed);
                    }
                    runs.add(end - runs.end(), FREE);
                }
            }
        })
    })
}

fn paint_compression<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let compressed = classes.add_all(&["compressed to under 1/4", "to under 1/2", "to under 3/4", "to more"], &[0xc9e0fe, 0x88bcfe, 0x3d94fd, 0x3072c1]);
    let halved = classes.add("not, zstd would halve it", 0xffcbae);
    let quartered = classes.add("not, zstd would save 1/4", 0xee7314);
    let hopeless = classes.add("not, zstd would save less", 0x99490f);
    let unsampled = classes.add("not, and not sampled yet", 0x0f6f42);
    let preallocated = classes.add("preallocated", 0x7e3293);
    by_data(scan, classes, move |extent, data| match data.file {
        None => NOT_READ,
        Some(FileFacts { form: Form::Preallocated, .. }) => preallocated,
        Some(FileFacts { form: Form::Written(Compression::None), .. }) => match data.sample {
            None => unsampled,
            Some(sample) => match saving(extent.length, sample, scan.sector_size) {
                saved if saved * 2 >= extent.length => halved,
                saved if saved * 4 >= extent.length => quartered,
                _ => hopeless,
            },
        },
        Some(facts) => {
            let quarters = u64::from(extent.length) * 4 / u64::from(facts.ram_sectors.max(1));
            compressed + quarters.min(3) as u8
        }
    })
}

fn paint_entropy<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let first = classes.add_all(
        &["under 1 bit per byte", "1 to 2", "2 to 4", "4 to 5", "5 to 6", "6 to 7.5", "7.5 to 8"],
        &[0xf5dfff, 0xebc1fe, 0xe2a1fe, 0xd584f7, 0xc469ea, 0xab5dcc, 0x9350af],
    );
    let compressed = classes.add("compressed, so almost 8", 0x1cb457);
    by_data(scan, classes, move |_, data| match (data.file, data.sample) {
        (_, Some(sample)) => {
            let bits = f64::from(sample.entropy) / 255.0 * 8.0;
            first + [1.0, 2.0, 4.0, 5.0, 6.0, 7.5].iter().take_while(|&&limit| bits >= limit).count() as u8
        }
        (Some(FileFacts { form: Form::Written(Compression::Zlib | Compression::Lzo | Compression::Zstd), .. }), None) => compressed,
        (_, None) => NOT_READ,
    })
}

fn paint_sharing<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let first = classes.add_all(&["used from 1 place", "2", "3 to 4", "5 to 16", "17 to 256", "more"], &[0x096d90, 0x0d88b2, 0x00a4d8, 0x4fbeee, 0x88d8fe, 0xcdeeff]);
    let scale = Scale { limits: vec![1, 2, 4, 16, 256], first };
    by_extent(scan, move |extent| scale.class_of(u64::from(extent.references)))
}

/// Which share of an extent with `data` no file uses, from 0 to 1, if that is known.
pub fn dead_share(data: Data) -> Option<f64> {
    let facts = data.file?;
    Some((f64::from(facts.dead_sectors?) / f64::from(facts.ram_sectors.max(1))).min(1.0))
}

fn paint_waste<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    let used = classes.add("in use", PLAIN);
    let copy = classes.add("copy of another extent", 0xdf7210);
    let dead = classes.add("dead: part of no file", 0xe31044);
    let zeros = classes.add("zeros", 0x72dbdf);
    Box::new(move |group| {
        paint_parts(group, scan.sector_size, |part, runs| match part {
            Part::Free(_, length) => runs.add(length, FREE),
            Part::Extent(&Extent { length, content: Content::Data(Data { checksums: Checksums::Unknown, .. } | Data { file: None, .. }), .. }) => runs.add(length, NOT_READ),
            Part::Extent(&Extent { length, content: Content::Data(data), .. }) if !data.is_copy => {
                let share = dead_share(data).unwrap_or(0.0);
                let dead_sectors = (f64::from(length) * share).round() as u32;
                let zero_sectors = u32::from(data.zero_sectors).min(length - dead_sectors);
                runs.add(zero_sectors, zeros);
                runs.add(length - zero_sectors - dead_sectors, used);
                runs.add(dead_sectors, dead);
            }
            Part::Extent(extent) => runs.add(extent.length, if matches!(extent.content, Content::Data(_)) { copy } else { used }),
        })
    })
}

fn paint_owner<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    const COLORS: [u32; 6] = [0x2e60ed, 0xaa4934, 0x4da71a, 0xdbe90f, 0xc860c5, 0x732fa2];
    let mut used = vec![0u64; scan.owners.len()];
    for extent in scan.groups.iter().flat_map(|group| &group.extents) {
        used[usize::from(extent.owner)] += u64::from(extent.length);
    }
    let mut largest: Vec<usize> = (0..used.len()).filter(|&index| tree::has_files(scan.owners[index]) && used[index] > 0).collect();
    largest.sort_by_key(|&index| std::cmp::Reverse(used[index]));
    let mut owners = vec![None; scan.owners.len()];
    for (&index, color) in largest.iter().zip(COLORS) {
        owners[index] = Some(classes.add(format!("subvolume {}", scan.owners[index]), color));
    }
    let others = classes.add("other subvolumes", PLAIN);
    let trees = classes.add("btrfs's own trees", 0x3ccfcf);
    for (owner, &id) in owners.iter_mut().zip(&scan.owners) {
        owner.get_or_insert(match id {
            0 => NOT_READ,
            id if tree::has_files(id) => others,
            _ => trees,
        });
    }
    by_extent(scan, move |extent| owners[usize::from(extent.owner)].expect("every owner has a class now"))
}

fn paint_order<'a>(scan: &'a Scan, classes: &mut Classes) -> Painter<'a> {
    const COLORS: [u32; 12] = [0x79600e, 0x866b0c, 0x947609, 0xa38105, 0xb18c00, 0xbe9819, 0xc8a53c, 0xd2b255, 0xddbf6c, 0xe7cc81, 0xf2d996, 0xfde6aa];
    let data = classes.add("data", PLAIN);
    let above = classes.add("blocks above the leaves", 0x4597fb);
    let first = classes.0.len() as u8;
    for (index, color) in COLORS.into_iter().enumerate() {
        classes.add(format!("leaves: {}/{} of their tree", index + 1, COLORS.len()), color);
    }
    by_extent(scan, move |extent| match extent.content {
        Content::Data(_) => data,
        Content::Tree { level: 0, place } => first + (usize::from(place) * COLORS.len() / 256) as u8,
        Content::Tree { .. } => above,
    })
}

/// What `painting`, made of `subject` with `coloring`, says as a whole.
fn summarize(coloring: Coloring, subject: Subject, painting: &Painting) -> Option<String> {
    let total = |name: &str| painting.classes.iter().zip(&painting.totals).find(|(class, _)| class.name == name).map_or(0, |(_, &bytes)| bytes);
    let sector = f64::from(subject.scan.sector_size);
    match coloring {
        Coloring::Fullness => {
            let [(data, data_used), (other, other_used)] = [true, false].map(|is_data| balance(subject.scan, is_data, subject.usage));
            let usage = subject.usage;
            Some(format!("-dusage={usage} picks {data} chunks with {} in them, -musage={usage} picks {other} with {}", amount(data_used), amount(other_used)))
        }
        Coloring::Changes => {
            let Some(previous) = subject.previous else {
                return Some("there is no earlier scan to compare with".to_string());
            };
            let used = |scan: &Scan| scan.groups.iter().map(|group| group.used).sum::<u64>();
            let now = used(subject.scan);
            let before = used(previous);
            let change = if now >= before { format!("{} more", amount(now - before)) } else { format!("{} less", amount(before - now)) };
            let gone: u64 = previous.groups.iter().filter(|old| same_group(subject.scan, old).is_none()).map(|old| old.used).sum();
            let gone = if gone > 0 { format!(" and {} in chunks that are gone", amount(gone)) } else { String::new() };
            Some(format!("{} written or replaced, {} freed{gone}; {change} is used than before", amount(total("written") + total("replaced")), amount(total("freed"))))
        }
        Coloring::Compression => {
            let Saving { sectors, saved, samples } = estimate_saving(subject.scan);
            // Fewer samples say too little.
            (samples >= 100).then(|| format!("zstd would save about {} of the {} that aren't compressed, judging by {samples} samples", amount((saved * sector) as u64), amount((sectors * sector) as u64)))
        }
        Coloring::Waste => Some(format!("{} of copies, {} dead, {} of zeros", amount(total("copy of another extent")), amount(total("dead: part of no file")), amount(total("zeros")))),
        Coloring::Order => {
            // The last leaf of a tree has none after it.
            let pairs: u64 = subject.scan.trees.iter().map(|tree| tree.leaves.saturating_sub(1)).sum();
            let followed: u64 = subject.scan.trees.iter().map(|tree| tree.followed).sum();
            (pairs > 0).then(|| format!("{:.0}% of the leaves have the next one in the MiB after them", followed as f64 / pairs as f64 * 100.0))
        }
        _ => None,
    }
}

/// Paint `subject` with `coloring`.
pub fn paint(coloring: Coloring, subject: Subject) -> Painting {
    let scan = subject.scan;
    let mut classes = Classes::new();
    let paint = match coloring {
        Coloring::Kind => paint_kind(scan, &mut classes),
        Coloring::Fullness => paint_fullness(scan, subject.usage, &mut classes),
        Coloring::FreeSpace => paint_free_space(scan, &mut classes),
        Coloring::Size => paint_size(scan, &mut classes),
        Coloring::Age => paint_age(scan, &mut classes),
        Coloring::Changes => paint_changes(scan, subject.previous, &mut classes),
        Coloring::Compression => paint_compression(scan, &mut classes),
        Coloring::Entropy => paint_entropy(scan, &mut classes),
        Coloring::Sharing => paint_sharing(scan, &mut classes),
        Coloring::Waste => paint_waste(scan, &mut classes),
        Coloring::Owner => paint_owner(scan, &mut classes),
        Coloring::Order => paint_order(scan, &mut classes),
    };
    let runs = parallel::map(scan.groups.len(), None, || (), |_, index| {
        let group = &scan.groups[index];
        let kept: Vec<(u32, u32)> = group.chunk.kept().iter().map(|range| ((range.start / u64::from(scan.sector_size)) as u32, (range.end / u64::from(scan.sector_size)) as u32)).collect();
        paint_kept(paint(group), &kept)
    });

    let mut totals = vec![0; classes.0.len()];
    let mut in_chunks = 0;
    for (group, runs) in scan.groups.iter().zip(&runs) {
        let mut start = 0;
        for &(end, class) in runs {
            totals[usize::from(class)] += u64::from(end - start) * u64::from(scan.sector_size);
            start = end;
        }
        let parts = group.chunk.part_length();
        in_chunks += parts * group.chunk.stripes.len() as u64;
        totals[usize::from(PARITY)] += parts * group.chunk.parities() as u64;
    }
    let devices: u64 = scan.devices.iter().map(|device| device.size).sum();
    let mut kept = 0;
    let mut kept_in_chunks = 0;
    for device in &scan.devices {
        let stripes = scan.groups.iter().flat_map(|group| group.chunk.stripes.iter().map(move |&(id, start)| (id, start, start + group.chunk.part_length())));
        let parts: Vec<(u64, u64)> = stripes.filter(|&(id, ..)| id == device.id).map(|(_, start, end)| (start, end)).collect();
        let first = parts.iter().map(|&(start, _)| start).min().unwrap_or(u64::MAX);
        let overlap = |start: u64, end: u64| kept_ranges(first).map(|kept| kept.end.min(end).saturating_sub(kept.start.max(start))).sum::<u64>();
        kept += overlap(0, device.size);
        kept_in_chunks += parts.iter().map(|&(start, end)| overlap(start, end)).sum::<u64>();
    }
    totals[usize::from(SUPERBLOCK)] = kept;
    totals[usize::from(NO_CHUNK)] = devices.saturating_sub(in_chunks + kept - kept_in_chunks);
    let mut painting = Painting { classes: classes.0, runs, totals, summary: None };
    painting.summary = summarize(coloring, subject, &painting);
    painting
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{Chunk, DeviceItem, Uuid};

    /// An extent of `length` sectors at `start`, with uncompressed data.
    fn extent(start: u32, length: u32, generation: u32) -> Extent {
        let file = FileFacts { form: Form::Written(Compression::None), ram_sectors: length, dead_sectors: Some(0), counted: 1 };
        let data = Data { file: Some(file), checksums: Checksums::All, ..Data::default() };
        Extent { start, length, generation, references: 1, owner: 0, content: Content::Data(data) }
    }

    /// A scan at `generation` of a filesystem with one chunk of 1600 sectors that has `extents`. The rest
    /// is free, but for the last 700 sectors, which the scan doesn't know.
    fn scan(generation: u64, extents: Vec<Extent>) -> Scan {
        let chunk = Chunk::new(1600 * 4096, Flags(Flags::DATA), vec![(1, 1 << 20)]).expect("the chunk is valid");
        let mut free = Vec::new();
        let mut end = 0;
        for (start, next) in extents.iter().map(|extent| (extent.start, extent.start + extent.length)).chain([(900, 0)]) {
            if start > end {
                free.push((end, start - end));
            }
            end = next;
        }
        let used = extents.iter().map(|extent| u64::from(extent.length) * 4096).sum();
        Scan {
            time: 1_000_000 + generation,
            fsid: Uuid::default(),
            label: String::new(),
            generation,
            sector_size: 4096,
            node_size: 16384,
            checksum_type: 0,
            devices: vec![DeviceItem { id: 1, size: 100 << 20, uuid: Uuid::default() }],
            groups: vec![Group { start: 1 << 30, chunk, used, extents, free }],
            owners: vec![0],
            trees: Vec::new(),
            anatomy: Vec::new(),
            clock: Vec::new(),
        }
    }

    /// The runs of the only chunk of `scan`, with the names of their classes.
    fn runs(coloring: Coloring, scan: &Scan, previous: Option<&Scan>) -> Vec<(u32, String)> {
        let painting = paint(coloring, Subject { scan, previous, usage: 50 });
        painting.runs[0].iter().map(|&(end, class)| (end, painting.classes[usize::from(class)].name.clone())).collect()
    }

    fn named(runs: &[(u32, &str)]) -> Vec<(u32, String)> {
        runs.iter().map(|&(end, name)| (end, name.to_string())).collect()
    }

    #[test]
    fn every_coloring_paints_every_sector_once() {
        let before = scan(5, vec![extent(0, 10, 3), extent(50, 300, 4), extent(700, 100, 5)]);
        let mut after = scan(9, vec![extent(0, 10, 3), extent(40, 20, 8), extent(100, 1, 7), extent(500, 300, 9)]);
        // Where the chunk begins on the device, and how much at the device's start isn't used.
        for ((start, kept), coloring) in [(1 << 20, 1 << 20), (0, 128 << 10)].into_iter().flat_map(|place| Coloring::ALL.map(|coloring| (place, coloring))) {
            after.groups[0].chunk.stripes[0].1 = start;
            let painting = paint(coloring, Subject { scan: &after, previous: Some(&before), usage: 50 });
            let mut end = 0;
            for &(next, class) in &painting.runs[0] {
                assert!(next > end && usize::from(class) < painting.classes.len(), "{coloring:?}");
                end = next;
            }
            assert_eq!(end, 1600, "{coloring:?}");
            // The superblock's copy at 64 MiB is outside of the chunk.
            assert_eq!(painting.totals.iter().sum::<u64>(), 100 << 20, "{coloring:?}");
            assert_eq!(painting.totals[usize::from(SUPERBLOCK)], kept + (64 << 10));
        }
    }

    #[test]
    fn colorings_have_a_key_and_colors_of_their_own() {
        let scan = scan(9, vec![extent(0, 10, 3)]);
        for (index, coloring) in Coloring::ALL.into_iter().enumerate() {
            assert!(Coloring::ALL[..index].iter().all(|other| other.label().0 != coloring.label().0));
            let classes = paint(coloring, Subject { scan: &scan, previous: None, usage: 50 }).classes;
            for (index, class) in classes.iter().enumerate() {
                assert!(class.name.len() <= 27, "the panel has room for {:?}", class.name);
                assert!(classes[..index].iter().all(|other| other.name != class.name && other.color != class.color), "{coloring:?} has {class:?} twice");
            }
        }
    }

    #[test]
    fn changes_are_what_happened_to_each_place() {
        let mut shared = extent(20, 10, 3);
        shared.references = 2;
        let before = scan(5, vec![extent(0, 10, 3), extent(20, 10, 3), extent(50, 50, 4), extent(200, 100, 5)]);
        // The extent at 50 is freed, and part of its place used again; so is the end of the one at 200.
        let after = scan(9, vec![extent(0, 10, 3), shared, extent(60, 10, 8), extent(250, 100, 9), extent(400, 10, 9), extent(500, 10, 5)]);
        let expected = [
            (10, "unchanged"),
            (20, "free in chunks"),
            (30, "used from more places"),
            (50, "free in chunks"),
            (60, "freed"),
            (70, "replaced"),
            (100, "freed"),
            (200, "free in chunks"),
            (250, "freed"),
            (300, "replaced"),
            (350, "written"),
            (400, "free in chunks"),
            (410, "written"),
            (500, "free in chunks"),
            // It is from before the last scan, which must have missed it.
            (510, "not read by the scan"),
            (900, "free in chunks"),
            (1600, "not read by the scan"),
        ];
        assert_eq!(runs(Coloring::Changes, &after, Some(&before)), named(&expected));
    }

    #[test]
    fn an_age_before_the_clock_is_unknown() {
        let mut scan = scan(1000, vec![extent(0, 10, 5), extent(10, 10, 400), extent(20, 10, 999)]);
        // Generation 100 was 3 days ago, and nothing is known of before that.
        scan.clock = vec![(100, scan.time - 3 * DAY), (1000, scan.time)];
        let expected = [(10, "not read by the scan"), (20, "last week"), (30, "last hour"), (900, "free in chunks"), (1600, "not read by the scan")];
        assert_eq!(runs(Coloring::Age, &scan, None), named(&expected));
    }

    #[test]
    fn a_chunk_on_a_superblock_has_a_hole() {
        let mut scan = scan(9, vec![extent(0, 100, 3)]);
        // The chunk begins 100 sectors before the superblock's copy, and the kernel leaves out the 16 sectors there.
        scan.groups[0].chunk.stripes[0].1 = (64 << 20) - 100 * 4096;
        scan.groups[0].free = vec![(116, 1484)];
        let expected = [(100, "data"), (116, "superblocks, reserved"), (1600, "free in chunks")];
        assert_eq!(runs(Coloring::Kind, &scan, None), named(&expected));
        assert_eq!(crate::scan::count_wrong(&scan.groups, 4096), 0);
        assert_eq!(paint(Coloring::Kind, Subject { scan: &scan, previous: None, usage: 50 }).totals.iter().sum::<u64>(), 100 << 20);
    }

    #[test]
    fn small_extents_between_long_free_ranges_stand_out() {
        let scan = scan(9, vec![extent(0, 100, 3), extent(300, 5, 3), extent(600, 100, 3)]);
        let expected = [(100, "used"), (300, "up to 1 MiB"), (305, "splits a long free range"), (600, "up to 8 MiB"), (700, "used"), (900, "up to 1 MiB"), (1600, "used")];
        assert_eq!(runs(Coloring::FreeSpace, &scan, None), named(&expected));
    }

    #[test]
    fn waste_is_as_long_as_it_is() {
        let mut half = extent(0, 100, 3);
        // Compressed to a quarter, and half of it dead.
        let file = FileFacts { form: Form::Written(Compression::Zstd), ram_sectors: 400, dead_sectors: Some(200), counted: 1 };
        half.content = Content::Data(Data { file: Some(file), zero_sectors: 10, checksums: Checksums::All, ..Data::default() });
        let mut copy = extent(200, 10, 3);
        copy.content = Content::Data(Data { file: Some(file), is_copy: true, checksums: Checksums::All, ..Data::default() });
        let expected = [(10, "zeros"), (50, "in use"), (100, "dead: part of no file"), (200, "free in chunks"), (210, "copy of another extent"), (900, "free in chunks"), (1600, "not read by the scan")];
        assert_eq!(runs(Coloring::Waste, &scan(9, vec![half, copy]), None), named(&expected));
    }

    #[test]
    fn the_estimate_makes_up_for_what_was_not_sampled() {
        // 2000 extents of 1 sector and 2000 of 32. All long ones would shrink to a quarter. Sampled are
        // about as many as a rate of 0.02 gives: 40 of the short and 945 of the long ones.
        let sample = Some(Sample { entropy: 0, squeezed: 63 });
        let mut extents = Vec::new();
        for index in 0..4000 {
            let (length, sampled) = if index < 2000 { (1, 40) } else { (32, 945) };
            let mut extent = extent(0, length, 3);
            if let Content::Data(data) = &mut extent.content && index % 2000 < sampled {
                data.sample = sample;
            }
            extents.push(extent);
        }
        let mut scan = scan(9, Vec::new());
        scan.groups[0].extents = extents;
        let Saving { sectors, saved, samples } = estimate_saving(&scan);
        assert_eq!((sectors, samples), (66000.0, 985));
        assert!((saved - 48000.0).abs() < 500.0, "{saved}");
    }

    #[test]
    fn compression_saves_whole_sectors() {
        let halved = Sample { entropy: 0, squeezed: 127 };
        assert_eq!(saving(1, halved, 4096), 0);
        assert_eq!(saving(2, halved, 4096), 1);
        assert_eq!(saving(33, halved, 4096), 16);
        assert_eq!(saving(8, halved, 16384), 4);
        assert_eq!(saving(100, Sample { entropy: 0, squeezed: 255 }, 4096), 0);
        // Each piece of 32 sectors still takes one.
        assert_eq!(saving(1, Sample { entropy: 0, squeezed: 0 }, 4096), 0);
        assert_eq!(saving(65, Sample { entropy: 0, squeezed: 0 }, 4096), 62);
    }

    #[test]
    fn balance_picks_as_the_kernel_does() {
        let mut scan = scan(9, Vec::new());
        // Nothing is used: only an empty chunk is picked with -dusage=0.
        assert_eq!(balance(&scan, true, 0), (1, 0));
        scan.groups[0].used = 640 * 4096;
        assert_eq!(balance(&scan, true, 0), (0, 0));
        assert_eq!(balance(&scan, true, 40), (0, 0));
        assert_eq!(balance(&scan, true, 41), (1, 640 * 4096));
        assert_eq!(balance(&scan, false, 41), (0, 0));
    }

    #[test]
    fn amounts_have_three_digits() {
        let cases = [(0, "0 B"), (999, "999 B"), (1000, "1.00 kB"), (9994, "9.99 kB"), (9995, "10.0 kB"), (99_949, "99.9 kB"), (99_950, "100 kB"), (999_499, "999 kB"), (999_500, "1.00 MB"), (685_000_000_000, "685 GB")];
        for (bytes, text) in cases {
            assert_eq!(amount(bytes), text);
        }
    }
}
