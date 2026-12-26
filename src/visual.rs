//! A static test page for eyeballing colours, attributes and glyph handling.

use std::fmt::Write as _;
use std::io;

use crate::term::Term;

macro_rules! w {
    ($dst:expr, $($arg:tt)*) => {
        write!($dst, $($arg)*).expect("writing to a String cannot fail")
    };
}

/// Converts hue (0..1) to RGB with full saturation and value.
fn hue_to_rgb(h: f64) -> (u8, u8, u8) {
    let h6 = (h.fract() * 6.0).max(0.0);
    let x = (1.0 - (h6 % 2.0 - 1.0).abs()) * 255.0;
    let (r, g, b) = match h6 as u32 {
        0 => (255.0, x, 0.0),
        1 => (x, 255.0, 0.0),
        2 => (0.0, 255.0, x),
        3 => (0.0, x, 255.0),
        4 => (x, 0.0, 255.0),
        _ => (255.0, 0.0, x),
    };
    (r as u8, g as u8, b as u8)
}

fn page(cols: usize) -> String {
    let mut s = String::from(
        "\x1b[0m\x1b[2J\x1b[H\x1b[1mtpbench visual check\x1b[0m  (look for banding, wrong colours, broken glyphs)\r\n\r\n",
    );

    s.push_str("16 colours\r\n");
    for base in [40, 100] {
        for i in 0..8 {
            w!(s, "\x1b[{}m   ", base + i);
        }
        s.push_str("\x1b[0m\r\n");
    }

    s.push_str("256-colour cube and greys\r\n");
    for row in 0..6 {
        for i in 0..36 {
            w!(s, "\x1b[48;5;{}m ", 16 + row * 36 + i);
        }
        s.push_str("\x1b[0m\r\n");
    }
    for i in 232..256 {
        w!(s, "\x1b[48;5;{i}m  ");
    }
    s.push_str("\x1b[0m\r\n");

    s.push_str("True colour: hue sweep / grey ramp / red-green-blue ramps\r\n");
    let w = cols.min(256);
    for kind in 0..5 {
        for x in 0..w {
            let t = x as f64 / w as f64;
            let (r, g, b) = match kind {
                0 => hue_to_rgb(t),
                1 => {
                    let v = (t * 255.0) as u8;
                    (v, v, v)
                }
                2 => ((t * 255.0) as u8, 0, 0),
                3 => (0, (t * 255.0) as u8, 0),
                _ => (0, 0, (t * 255.0) as u8),
            };
            w!(s, "\x1b[48;2;{r};{g};{b}m ");
        }
        s.push_str("\x1b[0m\r\n");
    }

    s.push_str("Attributes: ");
    for (code, name) in [
        (1, "bold"),
        (2, "dim"),
        (3, "italic"),
        (4, "underline"),
        (7, "reverse"),
        (9, "strike"),
        (53, "overline"),
    ] {
        w!(s, "\x1b[{code}m{name}\x1b[0m ");
    }
    s.push_str("\r\nUnderlines: ");
    for (style, name) in [
        (1, "single"),
        (2, "double"),
        (3, "curly"),
        (4, "dotted"),
        (5, "dashed"),
    ] {
        w!(s, "\x1b[4:{style};58;2;255;80;80m{name}\x1b[0m ");
    }
    s.push_str("\r\n\r\nBox drawing (UTF-8):  ┌─┬─┐ │ │ │ ├─┼─┤ └─┴─┘   Braille: ⠁⠃⠇⡇⣇⣧⣷⣿   Blocks: ▏▎▍▌▋▊▉█ ░▒▓\r\n");
    s.push_str(
        "Box drawing (DEC special graphics): \x1b(0lqqqwqqqk x x x tqqqnqqqu mqqqvqqqj\x1b(B\r\n",
    );
    s.push_str("Wide/emoji:  全角文字  😀 👍🏽 🇯🇵 👨\u{200d}👩\u{200d}👧 ❤\u{fe0f}  combining: e\u{301} a\u{308}\r\n");
    s.push_str("Ruler:       |1234567890|1234567890|1234567890|1234567890|\r\n");
    s.push_str("             |全全全全全全全全全全|\r\n\r\n");
    s.push_str("Press any key to continue with the benchmarks...");
    s
}

/// Shows the page and waits for a key press.
///
/// # Errors
///
/// Propagates terminal I/O failures.
pub fn show(term: &mut Term, cols: usize) -> io::Result<()> {
    term.send(page(cols))?;
    term.wait_key()?;
    term.send("\x1b[0m\x1b[2J\x1b[H")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hue_endpoints() {
        assert_eq!(hue_to_rgb(0.0), (255, 0, 0));
        assert_eq!(hue_to_rgb(1.0 / 3.0), (0, 255, 0));
        assert_eq!(hue_to_rgb(2.0 / 3.0), (0, 0, 255));
    }
}
