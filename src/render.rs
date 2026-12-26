//! Terminal-friendly text report: boxed tables, status badges, bars and colour strips.
//!
//! The renderer adapts to what the probes found: colours are emitted at the depth the
//! terminal supports (24-bit, 256, 16 or none), curly underlines are used for warnings
//! only where supported, and everything degrades to plain ASCII with `--plain`.

use std::fmt::Write as _;

use crate::bench::BenchResult;
use crate::probe::{Feature, Status};
use crate::report::{Report, TierResult, evaluate_tiers, fmt_rate};

type Rgb = (u8, u8, u8);

const OK: Rgb = (90, 210, 130);
const BAD: Rgb = (240, 95, 95);
const WARN: Rgb = (245, 190, 70);
const ACCENT: Rgb = (110, 170, 255);
const DIM: Rgb = (140, 140, 150);
const GRAD_FROM: Rgb = (60, 200, 230);
const GRAD_TO: Rgb = (200, 90, 230);

/// How many colours the output may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Depth {
    None,
    Ansi16,
    Ansi256,
    TrueColor,
}

/// Output capabilities chosen for this run.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub depth: Depth,
    pub unicode: bool,
    /// Whether styled (curly) underlines were verified.
    pub curly: bool,
    /// Total line width to lay out for.
    pub width: usize,
}

/// User-facing rendering options.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// ASCII only, no escape sequences.
    pub plain: bool,
    /// Whether stdout is a terminal (escape sequences are suppressed otherwise).
    pub stdout_tty: bool,
}

impl Style {
    /// Picks a style from the probe results and the output destination.
    pub fn choose(r: &Report, opts: Options) -> Self {
        let width = if opts.stdout_tty && r.winsize.cols > 0 {
            usize::from(r.winsize.cols).clamp(70, 160)
        } else {
            120
        };
        if opts.plain {
            return Self {
                depth: Depth::None,
                unicode: false,
                curly: false,
                width,
            };
        }
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let depth = if !opts.stdout_tty || no_color {
            Depth::None
        } else {
            match r.probe.colors.max_colors {
                n if n >= 1 << 24 => Depth::TrueColor,
                n if n >= 256 => Depth::Ansi256,
                n if n >= 16 => Depth::Ansi16,
                _ => Depth::None,
            }
        };
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        Self {
            depth,
            unicode: locale.contains("utf-8")
                || locale.contains("utf8")
                // Windows sets no locale variables, and std prints Unicode to its console.
                // Redirected output stays ASCII: PowerShell may decode it with a legacy code page.
                || (cfg!(windows) && opts.stdout_tty && locale.is_empty()),
            curly: depth > Depth::None && r.probe.has("curly_underline"),
            width,
        }
    }

    fn sgr_color(self, base: u8, (r, g, b): Rgb) -> Option<String> {
        match self.depth {
            Depth::None => None,
            Depth::TrueColor => Some(format!("{};2;{r};{g};{b}", base + 8)),
            Depth::Ansi256 => Some(format!("{};5;{}", base + 8, to_256(r, g, b))),
            Depth::Ansi16 => {
                let idx = u8::from(r > 127) | u8::from(g > 127) << 1 | u8::from(b > 127) << 2;
                let bright = r.max(g).max(b) > 200;
                let code = if bright { base + 60 } else { base } + idx;
                Some(code.to_string())
            }
        }
    }

    fn paint(self, s: &Span) -> String {
        if self.depth == Depth::None {
            return s.text.clone();
        }
        let mut params: Vec<String> = Vec::new();
        if s.bold {
            params.push("1".into());
        }
        if let Some(c) = s.fg {
            params.extend(self.sgr_color(30, c));
        }
        if let Some(c) = s.bg {
            params.extend(self.sgr_color(40, c));
        }
        if s.warn && self.curly && self.depth == Depth::TrueColor {
            params.push(format!("4:3;58;2;{};{};{}", WARN.0, WARN.1, WARN.2));
        }
        if params.is_empty() {
            return s.text.clone();
        }
        format!("\x1b[{}m{}\x1b[0m", params.join(";"), s.text)
    }

    fn ok_mark(self) -> &'static str {
        if self.unicode { "✓" } else { "Y" }
    }

    fn bad_mark(self) -> &'static str {
        if self.unicode { "✗" } else { "N" }
    }

    fn ellipsis(self) -> &'static str {
        if self.unicode { "…" } else { "~" }
    }
}

fn to_256(r: u8, g: u8, b: u8) -> u8 {
    let level = |v: u8| (f64::from(v) / 255.0 * 5.0).round() as u8;
    if r.abs_diff(g) < 12 && g.abs_diff(b) < 12 {
        let avg = ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8;
        return 232 + (f64::from(avg) / 255.0 * 23.0).round() as u8;
    }
    16 + 36 * level(r) + 6 * level(g) + level(b)
}

fn lerp(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let f = |x: u8, y: u8| {
        (f64::from(x) + (f64::from(y) - f64::from(x)) * t.clamp(0.0, 1.0)).round() as u8
    };
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

/// A run of identically styled text.
#[derive(Debug, Clone, Default)]
struct Span {
    text: String,
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    bold: bool,
    warn: bool,
}

impl Span {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    fn fg(mut self, c: Rgb) -> Self {
        self.fg = Some(c);
        self
    }

    fn bg(mut self, c: Rgb) -> Self {
        self.bg = Some(c);
        self
    }

    fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    fn warn(mut self) -> Self {
        self.warn = true;
        self
    }
}

type Cell = Vec<Span>;

fn cell(text: impl Into<String>) -> Cell {
    vec![Span::new(text)]
}

fn cell_fg(text: impl Into<String>, c: Rgb) -> Cell {
    vec![Span::new(text).fg(c)]
}

fn cell_width(c: &Cell) -> usize {
    c.iter().map(|s| s.text.chars().count()).sum()
}

fn truncate(c: &mut Cell, max: usize, ellipsis: &str) {
    if cell_width(c) <= max {
        return;
    }
    let keep = max.saturating_sub(ellipsis.chars().count());
    let mut used = 0;
    let mut out = Vec::new();
    for mut s in std::mem::take(c) {
        let n = s.text.chars().count();
        if used + n <= keep {
            used += n;
            out.push(s);
            continue;
        }
        s.text = s.text.chars().take(keep - used).collect();
        s.text.push_str(ellipsis);
        out.push(s);
        break;
    }
    *c = out;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
}

enum Row {
    Cells(Vec<Cell>),
    /// A full-width label row (no column separators).
    Section(Cell),
}

struct Table {
    head: Vec<Cell>,
    aligns: Vec<Align>,
    rows: Vec<Row>,
    /// Column that may be shrunk to fit the line width.
    flex: usize,
}

impl Table {
    fn new(head: &[&str], aligns: &[Align], flex: usize) -> Self {
        Self {
            head: head
                .iter()
                .map(|h| vec![Span::new(*h).bold().fg(ACCENT)])
                .collect(),
            aligns: aligns.to_vec(),
            rows: Vec::new(),
            flex,
        }
    }

    fn push(&mut self, cells: Vec<Cell>) {
        self.rows.push(Row::Cells(cells));
    }

    fn section(&mut self, label: &str) {
        self.rows
            .push(Row::Section(vec![Span::new(label).bold().fg(ACCENT)]));
    }

    fn ncols(&self) -> usize {
        self.aligns.len()
    }

    fn render(&mut self, st: Style, indent: usize) -> String {
        let n = self.ncols();
        let mut widths = vec![0usize; n];
        let rows = self.rows.iter().filter_map(|r| match r {
            Row::Cells(c) => Some(c),
            Row::Section(_) => None,
        });
        for cells in std::iter::once(&self.head).chain(rows) {
            for (i, c) in cells.iter().enumerate().take(n) {
                widths[i] = widths[i].max(cell_width(c));
            }
        }
        let overhead = indent + 3 * n + 1;
        let total: usize = widths.iter().sum::<usize>() + overhead;
        if total > st.width {
            let over = total - st.width;
            widths[self.flex] = widths[self.flex].saturating_sub(over).max(10);
        }
        let flex_w = widths[self.flex];
        let ell = st.ellipsis();
        for row in &mut self.rows {
            if let Row::Cells(cells) = row
                && let Some(c) = cells.get_mut(self.flex)
            {
                truncate(c, flex_w, ell);
            }
        }

        let glyphs = Glyphs::new(st.unicode);
        let inner: usize = widths.iter().map(|w| w + 2).sum::<usize>() + n - 1;
        let pad = " ".repeat(indent);
        let mut out = String::new();
        let has_head = !self.head.is_empty() && self.head.iter().any(|h| cell_width(h) > 0);

        // Sequence of (separators present?) for boundary joins.
        let sep_of = |r: Option<&Row>| matches!(r, Some(Row::Cells(_)));
        let mut prev_sep = false;
        let mut first = true;
        let mut lines: Vec<(Option<&Row>, bool)> = Vec::new();
        if has_head {
            lines.push((None, true));
        }
        for r in &self.rows {
            lines.push((Some(r), false));
        }
        let kind_sep = |l: &(Option<&Row>, bool)| l.1 || sep_of(l.0);
        for (idx, line) in lines.iter().enumerate() {
            let cur_sep = kind_sep(line);
            // Rule above this line when the separator layout changes, or at the top / below header.
            let needs_rule = first
                || prev_sep != cur_sep
                || (idx > 0 && lines[idx - 1].1)
                || matches!(line.0, Some(Row::Section(_)));
            if needs_rule {
                let pos = if first { RulePos::Top } else { RulePos::Mid };
                let above = !first && prev_sep;
                out.push_str(&pad);
                out.push_str(&rule(&glyphs, st, &widths, pos, above, cur_sep));
                out.push('\n');
            }
            first = false;
            out.push_str(&pad);
            match line {
                (None, true) => out.push_str(&self.row_line(st, &glyphs, &self.head, &widths)),
                (Some(Row::Cells(c)), _) => out.push_str(&self.row_line(st, &glyphs, c, &widths)),
                (Some(Row::Section(c)), _) => {
                    let mut cc = c.clone();
                    truncate(&mut cc, inner - 2, ell);
                    let w = cell_width(&cc);
                    let _ = write!(
                        out,
                        "{v} {}{} {v}",
                        paint_cell(st, &cc),
                        " ".repeat(inner - 2 - w),
                        v = glyphs.v
                    );
                }
                _ => {}
            }
            out.push('\n');
            prev_sep = cur_sep;
        }
        out.push_str(&pad);
        out.push_str(&rule(
            &glyphs,
            st,
            &widths,
            RulePos::Bottom,
            prev_sep,
            false,
        ));
        out.push('\n');
        out
    }

    fn row_line(&self, st: Style, g: &Glyphs, cells: &[Cell], widths: &[usize]) -> String {
        let mut s = String::from(g.v);
        for (i, w) in widths.iter().enumerate() {
            let empty = Cell::new();
            let c = cells.get(i).unwrap_or(&empty);
            let fill = w.saturating_sub(cell_width(c));
            let (l, r) = match self.aligns[i] {
                Align::Left => (0, fill),
                Align::Right => (fill, 0),
            };
            let _ = write!(
                s,
                " {}{}{} {}",
                " ".repeat(l),
                paint_cell(st, c),
                " ".repeat(r),
                g.v
            );
        }
        s
    }
}

fn paint_cell(st: Style, c: &Cell) -> String {
    c.iter().map(|s| st.paint(s)).collect()
}

struct Glyphs {
    h: &'static str,
    v: &'static str,
    tl: &'static str,
    tr: &'static str,
    bl: &'static str,
    br: &'static str,
    ml: &'static str,
    mr: &'static str,
    cross: &'static str,
    down: &'static str,
    up: &'static str,
}

impl Glyphs {
    fn new(unicode: bool) -> Self {
        if unicode {
            Self {
                h: "─",
                v: "│",
                tl: "╭",
                tr: "╮",
                bl: "╰",
                br: "╯",
                ml: "├",
                mr: "┤",
                cross: "┼",
                down: "┬",
                up: "┴",
            }
        } else {
            Self {
                h: "-",
                v: "|",
                tl: "+",
                tr: "+",
                bl: "+",
                br: "+",
                ml: "+",
                mr: "+",
                cross: "+",
                down: "+",
                up: "+",
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RulePos {
    Top,
    Mid,
    Bottom,
}

/// Horizontal rule; `above` / `below` say whether column separators exist on each side.
fn rule(g: &Glyphs, st: Style, widths: &[usize], pos: RulePos, above: bool, below: bool) -> String {
    let (l, r) = match pos {
        RulePos::Top => (g.tl, g.tr),
        RulePos::Mid => (g.ml, g.mr),
        RulePos::Bottom => (g.bl, g.br),
    };
    let join = match (above, below) {
        (true, true) => g.cross,
        (false, true) => g.down,
        (true, false) => g.up,
        (false, false) => g.h,
    };
    let mut s = String::from(l);
    for (i, w) in widths.iter().enumerate() {
        s.push_str(&g.h.repeat(w + 2));
        s.push_str(if i + 1 == widths.len() { r } else { join });
    }
    st.paint(&Span::new(s).fg(DIM))
}

/// Horizontal bar of `t` (0..=1) over `width` cells, using eighth blocks when possible.
fn bar(st: Style, t: f64, width: usize) -> Cell {
    const PARTIAL: [&str; 8] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let t = t.clamp(0.0, 1.0);
    let mut cell = Cell::new();
    if !st.unicode {
        let n = (t * width as f64).round() as usize;
        cell.push(Span::new("#".repeat(n)).fg(GRAD_FROM));
        cell.push(Span::new(".".repeat(width - n)).fg(DIM));
        return cell;
    }
    let eighths = (t * width as f64 * 8.0).round() as usize;
    let (full, part) = (eighths / 8, eighths % 8);
    for i in 0..width {
        let color = lerp(GRAD_FROM, GRAD_TO, i as f64 / width.max(2) as f64);
        if i < full {
            cell.push(Span::new("█").fg(color));
        } else if i == full && part > 0 {
            cell.push(Span::new(PARTIAL[part]).fg(color));
        } else {
            cell.push(Span::new(" "));
        }
    }
    cell
}

fn heading(st: Style, title: &str) -> String {
    let h = if st.unicode { "━" } else { "=" };
    let tail = st.width.saturating_sub(title.chars().count() + 5);
    format!(
        "\n{} {} {}\n",
        st.paint(&Span::new(h.repeat(2)).fg(ACCENT)),
        st.paint(&Span::new(title).bold()),
        st.paint(&Span::new(h.repeat(tail)).fg(ACCENT)),
    )
}

fn badge(st: Style, status: Status) -> Cell {
    match status {
        Status::Yes => vec![Span::new(st.ok_mark()).fg(OK).bold()],
        Status::No => vec![Span::new(st.bad_mark()).fg(BAD)],
        Status::Unknown => vec![Span::new("?").fg(WARN)],
    }
}

fn kv_table(rows: Vec<(String, Cell)>) -> Table {
    let mut t = Table::new(&["Item", "Value"], &[Align::Left, Align::Left], 1);
    for (k, v) in rows {
        t.push(vec![vec![Span::new(k).fg(DIM)], v]);
    }
    t
}

fn terminal_name(r: &Report) -> String {
    if let Some(x) = &r.probe.identity.xtversion {
        return x.clone();
    }
    match (r.env.get("TERM_PROGRAM"), r.env.get("TERM_PROGRAM_VERSION")) {
        (Some(p), Some(v)) => format!("{p} {v}"),
        (Some(p), None) => p.to_string(),
        _ => r.env.get("TERM").unwrap_or("unknown").to_string(),
    }
}

/// Renders a colour strip using the best colour mode the terminal supports.
fn color_strips(st: Style) -> String {
    let mut out = String::new();
    let w = (st.width - 6).min(96);
    let strip = |f: &dyn Fn(usize) -> Rgb, n: usize| -> String {
        let mut s = String::from("  ");
        for i in 0..n {
            s.push_str(&st.paint(&Span::new(" ").bg(f(i))));
        }
        s.push('\n');
        s
    };
    if st.depth == Depth::None {
        return out;
    }
    let label = |t: &str| format!("  {}\n", st.paint(&Span::new(t).fg(DIM)));
    let hsv = |t: f64| -> Rgb {
        let h6 = (t.fract() * 6.0).max(0.0);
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
    };
    out.push_str(&label(match st.depth {
        Depth::TrueColor => {
            "24-bit hue sweep / grey ramp (smooth = real true colour; visible bands = downsampled)"
        }
        Depth::Ansi256 => "colours as quantised to the 256-colour palette",
        _ => "colours as quantised to the 16 ANSI colours",
    }));
    out.push_str(&strip(&|i| hsv(i as f64 / w as f64), w));
    out.push_str(&strip(
        &|i| {
            let v = (i as f64 / (w - 1) as f64 * 255.0) as u8;
            (v, v, v)
        },
        w,
    ));
    out
}

/// Half the range across runs, relative to the median.
fn spread(b: &BenchResult, label: &str) -> String {
    b.metrics
        .iter()
        .find(|m| m.label == label && m.value > 0.0)
        .map_or_else(String::new, |m| {
            format!("±{:.0}%", (m.max - m.min) / 2.0 / m.value * 100.0)
        })
}

/// Looks up a metric value by label.
fn metric(b: &BenchResult, label: &str) -> Option<f64> {
    b.metrics.iter().find(|m| m.label == label).map(|m| m.value)
}

fn short_name(id: &str, fallback: &str) -> String {
    match id {
        "ascii_scroll" => "ASCII scroll",
        "sgr_16" => "SGR 16 colours",
        "sgr_256" => "SGR 256 colours",
        "sgr_truecolor" => "SGR 24-bit colour",
        "sgr_attrs" => "SGR attributes",
        "cursor_addressing" => "Cursor addressing (CUP)",
        "frames" => "Full repaint, 24-bit",
        "frames_sync2026" => "Full repaint + sync (2026)",
        "unicode_cjk" => "Unicode: CJK wide",
        "unicode_emoji" => "Unicode: emoji",
        "unicode_combining" => "Unicode: combining",
        "scroll_ops" => "Scroll ops (IL/DL/SU/SD)",
        "kitty_images" => "Kitty graphics 128x128",
        "sixel_images" => "Sixel 320x192",
        _ => fallback,
    }
    .to_string()
}

fn wrap_words(words: &[&str], width: usize, indent: &str) -> String {
    let mut out = String::new();
    let mut line = String::from(indent);
    for w in words {
        if line.chars().count() + w.len() + 1 > width && !line.trim().is_empty() {
            out.push_str(&line);
            out.push('\n');
            line = String::from(indent);
        }
        line.push_str(w);
        line.push(' ');
    }
    out.push_str(line.trim_end());
    out.push('\n');
    out
}

fn summary(r: &Report, st: Style) -> String {
    let c = &r.probe.colors;
    let basis_color = if c.basis == "verified" { OK } else { WARN };
    let mut rows: Vec<(String, Cell)> = vec![
        ("Terminal".into(), vec![Span::new(terminal_name(r)).bold()]),
        (
            "Colours".into(),
            vec![
                Span::new(&c.verdict),
                Span::new(format!("  [{}]", c.basis)).fg(basis_color),
            ],
        ),
        (
            "Size".into(),
            cell(format!(
                "{}x{} cells, {}x{} px",
                r.winsize.cols, r.winsize.rows, r.winsize.xpixel, r.winsize.ypixel
            )),
        ),
        (
            "Workload".into(),
            cell(format!(
                "{}x{} cells, {} run(s); scroll and erase costs still follow Size",
                r.workload.0.min(r.winsize.cols),
                r.workload.1.min(r.winsize.rows),
                r.runs
            )),
        ),
    ];
    let pick = |id: &str, label: &str| {
        r.benches
            .iter()
            .find(|b| b.id == id)
            .and_then(|b| metric(b, label))
    };
    if let Some(v) = pick("ascii_scroll", "throughput") {
        rows.push(("ASCII scroll".into(), cell(format!("{} MB/s", fmt_rate(v)))));
    }
    if let Some(v) = pick("sgr_truecolor", "cells") {
        rows.push((
            "24-bit colour".into(),
            cell(format!("{} cells/s", fmt_rate(v))),
        ));
    }
    if let Some(v) = pick("frames", "frames") {
        rows.push((
            "Full repaint".into(),
            cell(format!("{} fps parsed", fmt_rate(v))),
        ));
    }
    if let Some(v) = pick("frame_roundtrip", "frame p50") {
        rows.push(("Frame-locked".into(), cell(format!("{v:.2} ms median"))));
    }
    if let Some(m) = r
        .benches
        .iter()
        .flat_map(|b| &b.metrics)
        .find(|m| m.label == "refresh estimate")
    {
        rows.push((
            "Refresh (est.)".into(),
            cell(format!("~{:.0} Hz (heuristic)", m.value)),
        ));
    }
    let mut warnings: Vec<String> = Vec::new();
    if !r.probe.cpr_ok {
        warnings.push("terminal never answered cursor position reports; behavioural tests and benchmark sync were skipped".into());
    } else if !r.probe.responsive {
        warnings.push("terminal ignored DA1; query-based results are unreliable".into());
    }
    if let Some(mux) = r.env.multiplexer() {
        warnings.push(format!(
            "running inside {mux}: results describe the multiplexer, not the outer terminal"
        ));
    }
    if !r.benches.is_empty() && (r.winsize.cols < r.workload.0 || r.winsize.rows < r.workload.1) {
        warnings.push(format!(
            "window is smaller than the {}x{} workload: results are not comparable",
            r.workload.0, r.workload.1
        ));
    }
    if r.resized {
        warnings.push("window was resized during the run: results are not comparable".into());
    }
    if r.aborted {
        warnings.push("aborted by user; results are partial".into());
    }
    for w in warnings {
        rows.push((
            "Warning".into(),
            vec![
                Span::new(format!("{} {w}", if st.unicode { "⚠" } else { "!" }))
                    .fg(WARN)
                    .warn(),
            ],
        ));
    }
    kv_table(rows).render(st, 0)
}

fn environment(r: &Report, st: Style) -> String {
    let yn = |b: bool| if b { "on" } else { "off" };
    let mut rows: Vec<(String, Cell)> = vec![
        ("tty".into(), cell(&r.tty_name)),
        (
            "os / arch".into(),
            cell(format!("{} {}", r.env.os, r.env.arch)),
        ),
    ];
    let mut unset = Vec::new();
    for v in &r.env.vars {
        match &v.value {
            Some(val) => rows.push((v.name.to_string(), cell(val))),
            None => unset.push(v.name),
        }
    }
    if let Some(t) = &r.termios {
        rows.push((
            "termios speed".into(),
            cell(format!(
                "in {} / out {} baud (nominal; ptys do not throttle)",
                t.ispeed, t.ospeed
            )),
        ));
        rows.push((
            "termios flags".into(),
            cell(format!(
                "csize={} icanon={} echo={} isig={} opost={} onlcr={} iutf8={} (before raw mode)",
                t.csize_bits,
                yn(t.icanon),
                yn(t.echo),
                yn(t.isig),
                yn(t.opost),
                yn(t.onlcr),
                yn(t.iutf8)
            )),
        ));
    }
    let mut out = kv_table(rows).render(st, 0);
    if !unset.is_empty() {
        let line = wrap_words(&unset, st.width - 11, "  ");
        let _ = write!(
            out,
            "  {}\n{}",
            st.paint(&Span::new("not set:").fg(DIM)),
            st.paint(&Span::new(line).fg(DIM))
        );
    }
    out
}

fn identity(r: &Report, st: Style) -> String {
    use crate::probe::{da1_attribute, da1_level};
    let id = &r.probe.identity;
    let none = || "(no reply)".to_string();
    let da1 = id.da1.as_ref().map_or_else(none, |v| {
        let attrs: Vec<String> = v
            .iter()
            .skip(1)
            .map(|&n| match da1_attribute(n) {
                "" => n.to_string(),
                name => format!("{n}={name}"),
            })
            .collect();
        format!(
            "{v:?}  {} {}",
            v.first().map_or("", |&n| da1_level(n)),
            attrs.join(" ")
        )
    });
    let mut rows = vec![
        (
            "XTVERSION".to_string(),
            id.xtversion.clone().unwrap_or_else(none),
        ),
        ("DA1".into(), da1),
        (
            "DA2".into(),
            id.da2.as_ref().map_or_else(none, |v| format!("{v:?}")),
        ),
        ("DA3".into(), id.da3.clone().unwrap_or_else(none)),
    ];
    for (k, v) in &id.xtgettcap {
        rows.push((format!("terminfo {k}"), v.clone()));
    }
    rows.push((
        "text area".into(),
        id.text_area_px
            .map_or_else(none, |(w, h)| format!("{w}x{h} px")),
    ));
    rows.push((
        "cell size".into(),
        id.cell_px.map_or_else(none, |(w, h)| format!("{w}x{h} px")),
    ));
    rows.push((
        "default fg / bg".into(),
        format!(
            "{} / {}",
            id.default_fg.as_deref().unwrap_or("-"),
            id.default_bg.as_deref().unwrap_or("-")
        ),
    ));
    kv_table(rows.into_iter().map(|(k, v)| (k, cell(v))).collect()).render(st, 0)
}

fn ladder(st: Style, tiers: &[TierResult]) -> String {
    let mut t = Table::new(
        &["", "Tier", "Pass", "Progress", "Covers"],
        &[
            Align::Left,
            Align::Left,
            Align::Right,
            Align::Left,
            Align::Left,
        ],
        4,
    );
    for tier in tiers {
        let mark = if tier.ok() {
            vec![Span::new(st.ok_mark()).fg(OK).bold()]
        } else {
            vec![Span::new(st.bad_mark()).fg(BAD)]
        };
        let pass = if tier.unknown > 0 {
            format!("{}/{} (+{} ?)", tier.passed, tier.total, tier.unknown)
        } else {
            format!("{}/{}", tier.passed, tier.total)
        };
        let frac = tier.passed as f64 / tier.total as f64;
        let color = if tier.ok() {
            OK
        } else if tier.passed > 0 {
            WARN
        } else {
            BAD
        };
        let mut b = bar(st, frac, 12);
        for s in &mut b {
            if !s.text.trim().is_empty() && st.unicode {
                s.fg = Some(color);
            }
        }
        t.push(vec![
            mark,
            cell(tier.name),
            cell(pass),
            b,
            cell_fg(tier.summary, DIM),
        ]);
    }
    t.render(st, 0)
}

fn features(r: &Report, st: Style) -> String {
    let mut t = Table::new(
        &["", "Feature", "Detail"],
        &[Align::Left, Align::Left, Align::Left],
        2,
    );
    let mut group = "";
    for f in &r.probe.features {
        if f.group != group {
            group = f.group;
            t.section(group);
        }
        t.push(vec![
            badge(st, f.status),
            cell(&f.name),
            cell_fg(detail(f), DIM),
        ]);
    }
    let mut out = t.render(st, 0);
    let legend = format!(
        "  {} supported   {} not supported / no reply   {} could not be verified\n",
        st.paint(&Span::new(st.ok_mark()).fg(OK).bold()),
        st.paint(&Span::new(st.bad_mark()).fg(BAD)),
        st.paint(&Span::new("?").fg(WARN)),
    );
    out.push_str(&legend);
    out
}

fn detail(f: &Feature) -> String {
    match f.detail.as_str() {
        "verified by cursor position" => "verified".to_string(),
        d => d.to_string(),
    }
}

fn colours(r: &Report, st: Style) -> String {
    let c = &r.probe.colors;
    let yes = |b: bool| if b { "yes" } else { "no" };
    let rows = vec![
        (
            "Verdict".to_string(),
            cell(format!("{}  [{}]", c.verdict, c.basis)),
        ),
        (
            "COLORTERM".into(),
            cell(c.colorterm.as_deref().unwrap_or("(unset)")),
        ),
        ("TERM colour hint".into(), cell(c.term_hint)),
        (
            "terminfo Co / RGB".into(),
            cell(format!(
                "{} / {}",
                c.tcap_colors.map_or("-".into(), |n| n.to_string()),
                yes(c.tcap_rgb)
            )),
        ),
        (
            "OSC 4 palette".into(),
            cell(format!("{}/256 entries readable", c.palette_replies)),
        ),
        (
            "DECRQSS 24-bit echo".into(),
            cell(
                c.truecolor_decrqss
                    .map_or("no reply", |b| if b { "preserved" } else { "downsampled" }),
            ),
        ),
        (
            "Max simultaneous".into(),
            cell(format!("{} distinct colours", c.max_colors)),
        ),
    ];
    let mut out = kv_table(rows).render(st, 0);
    out.push_str(&color_strips(st));
    out
}

fn throughput_table(r: &Report, st: Style) -> String {
    let mut t = Table::new(
        &["Test", "MB/s", "range", "log scale", "Rates"],
        &[
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Left,
            Align::Left,
        ],
        4,
    );
    let rows: Vec<&BenchResult> = r
        .benches
        .iter()
        .filter(|b| !matches!(b.id, "latency" | "bandwidth" | "frame_roundtrip"))
        .collect();
    let max = rows
        .iter()
        .filter_map(|b| metric(b, "throughput"))
        .fold(1.0f64, f64::max);
    let scale = |v: f64| (v.max(0.1) / 0.1).log10() / (max / 0.1).log10();
    for b in rows {
        let name = short_name(b.id, &b.title);
        if let Some(why) = &b.skipped {
            t.push(vec![
                cell_fg(name, DIM),
                cell(""),
                cell(""),
                cell(""),
                cell_fg(format!("skipped: {why}"), DIM),
            ]);
            continue;
        }
        let mbs = metric(b, "throughput").unwrap_or(0.0);
        let rates: Vec<String> = b
            .metrics
            .iter()
            .skip(1)
            .map(|m| format!("{} {}", fmt_rate(m.value), m.unit))
            .collect();
        let mut rate_cell = cell(rates.join("  ·  "));
        if !b.synced {
            rate_cell.push(Span::new("  unsynced: write-side timing only").fg(WARN));
        }
        t.push(vec![
            cell(name),
            cell(fmt_rate(mbs)),
            cell(spread(b, "throughput")),
            bar(st, scale(mbs), 24),
            rate_cell,
        ]);
    }
    t.render(st, 0)
}

fn bandwidth_table(b: &BenchResult, st: Style) -> String {
    let mut t = Table::new(
        &["write() size", "MB/s", "range", "relative"],
        &[Align::Left, Align::Right, Align::Right, Align::Left],
        3,
    );
    let best = b
        .metrics
        .iter()
        .map(|m| m.value)
        .fold(f64::EPSILON, f64::max);
    for m in &b.metrics {
        let size = m.label.trim_start_matches("write ");
        let is_best = (m.value - best).abs() < f64::EPSILON;
        let mut size_cell = cell(size);
        if is_best {
            size_cell = vec![
                Span::new(format!("{size} {}", if st.unicode { "★" } else { "*" }))
                    .fg(OK)
                    .bold(),
            ];
        }
        t.push(vec![
            size_cell,
            cell(fmt_rate(m.value)),
            cell(spread(b, &m.label)),
            bar(st, m.value / best, 30),
        ]);
    }
    t.render(st, 0)
}

fn latency_table(r: &Report, st: Style) -> Option<String> {
    let lat = r
        .benches
        .iter()
        .find(|b| b.id == "latency" && b.skipped.is_none());
    let frame = r
        .benches
        .iter()
        .find(|b| b.id == "frame_roundtrip" && b.skipped.is_none());
    if lat.is_none() && frame.is_none() {
        return None;
    }
    let mut t = Table::new(
        &["Round trip (ms)", "min", "p50", "p95", "p99", "max", "n"],
        &[
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
        ],
        0,
    );
    let n = |v: Option<f64>| cell(v.map_or("-".to_string(), |x| format!("{x:.0}")));
    let f = |v: Option<f64>| cell(v.map_or("-".to_string(), |x| format!("{x:.2}")));
    if let Some(b) = lat {
        for prefix in ["CPR", "repaint+CPR"] {
            if metric(b, &format!("{prefix} p50")).is_none() {
                continue;
            }
            let name = if prefix == "CPR" {
                "cursor report only"
            } else {
                "repaint one row + report"
            };
            t.push(vec![
                cell(name),
                f(metric(b, &format!("{prefix} min"))),
                f(metric(b, &format!("{prefix} p50"))),
                f(metric(b, &format!("{prefix} p95"))),
                f(metric(b, &format!("{prefix} p99"))),
                f(metric(b, &format!("{prefix} max"))),
                n(metric(b, &format!("{prefix} n"))),
            ]);
        }
    }
    if let Some(b) = frame {
        t.push(vec![
            cell(format!(
                "full frame ({} fps)",
                fmt_rate(metric(b, "frames").unwrap_or(0.0))
            )),
            cell("-"),
            f(metric(b, "frame p50")),
            f(metric(b, "frame p95")),
            f(metric(b, "frame p99")),
            f(metric(b, "frame max")),
            n(metric(b, "frame n")),
        ]);
    }
    let mut out = t.render(st, 0);
    if let Some(n) = lat.and_then(|b| b.note.as_ref()) {
        let _ = writeln!(out, "  {}", st.paint(&Span::new(n).fg(DIM)));
    }
    Some(out)
}

/// Renders the full report as a styled string.
pub fn render(r: &Report, opts: Options) -> String {
    let st = Style::choose(r, opts);
    let tiers = evaluate_tiers(&r.probe);
    let mut o = String::new();

    let mut banner = Table::new(&[""], &[Align::Left], 0);
    banner.push(vec![vec![
        Span::new(format!("tpbench {}", env!("CARGO_PKG_VERSION")))
            .bold()
            .fg(ACCENT),
        Span::new("   terminal (pty) paint benchmark   "),
        Span::new(&r.timestamp).fg(DIM),
    ]]);
    o.push_str(&banner.render(st, 0));

    o.push_str(&heading(st, "Summary"));
    o.push_str(&summary(r, st));
    o.push_str(&heading(st, "Compatibility ladder  (teletype -> kitty)"));
    o.push_str(&ladder(st, &tiers));
    o.push_str(&heading(st, "Colours"));
    o.push_str(&colours(r, st));
    o.push_str(&heading(st, "Features"));
    o.push_str(&features(r, st));

    if !r.benches.is_empty() {
        o.push_str(&heading(
            st,
            &format!(
                "Benchmarks  (median of {} x {:.2} s, each ends with a cursor-report round trip)",
                r.runs, r.bench_seconds
            ),
        ));
        o.push_str(&throughput_table(r, st));
        let note =
            "range: spread within this invocation only; separate invocations can differ more";
        let _ = writeln!(o, "  {}", st.paint(&Span::new(note).fg(DIM)));
        if let Some(b) = r
            .benches
            .iter()
            .find(|b| b.id == "bandwidth" && b.skipped.is_none())
        {
            o.push_str(&heading(st, "pty bandwidth by write() size"));
            o.push_str(&bandwidth_table(b, st));
        }
        if let Some(t) = latency_table(r, st) {
            o.push_str(&heading(st, "Latency"));
            o.push_str(&t);
        }
    }

    o.push_str(&heading(st, "Terminal identity"));
    o.push_str(&identity(r, st));
    o.push_str(&heading(st, "Environment"));
    o.push_str(&environment(r, st));

    let note = "Rates measure how fast the terminal accepted and parsed output through the pty; GPU/vsync latency after parsing is not observable from inside the terminal.";
    let _ = write!(o, "\n{}\n", st.paint(&Span::new(note).fg(DIM)));
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_style() -> Style {
        Style {
            depth: Depth::None,
            unicode: false,
            curly: false,
            width: 60,
        }
    }

    #[test]
    fn table_aligns_and_truncates_flex_column() {
        let st = plain_style();
        let mut t = Table::new(&["A", "B"], &[Align::Left, Align::Right], 0);
        t.push(vec![cell("x".repeat(100)), cell("1")]);
        t.section("Group");
        t.push(vec![cell("short"), cell("22")]);
        let out = t.render(st, 0);
        let widths: Vec<usize> = out.lines().map(|l| l.chars().count()).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "ragged table:\n{out}"
        );
        assert!(widths[0] <= st.width);
        assert!(out.contains('~'), "expected truncation marker:\n{out}");
    }

    #[test]
    fn unicode_table_has_consistent_width() {
        let st = Style {
            unicode: true,
            ..plain_style()
        };
        let mut t = Table::new(&["Feature", "Detail"], &[Align::Left, Align::Left], 1);
        t.section("Colour");
        t.push(vec![cell("truecolor"), cell("yes")]);
        let out = t.render(st, 0);
        let widths: Vec<usize> = out.lines().map(|l| l.chars().count()).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "ragged table:\n{out}"
        );
        assert!(out.starts_with('╭') && out.contains('┴') && out.contains('┬'));
    }

    #[test]
    fn bar_fills_proportionally() {
        let st = Style {
            unicode: true,
            ..plain_style()
        };
        let full = bar(st, 1.0, 10);
        assert_eq!(full.iter().filter(|s| s.text == "█").count(), 10);
        let half = bar(st, 0.5, 10);
        assert_eq!(half.iter().filter(|s| s.text == "█").count(), 5);
        assert_eq!(cell_width(&half), 10);
    }

    #[test]
    fn color_depth_mapping() {
        assert_eq!(to_256(255, 0, 0), 196);
        assert!((232..=255).contains(&to_256(128, 128, 128)));
        let s16 = Style {
            depth: Depth::Ansi16,
            ..plain_style()
        };
        assert_eq!(s16.sgr_color(30, (240, 95, 95)).as_deref(), Some("91"));
    }
}
