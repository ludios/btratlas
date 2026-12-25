//! The viewer: the map on the terminal, and what the keys and the mouse do.

use crate::coloring::{Color, Coloring, Painting, Subject, amount, paint};
use crate::lookup::{DataExtent, Files};
use crate::map::{Address, Camera, Frame, Layout, Size, Space};
use crate::model::Scan;
use crate::panel::{self, Action, Place, data_extent, span};
use crate::row::{BOLD, DIM, PLAIN, REVERSE, on};
use crate::sixel;
use crate::store;
use crate::terminal::{Abilities, Button, Input, Special, Terminal};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

type Row = crate::row::Row<Action>;

/// How wide the panel is, and how wide the terminal has to be for it to be beside the map and not under it.
const PANEL: usize = 48;
const WIDE: usize = 100;
/// How many of the terminal's pixels wide a pixel of the map can be; `Action::Pixels` goes through these.
pub const SIDES: [usize; 5] = [1, 2, 3, 4, 6];
/// The color of what has no address: the lines between tiles, and the end of the map.
const NOWHERE: Color = [0, 0, 0];
/// The colors of the frames around the selection, and around its copies.
const SELECTED: Color = [255, 255, 255];
const COPY: Color = [255, 230, 0];
/// How many milliseconds after the last input files are looked up, and how long to wait for the first that are found, and
/// for more. In tmux, showing them makes the whole image be drawn again.
const PAUSE: u64 = 200;
const FIRST_FILES: u64 = 50;
const MORE_FILES: u64 = 500;
/// How often the viewer looks for new scans, in seconds.
const REFRESH: u64 = 10;

/// A square of a scan: the scan's file, and the square's first address and length.
type PlaceKey = (PathBuf, Address, u64);

/// What the viewer shows scans of.
pub struct Source {
    /// The scans' files, by the times of the scans.
    pub files: Vec<PathBuf>,
    /// Where new scans of the filesystem come in, if they are its own and not files that were named.
    pub directory: Option<PathBuf>,
    /// The filesystem's devices, if it can be read.
    pub devices: Option<Vec<PathBuf>>,
}

/// A scan's file, and what is read of it without its extents.
struct Entry {
    path: PathBuf,
    outline: Scan,
}

impl Entry {
    fn read(path: &Path) -> Result<Entry, String> {
        Ok(Entry { path: path.to_owned(), outline: store::read_outline(path)? })
    }
}

fn used(scan: &Scan) -> u64 {
    scan.groups.iter().map(|group| group.used).sum()
}

/// What takes the map's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Map,
    Help,
    Trees,
}

/// How the map is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Scale {
    /// Two pixels of the map are one character: its upper and its lower half.
    Halves,
    /// A pixel of the map is a square of so many of the terminal's pixels; and how many of these a character
    /// has, and how many colors the picture.
    Squares { side: usize, character: (usize, usize), colors: usize },
}

/// The part of the terminal that the map has, in characters and lines.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    line: usize,
    column: usize,
    columns: usize,
    lines: usize,
    scale: Scale,
    /// How many of the terminal's pixels a sixel image can have.
    limit: (usize, usize),
}

impl Area {
    /// How many of the terminal's pixels wide a pixel of the map is, or about how many if that isn't known.
    fn side(&self) -> f64 {
        if let Scale::Squares { side, .. } = self.scale { side as f64 } else { 8.0 }
    }

    /// How many pixels the map has.
    fn size(&self) -> Size {
        match self.scale {
            Scale::Halves => (self.columns as u32, self.lines as u32 * 2),
            Scale::Squares { side, character, .. } => {
                let width = (self.columns * character.0).min(self.limit.0);
                // Some terminals fill up the last band of sixels, which must not leave the map's lines.
                let height = (self.lines * character.1).min(self.limit.1) / sixel::BAND * sixel::BAND;
                ((width / side) as u32, (height / side) as u32)
            }
        }
    }

    /// The map's pixel at `x` and `y`, which are in characters and lines from the terminal's top left.
    fn pixel_at(&self, x: f64, y: f64) -> Option<(u32, u32)> {
        let x = x - self.column as f64;
        let y = y - self.line as f64;
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let (width, height) = match self.scale {
            Scale::Halves => (1.0, 0.5),
            Scale::Squares { side, character, .. } => (side as f64 / character.0 as f64, side as f64 / character.1 as f64),
        };
        let pixel = ((x / width) as u32, (y / height) as u32);
        let size = self.size();
        (pixel.0 < size.0 && pixel.1 < size.1).then_some(pixel)
    }
}

/// Text at a place of the terminal.
#[derive(Clone, Debug, PartialEq)]
struct Segment {
    line: usize,
    column: usize,
    text: String,
}

/// Keys that go together: the name of each, what it does, and whether it does something now.
type Keys<'a> = &'a [(&'a str, Action, bool)];

/// Everything that is on the terminal.
#[derive(Default)]
struct Screen {
    segments: Vec<Segment>,
    /// The image of the map, if it is one, for the place that `Area` says.
    image: Option<(Area, Rc<String>)>,
    /// Where a click does something: the line, the columns, and what.
    spots: Vec<(usize, Range<usize>, Action)>,
}

impl Screen {
    /// Add `row` at `line` and `column`. As many characters as it can have are cleared first.
    fn put(&mut self, line: usize, column: usize, row: &Row) {
        self.segments.push(Segment { line, column, text: format!("\x1b[{}X{}", row.limit, row.finish()) });
        self.spots.extend(row.spots.iter().map(|(columns, action)| (line, columns.start + column..columns.end + column, *action)));
    }
}

/// What a painting depends on.
#[derive(PartialEq)]
struct PaintingKey {
    scan: PathBuf,
    /// The scan that it is compared to.
    previous: Option<PathBuf>,
    coloring: Coloring,
    usage: u32,
}

/// What the picture of the map depends on.
#[derive(Clone, PartialEq)]
struct PictureKey {
    scan: PathBuf,
    previous: Option<PathBuf>,
    coloring: Coloring,
    usage: u32,
    space: Space,
    camera: Camera,
    selected: Option<Address>,
    area: Area,
}

/// The map as the terminal gets it.
#[derive(Clone)]
enum Picture {
    Rows(Rc<Vec<String>>),
    Image(Rc<String>),
}

/// What is in the middle of the map while it is zoomed in.
struct Middle {
    address: Address,
    /// How many of the terminal's pixels wide a square with one byte would be.
    scale: f64,
}

pub struct View {
    entries: Vec<Entry>,
    directory: Option<PathBuf>,
    devices: Option<Vec<PathBuf>>,
    /// Which of `entries` is shown.
    current: usize,
    frame: Frame,
    /// The scans that were read last.
    loaded: Vec<(PathBuf, Rc<Scan>)>,
    /// Files in `directory` that can't be shown: they are damaged, or of another version of btratlas or another filesystem.
    left_out: Vec<PathBuf>,
    coloring: Coloring,
    space: Space,
    /// The N of `btrfs balance start -dusage=N`.
    usage: u32,
    /// None shows the whole map, also after the terminal changed its size.
    camera: Option<Camera>,
    /// Where the map was last drawn, which `camera` is for.
    area: Option<Area>,
    selected: Option<Address>,
    page: Page,
    /// How many lines the page and the panel are scrolled by.
    page_offset: usize,
    panel_offset: usize,
    /// Whether to scroll the panel to what it says of the selection.
    is_new_selection: bool,
    /// Which of SIDES the map's pixels have, or None for characters.
    side: Option<usize>,
    files: Option<(PlaceKey, Files)>,
    painting: Option<(PaintingKey, Rc<Painting>)>,
    picture: Option<(PictureKey, Picture)>,
}

/// The time `time`, in seconds since 1970, in the local time zone: 2026-12-25 14:00.
fn clock(time: u64) -> String {
    let time = time as libc::time_t;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut parts) }.is_null() {
        return time.to_string();
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", parts.tm_year + 1900, parts.tm_mon + 1, parts.tm_mday, parts.tm_hour, parts.tm_min)
}

/// Draw a frame around the pixels `place` of `pixels`, a picture of `size`: a line of `color`, and a black
/// one around that, so that it shows on every color; that only if there is a gap. `gap` is how many pixels to leave between
/// the place and the frame.
fn mark(pixels: &mut [Color], size: Size, place: &(Range<i64>, Range<i64>), color: Color, gap: i64) {
    let around = (gap > 0).then_some((gap + 2, NOWHERE));
    for (distance, color) in around.into_iter().chain([(gap + 1, color)]) {
        let x = place.0.start - distance..place.0.end + distance;
        let y = place.1.start - distance..place.1.end + distance;
        for (x, y) in y.clone().flat_map(|y| x.clone().map(move |x| (x, y))) {
            let is_edge = x == place.0.start - distance || x == place.0.end + distance - 1 || y == place.1.start - distance || y == place.1.end + distance - 1;
            if is_edge && (0..i64::from(size.0)).contains(&x) && (0..i64::from(size.1)).contains(&y) {
                pixels[y as usize * size.0 as usize + x as usize] = color;
            }
        }
    }
}

/// Rows of characters that show `pixels`, which are in rows of `columns`: each character has the color of two
/// pixels, one above the other.
fn halves(pixels: &[Color], columns: usize) -> Vec<String> {
    let rows: Vec<&[Color]> = pixels.chunks(columns).collect();
    let lines = rows.as_chunks::<2>().0.iter().map(|[above, below]| {
        let mut line = String::new();
        let mut last = None;
        for (&[red, green, blue], &below) in above.iter().zip(*below) {
            if last != Some(([red, green, blue], below)) {
                line += &format!("\x1b[38;2;{red};{green};{blue};{}m", on(below));
                last = Some(([red, green, blue], below));
            }
            line.push('\u{2580}');
        }
        line + "\x1b[m"
    });
    lines.collect()
}

impl View {
    /// Fails if one of the source's files can't be read, or if they are of different filesystems. Of the filesystem's own
    /// scans, only one has to be readable: others can be of another version of btratlas, or be deleted just now.
    pub fn new(source: Source) -> Result<View, String> {
        let (entries, errors): (Vec<_>, Vec<_>) = source.files.iter().map(|path| Entry::read(path)).partition(Result::is_ok);
        let mut entries: Vec<Entry> = entries.into_iter().flatten().collect();
        if let Some(Err(error)) = errors.into_iter().next().filter(|_| source.directory.is_none() || entries.is_empty()) {
            return Err(error);
        }
        entries.sort_by_key(|entry| entry.outline.time);
        let first = entries.first().ok_or("there are no scans")?;
        if let Some(other) = entries.iter().find(|entry| entry.outline.fsid != first.outline.fsid) {
            return Err(format!("{} and {} are of different filesystems", first.path.display(), other.path.display()));
        }
        Ok(View {
            current: entries.len() - 1,
            frame: Frame::new(entries.iter().map(|entry| &entry.outline)),
            entries,
            directory: source.directory,
            devices: source.devices,
            loaded: Vec::new(),
            left_out: Vec::new(),
            coloring: Coloring::Kind,
            space: Space::Devices,
            usage: 50,
            camera: None,
            area: None,
            selected: None,
            page: Page::Map,
            page_offset: 0,
            panel_offset: 0,
            is_new_selection: false,
            side: Some(1),
            files: None,
            painting: None,
            picture: None,
        })
    }

    /// Add scans that were made since, and drop those that were deleted, but not all of them.
    fn refresh(&mut self) {
        let Some(directory) = &self.directory else {
            return;
        };
        let paths: Vec<PathBuf> = store::list(directory).into_iter().map(|(_, path)| path).collect();
        let shown = &self.entries[self.current];
        let mut new = Vec::new();
        for path in &paths {
            if self.left_out.contains(path) || self.entries.iter().any(|entry| entry.path == *path) {
                continue;
            }
            match Entry::read(path) {
                Ok(entry) if entry.outline.fsid == shown.outline.fsid => new.push(entry),
                _ => self.left_out.push(path.clone()),
            }
        }
        let kept = self.entries.iter().filter(|entry| paths.contains(&entry.path)).count();
        if new.is_empty() && (kept == 0 || kept == self.entries.len()) {
            return;
        }

        let shown = shown.path.clone();
        let was_last = self.current == self.entries.len() - 1;
        let middle = self.middle();
        self.entries.retain(|entry| paths.contains(&entry.path));
        self.entries.extend(new);
        self.entries.sort_by_key(|entry| entry.outline.time);
        let last = self.entries.len() - 1;
        self.current = if was_last { last } else { self.entries.iter().position(|entry| entry.path == shown).unwrap_or(last) };
        self.frame = Frame::new(self.entries.iter().map(|entry| &entry.outline));
        // It can be of other tiles.
        self.picture = None;
        self.keep(middle);
    }

    /// What is in the middle of the map as it was last drawn, unless that showed the whole map.
    fn middle(&self) -> Option<Middle> {
        let area = self.area.filter(|_| self.camera.is_some())?;
        let size = area.size();
        let (layout, camera) = self.layout(&self.entries[self.current].outline, size);
        let (address, _) = layout.nearest(camera, size, (size.0 / 2, size.1 / 2))?;
        Some(Middle { address, scale: layout.scale(camera.zoom) * area.side() })
    }

    /// Show what `middle` says in the middle of the map again, and about as large, after the tiles or `self.area`
    /// changed. Without it, show the whole map.
    fn keep(&mut self, middle: Option<Middle>) {
        self.camera = None;
        let (Some(Middle { address, scale }), Some(area)) = (middle, self.area) else {
            return;
        };
        let (layout, _) = self.layout(&self.entries[self.current].outline, area.size());
        let difference = |zoom: u32| (layout.scale(zoom) * area.side() / scale).ln().abs();
        let zoom = (0..=layout.closest()).min_by(|&one, &other| difference(one).total_cmp(&difference(other))).expect("there is one");
        self.camera = layout.find(address).filter(|_| zoom > 0).map(|center| layout.settle(Camera { zoom, center }, area.size()));
    }

    /// The scan with the number `index`, with its extents.
    fn load(&mut self, index: usize) -> Result<Rc<Scan>, String> {
        let path = &self.entries[index].path;
        if let Some(found) = self.loaded.iter().position(|(loaded, _)| loaded == path) {
            let entry = self.loaded.remove(found);
            self.loaded.push(entry);
        } else {
            self.loaded.push((path.clone(), Rc::new(store::read(path)?)));
            // Some hundred megabytes each, on a large filesystem.
            if self.loaded.len() > 4 {
                self.loaded.remove(0);
            }
        }
        Ok(self.loaded.last().expect("just added").1.clone())
    }

    /// The shown scan, painted. If a scan that this needs can't be read, because it is damaged or was deleted, it is
    /// dropped, and the one before it takes its place. Fails if there is no other, or if the user named the scans.
    fn paint(&mut self) -> Result<(Rc<Scan>, Rc<Painting>), String> {
        while let Some((index, error)) = [Some(self.current), self.previous()].into_iter().flatten().find_map(|index| Some((index, self.load(index).err()?))) {
            if self.entries.len() == 1 || self.directory.is_none() {
                return Err(error);
            }
            self.left_out.push(self.entries.remove(index).path);
            self.current = self.current.saturating_sub(1);
        }
        let scan = self.load(self.current)?;
        let previous = self.previous();
        let key = PaintingKey {
            scan: self.entries[self.current].path.clone(),
            previous: previous.map(|index| self.entries[index].path.clone()),
            coloring: self.coloring,
            usage: self.usage,
        };
        if let Some((_, painting)) = self.painting.as_ref().filter(|(painted, _)| *painted == key) {
            return Ok((scan, painting.clone()));
        }
        let previous = previous.map(|index| self.load(index)).transpose()?;
        let painting = Rc::new(paint(self.coloring, Subject { scan: &scan, previous: previous.as_deref(), usage: self.usage }));
        self.painting = Some((key, painting.clone()));
        Ok((scan, painting))
    }

    /// The number of the scan that the shown one is compared to, if the coloring does that.
    fn previous(&self) -> Option<usize> {
        self.current.checked_sub(1).filter(|_| self.coloring == Coloring::Changes)
    }

    /// Which part of the terminal the map gets, if that is `size` characters wide and high.
    fn area(&self, size: (usize, usize), abilities: Abilities) -> Area {
        let (width, height) = size;
        // The first line has the scans, and the last one the keys.
        let lines = height.saturating_sub(2).max(1);
        let is_wide = width >= WIDE;
        let scale = match (self.side, abilities.character) {
            (Some(side), Some(character)) if abilities.has_pixels() => Scale::Squares { side, character, colors: abilities.colors.unwrap_or(256).min(256) },
            _ => Scale::Halves,
        };
        let column = if is_wide { PANEL + 2 } else { 0 };
        let area = Area {
            line: 1,
            column,
            columns: width - column,
            lines: if is_wide { lines } else { lines.div_ceil(2) },
            scale,
            limit: abilities.limit.unwrap_or((usize::MAX, usize::MAX)),
        };
        // Large squares don't fit in a small terminal.
        let (columns, rows) = area.size();
        if columns > 0 && rows > 0 { area } else { Area { scale: Scale::Halves, ..area } }
    }

    fn layout(&self, scan: &Scan, size: Size) -> (Layout, Camera) {
        let layout = Layout::new(&self.frame, scan, self.space, size);
        let camera = self.camera.map_or_else(|| layout.whole(), |camera| layout.settle(camera, size));
        (layout, camera)
    }

    /// The picture of the map in `area`, from the last time if nothing changed.
    fn picture(&mut self, scan: &Scan, painting: &Painting, layout: &Layout, camera: Camera, area: Area) -> Picture {
        let key = PictureKey {
            scan: self.entries[self.current].path.clone(),
            previous: self.previous().map(|index| self.entries[index].path.clone()),
            coloring: self.coloring,
            usage: self.usage,
            space: self.space,
            camera,
            selected: self.selected,
            area,
        };
        if let Some((_, picture)) = self.picture.as_ref().filter(|(drawn, _)| *drawn == key) {
            return picture.clone();
        }
        let size = area.size();
        let mut pixels = layout.draw(scan, painting, camera, size, NOWHERE);
        if let Some(place) = self.place(scan, painting, layout, camera) {
            if let Some((address, length)) = place.extent() {
                let [edge, inside] = layout.outline(camera, size, address, length);
                for ((x, y), color) in edge.into_iter().map(|pixel| (pixel, SELECTED)).chain(inside.into_iter().map(|pixel| (pixel, NOWHERE))) {
                    pixels[y as usize * size.0 as usize + x as usize] = color;
                }
            }
            // A small frame is hard to find if the pixels are small.
            let least = if let Scale::Squares { side, .. } = area.scale { 10 / side as i64 } else { 0 };
            let copies = if self.space == Space::Devices { place.copies() } else { Vec::new() };
            let marks = copies.into_iter().map(|(device, address)| (Address::Device(device, address), COPY)).chain([(place.address, SELECTED)]);
            for (address, color) in marks {
                if let Some(square) = layout.find(address).and_then(|point| layout.pixels_of(camera, size, point)) {
                    let gap = (least - (square.0.end - square.0.start)).max(0) / 2;
                    mark(&mut pixels, size, &square, color, gap);
                }
            }
        }
        let picture = match area.scale {
            Scale::Halves => Picture::Rows(Rc::new(halves(&pixels, size.0 as usize))),
            // One color is black, for sixel::encode.
            Scale::Squares { side, colors, .. } => Picture::Image(Rc::new(sixel::encode(&pixels, size.0 as usize, side, colors - 1))),
        };
        self.picture = Some((key, picture.clone()));
        picture
    }

    /// The selected place, if there is one.
    fn place<'a>(&'a self, scan: &'a Scan, painting: &'a Painting, layout: &'a Layout, camera: Camera) -> Option<Place<'a>> {
        let address = self.selected?;
        let square = layout.square_of(address, camera.zoom)?;
        let is_last = self.current == self.entries.len() - 1;
        let is_same = |(path, start, length): &PlaceKey| is_last && *path == self.entries[self.current].path && (*start, *length) == square;
        let files = self.files.as_ref().filter(|(key, _)| is_same(key)).map(|(_, files)| files);
        Some(Place { scan, layout, painting, address, square, files })
    }

    /// The first line: which scan is shown, and all scans. `now` is the time in seconds since 1970.
    fn scans(&self, width: usize, now: u64) -> Row {
        let scan = &self.entries[self.current].outline;
        let mut row = Row::new(width);
        row.put(PLAIN, &format!("Scan {} of {}  ", self.current + 1, self.entries.len())).put(BOLD, &clock(scan.time));
        // The columns of the scans need the room more.
        let has_age = width >= 130;
        if has_age {
            row.put(DIM, &format!("  {} ago", span(now.saturating_sub(scan.time))));
        }
        row.put(PLAIN, &format!("  {} used  ", amount(used(scan))));
        // Where the texts of all scans end.
        row.to(if has_age { 76 } else { 52 });
        // As many scans as there is room for, around the one that is shown.
        let room = width.saturating_sub(row.width + 24).max(1);
        let first = self.current.saturating_sub(room / 2).min(self.entries.len().saturating_sub(room));
        let shown = &self.entries[first..self.entries.len().min(first + room)];
        let amounts: Vec<u64> = shown.iter().map(|entry| used(&entry.outline)).collect();
        let least = amounts.iter().copied().min().unwrap_or(0);
        let most = amounts.iter().copied().max().unwrap_or(0);
        for (index, &used) in amounts.iter().enumerate() {
            let height = if most > least { ((used - least) * 7).div_ceil(most - least) } else { 3 };
            let bar = char::from_u32(0x2581 + height as u32).expect("there are 8 such characters");
            row.button(if first + index == self.current { REVERSE } else { DIM }, &bar.to_string(), Action::Scan(first + index));
        }
        if amount(most) != amount(least) {
            row.put(DIM, &format!(" {} to {}", amount(least), amount(most)));
        }
        row
    }

    /// The last line: the keys, with those that do nothing now dimmed.
    fn keys(&self, layout: &Layout, camera: Camera, abilities: Abilities, width: usize) -> Row {
        let mut row = Row::new(width);
        let is_map = self.page == Page::Map;
        let page = |page: Page, name: &'static str| if self.page == page { "Map" } else { name };
        let closest = layout.closest();
        let entries: [(Keys, &str); 9] = [
            (&[("q", Action::Quit, true)], "Quit"),
            (&[("?", Action::Help, true)], page(Page::Help, "Help")),
            (&[("i", Action::Trees, true)], page(Page::Trees, "Trees")),
            (&[("<", Action::Step(-1), self.current > 0), (">", Action::Step(1), self.current + 1 < self.entries.len())], "Scan"),
            (&[("v", Action::Space, is_map)], if self.space == Space::Devices { "Logical" } else { "Devices" }),
            (&[("+", Action::Zoom(true), is_map && camera.zoom < closest), ("-", Action::Zoom(false), is_map && camera.zoom > 0)], "Zoom"),
            (&[("Home", Action::Whole, is_map && camera.zoom > 0)], "Whole"),
            (&[("p", Action::Pixels, is_map && abilities.has_pixels())], "Pixels"),
            (&[("[", Action::Usage(-10), is_map && self.coloring == Coloring::Fullness), ("]", Action::Usage(10), is_map && self.coloring == Coloring::Fullness)], "Usage"),
        ];
        for (keys, word) in entries {
            // An entry that doesn't fit is left out, with those after it.
            if row.width + keys.iter().map(|(key, ..)| key.len() + 1).sum::<usize>() + word.len() > width {
                break;
            }
            for &(key, action, works) in keys {
                // A key that does nothing now keeps its place.
                if works {
                    row.button(REVERSE, key, action);
                } else {
                    row.put(DIM, key);
                }
                row.put(PLAIN, " ");
            }
            row.put(if keys.iter().any(|&(.., works)| works) { PLAIN } else { DIM }, word).put(PLAIN, "  ");
        }
        row
    }

    /// The rows of the panel, `width` wide, and which of them are about the selection.
    fn panel(&self, scan: &Scan, painting: &Painting, place: Option<&Place>, width: usize) -> (Vec<Row>, Range<usize>) {
        let mut rows = panel::usage(scan, width);
        let mut add = |more: Vec<Row>| {
            if !more.is_empty() {
                rows.push(Row::new(width));
                rows.extend(more);
            }
            rows.len()
        };
        add(panel::colorings(self.coloring, width));
        let mut end = add(panel::legend(painting, width));
        if self.coloring == Coloring::Fullness {
            end = add(panel::balance(scan, self.usage, width));
        }
        let start = end;
        add(place.map_or(Vec::new(), |place| place.describe(width)));
        let end = add(place.map_or(Vec::new(), |place| place.table_of_files(width)));
        (rows, start..end)
    }

    /// Draw everything for a terminal of `size` characters, at the time `now` (in seconds since 1970).
    fn draw(&mut self, size: (usize, usize), abilities: Abilities, now: u64) -> Result<Screen, String> {
        let (width, height) = size;
        let mut screen = Screen::default();
        let area = self.area(size, abilities);
        if self.area != Some(area) {
            let middle = self.middle();
            self.area = Some(area);
            self.keep(middle);
        }
        let (scan, painting) = self.paint()?;
        let (layout, camera) = self.layout(&scan, area.size());
        screen.put(0, 0, &self.scans(width, now));
        if height > 1 {
            screen.put(height - 1, 0, &self.keys(&layout, camera, abilities, width));
        }
        let lines = height.saturating_sub(2);
        if lines == 0 {
            return Ok(screen);
        }
        if self.page != Page::Map {
            let rows = if self.page == Page::Help { panel::help(self.coloring, width) } else { panel::trees(&scan, width) };
            self.page_offset = self.page_offset.min(rows.len().saturating_sub(lines));
            for line in 0..lines {
                screen.put(line + 1, 0, rows.get(self.page_offset + line).unwrap_or(&Row::new(width)));
            }
            return Ok(screen);
        }

        match self.picture(&scan, &painting, &layout, camera, area) {
            Picture::Rows(rows) => screen.segments.extend(rows.iter().enumerate().map(|(index, text)| Segment { line: area.line + index, column: area.column, text: text.clone() })),
            Picture::Image(image) => screen.image = Some((area, image)),
        }
        let is_beside = area.column > 0;
        let columns = if is_beside { PANEL } else { width };
        // Under the map, the panel has as many lines as are left.
        let first = if is_beside { 1 } else { 1 + area.lines };
        let room = (1 + lines).saturating_sub(first);
        let place = self.place(&scan, &painting, &layout, camera);
        let (rows, about) = self.panel(&scan, &painting, place.as_ref(), columns);
        let mut offset = self.panel_offset;
        if std::mem::take(&mut self.is_new_selection) {
            // All of what is said of the selection, or at least its start.
            offset = offset.max(about.end.saturating_sub(room)).min(about.start + 1);
        }
        self.panel_offset = offset.min(rows.len().saturating_sub(room));
        for line in 0..room {
            screen.put(first + line, 0, rows.get(self.panel_offset + line).unwrap_or(&Row::new(columns)));
        }
        Ok(screen)
    }

    /// The place to select in the square of the map that has the `length` addresses from `address`: the start of
    /// the extent that has most of it, or `address` if there is none.
    fn best_in(&self, scan: &Scan, layout: &Layout, address: Address, length: u64) -> Address {
        layout.extents_in(scan, address, length).first().map_or(address, |overlap| overlap.first)
    }

    fn select(&mut self, address: Address) {
        self.is_new_selection |= self.selected != Some(address);
        self.selected = Some(address);
    }

    /// Move the selection by `right` and `down` squares, and the map with it. Without a selection, select what is in
    /// the middle.
    fn step(&mut self, scan: &Scan, layout: &Layout, camera: Camera, size: Size, right: i32, down: i32) {
        let middle = (i64::from(size.0) / 2, i64::from(size.1) / 2);
        let square = |camera: Camera, address: Address| layout.find(address).and_then(|point| layout.pixels_of(camera, size, point));
        let Some(old) = self.selected else {
            if let Some((address, length)) = layout.nearest(camera, size, (middle.0 as u32, middle.1 as u32)) {
                self.select(self.best_in(scan, layout, address, length));
            }
            return;
        };
        let Some(point) = layout.find(old) else {
            return;
        };
        // From a place that isn't in the picture, go on from there.
        let mut camera = if square(camera, old).is_some() { camera } else { layout.settle(Camera { center: point, ..camera }, size) };
        let Some((x, y)) = square(camera, old) else {
            return;
        };
        let width = x.end - x.start;
        let is_same = |found: (Address, u64)| layout.square_of(old, camera.zoom) == Some(found);
        let start = ((x.start + x.end) / 2, (y.start + y.end) / 2);
        // Past the line between two tiles, and past the empty end of one.
        let reach = i64::from(layout.outer_side(camera.zoom)) + width;
        for distance in 1..=reach {
            let pixel = (start.0 + distance * i64::from(right), start.1 + distance * i64::from(down));
            // Keep a margin around the selection, by moving the map.
            let beyond = |pixel: i64, pixels: u32| {
                let margin = (4 * width).min(i64::from(pixels) / 4);
                pixel - pixel.clamp(margin, (i64::from(pixels) - 1 - margin).max(margin))
            };
            let moved = layout.moved(camera, size, (beyond(pixel.0, size.0), beyond(pixel.1, size.1)));
            let origin = (layout.origin(moved, size), layout.origin(camera, size));
            let pixel = (pixel.0 - (origin.0.0 - origin.1.0), pixel.1 - (origin.0.1 - origin.1.1));
            if pixel.0 < 0 || pixel.1 < 0 || pixel.0 >= i64::from(size.0) || pixel.1 >= i64::from(size.1) {
                return;
            }
            if let Some(found) = layout.addresses_at(moved, size, (pixel.0 as u32, pixel.1 as u32)).filter(|&found| !is_same(found)) {
                camera = moved;
                self.camera = (camera.zoom > 0).then_some(camera);
                self.select(self.best_in(scan, layout, found.0, found.1));
                return;
            }
        }
    }

    /// Switch to the other address space, and keep the selection if it has a place there.
    fn switch_space(&mut self, scan: &Scan, layout: &Layout, size: Size, zoom: u32) {
        self.space = if self.space == Space::Devices { Space::Logical } else { Space::Devices };
        self.selected = self.selected.and_then(|address| {
            let logical = layout.logical(scan, address)?;
            if self.space == Space::Logical {
                return Some(Address::Logical(logical));
            }
            let group = scan.group_at(logical)?;
            group.chunk.places(logical - group.start).first().map(|&(device, address)| Address::Device(device, address))
        });
        self.camera = None;
        let (layout, _) = self.layout(scan, size);
        if zoom > 0 && let Some(center) = self.selected.and_then(|address| layout.find(address)) {
            self.camera = Some(layout.settle(Camera { zoom: zoom.min(layout.closest()), center }, size));
        }
    }

    /// Do `action`. `area` is the map's. Returns false to quit.
    fn act(&mut self, action: Action, area: Area) -> Result<bool, String> {
        let (scan, _) = self.paint()?;
        let size = area.size();
        let (layout, camera) = self.layout(&scan, size);
        let toggle = |page: Page, other: Page| if page == other { Page::Map } else { other };
        match action {
            Action::Quit => return Ok(false),
            // It leaves the page first, as the user may expect.
            Action::Help | Action::Trees => {
                self.page = toggle(self.page, if action == Action::Help { Page::Help } else { Page::Trees });
                self.page_offset = 0;
            }
            Action::Color(coloring) => self.coloring = coloring,
            Action::Scan(index) => self.current = index.min(self.entries.len() - 1),
            Action::Step(step) => self.current = self.current.saturating_add_signed(step).min(self.entries.len() - 1),
            Action::Space if self.page == Page::Map => self.switch_space(&scan, &layout, size, camera.zoom),
            Action::Pixels if self.page == Page::Map => {
                let next = self.side.map_or(0, |side| SIDES.iter().position(|&known| known == side).map_or(0, |index| index + 1));
                self.side = SIDES.get(next).copied();
            }
            Action::Zoom(is_closer) if self.page == Page::Map => {
                let square = self.selected.and_then(|address| layout.find(address)).and_then(|point| layout.pixels_of(camera, size, point));
                let pixel = square.map_or((size.0 / 2, size.1 / 2), |(x, y)| ((((x.start + x.end) / 2).clamp(0, i64::from(size.0) - 1)) as u32, (((y.start + y.end) / 2).clamp(0, i64::from(size.1) - 1)) as u32));
                self.zoom(&layout, camera, size, pixel, is_closer);
            }
            Action::Whole if self.page == Page::Map => self.camera = None,
            Action::Usage(step) if self.page == Page::Map && self.coloring == Coloring::Fullness => self.usage = self.usage.saturating_add_signed(step).clamp(0, 100),
            Action::Move(right, down) if self.page == Page::Map => self.step(&scan, &layout, camera, size, right, down),
            Action::Move(_, down) => self.page_offset = self.page_offset.saturating_add_signed(down as isize),
            Action::Scroll(lines) if self.page == Page::Map => self.panel_offset = self.panel_offset.saturating_add_signed(lines),
            Action::Scroll(lines) => self.page_offset = self.page_offset.saturating_add_signed(lines),
            // The files can have other names by now.
            Action::Redraw => self.files = None,
            Action::Space | Action::Pixels | Action::Zoom(_) | Action::Whole | Action::Usage(_) => {}
        }
        Ok(true)
    }

    fn zoom(&mut self, layout: &Layout, camera: Camera, size: Size, pixel: (u32, u32), is_closer: bool) {
        let camera = layout.zoomed(camera, size, pixel, is_closer);
        // The whole map stays whole when the terminal changes its size.
        self.camera = (camera.zoom > 0).then_some(camera);
    }

    /// The files in the selected square, if some of them aren't looked up yet and that is possible. That needs the
    /// filesystem to be there; and as names aren't in the scans, only the newest scan has them.
    fn unknown_files(&mut self, area: Area) -> Result<Option<&mut Files>, String> {
        let Some(selected) = self.selected.filter(|_| self.devices.is_some() && self.page == Page::Map && self.current == self.entries.len() - 1) else {
            // That stops a lookup that is still going on.
            self.files.take_if(|(_, files)| !files.is_done());
            return Ok(None);
        };
        let (scan, _) = self.paint()?;
        let (layout, camera) = self.layout(&scan, area.size());
        let Some((start, length)) = layout.square_of(selected, camera.zoom) else {
            return Ok(None);
        };
        let key = (self.entries[self.current].path.clone(), start, length);
        // Only the first extent has all of its names looked up, so that is the selected one, if it has data.
        let logical = layout.logical(&scan, selected).unwrap_or(u64::MAX);
        let is_selected = |(extent, _): &(DataExtent, u64)| (extent.address..extent.address + extent.length).contains(&logical);
        let is_same = |old: &PlaceKey, files: &Files| *old == key && files.extents.iter().position(is_selected).is_none_or(|index| index == 0);
        if self.files.as_ref().is_none_or(|(old, files)| !is_same(old, files)) {
            let overlaps = layout.extents_in(&scan, start, length);
            let mut extents: Vec<_> = overlaps.iter().filter_map(|overlap| {
                let group = &scan.groups[overlap.group];
                Some((data_extent(&scan, group, &group.extents[overlap.extent])?, overlap.bytes))
            }).collect();
            extents.sort_by_key(|extent| !is_selected(extent));
            self.files = Some((key, Files::new(extents)));
        }
        Ok(self.files.as_mut().map(|(_, files)| files).filter(|files| !files.is_done()))
    }

    /// Take the files that were found since the last time. Returns for how many milliseconds to wait for input before
    /// the next step: looking for more files, or starting to (`start_lookup`), or drawing the ones that were found.
    fn patience(&mut self, area: Area) -> Result<u64, String> {
        let Some(files) = self.unknown_files(area)? else {
            return Ok(1000);
        };
        if !files.is_started() {
            return Ok(PAUSE);
        }
        let had_begun = files.has_begun();
        let rest = files.age().map_or(0, |age| MORE_FILES.saturating_sub(age.as_millis() as u64));
        if rest > 0 {
            return Ok(rest);
        }
        if !files.receive() {
            return Ok(if had_begun { MORE_FILES } else { FIRST_FILES });
        }
        self.is_new_selection |= !had_begun;
        Ok(0)
    }

    /// Start to look up the files in the selected square, if that is possible and wasn't done yet.
    fn start_lookup(&mut self, area: Area) -> Result<(), String> {
        let devices = self.devices.clone().unwrap_or_default();
        let fsid = self.entries[self.current].outline.fsid;
        if let Some(files) = self.unknown_files(area)?.filter(|files| !files.is_started()) {
            files.start(devices, fsid);
        }
        Ok(())
    }
}

/// What a key does.
fn action_of(key: char) -> Option<Action> {
    let action = match key {
        'q' | '\u{3}' => Action::Quit,
        '?' => Action::Help,
        'i' => Action::Trees,
        '<' | ',' => Action::Step(-1),
        '>' | '.' => Action::Step(1),
        'v' => Action::Space,
        'p' => Action::Pixels,
        // = is + without Shift on many keyboards.
        '+' | '=' => Action::Zoom(true),
        '-' => Action::Zoom(false),
        '[' => Action::Usage(-10),
        ']' => Action::Usage(10),
        'j' => Action::Scroll(1),
        'k' => Action::Scroll(-1),
        '\u{c}' => Action::Redraw,
        key => Action::Color(Coloring::ALL.into_iter().find(|coloring| coloring.label().0 == key)?),
    };
    Some(action)
}

fn action_of_special(key: Special, lines: usize) -> Action {
    match key {
        Special::Up => Action::Move(0, -1),
        Special::Down => Action::Move(0, 1),
        Special::Left => Action::Move(-1, 0),
        Special::Right => Action::Move(1, 0),
        Special::Home => Action::Whole,
        Special::PageUp => Action::Scroll(-(lines as isize)),
        Special::PageDown => Action::Scroll(lines as isize),
    }
}

/// What to send to the terminal so that it shows `new` instead of `old`; everything if `is_lost`.
fn update(old: &Screen, new: &Screen, is_lost: bool) -> String {
    let area = |screen: &Screen| screen.image.as_ref().map(|(area, _)| *area);
    let places = |screen: &Screen| screen.segments.iter().map(|segment| (segment.line, segment.column)).collect::<Vec<_>>();
    let is_new = is_lost || area(old) != area(new) || places(old) != places(new);
    // Between the two ?2026 sequences, a terminal that knows them doesn't show what is half drawn.
    let mut text = "\x1b[?2026h".to_string();
    if is_new {
        text += "\x1b[2J";
    }
    let mut has_written = is_new;
    for (index, segment) in new.segments.iter().enumerate() {
        if is_new || old.segments[index] != *segment {
            text += &format!("\x1b[{};{}H{}", segment.line + 1, segment.column + 1, segment.text);
            has_written = true;
        }
    }
    text += "\x1b[?2026l";
    if let Some((area, image)) = &new.image {
        let is_same = !is_new && old.image.as_ref().is_some_and(|(_, old)| old == image);
        // tmux drops an image when a line beside it is written.
        let is_dropped = has_written && std::env::var_os("TMUX").is_some();
        if !is_same || is_dropped {
            // At the second ?2026, tmux draws the lines written since the first one over any image.
            text += &format!("\x1b[{};{}H{image}", area.line + 1, area.column + 1);
        }
    }
    text
}

/// Where the left button was pressed on the map, and where the mouse is since.
struct Drag {
    start: (u32, u32),
    last: (u32, u32),
    has_moved: bool,
}

/// Do what the mouse asks for on the map, or return the action that it asks for elsewhere. `drag` is where the button was
/// pressed, `at` where the mouse is in characters and lines, and `pixel` the map's pixel there.
fn mouse(view: &mut View, area: Area, shown: &Screen, drag: &mut Option<Drag>, button: Button, at: (f64, f64), pixel: Option<(u32, u32)>) -> Result<Option<Action>, String> {
    let (scan, _) = view.paint()?;
    let size = area.size();
    let (layout, camera) = view.layout(&scan, size);
    match (button, pixel) {
        (Button::Press, Some(pixel)) => *drag = Some(Drag { start: pixel, last: pixel, has_moved: false }),
        (Button::Press, None) => {
            let column = at.0 as usize;
            let line = at.1 as usize;
            return Ok(shown.spots.iter().find(|(spot, columns, _)| *spot == line && columns.contains(&column)).map(|&(.., action)| action));
        }
        (Button::Drag, Some(pixel)) => {
            if let Some(drag) = drag {
                let moved = (i64::from(drag.last.0) - i64::from(pixel.0), i64::from(drag.last.1) - i64::from(pixel.1));
                // A hand that clicks isn't quite still.
                drag.has_moved |= drag.start.0.abs_diff(pixel.0).max(drag.start.1.abs_diff(pixel.1)) > size.0.max(size.1) / 200;
                if drag.has_moved {
                    let camera = layout.moved(camera, size, moved);
                    view.camera = (camera.zoom > 0).then_some(camera);
                    drag.last = pixel;
                }
            }
        }
        (Button::Release, _) => {
            if let Some(Drag { start, has_moved: false, .. }) = drag.take() && let Some((address, length)) = layout.addresses_at(camera, size, start) {
                view.select(view.best_in(&scan, &layout, address, length));
            }
        }
        (Button::WheelUp | Button::WheelDown, Some(pixel)) => view.zoom(&layout, camera, size, pixel, button == Button::WheelUp),
        (Button::WheelUp, None) => return Ok(Some(Action::Scroll(-3))),
        (Button::WheelDown, None) => return Ok(Some(Action::Scroll(3))),
        (Button::Drag, None) => {}
    }
    Ok(None)
}

/// Show `source` on the terminal until the user quits. `side` is the size of the map's pixels from the last time (see
/// `View::side`). Returns what it was at the end.
pub fn show(source: Source, side: Option<usize>) -> Result<Option<usize>, String> {
    let mut view = View::new(source)?;
    view.side = side;
    // Fails before the terminal changes, if no scan can be read.
    view.paint()?;
    let mut terminal = Terminal::take()?;
    let mut shown = Screen::default();
    let mut drag: Option<Drag> = None;
    let mut refreshed = Instant::now();
    let mut is_lost = false;
    // The terminal's answers decide how the map is drawn, so wait for them a moment.
    terminal.is_lost()?;
    let mut waiting = terminal.inputs(100);
    is_lost |= shown.segments.is_empty();
    loop {
        let size = terminal.size();
        let abilities = terminal.abilities();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        is_lost |= terminal.is_lost()?;
        let screen = view.draw(size, abilities, now)?;
        terminal.write(&update(&shown, &screen, std::mem::take(&mut is_lost)))?;
        shown = screen;
        let area = view.area(size, abilities);

        let inputs = match waiting.take().filter(|inputs| !inputs.is_empty()) {
            Some(inputs) => inputs,
            None => {
                let Some(inputs) = terminal.inputs(view.patience(area)? as i32) else {
                    return Ok(view.side);
                };
                if inputs.is_empty() {
                    view.start_lookup(area)?;
                }
                inputs
            }
        };
        for input in inputs {
            let action = match input {
                Input::Key(key) => action_of(key),
                Input::Special(key) => Some(action_of_special(key, size.1 / 2)),
                Input::Mouse(button, x, y) => {
                    let pixel = area.pixel_at(x, y).filter(|_| view.page == Page::Map);
                    mouse(&mut view, area, &shown, &mut drag, button, (x, y), pixel)?
                }
            };
            if let Some(action) = action {
                is_lost |= action == Action::Redraw;
                // The key bar has it dimmed.
                let is_possible = action != Action::Pixels || abilities.has_pixels();
                if is_possible && !view.act(action, area)? {
                    return Ok(view.side);
                }
            }
        }
        // After the inputs, which are for the scans that are on the screen.
        if refreshed.elapsed().as_secs() >= REFRESH {
            view.refresh();
            refreshed = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Uuid;

    /// Whether `screen` keeps to a terminal of `size`.
    fn check(screen: &Screen, size: (usize, usize)) {
        // The line and the columns that each thing has.
        let mut taken = Vec::new();
        for Segment { line, column, text } in &screen.segments {
            // Without the escape sequences, but as wide as what one of them clears.
            let mut width = 0;
            let mut cleared = 0;
            let mut rest = text.as_str();
            while let Some(character) = rest.chars().next() {
                rest = &rest[character.len_utf8()..];
                if character == '\x1b' {
                    let (sequence, after) = rest.split_at(rest.find(|character: char| character.is_ascii_alphabetic()).expect("the sequence ends") + 1);
                    if let Some(count) = sequence.strip_suffix('X') {
                        cleared = count[1..].parse().expect("it says how many characters to clear");
                    }
                    rest = after;
                } else {
                    assert!(!character.is_control(), "{text:?}");
                    width += crate::row::width_of(character);
                }
            }
            taken.push((*line, *column, column + width.max(cleared)));
        }
        if let Some((area, _)) = &screen.image {
            taken.extend((area.line..area.line + area.lines).map(|line| (line, area.column, area.column + area.columns)));
        }
        taken.sort_unstable();
        assert!(taken.iter().all(|&(line, _, end)| line < size.1 && end <= size.0), "{taken:?} is on {size:?}");
        assert!(taken.windows(2).all(|pair| pair[0].0 != pair[1].0 || pair[0].2 <= pair[1].1), "nothing of {taken:?} covers something else");
    }

    #[test]
    fn whatever_the_user_does_there_is_a_picture() {
        let directory = std::env::temp_dir().join(format!("btratlas-test-view.{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("the directory can be made");
        let mut scan = store::tests::example();
        let mut files = Vec::new();
        for index in 0..3 {
            scan.time += 3600;
            scan.generation += 1;
            // A block group that only some of the scans have.
            if index == 2 {
                scan.groups.remove(0);
            }
            let path = directory.join(format!("{}.scan", scan.time));
            store::write(&scan, &path).expect("the scan can be written");
            files.push(path);
        }
        // SplitMix64 again.
        let mut state = 0u64;
        let mut random = |below: usize| {
            state = state.wrapping_add(0x9e3779b97f4a7c15);
            let value = (state ^ state >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
            ((value ^ value >> 27).wrapping_mul(0x94d049bb133111eb) >> 33) as usize % below
        };
        let keys: Vec<char> = "1234567890otvvpp++++--[]<>?i\u{c}z".chars().collect();
        let specials = [Special::Up, Special::Down, Special::Left, Special::Right, Special::Home, Special::PageUp, Special::PageDown];
        let buttons = [Button::Press, Button::Drag, Button::Release, Button::Release, Button::WheelUp, Button::WheelUp, Button::WheelDown];
        let terminals = [((200, 60), Some((10, 20))), ((120, 30), None), ((60, 20), Some((7, 13))), ((3, 2), None), ((1, 1), Some((10, 20))), ((1, 9), Some((5, 9)))];
        for first in 0..terminals.len() {
            let mut view = View::new(Source { files: files.clone(), directory: None, devices: None }).expect("the scans can be read");
            let mut drag = None;
            for step in 0..240 {
                // Each is there for a while, and then another.
                let (size, character) = terminals[if step < 120 { first } else { (first + step / 5) % terminals.len() }];
                let abilities = Abilities { sixels: true, character, limit: Some((400, 400)), colors: Some(16), precise_mouse: true };
                let screen = view.draw(size, abilities, scan.time + 100).expect("the scans can be read");
                check(&screen, size);
                let area = view.area(size, abilities);
                let action = match random(3) {
                    0 => action_of(keys[random(keys.len())]),
                    1 => Some(action_of_special(specials[random(specials.len())], size.1)),
                    _ => {
                        let x = random(size.0 * 10) as f64 / 10.0;
                        let y = random(size.1 * 10) as f64 / 10.0;
                        let pixel = area.pixel_at(x, y).filter(|_| view.page == Page::Map);
                        mouse(&mut view, area, &screen, &mut drag, buttons[random(buttons.len())], (x, y), pixel).expect("the scans can be read")
                    }
                };
                if let Some(action) = action.filter(|&action| action != Action::Quit) {
                    assert!(view.act(action, area).expect("the scans can be read"), "step {step}: {action:?} doesn't quit");
                }
            }
        }
        std::fs::remove_dir_all(&directory).expect("the directory can be deleted");
    }

    #[test]
    fn the_map_keeps_its_place_when_its_size_changes() {
        let directory = std::env::temp_dir().join(format!("btratlas-test-place.{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("the directory can be made");
        let path = directory.join("1.scan");
        store::write(&store::tests::example(), &path).expect("the scan can be written");
        let mut view = View::new(Source { files: vec![path], directory: None, devices: None }).expect("the scan can be read");
        let abilities = Abilities { sixels: true, character: Some((10, 20)), ..Abilities::default() };
        view.draw((200, 60), abilities, 0).expect("the scan can be read");
        let area = view.area((200, 60), abilities);
        // So far that a tile is larger than the picture, which could otherwise be at the edge of the map.
        for _ in 0..8 {
            let (layout, camera) = view.layout(&view.entries[0].outline, area.size());
            view.zoom(&layout, camera, area.size(), (500, 400), true);
        }
        let before = view.middle().expect("the map is zoomed in");
        let mut change = |size: (usize, usize), side: Option<usize>| {
            view.side = side;
            view.draw(size, abilities, 0).expect("the scan can be read");
            let area = view.area(size, abilities).size();
            let (layout, camera) = view.layout(&view.entries[0].outline, area);
            let (x, y) = layout.find(before.address).and_then(|point| layout.pixels_of(camera, area, point)).expect("the place is in the picture");
            assert!(x.start.abs_diff(i64::from(area.0) / 2) < 20 && y.start.abs_diff(i64::from(area.1) / 2) < 20, "{x:?} {y:?} of {area:?}");
            let scale = view.middle().expect("the map is still zoomed in").scale;
            assert!((0.4..2.5).contains(&(scale / before.scale)), "{scale} {}", before.scale);
        };
        change((150, 60), Some(1));
        change((150, 60), Some(3));
        change((150, 60), None);
        change((250, 40), Some(2));
        change((200, 60), Some(1));
        std::fs::remove_dir_all(&directory).expect("the directory can be deleted");
    }

    #[test]
    fn scans_can_come_and_go() {
        let directory = std::env::temp_dir().join(format!("btratlas-test-refresh.{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("the directory can be made");
        let path = |time: u64| directory.join(format!("{time}.scan"));
        let write = |time: u64, fsid: u8| {
            let scan = Scan { time, fsid: Uuid([fsid; 16]), ..store::tests::example() };
            store::write(&scan, &path(time)).expect("the scan can be written");
        };
        write(1, 7);
        std::fs::write(path(2), "not a scan").expect("the file can be written");
        write(3, 7);
        let files = [1, 2, 3].map(path).to_vec();
        assert!(View::new(Source { files: files.clone(), directory: None, devices: None }).is_err());
        let mut view = View::new(Source { files, directory: Some(directory.clone()), devices: None }).expect("two scans can be read");
        let times = |view: &View| view.entries.iter().map(|entry| entry.outline.time).collect::<Vec<_>>();
        assert_eq!((times(&view), view.current), (vec![1, 3], 1));

        // One of another filesystem is left out, and the newest scan goes on being shown.
        write(4, 7);
        write(5, 8);
        view.refresh();
        assert_eq!((times(&view), view.current), (vec![1, 3, 4], 2));
        // An older one stays shown.
        view.current = 1;
        std::fs::remove_file(path(1)).expect("the file can be deleted");
        write(6, 7);
        view.refresh();
        assert_eq!((times(&view), view.current), (vec![3, 4, 6], 0));

        // One whose extents can't be read is dropped when it is needed.
        let whole = std::fs::read(path(4)).expect("the file can be read");
        std::fs::write(path(4), &whole[..whole.len() - 1]).expect("the file can be written");
        view.current = 1;
        view.draw((100, 30), Abilities::default(), 9).expect("the others can be read");
        assert_eq!((times(&view), view.current), (vec![3, 6], 0));
        view.refresh();
        assert_eq!((times(&view), view.current), (vec![3, 6], 0));

        // If the user named the scans, it is an error.
        let mut named = View::new(Source { files: vec![path(3), path(4)], directory: None, devices: None }).expect("the outlines can be read");
        assert!(named.draw((100, 30), Abilities::default(), 9).is_err());

        // Without any file that can be read, the last scans stay.
        for time in [3, 4, 6] {
            std::fs::remove_file(path(time)).expect("the file can be deleted");
        }
        view.refresh();
        assert_eq!(times(&view), [3, 6]);
        view.draw((100, 30), Abilities::default(), 9).expect("the shown scan was read before");
        std::fs::remove_dir_all(&directory).expect("the directory can be deleted");
    }

    #[test]
    fn the_arrow_keys_go_from_square_to_square_and_back() {
        let directory = std::env::temp_dir().join(format!("btratlas-test-arrows.{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("the directory can be made");
        let path = directory.join("1.scan");
        store::write(&store::tests::example(), &path).expect("the scan can be written");
        let mut view = View::new(Source { files: vec![path], directory: None, devices: None }).expect("the scan can be read");
        let area = view.area((120, 40), Abilities::default());
        let square = |view: &mut View| {
            let (scan, _) = view.paint().unwrap();
            let (layout, camera) = view.layout(&scan, area.size());
            view.selected.and_then(|address| layout.square_of(address, camera.zoom))
        };
        let mut act = |action: Action| {
            view.act(action, area).expect("the scan can be read");
            square(&mut view)
        };
        let first = act(Action::Move(0, 0));
        assert!(first.is_some());
        for _ in 0..3 {
            act(Action::Zoom(true));
        }
        let middle = act(Action::Move(0, 0));
        for (there, back) in [((1, 0), (-1, 0)), ((0, 1), (0, -1))] {
            let mut seen = vec![middle];
            for _ in 0..5 {
                let next = act(Action::Move(there.0, there.1));
                assert!(!seen.contains(&next), "{next:?} is another square than {seen:?}");
                seen.push(next);
            }
            for expected in seen.iter().rev().skip(1) {
                assert_eq!(act(Action::Move(back.0, back.1)), *expected);
            }
        }
        std::fs::remove_dir_all(&directory).expect("the directory can be deleted");
    }

    /// Not a test: prints how long each step takes for the scan file $BTRATLAS_SCAN. Run it with
    /// `BTRATLAS_SCAN=FILE cargo test --release -- --ignored --nocapture time_of_each_step`.
    #[test]
    #[ignore = "it measures"]
    fn time_of_each_step() {
        let path = PathBuf::from(std::env::var_os("BTRATLAS_SCAN").expect("BTRATLAS_SCAN is the path of a scan"));
        let begun = Instant::now();
        let scan = store::read(&path).expect("the scan can be read");
        println!("read the scan: {:?}", begun.elapsed());
        for coloring in Coloring::ALL {
            let begun = Instant::now();
            let painting = paint(coloring, Subject { scan: &scan, previous: Some(&scan), usage: 50 });
            let painted = begun.elapsed();
            for (space, side) in [(Space::Devices, 1), (Space::Devices, 2), (Space::Logical, 1)] {
                let size = (1200 / side, 940 / side);
                let layout = Layout::new(&Frame::new([&scan]), &scan, space, size);
                let mut camera = layout.whole();
                for _ in 0..2 {
                    let begun = Instant::now();
                    let pixels = layout.draw(&scan, &painting, camera, size, NOWHERE);
                    let drawn = begun.elapsed();
                    let begun = Instant::now();
                    let image = sixel::encode(&pixels, size.0 as usize, side as usize, 255);
                    println!("{coloring:?}, {space:?}, pixels of {side}, zoom {}: painted in {painted:?}, drawn in {drawn:?}, encoded in {:?} to {} kB", camera.zoom, begun.elapsed(), image.len() / 1000);
                    camera = layout.zoomed(layout.zoomed(camera, size, (size.0 / 2, size.1 / 6), true), size, (size.0 / 2, size.1 / 6), true);
                }
            }
        }
    }
}
