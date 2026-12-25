//! Pictures as sixels: the escape sequence with which some terminals draw pixels.

use crate::coloring::Color;
use crate::parallel;
use std::collections::HashMap;

/// How many rows of pixels one character of a sixel sequence stands for: it is one pixel wide.
pub const BAND: usize = 6;

/// How many shades of red, green and blue are told apart when colors are chosen.
const SHADES: usize = 32;

/// The color's number among all that are told apart.
fn shade(color: Color) -> usize {
    color.iter().fold(0, |number, &value| number * SHADES + usize::from(value) * SHADES / 256)
}

/// Similar colors, to be drawn as one.
struct Bin {
    /// Its number (see `shade`).
    shade: usize,
    /// How many pixels have one of its colors, and the sums of their reds, greens and blues.
    count: u64,
    sums: [u64; 3],
}

impl Bin {
    fn mean(&self, part: usize) -> f64 {
        self.sums[part] as f64 / self.count as f64
    }
}

/// Choose up to `most` colors for `pixels`: returns them, and for each shade the number of its color.
/// If the pixels have no more shades than that, each gets the average of its colors, so a color that is
/// alone in its shade is drawn exactly. Otherwise, the shades are split in halves at the median of their
/// widest part until there are enough sets of them (median cut).
fn choose_colors(pixels: &[Color], most: usize) -> (Vec<Color>, Vec<u8>) {
    assert!((1..=255).contains(&most), "colors have a number each in a byte");
    let mut found: HashMap<usize, Bin> = HashMap::new();
    // Neighbors often have the same color.
    for run in pixels.chunk_by(|left, right| left == right) {
        let bin = found.entry(shade(run[0])).or_insert_with_key(|&shade| Bin { shade, count: 0, sums: [0; 3] });
        bin.count += run.len() as u64;
        for (sum, value) in bin.sums.iter_mut().zip(run[0]) {
            *sum += u64::from(value) * run.len() as u64;
        }
    }
    let mut bins: Vec<Bin> = found.into_values().collect();
    bins.sort_unstable_by_key(|bin| bin.shade);
    let mut sets: Vec<&mut [Bin]> = vec![&mut bins];
    while sets.len() < most {
        // Split the set with the most pixels times the square of its width: about what it adds to the error.
        let widest = |set: &[Bin]| {
            let width = |part: usize| {
                let values = || set.iter().map(|bin| bin.mean(part));
                values().fold(0.0, f64::max) - values().fold(255.0, f64::min)
            };
            (0..3).map(|part| (width(part), part)).max_by(|left, right| left.0.total_cmp(&right.0)).expect("a color has parts")
        };
        let score = |set: &[Bin]| if set.len() < 2 { -1.0 } else { widest(set).0.powi(2) * set.iter().map(|bin| bin.count).sum::<u64>() as f64 };
        let (index, best) = sets.iter().map(|set| score(set)).enumerate().max_by(|left, right| left.1.total_cmp(&right.1)).expect("there is a set");
        if best < 0.0 {
            break;
        }
        let set = sets.swap_remove(index);
        let part = widest(set).1;
        set.sort_unstable_by(|left, right| left.mean(part).total_cmp(&right.mean(part)));
        let half = set.iter().map(|bin| bin.count).sum::<u64>() / 2;
        let mut sum = 0;
        let middle = set.iter().take_while(|bin| {
            sum += bin.count;
            sum <= half
        }).count().clamp(1, set.len() - 1);
        let (left, right) = set.split_at_mut(middle);
        sets.push(left);
        sets.push(right);
    }
    let mut numbers = vec![0; SHADES.pow(3)];
    let mut colors = Vec::new();
    for (number, set) in sets.iter().enumerate() {
        let count: u64 = set.iter().map(|bin| bin.count).sum();
        colors.push([0, 1, 2].map(|part| ((set.iter().map(|bin| bin.sums[part]).sum::<u64>() + count / 2) / count.max(1)) as u8));
        for bin in set.iter() {
            numbers[bin.shade] = number as u8;
        }
    }
    (colors, numbers)
}

/// The escape sequence that draws `pixels`, with the top left corner of the first at the terminal's
/// cursor. They are in rows of `columns`, and each is drawn as a square of `side` by `side` of the
/// terminal's pixels. `most` is how many colors it can have, of the 256 or fewer that the terminal
/// has at a time.
pub fn encode(pixels: &[Color], columns: usize, side: usize, most: usize) -> String {
    assert!(columns > 0 && side > 0 && pixels.len().is_multiple_of(columns), "a picture has whole rows of pixels");
    let (colors, numbers) = choose_colors(pixels, most);
    let rows: Vec<&[Color]> = pixels.chunks(columns).collect();
    let height = rows.len() * side;
    // "1;1; says that pixels are as wide as high, and is followed by the picture's size.
    let mut text = format!("\x1bP0;1q\"1;1;{};{height}", columns * side);
    // Color 0 is black, and no pixel has it, because konsole fills with it what is left of the last band.
    // Without a definition of it, tmux sends an invalid one, which breaks color 1.
    for (number, color) in std::iter::once(&[0; 3]).chain(&colors).enumerate() {
        // Sixels take percentages.
        let [red, green, blue] = color.map(|value| (u32::from(value) * 100 + 127) / 255);
        text += &format!("#{number};2;{red};{green};{blue}");
    }
    let bands = parallel::map(height.div_ceil(BAND), None, || vec![0u8; colors.len() * columns], |masks, band| {
        // For each color, and each column, which of the band's rows of the terminal's pixels have it there:
        // the topmost is bit 0.
        masks.fill(0);
        let top = band * BAND;
        for y in top..height.min(top + BAND) {
            for (column, &color) in rows[y / side].iter().enumerate() {
                masks[usize::from(numbers[shade(color)]) * columns + column] |= 1 << (y - top);
            }
        }
        let mut text = String::new();
        for (number, masks) in (1..).zip(masks.chunks(columns)) {
            // What is right of the color's last pixel needn't be sent.
            let Some(last) = masks.iter().rposition(|&mask| mask != 0) else {
                continue;
            };
            text += &format!("#{number}");
            for run in masks[..=last].chunk_by(|left, right| left == right) {
                let pixels = run.len() * side;
                let sixel = char::from(b'?' + run[0]);
                if pixels > 3 {
                    text += &format!("!{pixels}{sixel}");
                } else {
                    text.extend(std::iter::repeat_n(sixel, pixels));
                }
            }
            // Back to the start of the band, for the next color.
            text.push('$');
        }
        text
    });
    // - goes to the start of the next band.
    text += &bands.join("-");
    text += "\x1b\\";
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draw the sixels `text`, as a terminal does: rows of pixels, each with the percentages of its color.
    fn drawn(text: &str) -> Vec<Vec<Option<[u32; 3]>>> {
        let text = text.strip_prefix("\x1bP0;1q\"1;1;").and_then(|text| text.strip_suffix("\x1b\\")).expect("it is a sixel sequence");
        let (size, text) = text.split_at(text.find('#').expect("it has colors"));
        let (width, height) = size.split_once(';').expect("it has a size");
        let (width, height): (usize, usize) = (width.parse().unwrap(), height.parse().unwrap());
        let mut picture = vec![vec![None; width]; height];
        let mut palette = HashMap::new();
        let mut color = 0;
        let mut x = 0;
        let mut top = 0;
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            rest = &rest[1..];
            let mut number = || {
                let end = rest.find(|character: char| !character.is_ascii_digit()).unwrap_or(rest.len());
                let (number, after) = rest.split_at(end);
                rest = after;
                number.parse::<usize>().expect("a number is there")
            };
            let mut draw = |count: usize, sixel: char| {
                let mask = sixel as u8 - b'?';
                for (y, x) in (0..BAND).filter(|bit| mask >> bit & 1 == 1).flat_map(|bit| (x..x + count).map(move |x| (top + bit, x))) {
                    assert_eq!(picture[y][x], None, "each pixel is drawn once");
                    picture[y][x] = Some(palette[&color]);
                }
                x += count;
            };
            match first {
                '#' => {
                    color = number();
                    if rest.starts_with(";2;") {
                        let parts: Vec<u32> = rest[3..].split(|character: char| !character.is_ascii_digit()).take(3).map(|part| part.parse().unwrap()).collect();
                        palette.insert(color, [parts[0], parts[1], parts[2]]);
                        let length = parts.iter().map(|part| part.to_string().len() + 1).sum::<usize>() + 2;
                        rest = &rest[length..];
                    }
                }
                '!' => {
                    let count = number();
                    let sixel = rest.chars().next().unwrap();
                    rest = &rest[1..];
                    draw(count, sixel);
                }
                '$' => x = 0,
                '-' => (x, top) = (0, top + BAND),
                sixel => draw(1, sixel),
            }
        }
        picture
    }

    fn percentages(color: Color) -> Option<[u32; 3]> {
        Some(color.map(|value| (u32::from(value) * 100 + 127) / 255))
    }

    #[test]
    fn a_picture_with_few_colors_is_drawn_exactly_at_every_size() {
        let colors = [[0x18, 0x18, 0x18], [0xfc, 0xfb, 0xed], [0x16, 0x71, 0xd9], [0, 0, 0]];
        let pixels: Vec<Color> = (0..7 * 11).map(|index| colors[index * index % 13 % 4]).collect();
        for side in 1..=8 {
            let picture = drawn(&encode(&pixels, 7, side, 255));
            assert_eq!((picture.len(), picture[0].len()), (11 * side, 7 * side));
            for (y, row) in picture.iter().enumerate() {
                for (x, &pixel) in row.iter().enumerate() {
                    assert_eq!(pixel, percentages(pixels[y / side * 7 + x / side]), "side {side}, at {x} {y}");
                }
            }
        }
    }

    #[test]
    fn many_colors_become_similar_ones() {
        // Every color with steps of 17, in a picture of 64 by 64.
        let pixels: Vec<Color> = (0..4096usize).map(|index| [index % 16, index / 16 % 16, index / 256].map(|value| value as u8 * 17)).collect();
        let picture = drawn(&encode(&pixels, 64, 1, 255));
        let mut used = std::collections::HashSet::new();
        for (index, &pixel) in pixels.iter().enumerate() {
            let shown = picture[index / 64][index % 64].expect("every pixel is drawn");
            used.insert(shown);
            for (shown, wanted) in shown.iter().zip(percentages(pixel).unwrap()) {
                assert!(shown.abs_diff(wanted) <= 15, "{pixel:?} is drawn as {shown:?}");
            }
        }
        assert!((200..=255).contains(&used.len()), "{}", used.len());
    }
}
