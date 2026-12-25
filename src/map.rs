//! The map: which address is where on it, at every zoom, and what color it has there.

use crate::coloring::{Color, NO_CHUNK, NOT_READ, PARITY, Painting, SUPERBLOCK};
use crate::format::{STRIPE, kept_ranges};
use crate::model::Scan;
use crate::parallel;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

/// Which addresses the map is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// Those of the devices, one after the other.
    Devices,
    /// The logical ones of the chunks.
    Logical,
}

/// An address in one of the spaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address {
    /// On the device with this ID.
    Device(u64, u64),
    Logical(u64),
}

impl Address {
    /// The address `bytes` after this one.
    pub fn after(self, bytes: u64) -> Address {
        match self {
            Address::Device(device, address) => Address::Device(device, address + bytes),
            Address::Logical(address) => Address::Logical(address + bytes),
        }
    }
}

/// A square of the map that has a range of addresses, along a Hilbert curve.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tile {
    /// The address that the tile has `skipped` bytes after its start: what comes before that is
    /// before the start of a device.
    start: Address,
    skipped: u64,
    /// How many bytes of the tile have addresses. The rest, at its end, is empty.
    length: u64,
}

/// Where the square number `index` along a Hilbert curve is, in a grid of `side` by `side` squares,
/// which is a power of two: from the left, and from the top. The curve begins at the top left and
/// ends at the top right. In a grid of twice as many squares each way, the squares `4 * index` to
/// `4 * index + 3` are where this one is.
fn hilbert(index: u64, side: u32) -> (u32, u32) {
    let mut x = 0;
    let mut y = 0;
    let mut rest = index;
    let mut size = 1;
    while size < side {
        let right = (rest >> 1 & 1) as u32;
        let down = (rest & 1) as u32 ^ right;
        if down == 0 {
            if right == 1 {
                (x, y) = (size - 1 - x, size - 1 - y);
            }
            (x, y) = (y, x);
        }
        x += size * right;
        y += size * down;
        rest >>= 2;
        size *= 2;
    }
    (x, y)
}

/// The reverse of `hilbert`: the number of the square at `x` and `y`.
fn hilbert_index(mut x: u32, mut y: u32, side: u32) -> u64 {
    let mut index = 0;
    let mut size = side / 2;
    while size > 0 {
        let right = u32::from(x & size != 0);
        let down = u32::from(y & size != 0);
        index += u64::from(size) * u64::from(size) * u64::from((3 * right) ^ down);
        if down == 0 {
            if right == 1 {
                (x, y) = (side - 1 - x, side - 1 - y);
            }
            (x, y) = (y, x);
        }
        size /= 2;
    }
    index
}

/// Where everything has its place, whichever of a filesystem's scans is shown.
#[derive(Debug, PartialEq)]
pub struct Frame {
    /// Ranges of logical addresses that chunks of any scan have: their starts and lengths. Each chunk of each scan begins
    /// one, and has the next ones too if a chunk of another scan begins in it, which btrfs can place where a deleted
    /// one was.
    ranges: Vec<(u64, u64)>,
    /// The devices, in the order of their IDs.
    devices: Vec<DeviceFrame>,
    /// The length of most chunks, and of most parts of them on a device.
    chunk_length: u64,
    part_length: u64,
    sector_size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DeviceFrame {
    id: u64,
    /// Its greatest size in any scan.
    size: u64,
    /// An address at which tiles begin: where most chunks do.
    origin: u64,
}

/// The length that half of the bytes of `lengths` are in chunks of, or in longer ones.
fn typical(mut lengths: Vec<u64>) -> u64 {
    lengths.sort_unstable();
    let half = lengths.iter().sum::<u64>() / 2;
    let mut sum = 0;
    lengths.into_iter().find(|length| {
        sum += length;
        sum >= half
    }).unwrap_or(0)
}

/// How many bytes a tile has, if most chunks have `length`: that, or what is next below it and can be cut
/// into squares down to `sector_size`, so that a tile is as wide as high.
fn tile_size(length: u64, sector_size: u64) -> u64 {
    let mut size = sector_size;
    while size * 4 <= length {
        size *= 4;
    }
    size
}

impl Frame {
    /// Make the frame of the scans `scans`, of one filesystem. Only their outlines matter.
    pub fn new<'a>(scans: impl IntoIterator<Item = &'a Scan>) -> Frame {
        // The length of the longest chunk that begins at each address.
        let mut chunks = BTreeMap::new();
        let mut sizes = BTreeMap::new();
        // For each address of each device where parts of chunks begin: how long the longest is, and how many bytes they
        // have in all scans.
        let mut parts: BTreeMap<(u64, u64), (u64, u64)> = BTreeMap::new();
        let mut sector_size = 4096;
        for scan in scans {
            sector_size = u64::from(scan.sector_size);
            for device in &scan.devices {
                let size: &mut u64 = sizes.entry(device.id).or_default();
                *size = device.size.max(*size);
            }
            for group in &scan.groups {
                let length: &mut u64 = chunks.entry(group.start).or_default();
                *length = group.chunk.length.max(*length);
                for &stripe in &group.chunk.stripes {
                    let (longest, sum) = parts.entry(stripe).or_default();
                    *longest = group.chunk.part_length().max(*longest);
                    *sum += group.chunk.part_length();
                }
            }
        }
        let part_length = tile_size(typical(parts.values().map(|&(longest, _)| longest).collect()), sector_size);
        let devices = sizes.into_iter().map(|(id, size)| {
            let mut origins: BTreeMap<u64, u64> = BTreeMap::new();
            for (&(_, start), (_, bytes)) in parts.range((id, 0)..=(id, u64::MAX)) {
                *origins.entry(start % part_length).or_default() += bytes;
            }
            let origin = origins.into_iter().max_by_key(|&(_, bytes)| bytes).map_or(0, |(start, _)| start);
            DeviceFrame { id, size, origin }
        });
        let mut ranges = Vec::new();
        // The end of the chunks so far.
        let mut end = 0;
        let nexts = chunks.keys().skip(1).copied().chain([u64::MAX]);
        for ((&start, &length), next) in chunks.iter().zip(nexts) {
            end = end.max(start + length);
            ranges.push((start, end.min(next) - start));
        }
        Frame { ranges, devices: devices.collect(), chunk_length: tile_size(typical(chunks.into_values().collect()), sector_size), part_length, sector_size }
    }

    /// The tiles of `size` bytes that `space` has: those of each device, or those of all `ranges`, each of which begins a
    /// new one.
    fn tiles(&self, space: Space, size: u64) -> Vec<Vec<Tile>> {
        let from = |start: Address, length: u64| (0..length).step_by(size as usize).map(move |offset| Tile { start: start.after(offset), skipped: 0, length: size.min(length - offset) });
        if space == Space::Logical {
            return vec![self.ranges.iter().flat_map(|&(start, length)| from(Address::Logical(start), length)).collect()];
        }
        let tiles = self.devices.iter().map(|&DeviceFrame { id, size: device_size, origin }| {
            let origin = (origin % size).min(device_size);
            let first = (origin > 0).then_some(Tile { start: Address::Device(id, 0), skipped: size - origin, length: origin });
            first.into_iter().chain(from(Address::Device(id, origin), device_size - origin)).collect()
        });
        tiles.collect()
    }
}

/// Part of a device that a chunk has.
#[derive(Clone, Copy, Debug)]
struct Part {
    /// Its index in `Scan::groups`, and which of the chunk's stripes it is.
    group: usize,
    stripe: usize,
    start: u64,
    length: u64,
}

/// Call `each` with the classes of `length` bytes that begin `offset` bytes into the block group with the
/// index `group`, each with a number of bytes.
fn classes_in(scan: &Scan, painting: &Painting, group: usize, offset: u64, length: u64, each: &mut impl FnMut(u8, u64)) {
    let sector = u64::from(scan.sector_size);
    let runs = &painting.runs[group];
    let end = offset + length;
    let mut start = offset;
    for &(run_end, class) in &runs[runs.partition_point(|&(run_end, _)| u64::from(run_end) * sector <= offset)..] {
        let until = end.min(u64::from(run_end) * sector);
        each(class, until - start);
        start = until;
        if start >= end {
            return;
        }
    }
    each(NOT_READ, end - start);
}

/// A part of an sRGB color as an amount of light, from 0 to 1, and back. An average of light looks like the
/// colors do from afar; an average of the sRGB numbers is too dark.
fn to_linear(value: u8) -> f64 {
    let value = f64::from(value) / 255.0;
    if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
}

fn from_linear(value: f64) -> u8 {
    let value = if value <= 0.0031308 { value * 12.92 } else { 1.055 * value.powf(1.0 / 2.4) - 0.055 };
    (value * 255.0).round() as u8
}

/// How the addresses of a space are laid out in tiles, for a map of a given size.
pub struct Layout {
    /// In rows, from the top left; None where a row has no more tiles.
    tiles: Vec<Option<Tile>>,
    /// How many tiles a row has.
    columns: usize,
    /// How many bytes a tile has: the filesystem's sector size times a power of 4.
    tile_size: u64,
    sector_size: u64,
    /// How many pixels wide and high a tile is when the whole map is shown.
    side: u32,
    /// The parts of the scan's chunks on each device, by its ID, in the order of their addresses.
    parts: BTreeMap<u64, Vec<Part>>,
}

/// An extent that has some of a range of addresses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overlap {
    /// The index of its block group, and its own in there.
    pub group: usize,
    pub extent: usize,
    /// The first of the addresses that it has, and how many it has.
    pub first: Address,
    pub bytes: u64,
}

/// Which part of the map is shown, and how large.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// How often everything was made twice as large.
    pub zoom: u32,
    /// The point of the map that is in the middle, counted in tiles from the top left.
    pub center: (f64, f64),
}

/// How many pixels a map or a part of it has: wide and high.
pub type Size = (u32, u32);

/// The number of columns, and the side of the square tiles, with which the tiles are the largest, and as many in a
/// row as fit: `counts` is how many tiles there are in each part of the map that begins a new row.
fn fit(counts: &[usize], size: Size) -> (usize, u32) {
    let most = counts.iter().copied().max().unwrap_or(1).max(1);
    let side = |columns: usize| {
        let rows: usize = counts.iter().map(|count| count.div_ceil(columns)).sum();
        (size.0 / columns as u32).min(size.1 / rows.max(1) as u32)
    };
    (1..=most.min(size.0.max(1) as usize)).map(|columns| (columns, side(columns))).max_by_key(|&(columns, side)| (side, columns)).unwrap_or((1, 0))
}

impl Layout {
    /// Lay out `space` of `scan` on a map of `size`, in `frame`, which has to be made of `scan` and any
    /// others.
    pub fn new(frame: &Frame, scan: &Scan, space: Space, size: Size) -> Layout {
        let mut parts: BTreeMap<u64, Vec<Part>> = BTreeMap::new();
        for (group, chunk) in scan.groups.iter().map(|group| &group.chunk).enumerate() {
            for (stripe, &(device, start)) in chunk.stripes.iter().enumerate() {
                parts.entry(device).or_default().push(Part { group, stripe, start, length: chunk.part_length() });
            }
        }
        parts.values_mut().for_each(|parts| parts.sort_unstable_by_key(|part| part.start));

        let mut tile_size = if space == Space::Devices { frame.part_length } else { frame.chunk_length };
        let bytes: u64 = frame.devices.iter().map(|device| device.size).sum();
        // As many tiles as there are pixels don't fit in any case.
        while space == Space::Devices && bytes / tile_size > u64::from(size.0) * u64::from(size.1) {
            tile_size *= 4;
        }
        loop {
            let tiles = frame.tiles(space, tile_size);
            let (columns, side) = fit(&tiles.iter().map(Vec::len).collect::<Vec<_>>(), size);
            if side == 0 && space == Space::Devices && tile_size < bytes {
                // There are more tiles than pixels, but perhaps not if each device has fewer.
                tile_size *= 4;
                continue;
            }
            let mut rows = Vec::new();
            for tiles in tiles {
                rows.extend(tiles.into_iter().map(Some));
                rows.resize(rows.len().next_multiple_of(columns), None);
            }
            return Layout { tiles: rows, columns, tile_size, sector_size: frame.sector_size, side: side.max(1), parts };
        }
    }

    fn rows(&self) -> usize {
        self.tiles.len() / self.columns
    }

    /// The camera that shows the whole map.
    pub fn whole(&self) -> Camera {
        Camera { zoom: 0, center: (self.columns as f64 / 2.0, self.rows() as f64 / 2.0) }
    }

    /// How many squares wide and high a tile is at the zoom `zoom`: a power of two, up to one for each
    /// sector, and otherwise as many as there are pixels, or up to twice as many.
    fn squares(&self, zoom: u32) -> u32 {
        let most = 1 << ((self.tile_size / self.sector_size).trailing_zeros() / 2);
        self.inner_side(zoom).next_power_of_two().min(most)
    }

    /// How many bytes a square has at the zoom `zoom`.
    pub fn square_size(&self, zoom: u32) -> u64 {
        self.tile_size / u64::from(self.squares(zoom)).pow(2)
    }

    /// The closest zoom: a sector is 16 pixels wide or more.
    pub fn closest(&self) -> u32 {
        (0..32).find(|&zoom| self.square_size(zoom) == self.sector_size && self.inner_side(zoom) / self.squares(zoom) >= 16).unwrap_or(0)
    }

    /// How many pixels wide and high a tile is at the zoom `zoom`, with the line that sets it apart from
    /// the next, which it only has if it is large enough; and without the line.
    pub fn outer_side(&self, zoom: u32) -> u32 {
        self.side << zoom
    }

    fn inner_side(&self, zoom: u32) -> u32 {
        let side = self.outer_side(zoom);
        if side >= 12 { side - 1 } else { side }
    }

    /// Which pixel of the whole map, as `camera` enlarges it, is the first of a picture of `size`:
    /// so that the camera's center is in the middle, but no more than needed is empty.
    pub fn origin(&self, camera: Camera, size: Size) -> (i64, i64) {
        let along = |center: f64, tiles: usize, pixels: u32| {
            let side = f64::from(self.outer_side(camera.zoom));
            let hidden = (tiles as f64 * side - f64::from(pixels)).max(0.0);
            (center * side - f64::from(pixels) / 2.0).clamp(0.0, hidden).round() as i64
        };
        (along(camera.center.0, self.columns, size.0), along(camera.center.1, self.rows(), size.1))
    }

    /// Bring the center of `camera` to where it is no further from the middle of the map than it looks
    /// in a picture of `size`.
    pub fn settle(&self, camera: Camera, size: Size) -> Camera {
        let side = f64::from(self.outer_side(camera.zoom));
        let origin = self.origin(camera, size);
        let along = |origin: i64, tiles: usize, pixels: u32| {
            if tiles as f64 * side <= f64::from(pixels) { tiles as f64 / 2.0 } else { (origin as f64 + f64::from(pixels) / 2.0) / side }
        };
        Camera { center: (along(origin.0, self.columns, size.0), along(origin.1, self.rows(), size.1)), ..camera }
    }

    /// The camera after making everything twice as large (`is_closer`) or half as large, so that
    /// what is at the pixel `pixel` of a picture of `size` stays there, as far as possible.
    pub fn zoomed(&self, camera: Camera, size: Size, pixel: (u32, u32), is_closer: bool) -> Camera {
        let zoom = if is_closer { (camera.zoom + 1).min(self.closest()) } else { camera.zoom.saturating_sub(1) };
        let origin = self.origin(camera, size);
        let along = |origin: i64, pixel: u32, pixels: u32| {
            let from_edge = origin + i64::from(pixel);
            let outer = i64::from(self.outer_side(camera.zoom));
            // Which part of its tile is to the left of the pixel's middle. The line beside the tile doesn't grow with it.
            let part = (((from_edge % outer) as f64 + 0.5) / f64::from(self.inner_side(camera.zoom))).min(1.0);
            let new_place = (from_edge / outer) as f64 * f64::from(self.outer_side(zoom)) + part * f64::from(self.inner_side(zoom));
            (new_place + f64::from(pixels) / 2.0 - f64::from(pixel) - 0.5) / f64::from(self.outer_side(zoom))
        };
        self.settle(Camera { zoom, center: (along(origin.0, pixel.0, size.0), along(origin.1, pixel.1, size.1)) }, size)
    }

    /// The camera after moving the picture's content by `pixels` to the left and up.
    pub fn moved(&self, camera: Camera, size: Size, pixels: (i64, i64)) -> Camera {
        let side = f64::from(self.outer_side(camera.zoom));
        let center = (camera.center.0 + pixels.0 as f64 / side, camera.center.1 + pixels.1 as f64 / side);
        self.settle(Camera { center, ..camera }, size)
    }

    /// How large the map is at the zoom `zoom`: how many pixels wide a square would be if it had one byte.
    pub fn scale(&self, zoom: u32) -> f64 {
        f64::from(self.outer_side(zoom)) / (self.tile_size as f64).sqrt()
    }

    /// The addresses of the square at the pixel `pixel` of a picture of `size`: the first, and how many
    /// bytes there are. None if there are no addresses.
    pub fn addresses_at(&self, camera: Camera, size: Size, pixel: (u32, u32)) -> Option<(Address, u64)> {
        let origin = self.origin(camera, size);
        let outer = i64::from(self.outer_side(camera.zoom));
        let x = origin.0 + i64::from(pixel.0);
        let y = origin.1 + i64::from(pixel.1);
        let column = (x / outer) as usize;
        let row = (y / outer) as usize;
        if column >= self.columns {
            return None;
        }
        let tile = (*self.tiles.get(row * self.columns + column)?)?;
        let squares = self.squares(camera.zoom);
        let inner = self.inner_side(camera.zoom);
        let along = |pixel: i64| {
            // The line beside a tile counts as its last squares.
            let pixel = ((pixel % outer) as u32).min(inner - 1) * squares;
            // Of the squares that a pixel shows, the first that begins in it (see `pixels_along`).
            if squares > inner { pixel.div_ceil(inner) } else { pixel / inner }
        };
        self.addresses_of(&tile, hilbert_index(along(x), along(y), squares), squares)
    }

    /// The addresses of the square number `index` of `tile`, if it has `squares` by `squares`.
    fn addresses_of(&self, tile: &Tile, index: u64, squares: u32) -> Option<(Address, u64)> {
        let size = self.tile_size / u64::from(squares).pow(2);
        let first = (index * size).max(tile.skipped);
        let end = ((index + 1) * size).min(tile.skipped + tile.length);
        (first < end).then(|| (tile.start.after(first - tile.skipped), end - first))
    }

    /// The tile that has `address`: its index and itself, and how many bytes into it the address is.
    fn tile_of(&self, address: Address) -> Option<(usize, &Tile, u64)> {
        self.tiles.iter().enumerate().find_map(|(index, tile)| {
            let tile = tile.as_ref()?;
            let offset = match (tile.start, address) {
                (Address::Device(device, start), Address::Device(wanted, address)) if device == wanted => address.checked_sub(start)?,
                (Address::Logical(start), Address::Logical(address)) => address.checked_sub(start)?,
                _ => return None,
            };
            (offset < tile.length).then_some((index, tile, offset + tile.skipped))
        })
    }

    /// The addresses of the square that has `address` at the zoom `zoom`: the first, and how many bytes.
    pub fn square_of(&self, address: Address, zoom: u32) -> Option<(Address, u64)> {
        let (_, tile, offset) = self.tile_of(address)?;
        self.addresses_of(tile, offset / self.square_size(zoom), self.squares(zoom))
    }

    /// Like `addresses_at`, but for the closest pixel that has addresses, if the one at `pixel` has none. (The
    /// closest by rows and columns through `pixel`.)
    pub fn nearest(&self, camera: Camera, size: Size, pixel: (u32, u32)) -> Option<(Address, u64)> {
        (0..size.0.max(size.1)).find_map(|distance| {
            let (x, y) = pixel;
            let around = [(x.checked_sub(distance), Some(y)), (Some(x + distance), Some(y)), (Some(x), y.checked_sub(distance)), (Some(x), Some(y + distance))];
            around.into_iter().find_map(|(x, y)| {
                let pixel = (x?, y?);
                if pixel.0 >= size.0 || pixel.1 >= size.1 { None } else { self.addresses_at(camera, size, pixel) }
            })
        })
    }

    /// Where `address` is on the map, in tiles from the top left: the middle of its sector.
    pub fn find(&self, address: Address) -> Option<(f64, f64)> {
        let (index, _, offset) = self.tile_of(address)?;
        let sectors = 1 << ((self.tile_size / self.sector_size).trailing_zeros() / 2);
        let (x, y) = hilbert(offset / self.sector_size, sectors);
        let along = |tile: usize, sector: u32| tile as f64 + (f64::from(sector) + 0.5) / f64::from(sectors);
        Some((along(index % self.columns, x), along(index / self.columns, y)))
    }

    /// Which columns of a tile's pixels show the column `square` of its squares, or the same for rows. If there are more
    /// squares than pixels, that is a pixel that shows others too.
    fn pixels_along(&self, square: u32, zoom: u32) -> Range<i64> {
        let squares = u64::from(self.squares(zoom));
        let inner = u64::from(self.inner_side(zoom));
        let square = u64::from(square);
        if squares > inner {
            let pixel = (square * inner / squares) as i64;
            return pixel..pixel + 1;
        }
        (square * inner).div_ceil(squares) as i64..((square + 1) * inner).div_ceil(squares) as i64
    }

    /// Which pixels of a picture of `size` show the point `point` of the map: those of its square. None if
    /// it isn't in the picture.
    pub fn pixels_of(&self, camera: Camera, size: Size, point: (f64, f64)) -> Option<(Range<i64>, Range<i64>)> {
        let origin = self.origin(camera, size);
        let squares = f64::from(self.squares(camera.zoom));
        let outer = i64::from(self.outer_side(camera.zoom));
        let along = |point: f64, origin: i64| {
            let tile = point.floor() as i64 * outer - origin;
            let pixels = self.pixels_along((point.fract() * squares) as u32, camera.zoom);
            tile + pixels.start..tile + pixels.end
        };
        let x = along(point.0, origin.0);
        let y = along(point.1, origin.1);
        (x.end > 0 && y.end > 0 && x.start < i64::from(size.0) && y.start < i64::from(size.1)).then_some((x, y))
    }

    /// Call `each` with the classes that `length` bytes from `address` have in `painting` of `scan`, each with a number of
    /// bytes. Logical addresses have to be in one of `Frame::ranges`. For a long range of a device with stripes, the
    /// numbers are estimates: see `chunks_on`.
    pub fn classes_at(&self, scan: &Scan, painting: &Painting, address: Address, length: u64, mut each: impl FnMut(u8, u64)) {
        match address {
            Address::Logical(address) => {
                let index = scan.groups.partition_point(|group| group.start <= address).checked_sub(1);
                match index.filter(|&index| address - scan.groups[index].start < scan.groups[index].chunk.length) {
                    Some(index) => {
                        let group = &scan.groups[index];
                        // Another scan's chunk can be longer.
                        let inside = length.min(group.start + group.chunk.length - address);
                        classes_in(scan, painting, index, address - group.start, inside, &mut each);
                        if inside < length {
                            each(NO_CHUNK, length - inside);
                        }
                    }
                    None => each(NO_CHUNK, length),
                }
            }
            Address::Device(device, address) => self.classes_on(scan, painting, device, address..address + length, &mut each),
        }
    }

    /// Like `classes_at`, for the range `range` of the device with the ID `device`.
    fn classes_on(&self, scan: &Scan, painting: &Painting, device: u64, range: Range<u64>, each: &mut impl FnMut(u8, u64)) {
        let first = self.parts.get(&device).and_then(|parts| parts.first()).map_or(u64::MAX, |part| part.start);
        let mut start = range.start;
        // A chunk can be there too, but doesn't use the place.
        for kept in kept_ranges(first) {
            if kept.start < range.end && kept.end > start {
                self.chunks_on(scan, painting, device, start..kept.start.max(start), each);
                let end = kept.end.min(range.end);
                each(SUPERBLOCK, end - kept.start.max(start));
                start = end;
            }
        }
        self.chunks_on(scan, painting, device, start..range.end, each);
    }

    /// Like `classes_on`, for a range that btrfs doesn't keep for itself.
    fn chunks_on(&self, scan: &Scan, painting: &Painting, device: u64, range: Range<u64>, each: &mut impl FnMut(u8, u64)) {
        let parts = self.parts.get(&device).map_or(&[][..], Vec::as_slice);
        let mut start = range.start;
        let first = parts.partition_point(|part| part.start + part.length <= range.start);
        for part in parts[first..].iter().take_while(|part| part.start < range.end) {
            if part.start > start {
                each(NO_CHUNK, part.start - start);
                start = part.start;
            }
            let end = range.end.min(part.start + part.length);
            let chunk = &scan.groups[part.group].chunk;
            if chunk.is_contiguous() {
                classes_in(scan, painting, part.group, start - part.start, end - start, each);
                start = end;
            } else if end - start > 16 * STRIPE {
                // So many stripes that their classes are about those of the rows of stripes that they
                // are in.
                let parity = (end - start) * chunk.parities() as u64 / chunk.stripes.len() as u64;
                let row = |address: u64| (address - part.start) / STRIPE * STRIPE * chunk.width();
                let bytes = row(end) - row(start);
                classes_in(scan, painting, part.group, row(start), bytes, &mut |class, amount| {
                    each(class, (amount as f64 / bytes as f64 * (end - start - parity) as f64) as u64);
                });
                if parity > 0 {
                    each(PARITY, parity);
                }
                start = end;
            }
            while start < end {
                let next = end.min((start - part.start + 1).next_multiple_of(STRIPE) + part.start);
                match chunk.logical(part.stripe, start - part.start) {
                    Some(offset) => classes_in(scan, painting, part.group, offset, next - start, each),
                    None => each(PARITY, next - start),
                }
                start = next;
            }
        }
        if start < range.end {
            each(NO_CHUNK, range.end - start);
        }
    }

    /// The logical address of what is at `address`, if it is in a chunk and isn't parity.
    pub fn logical(&self, scan: &Scan, address: Address) -> Option<u64> {
        match address {
            Address::Logical(address) => scan.group_at(address).map(|_| address),
            Address::Device(device, address) => {
                let parts = self.parts.get(&device)?;
                let part = parts[..parts.partition_point(|part| part.start <= address)].last()?;
                let group = &scan.groups[part.group];
                let offset = (address - part.start < part.length).then(|| group.chunk.logical(part.stripe, address - part.start))??;
                Some(group.start + offset)
            }
        }
    }

    /// Call `each` with the parts of the `length` addresses from `address` that are in chunks of `scan` and aren't parity:
    /// how far each is from `address`, the index of its block group, how far it is from the group's start, and how
    /// many bytes it has.
    fn pieces(&self, scan: &Scan, address: Address, length: u64, mut each: impl FnMut(u64, usize, u64, u64)) {
        let (device, address) = match address {
            Address::Logical(address) => {
                let index = scan.groups.partition_point(|group| group.start <= address).checked_sub(1);
                if let Some((index, group)) = index.map(|index| (index, &scan.groups[index])).filter(|(_, group)| address - group.start < group.chunk.length) {
                    each(0, index, address - group.start, length.min(group.start + group.chunk.length - address));
                }
                return;
            }
            Address::Device(device, address) => (device, address),
        };
        let parts = self.parts.get(&device).map_or(&[][..], Vec::as_slice);
        let first = parts.partition_point(|part| part.start + part.length <= address);
        for part in parts[first..].iter().take_while(|part| part.start < address + length) {
            let chunk = &scan.groups[part.group].chunk;
            let end = (address + length).min(part.start + part.length);
            let mut start = address.max(part.start);
            while start < end {
                let next = if chunk.is_contiguous() { end } else { end.min((start - part.start + 1).next_multiple_of(STRIPE) + part.start) };
                if let Some(offset) = chunk.logical(part.stripe, start - part.start) {
                    each(start - address, part.group, offset, next - start);
                }
                start = next;
            }
        }
    }

    /// The extents that have some of the `length` addresses from `address` in `scan`, those that have the most first.
    pub fn extents_in(&self, scan: &Scan, address: Address, length: u64) -> Vec<Overlap> {
        let sector_size = u64::from(scan.sector_size);
        let mut found: HashMap<(usize, usize), Overlap> = HashMap::new();
        self.pieces(scan, address, length, |distance, group, offset, length| {
            let extents = &scan.groups[group].extents;
            let first = extents.partition_point(|extent| u64::from(extent.start + extent.length) * sector_size <= offset);
            for (index, extent) in extents.iter().enumerate().skip(first) {
                let start = (u64::from(extent.start) * sector_size).max(offset);
                let end = (u64::from(extent.start + extent.length) * sector_size).min(offset + length);
                if start >= end {
                    break;
                }
                let first = address.after(distance + start - offset);
                found.entry((group, index)).or_insert(Overlap { group, extent: index, first, bytes: 0 }).bytes += end - start;
            }
        });
        let mut found: Vec<Overlap> = found.into_values().collect();
        found.sort_unstable_by_key(|overlap| (std::cmp::Reverse(overlap.bytes), overlap.group, overlap.extent));
        found
    }

    /// The picture of `size` that `camera` shows of `painting`, which is of `scan`: its pixels, in rows
    /// from the top left. `background` is the color of what has no addresses.
    pub fn draw(&self, scan: &Scan, painting: &Painting, camera: Camera, size: Size, background: Color) -> Vec<Color> {
        let colors: Vec<[f64; 3]> = painting.classes.iter().map(|class| class.color.map(to_linear)).collect();
        let (left, top) = self.origin(camera, size);
        let outer = i64::from(self.outer_side(camera.zoom));
        let inner = i64::from(self.inner_side(camera.zoom));
        let squares = self.squares(camera.zoom);
        // The first and the last column of a tile's squares that the pixel column `pixel` of the tile covers, or the same
        // for rows.
        let first_at = |pixel: i64| (pixel * i64::from(squares) / inner) as u32;
        let last_at = |pixel: i64| (((pixel + 1) * i64::from(squares) - 1) / inner) as u32;

        // The pixel at which the tile with an index begins.
        let corner_of = |index: usize| ((index % self.columns) as i64 * outer - left, (index / self.columns) as i64 * outer - top);
        let visible = |tile: &(usize, &Option<Tile>)| {
            let (x, y) = corner_of(tile.0);
            tile.1.is_some() && x + inner > 0 && y + inner > 0 && x < i64::from(size.0) && y < i64::from(size.1)
        };
        let shown: Vec<(usize, &Option<Tile>)> = self.tiles.iter().enumerate().filter(visible).collect();
        // The first and the last column of squares of each tile, and row, that are in the picture.
        let window_of = |index: usize| {
            let corner = corner_of(index);
            let along = |corner: i64, pixels: u32| (first_at((-corner).max(0)), last_at((i64::from(pixels) - 1 - corner).min(inner - 1)));
            (along(corner.0, size.0), along(corner.1, size.1))
        };
        // The work is split into pieces of the curve, each of which covers a square of `piece_side` by `piece_side`.
        let piece_side = squares.min(64);
        let piece = u64::from(piece_side).pow(2);
        let mut pieces = Vec::new();
        for (number, &(index, _)) in shown.iter().enumerate() {
            let (columns, rows) = window_of(index);
            for first in (0..u64::from(squares).pow(2)).step_by(piece as usize) {
                let (x, y) = hilbert(first, squares);
                let is_in = |at: u32, window: (u32, u32)| at / piece_side * piece_side <= window.1 && at / piece_side * piece_side + piece_side > window.0;
                if is_in(x, columns) && is_in(y, rows) {
                    pieces.push((number, first));
                }
            }
        }
        let drawn = parallel::map(pieces.len(), None, || (), |_, piece_index| {
            let (number, first) = pieces[piece_index];
            let (index, tile) = shown[number];
            let tile = tile.as_ref().expect("only those that are there are shown");
            let (columns, rows) = window_of(index);
            let mut found = Vec::new();
            for square in first..first + piece {
                let (x, y) = hilbert(square, squares);
                if x < columns.0 || x > columns.1 || y < rows.0 || y > rows.1 {
                    continue;
                }
                let Some((address, length)) = self.addresses_of(tile, square, squares) else {
                    continue;
                };
                let mut sum = [0.0; 3];
                let mut bytes = 0;
                self.classes_at(scan, painting, address, length, |class, amount| {
                    bytes += amount;
                    for (sum, value) in sum.iter_mut().zip(colors[usize::from(class)]) {
                        *sum += value * amount as f64;
                    }
                });
                found.push((x, y, sum.map(|value| (value / bytes.max(1) as f64) as f32)));
            }
            (number, found)
        });
        // The light of each tile's squares that are in its window, in rows.
        let windows: Vec<_> = shown.iter().map(|&(index, _)| window_of(index)).collect();
        let mut tiles: Vec<Vec<[f32; 3]>> = windows.iter().map(|&(columns, rows)| {
            vec![background.map(|value| to_linear(value) as f32); (columns.1 - columns.0 + 1) as usize * (rows.1 - rows.0 + 1) as usize]
        }).collect();
        let place = |(columns, rows): ((u32, u32), (u32, u32)), x: u32, y: u32| ((y - rows.0) * (columns.1 - columns.0 + 1) + x - columns.0) as usize;
        for (number, found) in drawn {
            for (x, y, light) in found {
                tiles[number][place(windows[number], x, y)] = light;
            }
        }
        // For each column of the picture's pixels: which column of tiles it is in, and which of the tile's columns of
        // squares it covers, each with the share of the pixel that it has; None between tiles. Or the same for rows.
        let covered = |pixels: u32, origin: i64| {
            let columns = (0..i64::from(pixels)).map(|pixel| {
                let tile = (pixel + origin) / outer;
                let pixel = (pixel + origin) % outer;
                if pixel >= inner {
                    return None;
                }
                if i64::from(squares) <= inner {
                    return Some((tile as usize, vec![(first_at(pixel), 1.0)]));
                }
                let share = |square: u32| {
                    // In parts of a square, of which each square has `inner`.
                    let start = (pixel * i64::from(squares)).max(i64::from(square) * inner);
                    let end = ((pixel + 1) * i64::from(squares)).min((i64::from(square) + 1) * inner);
                    (end - start) as f32 / squares as f32
                };
                Some((tile as usize, (first_at(pixel)..=last_at(pixel)).map(|square| (square, share(square))).collect()))
            });
            columns.collect::<Vec<Option<(usize, Vec<(u32, f32)>)>>>()
        };
        let columns = covered(size.0, left);
        let rows = covered(size.1, top);
        let numbers: HashMap<usize, usize> = shown.iter().enumerate().map(|(number, &(index, _))| (index, number)).collect();

        let pixels = parallel::map(rows.len(), None, || (), |_, y| {
            let pixels = columns.iter().map(|column| {
                let (Some((column, xs)), Some((row, ys))) = (column, &rows[y]) else {
                    return background;
                };
                let Some(&number) = numbers.get(&(row * self.columns + column)).filter(|_| *column < self.columns) else {
                    return background;
                };
                let mut light = [0.0f32; 3];
                for &(y, height) in ys {
                    for &(x, width) in xs {
                        for (light, value) in light.iter_mut().zip(tiles[number][place(windows[number], x, y)]) {
                            *light += value * height * width;
                        }
                    }
                }
                light.map(|value| from_linear(f64::from(value)))
            });
            pixels.collect::<Vec<_>>()
        });
        pixels.concat()
    }

    /// The pixels of a picture of `size` that show the `length` addresses from `address` and have a neighbor that doesn't,
    /// and the ones that would be next if they were taken away. Either are left out if nothing would remain inside of
    /// them.
    pub fn outline(&self, camera: Camera, size: Size, address: Address, length: u64) -> [Vec<(u32, u32)>; 2] {
        // How many pixels around the picture count too, so that its own edge isn't taken for one of the addresses'.
        const MARGIN: i64 = 2;
        let square_size = self.square_size(camera.zoom);
        let squares = self.squares(camera.zoom);
        let (left, top) = self.origin(camera, size);
        let outer = i64::from(self.outer_side(camera.zoom));
        let width = i64::from(size.0) + 2 * MARGIN;
        let height = i64::from(size.1) + 2 * MARGIN;
        // For each pixel of the picture and its margin, whether it shows the addresses.
        let mut covered = vec![false; (width * height) as usize];
        let mut done = 0;
        while done < length {
            // A range can go on in the next tile.
            let Some((index, tile, offset)) = self.tile_of(address.after(done)) else {
                break;
            };
            let end = (offset + length - done).min(tile.skipped + tile.length);
            let corner = ((index % self.columns) as i64 * outer - left, (index / self.columns) as i64 * outer - top);
            if corner.0 < i64::from(size.0) + MARGIN && corner.1 < i64::from(size.1) + MARGIN && corner.0 + outer > -MARGIN && corner.1 + outer > -MARGIN {
                for square in offset / square_size..=(end - 1) / square_size {
                    let (x, y) = hilbert(square, squares);
                    let columns = self.pixels_along(x, camera.zoom);
                    let rows = self.pixels_along(y, camera.zoom);
                    let first = (corner.0 + columns.start + MARGIN).clamp(0, width);
                    let end = (corner.0 + columns.end + MARGIN).clamp(0, width);
                    for row in (corner.1 + rows.start + MARGIN).max(0)..(corner.1 + rows.end + MARGIN).min(height) {
                        covered[(row * width + first) as usize..(row * width + end) as usize].fill(true);
                    }
                }
            }
            done += end - offset;
        }
        [(); 2].map(|()| {
            let is_covered = |x: i64, y: i64| (0..width).contains(&x) && (0..height).contains(&y) && covered[(y * width + x) as usize];
            let is_edge = |&(x, y): &(i64, i64)| is_covered(x, y) && [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)].iter().any(|&(x, y)| !is_covered(x, y));
            let mut edge: Vec<(i64, i64)> = (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).filter(is_edge).collect();
            for &(x, y) in &edge {
                covered[(y * width + x) as usize] = false;
            }
            if !covered.contains(&true) {
                edge.clear();
            }
            let shown = edge.into_iter().map(|(x, y)| (x - MARGIN, y - MARGIN)).filter(|&(x, y)| (0..i64::from(size.0)).contains(&x) && (0..i64::from(size.1)).contains(&y));
            shown.map(|(x, y)| (x as u32, y as u32)).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coloring::{Coloring, FREE, Subject, paint};
    use crate::format::{Chunk, DeviceItem, Flags, Uuid};
    use crate::model::{Checksums, Content, Data, Extent, Group};

    #[test]
    fn the_curve_visits_each_square_once_without_a_jump() {
        for side in [1, 2, 4, 32] {
            let squares: Vec<_> = (0..u64::from(side * side)).map(|index| hilbert(index, side)).collect();
            assert_eq!(squares[0], (0, 0));
            assert_eq!(squares.last(), Some(&(side - 1, 0)));
            for pair in squares.windows(2) {
                assert_eq!(pair[0].0.abs_diff(pair[1].0) + pair[0].1.abs_diff(pair[1].1), 1);
            }
            for (index, &(x, y)) in squares.iter().enumerate() {
                assert_eq!(hilbert_index(x, y, side), index as u64);
            }
        }
    }

    #[test]
    fn zooming_in_splits_each_square_in_place() {
        for index in 0..64 * 64 {
            let (x, y) = hilbert(index, 64);
            assert_eq!(hilbert(index / 4, 32), (x / 2, y / 2));
        }
    }

    /// A scan of three devices with 64 MiB each. One chunk has the profile `profile` (a bit of `Flags`), a part of
    /// 16 MiB on each of the first `count` devices, and an extent in every second 1 MiB.
    fn example(profile: u64, count: u64) -> Scan {
        let devices = [1, 2, 3].map(|id| DeviceItem { id, size: 64 << 20, uuid: Uuid([id as u8; 16]) });
        let chunk = [16 << 20, 32 << 20, 48 << 20].into_iter().find_map(|length| {
            let chunk = Chunk::new(length, Flags(Flags::DATA | profile), (1..=count).map(|id| (id, id * (5 << 20))).collect())?;
            (chunk.part_length() == 16 << 20).then_some(chunk)
        }).expect("a length fits");
        let extents = (0..chunk.length >> 20).step_by(2).map(|start| Extent {
            start: (start << 8) as u32,
            length: 256,
            generation: 7,
            references: 1,
            owner: 0,
            content: Content::Data(Data { checksums: Checksums::All, ..Data::default() }),
        });
        let free = (1..chunk.length >> 20).step_by(2).map(|start| ((start << 8) as u32, 256));
        let group = Group { start: 1 << 30, used: chunk.length / 2, extents: extents.collect(), free: free.collect(), chunk };
        Scan {
            time: 1000,
            fsid: Uuid::default(),
            label: String::new(),
            generation: 7,
            sector_size: 4096,
            node_size: 16384,
            checksum_type: 0,
            devices: devices.to_vec(),
            groups: vec![group],
            owners: vec![0],
            trees: Vec::new(),
            anatomy: Vec::new(),
            clock: Vec::new(),
        }
    }

    #[test]
    fn a_place_is_where_its_address_is_found() {
        for (profile, count) in [(1 << 3, 3), (1 << 4, 2), (1 << 7, 3)] {
            let scan = example(profile, count);
            for space in [Space::Devices, Space::Logical] {
                let size = (150, 97);
                let layout = Layout::new(&Frame::new([&scan]), &scan, space, size);
                let mut camera = layout.whole();
                for _ in 0..=layout.closest() {
                    for pixel in (0..size.0 * size.1).step_by(7).map(|index| (index % size.0, index / size.0)) {
                        let Some((address, length)) = layout.addresses_at(camera, size, pixel) else {
                            continue;
                        };
                        assert_eq!(length, layout.square_size(camera.zoom).min(length));
                        let point = layout.find(address).expect("the address is on the map");
                        let (x, y) = layout.pixels_of(camera, size, point).expect("the address is in the picture");
                        // The line beside a tile counts as the tile's last square.
                        let is_in = |range: Range<i64>, pixel: u32| (range.start..=range.end).contains(&i64::from(pixel));
                        assert!(is_in(x.clone(), pixel.0) && is_in(y.clone(), pixel.1), "{pixel:?} has {address:?}, which is at {x:?} {y:?} (zoom {})", camera.zoom);
                    }
                    camera = layout.zoomed(camera, size, (40, 30), true);
                }
            }
        }
    }

    #[test]
    fn zooming_keeps_what_is_under_the_mouse() {
        let scan = example(1 << 4, 2);
        let size = (300, 200);
        let layout = Layout::new(&Frame::new([&scan]), &scan, Space::Devices, size);
        let pixel = (77, 58);
        let mut camera = layout.whole();
        for _ in 0..4 {
            camera = layout.zoomed(camera, size, pixel, true);
            let (address, _) = layout.addresses_at(camera, size, pixel).expect("an address is there");
            // Where it was when the whole map was shown, or beside that, because a picture begins with a whole pixel.
            let point = layout.find(address).expect("the address is on the map");
            let (x, y) = layout.pixels_of(layout.whole(), size, point).expect("the whole map is shown");
            assert!(x.start.abs_diff(77) <= 1 && y.start.abs_diff(58) <= 1, "{address:?} was at {x:?} {y:?}");
        }
        // And all the way out again shows all of it.
        for _ in 0..4 {
            camera = layout.zoomed(camera, size, pixel, false);
        }
        assert_eq!(camera, layout.whole());
    }

    #[test]
    fn every_byte_of_the_devices_has_a_class() {
        // The last is RAID5 on two devices, with one part for data in each row.
        for (profile, count) in [(1 << 3, 3), (1 << 4, 2), (1 << 7, 3), (1 << 7, 2)] {
            let scan = example(profile, count);
            let painting = paint(Coloring::Kind, Subject { scan: &scan, previous: None, usage: 50 });
            let layout = Layout::new(&Frame::new([&scan]), &scan, Space::Devices, (100, 100));
            // In pieces of a sector, a stripe and a bit, and all at once: the sums are the same.
            for piece in [4096, 200 << 10, 64 << 20] {
                let mut sums = vec![0; painting.classes.len()];
                for device in 1..=3 {
                    for start in (0..64 << 20).step_by(piece) {
                        layout.classes_at(&scan, &painting, Address::Device(device, start as u64), piece.min((64 << 20) - start) as u64, |class, bytes| sums[usize::from(class)] += bytes);
                    }
                }
                // A piece with many stripes is scaled, and each of its classes rounded down.
                assert!((3 * (64 << 20) - sums.iter().sum::<u64>()) < 100, "profile {profile} on {count}, pieces of {piece}");
                assert!(sums[usize::from(PARITY)].abs_diff(if profile == 1 << 7 { 16 << 20 } else { 0 }) < 100);
                assert_eq!(sums[usize::from(SUPERBLOCK)], 3 << 20);
            }
        }
    }

    #[test]
    fn every_address_keeps_its_place_in_another_scan() {
        let before = example(1 << 3, 3);
        let mut after = example(1 << 3, 3);
        // The chunk is replaced by one that is elsewhere, and a device grew.
        after.groups[0].start += after.groups[0].chunk.length;
        after.groups[0].chunk.stripes.iter_mut().for_each(|stripe| stripe.1 += 3 << 20);
        after.devices[0].size *= 2;
        let frame = Frame::new([&before, &after]);
        for (space, address) in [(Space::Devices, Address::Device(2, 12 << 20)), (Space::Logical, Address::Logical(1 << 30)), (Space::Logical, Address::Logical(after.groups[0].start))] {
            let [first, second] = [&before, &after].map(|scan| Layout::new(&frame, scan, space, (150, 97)));
            assert_eq!(first.whole(), second.whole());
            assert!(first.find(address).is_some());
            assert_eq!(first.find(address), second.find(address));
        }
    }

    #[test]
    fn chunks_that_took_the_place_of_a_longer_one_have_their_own_tiles() {
        let before = example(1 << 4, 2);
        let mut after = example(1 << 4, 2);
        // One of 16 MiB was at 1 GiB, and now two are there of 4 and 8 MiB.
        let short = |start: u64, length: u64| Group { start, chunk: Chunk::new(length, Flags(Flags::DATA), vec![(1, start)]).expect("the length fits"), used: 0, extents: Vec::new(), free: vec![(0, (length >> 12) as u32)] };
        after.groups = vec![short(1 << 30, 4 << 20), short((1 << 30) + (4 << 20), 8 << 20)];
        let frame = Frame::new([&before, &after]);
        assert_eq!(frame.ranges, [(1 << 30, 4 << 20), ((1 << 30) + (4 << 20), 12 << 20)]);
        let painting = paint(Coloring::Kind, Subject { scan: &after, previous: None, usage: 50 });
        let layout = Layout::new(&frame, &after, Space::Logical, (100, 100));
        let mut sums = vec![0; painting.classes.len()];
        for &(start, length) in &frame.ranges {
            layout.classes_at(&after, &painting, Address::Logical(start), length, |class, bytes| sums[usize::from(class)] += bytes);
        }
        assert_eq!((sums[usize::from(FREE)], sums[usize::from(NO_CHUNK)]), (12 << 20, 4 << 20));
    }

    #[test]
    fn a_part_of_the_map_looks_the_same_in_a_smaller_picture() {
        let scan = example(1 << 3, 3);
        let painting = paint(Coloring::Kind, Subject { scan: &scan, previous: None, usage: 50 });
        let size = (300, 200);
        let layout = Layout::new(&Frame::new([&scan]), &scan, Space::Devices, size);
        let mut camera = layout.whole();
        for _ in 0..=layout.closest() {
            let whole = layout.draw(&scan, &painting, camera, size, [1, 2, 3]);
            // The same middle, with less around it.
            let small = (100, 60);
            let part = layout.draw(&scan, &painting, camera, small, [1, 2, 3]);
            let [origin, small_origin] = [size, small].map(|size| layout.origin(camera, size));
            let left = (small_origin.0 - origin.0) as usize;
            let top = (small_origin.1 - origin.1) as usize;
            for (y, row) in part.chunks(100).enumerate() {
                assert_eq!(row, &whole[(top + y) * 300 + left..][..100], "row {y} at zoom {}", camera.zoom);
            }
            camera = layout.zoomed(camera, size, (150, 100), true);
        }
    }

    #[test]
    fn an_outline_is_around_its_addresses() {
        let scan = example(1 << 3, 3);
        let size = (300, 200);
        let layout = Layout::new(&Frame::new([&scan]), &scan, Space::Logical, size);
        let group = &scan.groups[0];
        let start = group.start + (3 << 20);
        let end = group.start + (9 << 20);
        let mut camera = layout.whole();
        for _ in 0..=layout.closest() {
            let is_in = |(x, y): (u32, u32)| matches!(layout.addresses_at(camera, size, (x, y)), Some((Address::Logical(address), length)) if address < end && address + length > start);
            let [edge, inside] = layout.outline(camera, size, Address::Logical(start), end - start);
            assert!(edge.iter().chain(&inside).all(|&pixel| is_in(pixel)));
            // Every pixel with a neighbor that shows other addresses.
            let is_edge = |(x, y): (u32, u32)| is_in((x, y)) && [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)].into_iter().any(|(x, y)| x < size.0 && y < size.1 && !is_in((x, y)));
            let expected = (0..size.1).flat_map(|y| (0..size.0).map(move |x| (x, y))).filter(|&pixel| is_edge(pixel)).count();
            assert!(edge.is_empty() || edge.len() >= expected, "zoom {}: {} {expected}", camera.zoom, edge.len());
            assert!(!edge.is_empty() || expected < 20);
            camera = layout.zoomed(camera, size, (150, 100), true);
        }
    }

    #[test]
    fn tiles_stay_as_they_are_when_scans_are_added() {
        let scan = example(1 << 3, 3);
        let layout = |scans: usize| Layout::new(&Frame::new(vec![&scan; scans]), &scan, Space::Devices, (300, 200));
        assert_eq!(layout(1).tile_size, layout(50).tile_size);
    }

    #[test]
    fn a_map_can_have_fewer_rows_than_devices() {
        let scan = example(1 << 3, 3);
        let layout = Layout::new(&Frame::new([&scan]), &scan, Space::Devices, (40, 1));
        assert!(layout.tile_size < 1 << 40);
        let painting = paint(Coloring::Kind, Subject { scan: &scan, previous: None, usage: 50 });
        assert_eq!(layout.draw(&scan, &painting, layout.whole(), (40, 1), [1, 2, 3]).len(), 40);
    }

    #[test]
    fn an_average_is_of_light() {
        assert_eq!(from_linear((to_linear(0) + to_linear(255)) / 2.0), 188);
        assert!((0..=255).all(|value| from_linear(to_linear(value)) == value));
    }
}
