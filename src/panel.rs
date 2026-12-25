//! What is written beside the map, and the pages that take its place.

use crate::coloring::{self, Coloring, Painting, amount, dead_share};
use crate::format::{Compression, Flags, item, tree};
use crate::lookup::{DataExtent, Files};
use crate::map::{Address, Layout};
use crate::model::{Checksums, Content, Data, Extent, Form, Group, Scan};
use crate::row::{BOLD, DIM, PLAIN, REVERSE, ending, on, wrap};
use std::collections::BTreeMap;

/// What the user can ask for with a key or a click.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Quit,
    /// Show or leave the page.
    Help,
    Trees,
    Color(Coloring),
    /// Go to the scan with this number, or this many further.
    Scan(usize),
    Step(isize),
    /// Switch between the devices and the logical space.
    Space,
    /// Change the size of the map's pixels.
    Pixels,
    /// Zoom in or out at the selection.
    Zoom(bool),
    Whole,
    /// Change the N of `btrfs balance start -dusage=N` by this much.
    Usage(i32),
    /// Move the selection by so many squares to the right and down.
    Move(i32, i32),
    /// Scroll the panel, or the page, by so many lines.
    Scroll(isize),
    Redraw,
}

type Row = crate::row::Row<Action>;

/// How wide the names of facts are.
const LABEL: usize = 11;
/// How many files the table of those in a square names.
const MOST_FILES: usize = 12;

/// A length or an address's distance, as people say it who count in powers of two: 128 KiB.
fn length(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for larger in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = larger;
    }
    if value.fract() < 0.05 || value >= 100.0 { format!("{value:.0} {unit}") } else { format!("{value:.1} {unit}") }
}

/// `part` of `whole` in percent, with one decimal.
fn percent(part: f64, whole: f64) -> String {
    let share = if whole > 0.0 { part / whole * 100.0 } else { 0.0 };
    // Not 0.0% of something, or 100.0% of not quite all.
    if share > 0.0 && share < 0.1 {
        "<0.1%".to_string()
    } else if share > 99.9 && part < whole {
        ">99.9%".to_string()
    } else {
        format!("{share:.1}%")
    }
}

/// How long `seconds` are, in the largest unit of which there are two or more: 3 days.
pub fn span(seconds: u64) -> String {
    let units = [(365 * 86400, "years"), (30 * 86400, "months"), (7 * 86400, "weeks"), (86400, "days"), (3600, "hours"), (60, "minutes"), (1, "seconds")];
    let (size, unit) = units.into_iter().find(|&(size, _)| seconds >= 2 * size).unwrap_or((1, if seconds == 1 { "second" } else { "seconds" }));
    format!("{} {unit}", seconds / size)
}

/// `number` with a comma after each three digits.
fn count(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// `one` for 1, or else `many`, after the number.
fn plural(number: u64, one: &str, many: &str) -> String {
    format!("{} {}", count(number), if number == 1 { one } else { many })
}

/// What the tree with the ID `id` is called.
pub fn tree_name(id: u64) -> String {
    match id {
        tree::ROOT => "root tree".to_string(),
        tree::EXTENT => "extent tree".to_string(),
        tree::CHUNK => "chunk tree".to_string(),
        tree::DEV => "device tree".to_string(),
        tree::FS => "top-level subvolume".to_string(),
        tree::CSUM => "checksum tree".to_string(),
        tree::QUOTA => "quota tree".to_string(),
        tree::UUID => "UUID tree".to_string(),
        tree::FREE_SPACE => "free space tree".to_string(),
        tree::BLOCK_GROUP => "block group tree".to_string(),
        tree::LOG => "log tree".to_string(),
        tree::DATA_RELOC => "relocation tree".to_string(),
        id if tree::has_files(id) => format!("subvolume {id}"),
        id => format!("tree {}", id as i64),
    }
}

/// What the items of the type `kind` are.
fn item_name(kind: u8) -> &'static str {
    match kind {
        item::INODE => "inodes",
        item::INODE_REF | item::INODE_EXTREF => "names by inode",
        item::XATTR => "extended attributes",
        item::VERITY_DESC | item::VERITY_MERKLE => "fs-verity",
        item::ORPHAN => "orphans",
        item::DIR_ITEM => "directory entries by hash",
        item::DIR_INDEX => "directory entries by number",
        item::EXTENT_DATA => "file extents and small files",
        item::EXTENT_CSUM => "checksums",
        item::EXTENT => "data extents",
        item::METADATA => "metadata extents",
        item::TREE_BLOCK_REF | item::EXTENT_DATA_REF | item::SHARED_BLOCK_REF | item::SHARED_DATA_REF => "references to extents",
        item::BLOCK_GROUP => "block groups",
        item::FREE_SPACE_INFO | item::FREE_SPACE_EXTENT | item::FREE_SPACE_BITMAP => "free space",
        item::ROOT => "roots",
        item::DEV_EXTENT => "device extents",
        item::DEV => "devices",
        item::CHUNK => "chunks",
        _ => "others",
    }
}

/// A row with a fact: its name, and then `value`.
fn fact(width: usize, label: &str, value: &str) -> Row {
    let mut row = Row::new(width);
    row.put(DIM, label).to(LABEL).put(PLAIN, value);
    row
}

/// Like `fact`, in as many rows as `value` needs.
fn long_fact(width: usize, label: &str, value: &str) -> Vec<Row> {
    let lines = wrap(value, width.saturating_sub(LABEL).max(2));
    lines.iter().enumerate().map(|(index, line)| fact(width, if index == 0 { label } else { "" }, line)).collect()
}

/// A table of how much of the chunks of each kind is used, in `scan`.
pub fn usage(scan: &Scan, width: usize) -> Vec<Row> {
    // Used, in chunks, and on the devices.
    let mut kinds: BTreeMap<Flags, (u64, u64)> = BTreeMap::new();
    let mut on_devices = 0;
    for group in &scan.groups {
        let kind = kinds.entry(group.chunk.flags).or_default();
        kind.0 += group.used;
        kind.1 += group.chunk.length;
        on_devices += group.chunk.part_length() * group.chunk.stripes.len() as u64;
    }
    let mut header = Row::new(width);
    header.put(DIM, "").to(20).right(DIM, 8, "used").put(DIM, " of").right(DIM, 9, "chunks");
    let mut rows = vec![header];
    for (flags, (used, length)) in kinds {
        let mut row = Row::new(width);
        row.put(PLAIN, &format!("{}, {}", flags.purpose(), flags.profile())).to(20).right(PLAIN, 8, &amount(used)).to(31).right(PLAIN, 9, &amount(length)).right(PLAIN, 7, &percent(used as f64, length as f64));
        rows.push(row);
    }
    let devices: u64 = scan.devices.iter().map(|device| device.size).sum();
    let mut row = Row::new(width);
    row.put(PLAIN, "in no chunk").to(20).right(PLAIN, 8, &amount(devices.saturating_sub(on_devices))).put(DIM, " of").right(PLAIN, 9, &amount(devices)).right(PLAIN, 7, &percent(devices.saturating_sub(on_devices) as f64, devices as f64));
    rows.push(row);
    rows
}

/// The colorings to choose from, in two columns. `chosen` is the one that is shown.
pub fn colorings(chosen: Coloring, width: usize) -> Vec<Row> {
    let half = Coloring::ALL.len() / 2;
    let rows = (0..half).map(|index| {
        let mut row = Row::new(width);
        for coloring in [Coloring::ALL[index], Coloring::ALL[index + half]] {
            let (key, name) = coloring.label();
            row.button(REVERSE, &key.to_string(), Action::Color(coloring));
            row.button(if coloring == chosen { REVERSE } else { PLAIN }, &format!(" {name} "), Action::Color(coloring));
            row.to(width / 2);
        }
        row
    });
    rows.collect()
}

/// The classes of `painting` that anything has, with how much, also as a share of all chunks; and what it says as a
/// whole.
pub fn legend(painting: &Painting, width: usize) -> Vec<Row> {
    let is_in_chunks = |number: usize| ![coloring::NO_CHUNK, coloring::PARITY, coloring::SUPERBLOCK].map(usize::from).contains(&number);
    let whole: u64 = (0..painting.totals.len()).filter(|&number| is_in_chunks(number)).map(|number| painting.totals[number]).sum();
    let mut rows = Vec::new();
    // Its own classes first.
    let numbers = (coloring::OWN as usize..painting.classes.len()).chain(0..coloring::OWN as usize);
    for number in numbers.filter(|&number| painting.totals[number] > 0) {
        let class = &painting.classes[number];
        let mut row = Row::new(width);
        row.put(&on(class.color), "   ").put(PLAIN, " ");
        // The numbers stay in their columns, whatever the name.
        let mut name = Row::new(width.saturating_sub(4 + 17));
        name.put(PLAIN, &class.name);
        row.append(name);
        row.to(width.saturating_sub(16)).right(PLAIN, 9, &amount(painting.totals[number]));
        if is_in_chunks(number) {
            row.right(DIM, 7, &percent(painting.totals[number] as f64, whole as f64));
        }
        rows.push(row);
    }
    if let Some(summary) = &painting.summary {
        let lines = wrap(summary, width.max(2));
        rows.extend(lines.iter().map(|line| {
            let mut row = Row::new(width);
            row.put(PLAIN, line);
            row
        }));
    }
    rows
}

/// What `btrfs balance` would pick of `scan` with each usage filter. `usage` is the chosen one.
pub fn balance(scan: &Scan, usage: u32, width: usize) -> Vec<Row> {
    let mut header = Row::new(width);
    header.put(DIM, "  N").to(4).right(DIM, 20, "-dusage=N picks").right(DIM, 20, "-musage=N picks");
    let mut rows = vec![header];
    for limit in (10..=100).step_by(10) {
        let style = if limit == usage { REVERSE } else { PLAIN };
        let mut row = Row::new(width);
        row.button(style, &format!("{limit:>3}"), Action::Usage(limit as i32 - usage as i32)).to(4);
        for is_data in [true, false] {
            let (chunks, used) = coloring::balance(scan, is_data, limit);
            row.right(PLAIN, 6, &count(chunks as u64)).right(DIM, 14, &format!("with {}", amount(used)));
        }
        rows.push(row);
    }
    rows
}

/// The extent of `group` that has the sector `sector`.
pub fn extent_at(group: &Group, sector: u32) -> Option<&Extent> {
    let extent = &group.extents[group.extents.partition_point(|extent| extent.start <= sector).checked_sub(1)?];
    (sector < extent.start + extent.length).then_some(extent)
}

/// `extent` of `group`, in `scan`, if it is one of data.
pub fn data_extent(scan: &Scan, group: &Group, extent: &Extent) -> Option<DataExtent> {
    let size = u64::from(scan.sector_size);
    matches!(extent.content, Content::Data(_)).then(|| DataExtent { address: group.start + u64::from(extent.start) * size, length: u64::from(extent.length) * size, generation: extent.generation })
}

/// What is under a place of the map.
pub struct Place<'a> {
    pub scan: &'a Scan,
    pub layout: &'a Layout,
    pub painting: &'a Painting,
    pub address: Address,
    /// The addresses of the map's square around it: the first, and how many bytes.
    pub square: (Address, u64),
    /// The files in the square. None if they can't be looked up.
    pub files: Option<&'a Files>,
}

impl Place<'_> {
    /// The place's block group, and its sector there.
    fn group(&self) -> Option<(&Group, u32)> {
        let address = self.layout.logical(self.scan, self.address)?;
        let group = self.scan.group_at(address)?;
        Some((group, ((address - group.start) / u64::from(self.scan.sector_size)) as u32))
    }

    /// Where the extent at the place is in the space that the map shows: its first address, and how many bytes. None
    /// if it isn't in one piece there.
    pub fn extent(&self) -> Option<(Address, u64)> {
        let (group, sector) = self.group()?;
        let extent = extent_at(group, sector)?;
        let sector_size = u64::from(self.scan.sector_size);
        let start = u64::from(extent.start) * sector_size;
        let length = u64::from(extent.length) * sector_size;
        match self.address {
            Address::Logical(_) => Some((Address::Logical(group.start + start), length)),
            Address::Device(device, address) if group.chunk.is_contiguous() => {
                let offset = self.layout.logical(self.scan, self.address)? - group.start;
                Some((Address::Device(device, address - (offset - start)), length))
            }
            Address::Device(..) => None,
        }
    }

    /// The other places on the devices that have the same data: each with the device's ID and the address.
    pub fn copies(&self) -> Vec<(u64, u64)> {
        let Some(address) = self.layout.logical(self.scan, self.address) else {
            return Vec::new();
        };
        let group = self.scan.group_at(address).expect("the logical address is in a group");
        let mut places = group.chunk.places(address - group.start);
        if let Address::Device(device, address) = self.address {
            places.retain(|&place| place != (device, address));
        }
        places
    }

    /// All that is known of the place.
    pub fn describe(&self, width: usize) -> Vec<Row> {
        let mut rows = Vec::new();
        if let Address::Device(device, address) = self.address {
            rows.push(fact(width, "Device", &format!("{device}, at {address}")));
        }
        let label = if matches!(self.address, Address::Device(..)) { "Copy" } else { "Device" };
        for (device, address) in self.copies() {
            rows.push(fact(width, label, &format!("{device}, at {address}")));
        }
        if let Some(address) = self.layout.logical(self.scan, self.address) {
            rows.push(fact(width, "Logical", &address.to_string()));
        }

        let mut classes = vec![0; self.painting.classes.len()];
        self.layout.classes_at(self.scan, self.painting, self.square.0, self.square.1, |class, bytes| classes[usize::from(class)] += bytes);
        let mut found: Vec<(u64, &str)> = classes.iter().zip(&self.painting.classes).filter(|(bytes, _)| **bytes > 0).map(|(&bytes, class)| (bytes, class.name.as_str())).collect();
        found.sort_unstable_by_key(|&(bytes, _)| std::cmp::Reverse(bytes));
        let mut parts: Vec<String> = found.iter().take(4).map(|&(bytes, name)| if found.len() == 1 { name.to_string() } else { format!("{} {name}", percent(bytes as f64, self.square.1 as f64)) }).collect();
        if found.len() > 4 {
            let others = found[4..].iter().map(|&(bytes, _)| bytes).sum::<u64>();
            parts.push(format!("{} others", percent(others as f64, self.square.1 as f64)));
        }
        rows.extend(long_fact(width, "Square", &format!("{}: {}", length(self.square.1), parts.join(", "))));

        let Some((group, sector)) = self.group() else {
            return rows;
        };
        let sector_size = u64::from(self.scan.sector_size);
        rows.push(fact(width, "Chunk", &format!("{}, {}, {}, {} full", group.chunk.flags.purpose(), group.chunk.flags.profile(), length(group.chunk.length), percent(group.used as f64, group.chunk.length as f64))));
        let longest = group.free.iter().map(|&(_, length)| length).max().unwrap_or(0);
        rows.push(fact(width, "", &format!("{}, longest free {}", plural(group.extents.len() as u64, "extent", "extents"), length(u64::from(longest) * sector_size))));
        if let Some(extent) = extent_at(group, sector) {
            rows.extend(self.describe_extent(group, extent, width));
        } else if let Some(&(start, sectors)) = group.free.iter().find(|&&(start, sectors)| (start..start + sectors).contains(&sector)) {
            rows.push(fact(width, "Free", &format!("{} at {}", length(u64::from(sectors) * sector_size), group.start + u64::from(start) * sector_size)));
        }
        rows
    }

    /// What is known of `extent`, which is in `group`.
    fn describe_extent(&self, group: &Group, extent: &Extent, width: usize) -> Vec<Row> {
        let scan = self.scan;
        let sector_size = u64::from(scan.sector_size);
        let bytes = u64::from(extent.length) * sector_size;
        let mut rows = vec![fact(width, "Extent", &format!("{} at {}", length(bytes), group.start + u64::from(extent.start) * sector_size))];
        let generation = u64::from(extent.generation);
        let written = if let Some(time) = scan.time_of(generation) { format!("about {} before the scan, ", span(scan.time.saturating_sub(time))) } else { String::new() };
        rows.extend(long_fact(width, "Written", &format!("{written}generation {generation}")));
        let more = if extent.references == u16::MAX { "at least " } else { "" };
        let owner = scan.owners.get(usize::from(extent.owner)).copied().filter(|&owner| owner != 0);
        let used = match (extent.references, owner) {
            (1, Some(owner)) => format!("once, by the {}", tree_name(owner)),
            (times, Some(owner)) => format!("{more}{}, first by the {}", plural(u64::from(times), "time", "times"), tree_name(owner)),
            (times, None) => format!("{more}{}", plural(u64::from(times), "time", "times")),
        };
        rows.extend(long_fact(width, "Used", &used));
        match extent.content {
            Content::Tree { level: 0, place } => rows.push(fact(width, "Btree", &format!("a leaf, {:.0}% into its tree", f64::from(place) / 2.55))),
            Content::Tree { level, .. } => rows.push(fact(width, "Btree", &format!("a block at level {level}, above the leaves"))),
            Content::Data(data) => {
                rows.extend(self.describe_data(data, bytes, width));
                rows.extend(self.describe_users(data_extent(scan, group, extent).expect("it has data"), width));
            }
        }
        rows
    }

    /// What is known of the data `data` in an extent of `bytes` bytes.
    fn describe_data(&self, data: Data, bytes: u64, width: usize) -> Vec<Row> {
        let mut rows = Vec::new();
        let sector_size = u64::from(self.scan.sector_size);
        let form = match data.file.map(|file| (file.form, u64::from(file.ram_sectors) * sector_size)) {
            None => "compression not read yet".to_string(),
            Some((Form::Preallocated, _)) => "preallocated, not all of it written".to_string(),
            Some((Form::Written(Compression::None), _)) => "not compressed".to_string(),
            Some((Form::Written(compression), original)) => format!("{} of {} by {}", percent(bytes as f64, original as f64), length(original), compression.name()),
        };
        rows.push(fact(width, "Data", &form));
        if let Some(sample) = data.sample {
            rows.push(fact(width, "Sample", &format!("{:.2} bits per byte, {:.0}% after zstd", f64::from(sample.entropy) / 255.0 * 8.0, f64::from(sample.squeezed) / 2.55)));
        }
        if let Some(share) = dead_share(data).filter(|&share| share > 0.0) {
            rows.push(fact(width, "Dead", &format!("{:.1}% of it is part of no file", share * 100.0)));
        }
        let checksums = match data.checksums {
            Checksums::Unknown => "not read yet",
            Checksums::None => "none",
            Checksums::Some => "for a part",
            Checksums::All => "for all",
        };
        let zeros = if data.zero_sectors > 0 { format!(", {} of zeros", length(u64::from(data.zero_sectors) * sector_size)) } else { String::new() };
        rows.push(fact(width, "Checksums", &format!("{checksums}{zeros}")));
        if data.is_copy {
            rows.push(fact(width, "Copy", "an extent before it has the same data"));
        }
        rows
    }

    /// The files that use `extent`, if they are looked up.
    fn describe_users(&self, extent: DataExtent, width: usize) -> Vec<Row> {
        let users = match self.files.and_then(|files| files.of(extent)) {
            None => return Vec::new(),
            Some(Err(error)) => return long_fact(width, "Files", error),
            Some(Ok(None)) => return vec![fact(width, "Files", "the extent is gone since the scan")],
            Some(Ok(Some(users))) => users,
        };
        let mut rows = Vec::new();
        for (index, name) in users.names.iter().enumerate() {
            rows.extend(long_fact(width, if index == 0 { "Files" } else { "" }, name));
        }
        if users.names.is_empty() {
            rows.push(fact(width, "Files", if users.has_more { "none found, but there may be some" } else { "none with a name" }));
        } else if users.has_more {
            rows.push(fact(width, "", "and more"));
        }
        rows
    }

    /// The table of the files that have the most of the square, if it has several extents and they are looked up.
    pub fn table_of_files(&self, width: usize) -> Vec<Row> {
        let Some(files) = self.files.filter(|files| files.has_begun() && files.extents.len() > 1) else {
            return Vec::new();
        };
        let row = |style: &str, bytes: u64, text: &str| {
            let mut row = Row::new(width);
            row.right(style, 9, &length(bytes)).put(PLAIN, "  ").put(style, &ending(text, width.saturating_sub(11)));
            row
        };
        let (names, rest) = files.by_name();
        let mut header = Row::new(width);
        header.right(DIM, 9, "in square").put(DIM, "  file");
        let mut rows = vec![header];
        rows.extend(names.iter().take(MOST_FILES).map(|&(name, bytes)| row(PLAIN, bytes, name)));
        let others = names.iter().skip(MOST_FILES);
        let others = (others.clone().map(|&(_, bytes)| bytes).sum(), plural(others.count() as u64, "other file", "other files"));
        let rest = [others, (rest.nameless, "without a name".to_string()), (rest.gone, "gone since the scan".to_string()), (rest.failed, "couldn't be looked up".to_string()), (rest.unknown, "not looked up".to_string())];
        rows.extend(rest.iter().filter(|(bytes, _)| *bytes > 0).map(|(bytes, text)| row(DIM, *bytes, text)));
        rows
    }
}

/// The page about the trees of `scan`.
pub fn trees(scan: &Scan, width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut header = Row::new(width);
    header.put(DIM, "Tree").to(24).right(DIM, 9, "size").right(DIM, 8, "levels").right(DIM, 12, "leaves full").right(DIM, 11, "in order").put(DIM, "  What its leaves have, by size");
    rows.push(header);
    let node = u64::from(scan.node_size);
    let mut order: Vec<_> = scan.trees.iter().filter(|tree| tree.nodes + tree.leaves > 0).collect();
    order.sort_by_key(|tree| std::cmp::Reverse(tree.nodes + tree.leaves));
    for tree in order {
        let mut row = Row::new(width);
        row.put(PLAIN, &tree_name(tree.id)).to(24).right(PLAIN, 9, &amount((tree.nodes + tree.leaves) * node)).right(PLAIN, 8, &(u32::from(tree.level) + 1).to_string());
        let anatomy = scan.anatomy.iter().find(|anatomy| anatomy.tree == tree.id && anatomy.leaves > 0);
        row.right(PLAIN, 12, &anatomy.map_or(String::new(), |anatomy| format!("{:.0}%", anatomy.used as f64 / (anatomy.leaves * node) as f64 * 100.0)));
        row.right(PLAIN, 11, &if tree.leaves > 1 { format!("{:.0}%", tree.followed as f64 / (tree.leaves - 1) as f64 * 100.0) } else { String::new() });
        if let Some(anatomy) = anatomy {
            let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
            for &(kind, _, bytes) in &anatomy.items {
                *kinds.entry(item_name(kind)).or_default() += bytes;
            }
            let mut kinds: Vec<_> = kinds.into_iter().collect();
            kinds.sort_by_key(|&(_, bytes)| std::cmp::Reverse(bytes));
            let whole: u64 = kinds.iter().map(|&(_, bytes)| bytes).sum();
            let parts: Vec<String> = kinds.iter().take(4).map(|&(name, bytes)| format!("{:.0}% {name}", bytes as f64 / whole.max(1) as f64 * 100.0)).collect();
            row.put(PLAIN, "  ").put(PLAIN, &parts.join(", "));
        }
        rows.push(row);
    }
    rows.push(Row::new(width));
    let notes = [
        "Snapshots share blocks with the subvolume that they were made of. A shared block counts for the tree with the lowest ID.",
        "In order: for how many of the leaves the next one, by the keys, is in the MiB after it on the disk. Reading a tree in order, as du and backups do, seeks to each of the others.",
        "How full the leaves are, and what they have, is from a random sample of the leaves of all trees, so small trees can lack it. btrfs splits a leaf when it is full.",
    ];
    for line in notes.iter().flat_map(|note| wrap(note, width.clamp(2, 100))) {
        let mut row = Row::new(width);
        row.put(DIM, &line);
        rows.push(row);
    }
    rows
}

/// The keys, with what they do.
const KEYS: [(&str, &str); 15] = [
    ("1 to 9, 0, o, t", "choose what the colors show; or click on its name"),
    ("arrow keys", "move the selection; or click on a place"),
    ("+ -", "zoom in and out at the selection; the wheel does it at the mouse"),
    ("Home", "show the whole filesystem"),
    ("dragging", "moves the map"),
    ("< >", "go to the scan before or after; or click on its column at the top"),
    ("v", "switch between the devices, and the logical addresses that btrfs gives to its chunks"),
    ("[ ]", "change the N of btrfs balance -dusage=N -musage=N, for the coloring Fullness"),
    ("p", "change the size of the map's pixels, or draw it with characters"),
    ("i", "show the btrees, or go back to the map"),
    ("PgUp PgDn", "scroll the panel, or the page"),
    ("j k", "the same, by one line"),
    ("?", "show this page, or go back to the map"),
    ("Ctrl-L", "draw everything, and look the names of files up, again"),
    ("q", "quit"),
];

/// The page that explains `coloring` and the keys.
pub fn help(coloring: Coloring, width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut add = |style: &str, text: &str| {
        let mut row = Row::new(width);
        row.put(style, text);
        rows.push(row);
    };
    add(BOLD, coloring.label().1);
    for paragraph in coloring.about() {
        for line in wrap(paragraph, width.clamp(2, 100)) {
            add(PLAIN, &line);
        }
        add(PLAIN, "");
    }
    add(BOLD, "The map");
    let map = [
        "Each tile is a range of addresses, as long as most chunks are: usually 1 GiB. Inside, the addresses follow a Hilbert curve from the top left corner to the top right one, so what is close on the disk is close on the map. Zooming in cuts each square into four, until it is one sector. A square has the average color of what is in it.",
        "The panel names the files that use the selected extent, and those that have the most of the selected square. If several files share an extent, the square's table counts it for one of them. The names come from the filesystem as it is now, so only the newest scan has them. btratlas has to read the devices for this, which usually only root can do.",
    ];
    for paragraph in map {
        for line in wrap(paragraph, width.clamp(2, 100)) {
            add(PLAIN, &line);
        }
        add(PLAIN, "");
    }
    add(BOLD, "Keys");
    for (key, meaning) in KEYS {
        for (index, line) in wrap(meaning, width.saturating_sub(17).max(2)).iter().enumerate() {
            add(PLAIN, &format!("{:<17}{line}", if index == 0 { key } else { "" }));
        }
    }
    rows
}
