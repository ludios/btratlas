//! Lines of text for the terminal, with colors, and with places that can be clicked.

use crate::coloring::Color;
use std::ops::Range;

pub const PLAIN:   &str = "";
pub const BOLD:    &str = "1";
pub const DIM:     &str = "2";
pub const REVERSE: &str = "7";

/// The style of text whose background is `color`.
pub fn on(color: Color) -> String {
    let [red, green, blue] = color;
    format!("48;2;{red};{green};{blue}")
}

/// How many characters wide the terminal shows `character`. Terminals differ for some, but these are the
/// large ranges.
pub fn width_of(character: char) -> usize {
    match character {
        '\u{300}'..='\u{36f}' | '\u{483}'..='\u{489}' | '\u{591}'..='\u{5bd}' | '\u{610}'..='\u{61a}' | '\u{64b}'..='\u{65f}' | '\u{1ab0}'..='\u{1aff}' | '\u{20d0}'..='\u{20ff}' | '\u{fe00}'..='\u{fe0f}' | '\u{fe20}'..='\u{fe2f}' => 0,
        '\u{1100}'..='\u{115f}' | '\u{2e80}'..='\u{303e}' | '\u{3041}'..='\u{a4cf}' | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}' | '\u{fe30}'..='\u{fe6f}' | '\u{ff00}'..='\u{ff60}' | '\u{ffe0}'..='\u{ffe6}' | '\u{1f300}'..='\u{1f64f}' | '\u{1f680}'..='\u{1f6ff}' | '\u{1f900}'..='\u{1f9ff}' | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

/// A line, or a part of one. `A` is what a click can do.
#[derive(Clone, Debug)]
pub struct Row<A> {
    /// Pieces of text, each with its style: the numbers of the escape sequence that sets it.
    pieces: Vec<(String, String)>,
    /// How many characters wide it is, and can be.
    pub width: usize,
    pub limit: usize,
    /// Where a click does something.
    pub spots: Vec<(Range<usize>, A)>,
}

impl<A> Row<A> {
    /// An empty one with room for `limit` characters. What doesn't fit is left out.
    pub fn new(limit: usize) -> Row<A> {
        Row { pieces: Vec::new(), width: 0, limit, spots: Vec::new() }
    }

    /// Add `text`, in the style `style`.
    pub fn put(&mut self, style: &str, text: &str) -> &mut Row<A> {
        let mut fitting = String::new();
        for character in text.chars() {
            let width = width_of(character);
            if self.width + width > self.limit {
                break;
            }
            self.width += width;
            fitting.push(character);
        }
        self.pieces.push((style.to_string(), fitting));
        self
    }

    /// Like `put`, with spaces before `text` so that it is `width` characters wide.
    pub fn right(&mut self, style: &str, width: usize, text: &str) -> &mut Row<A> {
        self.put(style, &format!("{text:>width$}"))
    }

    /// Like `put`, for text on which a click does `action`.
    pub fn button(&mut self, style: &str, text: &str, action: A) -> &mut Row<A> {
        let start = self.width;
        self.put(style, text);
        self.spots.push((start..self.width, action));
        self
    }

    /// Add spaces up to the column `column`.
    pub fn to(&mut self, column: usize) -> &mut Row<A> {
        let missing = column.saturating_sub(self.width);
        self.put(PLAIN, &" ".repeat(missing))
    }

    /// Put `other` after this one.
    pub fn append(&mut self, other: Row<A>) {
        let start = self.width;
        assert!(start + other.width <= self.limit, "there is room for the row");
        self.pieces.extend(other.pieces);
        self.spots.extend(other.spots.into_iter().map(|(range, action)| (range.start + start..range.end + start, action)));
        self.width += other.width;
    }

    /// The text without any style.
    #[cfg(test)]
    pub fn text(&self) -> String {
        self.pieces.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// What to send to the terminal.
    pub fn finish(&self) -> String {
        let mut line = String::new();
        for (style, text) in self.pieces.iter().filter(|(_, text)| !text.is_empty()) {
            if style.is_empty() {
                line += text;
            } else {
                line += &format!("\x1b[{style}m{text}\x1b[m");
            }
        }
        line
    }
}

/// The end of `text`, in up to `width` characters, of which the first is `…` if the start is missing.
pub fn ending(text: &str, width: usize) -> String {
    if text.chars().map(width_of).sum::<usize>() <= width {
        return text.to_string();
    }
    let mut used = 1;
    let fitting = text.char_indices().rev().take_while(|&(_, character)| {
        used += width_of(character);
        used <= width
    });
    let start = fitting.last().map_or(text.len(), |(start, _)| start);
    format!("\u{2026}{}", &text[start..])
}

/// Break `text` into lines of up to `width` characters, at spaces where there are some.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    assert!(width >= 2, "every character fits on a line");
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_inclusive(' ') {
        let length: usize = word.trim_end().chars().map(width_of).sum();
        if used > 0 && used + length > width {
            lines.push(std::mem::take(&mut line).trim_end().to_string());
            used = 0;
        }
        for character in word.chars() {
            if used + width_of(character) > width {
                // A space at the end of a full line is left out.
                if character == ' ' {
                    continue;
                }
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            used += width_of(character);
            line.push(character);
        }
    }
    if !line.is_empty() {
        lines.push(line.trim_end().to_string());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_text_keeps_its_end() {
        assert_eq!(ending("abcdef", 6), "abcdef");
        assert_eq!(ending("abcdef", 5), "\u{2026}cdef");
        // The wide character doesn't fit.
        assert_eq!(ending("ab\u{65e5}ef", 4), "\u{2026}ef");
        assert_eq!(ending("abcdef", 1), "\u{2026}");
    }

    #[test]
    fn a_row_keeps_to_its_width() {
        let mut row = Row::new(10);
        row.put(BOLD, "ab").button(PLAIN, "cdef", 1).right(PLAIN, 3, "g").put(PLAIN, "\u{65e5}\u{672c}");
        // The wide character would end beyond the limit.
        assert_eq!((row.text().as_str(), row.width), ("abcdef  g", 9));
        assert_eq!(row.spots, [(2..6, 1)]);
        assert_eq!(row.finish(), "\x1b[1mab\x1b[mcdef  g");
    }

    #[test]
    fn text_is_wrapped_at_spaces() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("a/very/long/path b", 6), ["a/very", "/long/", "path b"]);
        assert_eq!(wrap("", 7), [""; 0]);
    }
}
