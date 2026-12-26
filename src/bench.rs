//! Throughput and latency benchmarks.
//!
//! Every test streams escape sequences into the pty for a fixed time, then asks for
//! a cursor position report. The report can only come back after the terminal has
//! parsed everything sent before it, so the elapsed time covers the whole pipeline:
//! pty buffer, parser, and (for terminals that tie parsing to rendering) drawing.

use std::fmt::Write as _;
use std::io;
use std::time::{Duration, Instant};

use crate::term::Term;

/// Longest we wait for the terminal to catch up at the end of a test.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);

/// Appends formatted text to a `String`.
macro_rules! w {
    ($dst:expr, $($arg:tt)*) => {
        write!($dst, $($arg)*).expect("writing to a String cannot fail")
    };
}

/// A single measured number.
#[derive(Debug, Clone)]
pub struct Metric {
    pub label: String,
    pub value: f64,
    /// Lowest and highest value across runs.
    pub min: f64,
    pub max: f64,
    pub unit: &'static str,
}

impl Metric {
    fn new(label: impl Into<String>, value: f64, unit: &'static str) -> Self {
        Self {
            label: label.into(),
            value,
            min: value,
            max: value,
            unit,
        }
    }
}

/// Result of one benchmark.
#[derive(Debug, Clone)]
pub struct BenchResult {
    pub id: &'static str,
    pub title: String,
    pub bytes: u64,
    pub secs: f64,
    /// False when the terminal never confirmed it caught up (times are write-side only).
    pub synced: bool,
    pub metrics: Vec<Metric>,
    /// Raw round-trip times in ms by series, pooled across runs before taking percentiles.
    pub samples: Vec<(&'static str, Vec<f64>)>,
    pub note: Option<String>,
    pub skipped: Option<String>,
}

impl BenchResult {
    fn skipped(id: &'static str, title: &str, why: &str) -> Self {
        Self {
            id,
            title: title.to_string(),
            bytes: 0,
            secs: 0.0,
            synced: false,
            metrics: Vec::new(),
            samples: Vec::new(),
            note: None,
            skipped: Some(why.to_string()),
        }
    }
}

/// What the benchmarks need to know about the terminal.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub duration: Duration,
    /// Size of the generated workload, independent of the window.
    pub cols: usize,
    pub rows: usize,
    /// Height of the real grid.
    pub screen_rows: usize,
    pub can_sync: bool,
    pub sync_2026: bool,
    pub kitty_graphics: bool,
    pub sixel: bool,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }

    fn ascii(&mut self) -> char {
        char::from(b'!' + self.below(94) as u8)
    }
}

struct Run {
    iters: u64,
    bytes: u64,
    secs: f64,
    synced: bool,
}

fn sync(term: &mut Term, plan: &Plan) -> io::Result<bool> {
    if !plan.can_sync {
        return Ok(false);
    }
    Ok(term.cpr(SYNC_TIMEOUT)?.is_some())
}

fn reset_screen(plan: &Plan) -> String {
    format!("\x1b[0m\x1b[?7h\x1b[r\x1b[2J\x1b[{};1H", plan.screen_rows)
}

/// Streams `payloads` round-robin for the plan's duration and times it end to end.
fn stream(
    term: &mut Term,
    plan: &Plan,
    duration: Duration,
    setup: &str,
    payloads: &[Vec<u8>],
) -> io::Result<Run> {
    term.send(setup)?;
    term.send(&payloads[0])?;
    sync(term, plan)?; // warm-up: caches, glyph atlas, first-frame allocations
    let start = Instant::now();
    let (mut iters, mut bytes) = (0u64, 0u64);
    let mut next_poll = 0u64;
    while start.elapsed() < duration {
        let p = &payloads[(iters as usize) % payloads.len()];
        term.send(p)?;
        bytes += p.len() as u64;
        iters += 1;
        if bytes >= next_poll {
            next_poll = bytes + 65536;
            if term.poll_abort()? {
                break;
            }
        }
    }
    let synced = sync(term, plan)?;
    Ok(Run {
        iters,
        bytes,
        secs: start.elapsed().as_secs_f64(),
        synced,
    })
}

/// Builds a result: raw throughput plus per-iteration quantities converted to rates.
fn finish(
    id: &'static str,
    title: &str,
    run: &Run,
    per_iter: &[(&str, f64, &'static str)],
) -> BenchResult {
    let secs = run.secs.max(f64::EPSILON);
    let mut metrics = vec![Metric::new(
        "throughput",
        run.bytes as f64 / 1e6 / secs,
        "MB/s",
    )];
    for &(label, per, unit) in per_iter {
        metrics.push(Metric::new(label, per * run.iters as f64 / secs, unit));
    }
    BenchResult {
        id,
        title: title.to_string(),
        bytes: run.bytes,
        secs: run.secs,
        synced: run.synced,
        metrics,
        samples: Vec::new(),
        note: None,
        skipped: None,
    }
}

fn ascii_lines(rng: &mut Rng, cols: usize, lines: usize) -> String {
    let mut s = String::with_capacity((cols + 2) * lines);
    for _ in 0..lines {
        s.extend((0..cols).map(|_| rng.ascii()));
        s.push_str("\r\n");
    }
    s
}

/// Pages of text where every cell carries SGR produced by `sgr`.
fn colored_lines(
    rng: &mut Rng,
    cols: usize,
    lines: usize,
    sgr: impl Fn(&mut Rng, &mut String),
) -> String {
    let mut s = String::new();
    for _ in 0..lines {
        for _ in 0..cols {
            sgr(rng, &mut s);
            s.push(rng.ascii());
        }
        s.push_str("\x1b[0m\r\n");
    }
    s
}

fn bench_ascii_scroll(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    let mut rng = Rng(1);
    let lines = 256;
    let payloads: Vec<Vec<u8>> = (0..4)
        .map(|_| ascii_lines(&mut rng, plan.cols, lines).into_bytes())
        .collect();
    let run = stream(term, plan, plan.duration, &reset_screen(plan), &payloads)?;
    Ok(finish(
        "ascii_scroll",
        "Plain ASCII scrolling",
        &run,
        &[
            ("lines", lines as f64, "lines/s"),
            ("cells", (lines * plan.cols) as f64, "cells/s"),
        ],
    ))
}

fn bench_sgr(
    term: &mut Term,
    plan: &Plan,
    id: &'static str,
    title: &str,
    sgr: impl Fn(&mut Rng, &mut String) + Copy,
) -> io::Result<BenchResult> {
    let mut rng = Rng(2);
    let lines = 64;
    let payloads: Vec<Vec<u8>> = (0..4)
        .map(|_| colored_lines(&mut rng, plan.cols, lines, sgr).into_bytes())
        .collect();
    let run = stream(term, plan, plan.duration, &reset_screen(plan), &payloads)?;
    Ok(finish(
        id,
        title,
        &run,
        &[("cells", (lines * plan.cols) as f64, "cells/s")],
    ))
}

fn bench_sgr_attrs(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    let mut rng = Rng(3);
    const ATTRS: [u32; 6] = [1, 2, 3, 4, 7, 9];
    let lines = 64;
    let words_per_line = plan.cols / 7;
    let mut payloads = Vec::new();
    for _ in 0..4 {
        let mut s = String::new();
        for _ in 0..lines {
            for _ in 0..words_per_line {
                w!(s, "\x1b[{}m", ATTRS[rng.below(ATTRS.len() as u32) as usize]);
                s.extend((0..6).map(|_| rng.ascii()));
                s.push_str("\x1b[0m ");
            }
            s.push_str("\r\n");
        }
        payloads.push(s.into_bytes());
    }
    let run = stream(term, plan, plan.duration, &reset_screen(plan), &payloads)?;
    Ok(finish(
        "sgr_attrs",
        "Text attributes (bold/dim/italic/underline/reverse/strike)",
        &run,
        &[("cells", (lines * words_per_line * 7) as f64, "cells/s")],
    ))
}

fn bench_cursor_addressing(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    let mut rng = Rng(4);
    let cells = 4096;
    let payloads: Vec<Vec<u8>> = (0..4)
        .map(|_| {
            let mut s = String::new();
            for _ in 0..cells {
                w!(
                    s,
                    "\x1b[{};{}H{}",
                    1 + rng.below(plan.rows as u32),
                    1 + rng.below(plan.cols as u32 - 1),
                    rng.ascii()
                );
            }
            s.into_bytes()
        })
        .collect();
    let run = stream(term, plan, plan.duration, &reset_screen(plan), &payloads)?;
    Ok(finish(
        "cursor_addressing",
        "Random-access cell updates (CUP + char)",
        &run,
        &[("cells", cells as f64, "cells/s")],
    ))
}

fn truecolor_frame(rng: &mut Rng, plan: &Plan, sync_wrap: bool) -> Vec<u8> {
    let mut s = String::new();
    if sync_wrap {
        s.push_str("\x1b[?2026h");
    }
    s.push_str("\x1b[H");
    for r in 0..plan.rows {
        for _ in 0..plan.cols {
            w!(
                s,
                "\x1b[38;2;{};{};{};48;2;{};{};{}m{}",
                rng.below(256),
                rng.below(256),
                rng.below(256),
                rng.below(256),
                rng.below(256),
                rng.below(256),
                rng.ascii()
            );
        }
        if r + 1 < plan.rows {
            s.push_str("\x1b[0m\r\n");
        }
    }
    s.push_str("\x1b[0m");
    if sync_wrap {
        s.push_str("\x1b[?2026l");
    }
    s.into_bytes()
}

fn bench_frames(term: &mut Term, plan: &Plan, sync_wrap: bool) -> io::Result<BenchResult> {
    let mut rng = Rng(5);
    let frames: Vec<Vec<u8>> = (0..8)
        .map(|_| truecolor_frame(&mut rng, plan, sync_wrap))
        .collect();
    let run = stream(term, plan, plan.duration, "\x1b[0m\x1b[r\x1b[2J", &frames)?;
    let (id, title) = if sync_wrap {
        (
            "frames_sync2026",
            "Full-screen truecolor repaint, wrapped in synchronized output (2026)",
        )
    } else {
        ("frames", "Full-screen truecolor repaint, pipelined")
    };
    Ok(finish(
        id,
        title,
        &run,
        &[
            ("frames", 1.0, "fps parsed"),
            ("cells", (plan.cols * plan.rows) as f64, "cells/s"),
        ],
    ))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx]
}

fn bench_frame_roundtrip(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    if !plan.can_sync {
        return Ok(BenchResult::skipped(
            "frame_roundtrip",
            "Frame-locked repaint",
            "terminal does not answer CPR",
        ));
    }
    let mut rng = Rng(6);
    let frames: Vec<Vec<u8>> = (0..4)
        .map(|_| truecolor_frame(&mut rng, plan, false))
        .collect();
    term.send("\x1b[0m\x1b[r\x1b[2J")?;
    let mut times = Vec::new();
    let mut bytes = 0u64;
    let start = Instant::now();
    while start.elapsed() < plan.duration {
        let f = &frames[times.len() % frames.len()];
        let t = Instant::now();
        term.send(f)?;
        if term.cpr(SYNC_TIMEOUT)?.is_none() {
            break;
        }
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        bytes += f.len() as u64;
        if term.aborted() {
            break;
        }
    }
    let secs = start.elapsed().as_secs_f64();
    let fps = times.len() as f64 / secs.max(f64::EPSILON);
    Ok(BenchResult {
        id: "frame_roundtrip",
        title: "Frame-locked repaint (write frame, wait for terminal to catch up, repeat)".into(),
        bytes,
        secs,
        synced: true,
        metrics: vec![Metric::new("frames", fps, "fps parsed")],
        samples: vec![("frame", times)],
        note: Some("fps here is bounded by terminal latency, not just throughput".into()),
        skipped: None,
    })
}

fn bench_unicode(
    term: &mut Term,
    plan: &Plan,
    id: &'static str,
    title: &str,
    kind: UnicodeKind,
) -> io::Result<BenchResult> {
    let mut rng = Rng(7);
    let lines = 64;
    let mut cells_per_line = plan.cols;
    let mut payloads = Vec::new();
    for _ in 0..4 {
        let mut s = String::new();
        for _ in 0..lines {
            let (text, cells) = unicode_line(&mut rng, plan.cols, kind);
            cells_per_line = cells;
            s.push_str(&text);
            s.push_str("\r\n");
        }
        payloads.push(s.into_bytes());
    }
    let run = stream(term, plan, plan.duration, &reset_screen(plan), &payloads)?;
    Ok(finish(
        id,
        title,
        &run,
        &[("cells", (lines * cells_per_line) as f64, "cells/s")],
    ))
}

#[derive(Clone, Copy)]
enum UnicodeKind {
    Cjk,
    Emoji,
    Combining,
}

/// Returns a line of text and how many cells it occupies.
fn unicode_line(rng: &mut Rng, cols: usize, kind: UnicodeKind) -> (String, usize) {
    let mut s = String::new();
    match kind {
        UnicodeKind::Cjk => {
            let n = cols / 2;
            s.extend((0..n).filter_map(|_| char::from_u32(0x4E00 + rng.below(0x51A5))));
            (s, n * 2)
        }
        UnicodeKind::Emoji => {
            let n = cols / 2;
            s.extend((0..n).filter_map(|_| char::from_u32(0x1F600 + rng.below(0x50))));
            (s, n * 2)
        }
        UnicodeKind::Combining => {
            for _ in 0..cols {
                s.push(char::from(b'a' + rng.below(26) as u8));
                s.extend(char::from_u32(0x0300 + rng.below(0x70)));
            }
            (s, cols)
        }
    }
}

fn bench_scroll_ops(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    let mut rng = Rng(8);
    let mut fill = String::from("\x1b[H");
    for _ in 1..plan.screen_rows {
        fill.push_str(&ascii_lines(&mut rng, plan.cols, 1));
    }
    let ops = 256;
    let mut s = String::new();
    for _ in 0..ops / 4 {
        s.push_str("\x1b[H\x1b[8L\x1b[8M\x1b[3S\x1b[3T");
    }
    let run = stream(
        term,
        plan,
        plan.duration,
        &format!("{}{fill}", reset_screen(plan)),
        &[s.into_bytes()],
    )?;
    Ok(finish(
        "scroll_ops",
        "Screen scroll operations (IL/DL/SU/SD)",
        &run,
        &[("ops", ops as f64, "ops/s")],
    ))
}

/// Chunk sizes for the write-size sweep.
const CHUNKS: &[(usize, &str)] = &[
    (64, "64 B"),
    (256, "256 B"),
    (1024, "1 KiB"),
    (4096, "4 KiB"),
    (16384, "16 KiB"),
    (65536, "64 KiB"),
    (262_144, "256 KiB"),
    (1_048_576, "1 MiB"),
];

fn bench_bandwidth(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    let mut rng = Rng(9);
    let text = ascii_lines(&mut rng, plan.cols, 4096).into_bytes();
    let per = (plan.duration / 3).max(Duration::from_millis(150));
    let mut metrics = Vec::new();
    let (mut bytes, mut secs) = (0u64, 0.0);
    let mut synced = true;
    for &(size, label) in CHUNKS {
        let payload: Vec<u8> = text.iter().copied().cycle().take(size).collect();
        let run = stream(term, plan, per, &reset_screen(plan), &[payload])?;
        let mbs = run.bytes as f64 / 1e6 / run.secs.max(f64::EPSILON);
        metrics.push(Metric::new(format!("write {label}"), mbs, "MB/s"));
        bytes += run.bytes;
        secs += run.secs;
        synced &= run.synced;
        if term.aborted() {
            break;
        }
    }
    Ok(BenchResult {
        id: "bandwidth",
        title: "pty bandwidth by write() size (ASCII scroll)".into(),
        bytes,
        secs,
        synced,
        metrics,
        samples: Vec::new(),
        note: None,
        skipped: None,
    })
}

/// Samples round-trip times for `make()` followed by a CPR.
fn sample_rtt(
    term: &mut Term,
    budget: Duration,
    mut make: impl FnMut(usize) -> String,
) -> io::Result<Vec<f64>> {
    let start = Instant::now();
    let mut v = Vec::new();
    while start.elapsed() < budget && v.len() < 2000 {
        let payload = make(v.len());
        let t = Instant::now();
        term.send(payload)?;
        if term.cpr(Duration::from_secs(2))?.is_none() {
            break;
        }
        v.push(t.elapsed().as_secs_f64() * 1000.0);
        if term.aborted() {
            break;
        }
    }
    Ok(v)
}

/// Guesses a refresh-locked period from round-trip samples that cluster tightly.
fn refresh_hint(samples: &[f64]) -> Option<f64> {
    if samples.len() < 30 {
        return None;
    }
    let mut v = samples.to_vec();
    v.sort_by(f64::total_cmp);
    let (p10, p50, p90) = (
        percentile(&v, 0.1),
        percentile(&v, 0.5),
        percentile(&v, 0.9),
    );
    ((4.0..=40.0).contains(&p50) && (p90 - p10) / p50 < 0.35).then(|| 1000.0 / p50)
}

fn bench_latency(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    if !plan.can_sync {
        return Ok(BenchResult::skipped(
            "latency",
            "Round-trip latency",
            "terminal does not answer CPR",
        ));
    }
    let half = plan.duration / 2;
    term.send(reset_screen(plan))?;
    let bare = sample_rtt(term, half, |_| String::new())?;
    let cols = plan.cols;
    let dirty = sample_rtt(term, half, |i| {
        let mut s = String::from("\x1b[1;1H");
        w!(
            s,
            "\x1b[48;2;{};{};{}m",
            i % 256,
            (i * 7) % 256,
            (i * 13) % 256
        );
        s.push_str(&" ".repeat(cols));
        s.push_str("\x1b[0m");
        s
    })?;
    Ok(BenchResult {
        id: "latency",
        title: "Round-trip latency".into(),
        bytes: 0,
        secs: plan.duration.as_secs_f64(),
        synced: true,
        metrics: Vec::new(),
        samples: vec![("CPR", bare), ("repaint+CPR", dirty)],
        note: None,
        skipped: None,
    })
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, &b)| acc | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(B64[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn kitty_image(w: usize, h: usize, seed: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            rgb.push(((x * 255 / w) + seed * 37) as u8);
            rgb.push(((y * 255 / h) + seed * 91) as u8);
            rgb.push((((x ^ y) * 3) + seed * 13) as u8);
        }
    }
    let b64 = base64(&rgb);
    let mut out = String::from("\x1b[H");
    let chunks: Vec<&str> = b64
        .as_bytes()
        .chunks(4096)
        .map(|c| std::str::from_utf8(c).expect("base64 is ASCII"))
        .collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            w!(
                out,
                "\x1b_Ga=T,f=24,s={w},v={h},i=1,q=2,C=1,m={more};{c}\x1b\\"
            );
        } else {
            w!(out, "\x1b_Gm={more},q=2;{c}\x1b\\");
        }
    }
    out.into_bytes()
}

fn bench_kitty(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    if !plan.kitty_graphics {
        return Ok(BenchResult::skipped(
            "kitty_images",
            "Kitty graphics protocol image transmit+display",
            "not supported",
        ));
    }
    let (w, h) = (128, 128);
    let images: Vec<Vec<u8>> = (0..4).map(|i| kitty_image(w, h, i)).collect();
    let run = stream(term, plan, plan.duration, "\x1b[0m\x1b[2J", &images)?;
    term.send("\x1b_Ga=d,d=A,q=2\x1b\\")?;
    Ok(finish(
        "kitty_images",
        "Kitty graphics: transmit + display 128x128 RGB (uncompressed, direct)",
        &run,
        &[
            ("images", 1.0, "img/s"),
            ("pixels", (w * h) as f64 / 1e6, "Mpx/s"),
        ],
    ))
}

fn sixel_image(w: usize, h: usize, band_shift: usize) -> Vec<u8> {
    const COLORS: usize = 16;
    let stripe = w / COLORS;
    let mut s = format!("\x1b[H\x1bPq\"1;1;{w};{h}");
    for c in 0..COLORS {
        let hue = c as f64 / COLORS as f64;
        let (r, g, b) = (
            (50.0 + 50.0 * (hue * std::f64::consts::TAU).sin()) as u32,
            (50.0 + 50.0 * (hue * std::f64::consts::TAU + 2.1).sin()) as u32,
            (50.0 + 50.0 * (hue * std::f64::consts::TAU + 4.2).sin()) as u32,
        );
        w!(s, "#{c};2;{r};{g};{b}");
    }
    for band in 0..h.div_ceil(6) {
        for c in 0..COLORS {
            let pos = (c + COLORS - (band + band_shift) % COLORS) % COLORS;
            w!(s, "#{c}");
            if pos > 0 {
                w!(s, "!{}?", pos * stripe);
            }
            w!(s, "!{stripe}~$");
        }
        s.push('-');
    }
    s.push_str("\x1b\\");
    s.into_bytes()
}

fn bench_sixel(term: &mut Term, plan: &Plan) -> io::Result<BenchResult> {
    if !plan.sixel {
        return Ok(BenchResult::skipped(
            "sixel_images",
            "Sixel image display",
            "not supported",
        ));
    }
    let (w, h) = (320, 192);
    let images: Vec<Vec<u8>> = (0..4).map(|i| sixel_image(w, h, i)).collect();
    let run = stream(term, plan, plan.duration, "\x1b[0m\x1b[2J", &images)?;
    Ok(finish(
        "sixel_images",
        "Sixel: display 320x192, 16 colours",
        &run,
        &[
            ("images", 1.0, "img/s"),
            ("pixels", (w * h) as f64 / 1e6, "Mpx/s"),
        ],
    ))
}

fn median(sorted: &[f64]) -> f64 {
    let middle = sorted.len() / 2;
    match sorted.get(middle) {
        Some(&upper) if sorted.len().is_multiple_of(2) => (sorted[middle - 1] + upper) / 2.0,
        Some(&upper) => upper,
        None => 0.0,
    }
}

/// Merges repeated runs: median (with range) for rates, pooled percentiles for latencies.
fn aggregate(runs: Vec<Vec<BenchResult>>) -> Vec<BenchResult> {
    let mut runs = runs.into_iter();
    let mut merged = runs.next().unwrap_or_default();
    let rest: Vec<Vec<BenchResult>> = runs.collect();
    for result in &mut merged {
        let others: Vec<&BenchResult> = rest
            .iter()
            .filter_map(|run| run.iter().find(|other| other.id == result.id))
            .collect();
        for metric in &mut result.metrics {
            let mut values = vec![metric.value];
            values.extend(others.iter().filter_map(|other| {
                let found = other.metrics.iter().find(|m| m.label == metric.label);
                found.map(|m| m.value)
            }));
            values.sort_by(f64::total_cmp);
            metric.min = values.first().copied().unwrap_or(metric.value);
            metric.max = values.last().copied().unwrap_or(metric.value);
            metric.value = median(&values);
        }
        for other in &others {
            result.bytes += other.bytes;
            result.secs += other.secs;
            result.synced &= other.synced;
            for (series, pooled) in &mut result.samples {
                if let Some((_, samples)) = other.samples.iter().find(|(name, _)| name == series) {
                    pooled.extend_from_slice(samples);
                }
            }
        }
        summarise_samples(result);
    }
    merged
}

fn summarise_samples(result: &mut BenchResult) {
    let mut hint = None;
    for (series, samples) in &mut result.samples {
        if samples.is_empty() {
            continue;
        }
        samples.sort_by(f64::total_cmp);
        let stats: &[(&str, f64)] = if *series == "frame" {
            &[("p50", 0.5), ("p95", 0.95), ("p99", 0.99), ("max", 1.0)]
        } else {
            &[
                ("min", 0.0),
                ("p50", 0.5),
                ("p95", 0.95),
                ("p99", 0.99),
                ("max", 1.0),
            ]
        };
        for &(name, p) in stats {
            result.metrics.push(Metric::new(
                format!("{series} {name}"),
                percentile(samples, p),
                "ms",
            ));
        }
        result
            .metrics
            .push(Metric::new(format!("{series} n"), samples.len() as f64, ""));
        if result.id == "latency" {
            hint = refresh_hint(samples).or(hint);
        }
    }
    if result.id == "latency" {
        result.note = Some(match hint {
            Some(hz) => format!(
                "round trips cluster tightly: parsing looks tied to a ~{hz:.0} Hz tick (heuristic refresh-rate estimate)"
            ),
            None => "no refresh-locked clustering detected; terminal answers as fast as it parses"
                .to_string(),
        });
        if let Some(hz) = hint {
            result
                .metrics
                .push(Metric::new("refresh estimate", hz, "Hz"));
        }
    }
}

/// Runs the whole suite `runs` times, stopping early if the user aborts.
///
/// # Errors
///
/// Propagates terminal I/O failures.
pub fn run_all(term: &mut Term, plan: &Plan, runs: usize) -> io::Result<Vec<BenchResult>> {
    type Step = Box<dyn Fn(&mut Term, &Plan) -> io::Result<BenchResult>>;
    let mut steps: Vec<Step> = vec![
        Box::new(bench_latency),
        Box::new(bench_bandwidth),
        Box::new(bench_ascii_scroll),
        Box::new(|t, p| {
            bench_sgr(t, p, "sgr_16", "SGR 16 colours (fg+bg per cell)", |r, s| {
                w!(
                    s,
                    "\x1b[{};{}m",
                    if r.below(2) == 0 {
                        30 + r.below(8)
                    } else {
                        90 + r.below(8)
                    },
                    40 + r.below(8)
                );
            })
        }),
        Box::new(|t, p| {
            bench_sgr(
                t,
                p,
                "sgr_256",
                "SGR 256 colours (fg+bg per cell)",
                |r, s| {
                    w!(s, "\x1b[38;5;{};48;5;{}m", r.below(256), r.below(256));
                },
            )
        }),
        Box::new(|t, p| {
            bench_sgr(
                t,
                p,
                "sgr_truecolor",
                "SGR 24-bit colour (fg+bg per cell)",
                |r, s| {
                    w!(
                        s,
                        "\x1b[38;2;{};{};{};48;2;{};{};{}m",
                        r.below(256),
                        r.below(256),
                        r.below(256),
                        r.below(256),
                        r.below(256),
                        r.below(256)
                    );
                },
            )
        }),
        Box::new(bench_sgr_attrs),
        Box::new(bench_cursor_addressing),
        Box::new(|t, p| bench_frames(t, p, false)),
    ];
    if plan.sync_2026 {
        steps.push(Box::new(|t, p| bench_frames(t, p, true)));
    }
    steps.push(Box::new(bench_frame_roundtrip));
    steps.push(Box::new(|t, p| {
        bench_unicode(
            t,
            p,
            "unicode_cjk",
            "Unicode: CJK wide characters",
            UnicodeKind::Cjk,
        )
    }));
    steps.push(Box::new(|t, p| {
        bench_unicode(
            t,
            p,
            "unicode_emoji",
            "Unicode: wide emoji",
            UnicodeKind::Emoji,
        )
    }));
    steps.push(Box::new(|t, p| {
        bench_unicode(
            t,
            p,
            "unicode_combining",
            "Unicode: base + combining marks",
            UnicodeKind::Combining,
        )
    }));
    steps.push(Box::new(bench_scroll_ops));
    steps.push(Box::new(bench_kitty));
    steps.push(Box::new(bench_sixel));

    // Repeating the suite rather than each test spreads slow drift over every test.
    let mut all = Vec::new();
    for _ in 0..runs {
        let mut results = Vec::new();
        for step in &steps {
            if term.aborted() {
                break;
            }
            results.push(step(term, plan)?);
        }
        all.push(results);
    }
    term.send("\x1b[0m\x1b[r\x1b[2J\x1b[H")?;
    Ok(aggregate(all))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn aggregate_takes_median_and_pools_samples() {
        let run = |rate: f64, rtt: f64| {
            let mut result = BenchResult::skipped("frame_roundtrip", "", "");
            result.metrics = vec![Metric::new("frames", rate, "fps")];
            result.samples = vec![("frame", vec![rtt])];
            vec![result]
        };
        let merged = aggregate(vec![run(30.0, 3.0), run(10.0, 1.0), run(20.0, 90.0)]);
        let get = |label: &str| merged[0].metrics.iter().find(|m| m.label == label).unwrap();
        assert_eq!(
            (get("frames").value, get("frames").min, get("frames").max),
            (20.0, 10.0, 30.0)
        );
        assert_eq!(get("frame p50").value, 3.0);
        assert_eq!(get("frame max").value, 90.0);
        assert_eq!(get("frame n").value, 3.0);
    }

    #[test]
    fn percentile_edges() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile(&v, 0.0), 1.0);
        assert_eq!(percentile(&v, 0.5), 3.0);
        assert_eq!(percentile(&v, 1.0), 5.0);
        assert_eq!(percentile(&[], 0.5), 0.0);
    }

    #[test]
    fn refresh_hint_detects_tight_cluster() {
        let tight: Vec<f64> = (0..60).map(|i| 16.6 + f64::from(i % 3) * 0.1).collect();
        let hz = refresh_hint(&tight).expect("cluster should be detected");
        assert!((hz - 60.0).abs() < 1.5, "got {hz}");
        let spread: Vec<f64> = (0..60).map(|i| 1.0 + f64::from(i)).collect();
        assert!(refresh_hint(&spread).is_none());
    }

    #[test]
    fn sixel_image_is_well_formed() {
        let s = String::from_utf8(sixel_image(320, 192, 0)).unwrap();
        assert!(s.starts_with("\x1b[H\x1bPq\"1;1;320;192"));
        assert!(s.ends_with("\x1b\\"));
        assert_eq!(s.matches('-').count(), 32);
    }
}
