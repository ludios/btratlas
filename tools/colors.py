#!/usr/bin/env python3
"""Search for the colors in src/coloring.rs, and check the ones that are there.

On the map, any two classes of a coloring can touch, so any two of their colors have to look
different, also with protanopia, deuteranopia or tritanopia (Machado, Oliveira and Fernandes, 2009,
at full severity). For each set of classes below, this takes random colors from the range of
lightness, chroma and hue that is given for each class, and keeps the set whose two most similar
colors are the least similar (by their distance in OKLab, times 100). The common classes have the
same colors in every set.

Usage: tools/colors.py SET...  search for colors for these sets, which are named below
       tools/colors.py ramps   print the ramps, whose steps are evenly spaced in lightness
       tools/colors.py check   list the most similar colors of each coloring in src/coloring.rs
"""

import math
import pathlib
import random
import re
import sys

# The classes that every coloring has, and used space that a coloring isn't about.
COMMON = {"NO_CHUNK": 0x181818, "FREE": 0x32424f, "NOT_READ": 0x969995, "PARITY": 0x17007b, "SUPERBLOCK": 0xfcfbed}
PLAIN = 0x5f6786

# For each class, either its color, or the range of lightness, of chroma and of hue in which to search.
SETS = {
    "kind": {
        **COMMON,
        "DATA":            ((0.52, 0.64), (0.12, 0.19), (245, 265)),
        "NO_CHECKSUMS":    ((0.55, 0.85), (0.08, 0.22), (190, 340)),
        "PREALLOCATED":    ((0.80, 0.93), (0.04, 0.12), (180, 270)),
        "FILES_TREES":     ((0.62, 0.76), (0.13, 0.20), (35, 65)),
        "EXTENT_TREE":     ((0.82, 0.92), (0.12, 0.19), (85, 110)),
        "CHECKSUM_TREE":   ((0.45, 0.85), (0.10, 0.22), (130, 165)),
        "OTHER_TREES":     ((0.45, 0.68), (0.16, 0.25), (0, 30)),
    },
    "changes": {
        **COMMON,
        "SAME":            PLAIN,
        "WRITTEN":         ((0.70, 0.90), (0.15, 0.24), (130, 155)),
        "REPLACED":        ((0.75, 0.92), (0.12, 0.19), (70, 105)),
        "FREED":           ((0.48, 0.66), (0.16, 0.25), (10, 35)),
        "MORE_SHARED":     ((0.50, 0.70), (0.12, 0.20), (245, 265)),
        "LESS_SHARED":     ((0.60, 0.85), (0.10, 0.22), (300, 340)),
    },
    "waste": {
        **COMMON,
        "IN_USE":          PLAIN,
        "COPY":            ((0.62, 0.80), (0.13, 0.20), (35, 75)),
        "DEAD":            ((0.50, 0.66), (0.16, 0.25), (350, 380)),
        "ZEROS":           ((0.80, 0.93), (0.08, 0.16), (180, 220)),
    },
    "compression": {
        **COMMON,
        "METADATA":        PLAIN,
        **{f"COMPRESSED_{color:x}": color for color in (0xc9e0fe, 0x88bcfe, 0x3d94fd, 0x3072c1)},
        **{f"SAVING_{color:x}": color for color in (0xffcbae, 0xee7314, 0x99490f)},
        "NOT_SAMPLED":     ((0.35, 0.72), (0.04, 0.13), (60, 170)),
        "PREALLOCATED":    ((0.45, 0.90), (0.08, 0.22), (290, 360)),
    },
    "owners": {
        **COMMON,
        **{f"OWNER_{number}": ((0.45, 0.92), (0.10, 0.22), (hue - 25, hue + 25)) for number, hue in enumerate((255, 50, 160, 95, 350, 300))},
        "OTHERS":          PLAIN,
        "TREES":           ((0.35, 0.95), (0.03, 0.12), (170, 230)),
    },
}

# The hue and the highest chroma of each ramp, its lowest and highest lightness, and its number of steps.
RAMPS = {
    "fullness":   (255, 0.17, 0.47, 0.93, 10),
    "free":       (90, 0.16, 0.50, 0.93, 6),
    "size":       (150, 0.18, 0.55, 0.93, 7),
    "age":        (55, 0.18, 0.50, 0.93, 7),
    "compressed": (255, 0.18, 0.55, 0.90, 4),
    "saving":     (50, 0.18, 0.50, 0.88, 3),
    "entropy":    (315, 0.20, 0.55, 0.93, 7),
    "sharing":    (230, 0.14, 0.50, 0.93, 6),
    "order":      (90, 0.14, 0.50, 0.93, 12),
}

MACHADO = [
    ((0.152286, 1.052583, -0.204868), (0.114503, 0.786281, 0.099216), (-0.003882, -0.048116, 1.051998)),
    ((0.367322, 0.860646, -0.227968), (0.280085, 0.672501, 0.047413), (-0.011820, 0.042940, 0.968881)),
    ((1.255528, -0.076749, -0.178779), (-0.078411, 0.930809, 0.147602), (0.004733, 0.691367, 0.303900)),
]


def to_linear(lightness, chroma, hue):
    """The linear sRGB color with these OKLCH coordinates; its parts can be outside of 0 to 1."""
    a = chroma * math.cos(math.radians(hue))
    b = chroma * math.sin(math.radians(hue))
    l = (lightness + 0.3963377774 * a + 0.2158037573 * b) ** 3
    m = (lightness - 0.1055613458 * a - 0.0638541728 * b) ** 3
    s = (lightness - 0.0894841775 * a - 1.2914855480 * b) ** 3
    return (4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s, -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s, -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s)


def to_oklab(linear):
    """The OKLab coordinates of a linear sRGB color."""
    red, green, blue = (max(0.0, value) for value in linear)
    l = (0.4122214708 * red + 0.5363325363 * green + 0.0514459929 * blue) ** (1 / 3)
    m = (0.2119034982 * red + 0.6806995451 * green + 0.1073969566 * blue) ** (1 / 3)
    s = (0.0883024619 * red + 0.2817188376 * green + 0.6299787005 * blue) ** (1 / 3)
    return (0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s, 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s, 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s)


def to_hex(linear):
    """The sRGB color as #rrggbb."""
    values = [min(1.0, max(0.0, value)) for value in linear]
    return "#" + "".join(f"{round(255 * (12.92 * value if value <= 0.0031308 else 1.055 * value ** (1 / 2.4) - 0.055)):02x}" for value in values)


def see(linear):
    """The linear sRGB color `linear`, and how it looks to each kind of eye."""
    seen = [linear] + [tuple(sum(factor * value for factor, value in zip(row, linear)) for row in matrix) for matrix in MACHADO]
    return linear, [to_oklab(color) for color in seen]


def from_hex(color):
    """Like `see`, for the sRGB color 0xrrggbb."""
    values = [(color >> shift & 255) / 255 for shift in (16, 8, 0)]
    return see(tuple(value / 12.92 if value <= 0.04045 else ((value + 0.055) / 1.055) ** 2.4 for value in values))


def draw(wanted, generator):
    """The color `wanted`, or a random one in its ranges that sRGB has, as `see` returns it."""
    if isinstance(wanted, int):
        return from_hex(wanted)
    while True:
        linear = to_linear(*(generator.uniform(*bounds) for bounds in wanted))
        if all(-0.001 <= value <= 1.001 for value in linear):
            return see(linear)


def similarity(left, right):
    """How far apart two colors look, at worst: 1 is just enough (16 for most eyes, 8 for color-blind ones)."""
    return min(100 * math.dist(a, b) / (16 if index == 0 else 8) for index, (a, b) in enumerate(zip(left[1], right[1])))


def search(classes, generator, starts=12, steps=2500):
    """Colors for `classes`, by random changes of the two colors that are the most similar."""
    best = (0, None)
    # The colors that are searched for come first, so that each pair with one of them has it first.
    names = sorted(classes, key=lambda name: isinstance(classes[name], int))
    count = sum(not isinstance(classes[name], int) for name in names)
    for _ in range(starts):
        colors = {name: draw(classes[name], generator) for name in names}

        def worst():
            return min((similarity(colors[a], colors[b]), a, b) for index, a in enumerate(names[:count]) for b in names[index + 1:])

        now = worst()
        for _ in range(steps):
            name = generator.choice([name for name in now[1:] if name in names[:count]])
            old = colors[name]
            colors[name] = draw(classes[name], generator)
            new = worst()
            if new[0] >= now[0]:
                now = new
            else:
                colors[name] = old
        if now[0] > best[0]:
            best = (now[0], dict(colors), now[1:])
    return best


def check():
    """List the most similar colors of each coloring in src/coloring.rs, but not those of one ramp."""
    source = (pathlib.Path(__file__).parent.parent / "src/coloring.rs").read_text().split("#[cfg(test)]")[0]
    colors = lambda text: [int(color, 16) for color in re.findall(r"0x([0-9a-f]{6})", text)]
    common = colors(source[source.index("const COMMON"):source.index("const OWN")])
    for function in re.split(r"\nfn ", source)[1:]:
        name = function[:function.index("<")] if function.startswith("paint_") else ""
        own = colors(function)
        if not own:
            continue
        ramps = [colors(ramp) for ramp in re.findall(r"\[(0x[^\]]*)\]", function) if name != "paint_owner"]
        own = sorted({*own, PLAIN} if re.search("PLAIN|by_data", function) else set(own))
        pairs = [(a, b) for index, a in enumerate(common + own) for b in (common + own)[index + 1:] if not any(a in ramp and b in ramp for ramp in ramps)]
        worst = sorted((similarity(from_hex(a), from_hex(b)), a, b) for a, b in pairs)
        print(f"{name}: {', '.join(f'{score:.2f} {a:06x} {b:06x}' for score, a, b in worst[:5])}")


def main():
    for title in sys.argv[1:] or ["check"]:
        if title == "check":
            check()
            continue
        if title == "ramps":
            for name, (hue, chroma, lowest, highest, steps) in RAMPS.items():
                colors = []
                for step in range(steps):
                    lightness = lowest + (highest - lowest) * step / (steps - 1)
                    # Less chroma at both ends, where sRGB has less.
                    strength = chroma * (1 - abs(lightness - 0.68) * 1.7)
                    while not all(-0.001 <= value <= 1.001 for value in to_linear(lightness, strength, hue)):
                        strength *= 0.97
                    colors.append(to_hex(to_linear(lightness, strength, hue)))
                print(f"{name}: {' '.join(colors)}")
            continue
        score, colors, pair = search(SETS[title], random.Random(1))
        print(f"{title}: {score:.2f} ({pair[0]} and {pair[1]})")
        for name, color in colors.items():
            print(f"    {name:14} {to_hex(color[0])}")


if __name__ == "__main__":
    main()
