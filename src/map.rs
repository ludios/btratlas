//! The map: which address is where on it, at every zoom, and what color it has there.

use crate::coloring::{Color, NO_CHUNK, NOT_READ, PARITY, Painting, SUPERBLOCK};
use crate::format::{RESERVED, STRIPE, SUPERBLOCKS};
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
    /// On the device with this index in `Scan::devices`.
    Device(usize, u64),
    Logical(u64),
}

impl Address {
    /// The address `bytes` after this one.
    fn after(self, bytes: u64) -> Address {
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
    let (mut x, mut y) = (0, 0);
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
        index += u64::from(size) * u64::from(size) * u64::from(3 * right ^ down);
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

/// Part of a device that a chunk has.
#[derive(Clone, Copy, Debug)]
struct Part {
    /// Its index in `Scan::groups`, and which of the chunk's stripes it is.
    group: usize,
    stripe: usize,
    start: u64,
    length: u64,
}

/// How the addresses of a space are laid out in tiles, for a map of a given size.
pub struct Layout {
    pub space: Space,
    /// In rows, from the top left; None where a row has no more tiles.
    tiles: Vec<Option<Tile>>,
    /// How many tiles a row has.
    columns: usize,
    /// How many bytes a tile has: the scan's sector size times a power of 4.
    tile_size: u64,
    sector_size: u64,
    /// How many pixels wide and high a tile is when the whole map is shown.
    side: u32,
    /// The parts of chunks on each of `Scan::devices`, in the order of their addresses.
    parts: Vec<Vec<Part>>,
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

/// The number of columns, and the side of the square tiles, with which the tiles are the largest:
/// `counts` is how many tiles there are in each part of the map that begins a new row.
fn fit(counts: &[usize], size: Size) -> (usize, u32) {
    let most = counts.iter().copied().max().unwrap_or(1).max(1);
    let side = |columns: usize| {
        let rows: usize = counts.iter().map(|count| count.div_ceil(columns)).sum();
        (size.0 / columns as u32).min(size.1 / rows.max(1) as u32)
    };
    (1..=most.min(size.0.max(1) as usize)).map(|columns| (columns, side(columns))).max_by_key(|&(columns, side)| (side, std::cmp::Reverse(columns))).unwrap_or((1, 0))
}

impl Layout {
    /// Lay out `space` of `scan` on a map of `size`. `chunks` are the logical addresses and lengths
    /// of chunks that get a tile in the logical space, though the scan may not have them.
    pub fn new(scan: &Scan, space: Space, size: Size, chunks: &BTreeMap<u64, u64>) -> Layout {
        let sector_size = u64::from(scan.sector_size);
        let mut parts: Vec<Vec<Part>> = scan.devices.iter().map(|_| Vec::new()).collect();
        for (group, chunk) in scan.groups.iter().map(|group| &group.chunk).enumerate() {
            for (stripe, &(id, start)) in chunk.stripes.iter().enumerate() {
                if let Some(device) = scan.devices.iter().position(|device| device.id == id) {
                    parts[device].push(Part { group, stripe, start, length: chunk.part_length() });
                }
            }
        }
        parts.iter_mut().for_each(|parts| parts.sort_unstable_by_key(|part| part.start));

        let lengths = match space {
            Space::Devices => parts.iter().flatten().map(|part| part.length).collect(),
            Space::Logical => chunks.values().copied().collect(),
        };
        let typical = typical(lengths);
        let mut tile_size = sector_size;
        while tile_size * 4 <= typical {
            tile_size *= 4;
        }
        loop {
            let tiles = match space {
                Space::Devices => device_tiles(scan, &parts, tile_size),
                Space::Logical => vec![logical_tiles(chunks, tile_size)],
            };
            let (columns, side) = fit(&tiles.iter().map(Vec::len).collect::<Vec<_>>(), size);
            if side == 0 && space == Space::Devices && tile_size < 1 << 60 {
                // There are more tiles than pixels.
                tile_size *= 4;
                continue;
            }
            let mut rows = Vec::new();
            for tiles in tiles {
                rows.extend(tiles.into_iter().map(Some));
                rows.resize(rows.len().next_multiple_of(columns), None);
            }
            return Layout { space, tiles: rows, columns, tile_size, sector_size, side: side.max(1), parts };
        }
    }

    fn rows(&self) -> usize {
        self.tiles.len() / self.columns
    }

    /// The camera that shows the whole map.
    pub fn whole(&self) -> Camera {
        Camera { zoom: 0, center: (self.columns as f64 / 2.0, self.rows() as f64 / 2.0) }
    }

    /// How many squares wide and high a tile is at the zoom `zoom`: as many as there are pixels, up to
    /// one for each sector, but a power of two.
    fn squares(&self, zoom: u32) -> u32 {
        let most = 1 << ((self.tile_size / self.sector_size).trailing_zeros() / 2);
        let pixels = self.inner_side(zoom);
        (1 << pixels.ilog2()).min(most)
    }

    /// How many bytes a square has at the zoom `zoom`.
    pub fn square_size(&self, zoom: u32) -> u64 {
        self.tile_size / u64::from(self.squares(zoom)).pow(2)
    }

    pub fn tile_size(&self) -> u64 {
        self.tile_size
    }

    /// The closest zoom: a sector is 16 pixels wide or more.
    pub fn closest(&self) -> u32 {
        (0..32).find(|&zoom| self.square_size(zoom) == self.sector_size && self.inner_side(zoom) / self.squares(zoom) >= 16).unwrap_or(0)
    }

    /// How many pixels wide and high a tile is at the zoom `zoom`, with the line that sets it apart from
    /// the next, which it only has if it is large enough; and without the line.
    fn outer_side(&self, zoom: u32) -> u32 {
        self.side << zoom
    }

    fn inner_side(&self, zoom: u32) -> u32 {
        let side = self.outer_side(zoom);
        if side >= 12 { side - 1 } else { side }
    }

    /// Which pixel of the whole map, as `camera` enlarges it, is the first of a picture of `size`:
    /// so that the camera's center is in the middle, but no more than needed is empty.
    fn origin(&self, camera: Camera, size: Size) -> (i64, i64) {
        let along = |center: f64, tiles: usize, pixels: u32| {
            let side = f64::from(self.outer_side(camera.zoom));
            let hidden = (tiles as f64 * side - f64::from(pixels)).max(0.0);
            (center * side - f64::from(pixels) / 2.0).clamp(0.0, hidden) as i64
        };
        (along(camera.center.0, self.columns, size.0), along(camera.center.1, self.rows(), size.1))
    }

    /// Bring the center of `camera` to where it is no further from the middle of the map than it looks
    /// in a picture of `size`.
    pub fn settle(&self, camera: Camera, size: Size) -> Camera {
        let side = f64::from(self.outer_side(camera.zoom));
        let origin = self.origin(camera, size);
        let along = |center: f64, tiles: usize, pixels: u32, origin: i64| {
            if tiles as f64 * side <= f64::from(pixels) { tiles as f64 / 2.0 } else { center.clamp(origin as f64 / side, (origin as f64 + f64::from(pixels)) / side) }
        };
        let middle = |origin: i64, pixels: u32| (origin as f64 + f64::from(pixels) / 2.0) / side;
        let center = (along(middle(origin.0, size.0), self.columns, size.0, origin.0), along(middle(origin.1, size.1), self.rows(), size.1, origin.1));
        Camera { center, ..camera }
    }

    /// The camera after making everything twice as large (`is_closer`) or half as large, so that
    /// what is at the pixel `pixel` of a picture of `size` stays there, as far as possible.
    pub fn zoomed(&self, camera: Camera, size: Size, pixel: (u32, u32), is_closer: bool) -> Camera {
        let zoom = if is_closer { (camera.zoom + 1).min(self.closest()) } else { camera.zoom.saturating_sub(1) };
        let point = self.point(camera, size, pixel);
        let side = f64::from(self.outer_side(zoom));
        let along = |point: f64, pixel: u32, pixels: u32| point + (f64::from(pixels) / 2.0 - f64::from(pixel)) / side;
        self.settle(Camera { zoom, center: (along(point.0, pixel.0, size.0), along(point.1, pixel.1, size.1)) }, size)
    }

    /// The camera after moving the picture's content by `pixels` to the left and up.
    pub fn moved(&self, camera: Camera, size: Size, pixels: (i64, i64)) -> Camera {
        let side = f64::from(self.outer_side(camera.zoom));
        let center = (camera.center.0 + pixels.0 as f64 / side, camera.center.1 + pixels.1 as f64 / side);
        self.settle(Camera { center, ..camera }, size)
    }

    /// The point of the map at the pixel `pixel` of a picture of `size`, in tiles from the top left.
    fn point(&self, camera: Camera, size: Size, pixel: (u32, u32)) -> (f64, f64) {
        let origin = self.origin(camera, size);
        let side = f64::from(self.outer_side(camera.zoom));
        ((origin.0 as f64 + f64::from(pixel.0) + 0.5) / side, (origin.1 as f64 + f64::from(pixel.1) + 0.5) / side)
    }

    /// The addresses of the square at the pixel `pixel` of a picture of `size`: the first, and how many
    /// bytes there are. None if there are no addresses.
    pub fn addresses_at(&self, camera: Camera, size: Size, pixel: (u32, u32)) -> Option<(Address, u64)> {
        let origin = self.origin(camera, size);
        let outer = i64::from(self.outer_side(camera.zoom));
        let (x, y) = (origin.0 + i64::from(pixel.0), origin.1 + i64::from(pixel.1));
        let (column, row) = ((x / outer) as usize, (y / outer) as usize);
        if column >= self.columns {
            return None;
        }
        let tile = (*self.tiles.get(row * self.columns + column)?)?;
        let squares = self.squares(camera.zoom);
        // The line beside a tile counts as its last squares.
        let inner = i64::from(self.inner_side(camera.zoom));
        let along = |pixel: i64| ((pixel % outer).min(inner - 1) * i64::from(squares) / inner) as u32;
        self.addresses_of(&tile, hilbert_index(along(x), along(y), squares), squares)
    }

    /// The addresses of the square number `index` of `tile`, if it has `squares` by `squares`.
    fn addresses_of(&self, tile: &Tile, index: u64, squares: u32) -> Option<(Address, u64)> {
        let size = self.tile_size / u64::from(squares).pow(2);
        let first = (index * size).max(tile.skipped);
        let end = ((index + 1) * size).min(tile.skipped + tile.length);
        (first < end).then(|| (tile.start.after(first - tile.skipped), end - first))
    }

    /// Where `address` is on the map, in tiles from the top left: the middle of its sector.
    pub fn find(&self, address: Address) -> Option<(f64, f64)> {
        let (index, offset) = self.tiles.iter().enumerate().find_map(|(index, tile)| {
            let tile = tile.as_ref()?;
            let offset = match (tile.start, address) {
                (Address::Device(device, start), Address::Device(wanted, address)) if device == wanted => address.checked_sub(start)?,
                (Address::Logical(start), Address::Logical(address)) => address.checked_sub(start)?,
                _ => return None,
            };
            (offset < tile.length).then_some((index, offset + tile.skipped))
        })?;
        let sectors = 1 << ((self.tile_size / self.sector_size).trailing_zeros() / 2);
        let (x, y) = hilbert(offset / self.sector_size, sectors);
        let along = |tile: usize, sector: u32| tile as f64 + (f64::from(sector) + 0.5) / f64::from(sectors);
        Some((along(index % self.columns, x), along(index / self.columns, y)))
    }

    /// Which pixels of a picture of `size` show the point `point` of the map: those of its square. None if
    /// it isn't in the picture.
    pub fn pixels_of(&self, camera: Camera, size: Size, point: (f64, f64)) -> Option<(Range<i64>, Range<i64>)> {
        let origin = self.origin(camera, size);
        let squares = f64::from(self.squares(camera.zoom));
        let outer = i64::from(self.outer_side(camera.zoom));
        let inner = f64::from(self.inner_side(camera.zoom));
        let along = |point: f64, origin: i64| {
            let square = (point.fract() * squares).floor();
            let start = point.floor() as i64 * outer - origin;
            start + (square / squares * inner).ceil() as i64..start + ((square + 1.0) / squares * inner).ceil() as i64
        };
        let (x, y) = (along(point.0, origin.0), along(point.1, origin.1));
        (x.end > 0 && y.end > 0 && x.start < i64::from(size.0) && y.start < i64::from(size.1)).then_some((x, y))
    }

    /// Call `each` with the classes that `length` bytes from `address` have in `painting` of `scan`,
    /// each with a number of bytes.
    pub fn classes_at(&self, scan: &Scan, painting: &Painting, address: Address, length: u64, mut each: impl FnMut(u8, u64)) {
        match address {
            Address::Logical(address) => {
                let index = scan.groups.partition_point(|group| group.start <= address).checked_sub(1);
                match index.filter(|&index| address - scan.groups[index].start < scan.groups[index].chunk.length) {
                    Some(index) => classes_in(scan, painting, index, address - scan.groups[index].start, length, &mut each),
                    None => each(NO_CHUNK, length),
                }
            }
            Address::Device(device, address) => self.classes_on(scan, painting, device, address..address + length, &mut each),
        }
    }

    /// Like `classes_at`, for the range `range` of the device with the index `device`.
    fn classes_on(&self, scan: &Scan, painting: &Painting, device: usize, range: Range<u64>, each: &mut impl FnMut(u8, u64)) {
        // What btrfs keeps for itself: a chunk can be there too, but doesn't use the place.
        let kept = std::iter::once(0..RESERVED).chain(SUPERBLOCKS.into_iter().filter(|&start| start >= RESERVED).map(|start| start..start + STRIPE));
        let mut start = range.start;
        for kept in kept {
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
    fn chunks_on(&self, scan: &Scan, painting: &Painting, device: usize, range: Range<u64>, each: &mut impl FnMut(u8, u64)) {
        let parts = &self.parts[device];
        let mut start = range.start;
        let first = parts.partition_point(|part| part.start + part.length <= range.start);
        for part in parts[first..].iter().take_while(|part| part.start < range.end) {
            if part.start > start {
                each(NO_CHUNK, part.start - start);
                start = part.start;
            }
            let end = range.end.min(part.start + part.length);
            let chunk = &scan.groups[part.group].chunk;
            let (width, count) = (chunk.width(), chunk.stripes.len() as u64);
            if width == 1 {
                classes_in(scan, painting, part.group, start - part.start, end - start, each);
                start = end;
            } else if end - start > 16 * STRIPE {
                // So many stripes that their classes are about those of the rows of stripes that they
                // are in.
                let parity = (end - start) * chunk.parities() as u64 / count;
                let row = |address: u64| (address - part.start) / STRIPE * STRIPE * width;
                let bytes = row(end) - row(start);
                classes_in(scan, painting, part.group, row(start), bytes, &mut |class, amount| {
                    each(class, (amount as f64 / bytes as f64 * (end - start - parity) as f64) as u64);
                });
                each(PARITY, parity);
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
                let parts = self.parts.get(device)?;
                let part = parts[..parts.partition_point(|part| part.start <= address)].last()?;
                let group = &scan.groups[part.group];
                let offset = (address - part.start < part.length).then(|| group.chunk.logical(part.stripe, address - part.start))??;
                Some(group.start + offset)
            }
        }
    }

    /// The picture of `size` that `camera` shows of `painting`, which is of `scan`: its pixels, in rows
    /// from the top left. `background` is the color of what has no addresses.
    pub fn draw(&self, scan: &Scan, painting: &Painting, camera: Camera, size: Size, background: Color) -> Vec<Color> {
        let colors: Vec<[f64; 3]> = painting.classes.iter().map(|class| class.color.map(to_linear)).collect();
        let (left, top) = self.origin(camera, size);
        let outer = i64::from(self.outer_side(camera.zoom));
        let inner = i64::from(self.inner_side(camera.zoom));
        let squares = self.squares(camera.zoom);
        // The column or row of a tile's squares that the pixel `pixel` of the tile shows.
        let square_at = |pixel: i64| (pixel * i64::from(squares) / inner) as u32;

        let visible = |tile: &(usize, &Option<Tile>)| {
            let (x, y) = ((tile.0 % self.columns) as i64 * outer - left, (tile.0 / self.columns) as i64 * outer - top);
            tile.1.is_some() && x + inner > 0 && y + inner > 0 && x < i64::from(size.0) && y < i64::from(size.1)
        };
        let shown: Vec<(usize, &Option<Tile>)> = self.tiles.iter().enumerate().filter(visible).collect();
        // The work is split evenly, though there may be a single tile.
        let per_tile = u64::from(squares).pow(2);
        let piece = per_tile.min(4096);
        let pieces = per_tile / piece;
        let drawn = parallel::map(shown.len() * pieces as usize, None, || (), |_, number| {
            let (index, tile) = shown[number / pieces as usize];
            let tile = tile.as_ref().expect("only those that are there are shown");
            let corner = ((index % self.columns) as i64 * outer - left, (index / self.columns) as i64 * outer - top);
            // The first and the last square that is in the picture.
            let along = |corner: i64, pixels: u32| (square_at((-corner).max(0)), square_at((i64::from(pixels) - 1 - corner).min(inner - 1)));
            let (columns, rows) = (along(corner.0, size.0), along(corner.1, size.1));
            let mut found = Vec::new();
            let first = number as u64 % pieces * piece;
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
                found.push((x, y, sum.map(|value| from_linear(value / bytes.max(1) as f64))));
            }
            (number / pieces as usize, found)
        });
        let mut tiles: Vec<Vec<Color>> = vec![vec![background; per_tile as usize]; shown.len()];
        for (tile, found) in drawn {
            for (x, y, color) in found {
                tiles[tile][y as usize * squares as usize + x as usize] = color;
            }
        }
        let numbers: HashMap<usize, usize> = shown.iter().enumerate().map(|(number, &(index, _))| (index, number)).collect();

        let mut pixels = Vec::with_capacity(size.0 as usize * size.1 as usize);
        for y in 0..i64::from(size.1) {
            for x in 0..i64::from(size.0) {
                let (column, in_column) = ((x + left) / outer, (x + left) % outer);
                let (row, in_row) = ((y + top) / outer, (y + top) % outer);
                let is_tile = (column as usize) < self.columns && in_column < inner && in_row < inner;
                let number = if is_tile { numbers.get(&(row as usize * self.columns + column as usize)) } else { None };
                pixels.push(number.map_or(background, |&number| tiles[number][square_at(in_row) as usize * squares as usize + square_at(in_column) as usize]));
            }
        }
        pixels
    }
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

/// The tiles of each of the scan's devices. `parts` are the chunks' parts on each. Tiles begin where most
/// chunks do.
fn device_tiles(scan: &Scan, parts: &[Vec<Part>], size: u64) -> Vec<Vec<Tile>> {
    let mut tiles = Vec::new();
    for (device, (item, parts)) in scan.devices.iter().zip(parts).enumerate() {
        let mut starts: BTreeMap<u64, u64> = BTreeMap::new();
        for part in parts {
            *starts.entry(part.start % size).or_default() += part.length;
        }
        let origin = starts.into_iter().max_by_key(|&(_, bytes)| bytes).map_or(0, |(start, _)| start);
        let mut own = Vec::new();
        if origin > 0 {
            own.push(Tile { start: Address::Device(device, 0), skipped: size - origin, length: origin.min(item.size) });
        }
        for start in (origin..item.size).step_by(size as usize) {
            own.push(Tile { start: Address::Device(device, start), skipped: 0, length: size.min(item.size - start) });
        }
        tiles.push(own);
    }
    tiles
}

/// The tiles of the logical space: each of `chunks`, by its address and length, begins a new one.
fn logical_tiles(chunks: &BTreeMap<u64, u64>, size: u64) -> Vec<Tile> {
    let tiles = chunks.iter().flat_map(|(&start, &length)| {
        (0..length).step_by(size as usize).map(move |offset| Tile { start: Address::Logical(start + offset), skipped: 0, length: size.min(length - offset) })
    });
    tiles.collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coloring::{Coloring, Subject, paint};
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

    /// A scan of two devices with 64 MiB each. One chunk has the profile `profile` (a bit of `Flags`),
    /// and one extent in each second 1 MiB of it.
    fn example(profile: u64) -> Scan {
        let devices = [1, 2, 3].map(|id| DeviceItem { id, size: 64 << 20, uuid: Uuid([id as u8; 16]) });
        let chunk = [16 << 20, 32 << 20, 48 << 20].into_iter().find_map(|length| {
            let count = if profile == 1 << 4 { 2 } else { 3 };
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

    fn chunks(scan: &Scan) -> BTreeMap<u64, u64> {
        scan.groups.iter().map(|group| (group.start, group.chunk.length)).collect()
    }

    #[test]
    fn a_place_is_where_its_address_is_found() {
        for profile in [1 << 3, 1 << 4, 1 << 7] {
            let scan = example(profile);
            for space in [Space::Devices, Space::Logical] {
                let size = (150, 97);
                let layout = Layout::new(&scan, space, size, &chunks(&scan));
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
        let scan = example(1 << 4);
        let size = (300, 200);
        let layout = Layout::new(&scan, Space::Devices, size, &chunks(&scan));
        let pixel = (77, 58);
        let mut camera = layout.whole();
        let before = layout.addresses_at(camera, size, pixel).expect("an address is there");
        for _ in 0..4 {
            camera = layout.zoomed(camera, size, pixel, true);
            let (address, length) = layout.addresses_at(camera, size, pixel).expect("an address is there");
            let (Address::Device(device, address), Address::Device(old_device, old)) = (address, before.0) else {
                unreachable!("the map is of devices");
            };
            assert_eq!(device, old_device);
            assert!(address >= old && address + length <= old + before.1, "{address} is in {before:?}");
        }
        // And all the way out again shows all of it.
        for _ in 0..4 {
            camera = layout.zoomed(camera, size, pixel, false);
        }
        assert_eq!(camera, layout.whole());
    }

    #[test]
    fn every_byte_of_the_devices_has_a_class() {
        for profile in [1 << 3, 1 << 4, 1 << 7] {
            let scan = example(profile);
            let painting = paint(Coloring::Kind, Subject { scan: &scan, previous: None, usage: 50 });
            let layout = Layout::new(&scan, Space::Devices, (100, 100), &chunks(&scan));
            // In pieces of a sector, a stripe and a bit, and all at once: the sums are the same.
            for piece in [4096, 200 << 10, 64 << 20] {
                let mut sums = vec![0; painting.classes.len()];
                for device in 0..3 {
                    for start in (0..64 << 20).step_by(piece) {
                        layout.classes_at(&scan, &painting, Address::Device(device, start as u64), piece.min((64 << 20) - start) as u64, |class, bytes| sums[usize::from(class)] += bytes);
                    }
                }
                // A piece with many stripes is scaled, and each of its classes rounded down.
                assert!((3 * (64 << 20) - sums.iter().sum::<u64>()) < 100, "profile {profile}, pieces of {piece}");
                assert!(sums[usize::from(PARITY)].abs_diff(if profile == 1 << 7 { 16 << 20 } else { 0 }) < 100);
                assert_eq!(sums[usize::from(SUPERBLOCK)], 3 << 20);
            }
        }
    }

    #[test]
    fn an_average_is_of_light() {
        assert_eq!(from_linear((to_linear(0) + to_linear(255)) / 2.0), 188);
        assert!((0..=255).all(|value| from_linear(to_linear(value)) == value));
    }
}
