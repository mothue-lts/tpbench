//! tpbench: terminal (pty) paint benchmark.
//!
//! Probes how much of the escape-sequence world a terminal understands, from
//! teletype control characters up to the kitty protocols, and measures how fast it
//! can take output.

mod behavior;
mod bench;
mod env;
mod probe;
mod render;
mod report;
mod term;
mod tty;
mod visual;

use std::error::Error;
use std::fs;
use std::io::{self, IsTerminal as _};
use std::process::ExitCode;
use std::time::Duration;

use bench::Plan;
use env::EnvInfo;
use probe::Probe;
use report::Report;
use term::Term;
use tty::{Tty, WinSize};

const USAGE: &str = "\
tpbench - terminal (pty) paint benchmark

USAGE:
    tpb [OPTIONS]

OPTIONS:
    -q, --quick            Short benchmarks (one run, 0.3 s per test)
    -d, --duration <SEC>   Seconds per benchmark test and run (default 0.5)
        --runs <N>         Repeat the suite N times, report median and range (default 3)
        --size <CxR>       Workload size, independent of the window (default 100x30)
        --json <PATH>      Also write the full result as JSON ('-' = stdout only)
        --no-bench         Probe capabilities only, skip the speed tests
        --visual           Show a colour/glyph test page first (waits for a key)
        --plain            ASCII tables, no colours (also automatic when stdout is not a tty)
    -h, --help             Print this help
    -V, --version          Print version

While running, press q or Ctrl-C to abort. Output goes straight to the terminal,
so stdout can be redirected without affecting the measurement.
";

const MIN_COLS: u16 = 40;
const MIN_ROWS: u16 = 12;

#[derive(Debug)]
struct Config {
    duration: Duration,
    runs: usize,
    size: (u16, u16),
    json: Option<String>,
    bench: bool,
    visual: bool,
    plain: bool,
}

enum Cli {
    Run(Config),
    Exit(&'static str),
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Cli, String> {
    let mut cfg = Config {
        duration: Duration::from_millis(500),
        runs: 3,
        size: (100, 30),
        json: None,
        bench: true,
        visual: false,
        plain: false,
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(Cli::Exit(USAGE)),
            "-V" | "--version" => {
                return Ok(Cli::Exit(concat!("tpbench ", env!("CARGO_PKG_VERSION"), "\n")));
            }
            "-q" | "--quick" => {
                cfg.duration = Duration::from_millis(300);
                cfg.runs = 1;
            }
            "--runs" => {
                let v = it.next().ok_or("--runs needs a value")?;
                cfg.runs = v
                    .parse()
                    .ok()
                    .filter(|runs| (1..=20).contains(runs))
                    .ok_or_else(|| format!("invalid run count '{v}' (1 to 20)"))?;
            }
            "--size" => {
                let v = it.next().ok_or("--size needs a value")?;
                cfg.size = v
                    .split_once('x')
                    .and_then(|(c, r)| Some((c.parse().ok()?, r.parse().ok()?)))
                    .filter(|&(c, r)| {
                        (MIN_COLS..=500).contains(&c) && (MIN_ROWS..=200).contains(&r)
                    })
                    .ok_or_else(|| format!("invalid size '{v}' (expected COLSxROWS)"))?;
            }
            "--no-bench" => cfg.bench = false,
            "--visual" => cfg.visual = true,
            "--plain" => cfg.plain = true,
            "-d" | "--duration" => {
                let v = it.next().ok_or("--duration needs a value")?;
                let secs: f64 = v.parse().map_err(|_| format!("invalid duration '{v}'"))?;
                if !(0.05..=60.0).contains(&secs) {
                    return Err("duration must be between 0.05 and 60 seconds".into());
                }
                cfg.duration = Duration::from_secs_f64(secs);
            }
            "--json" => cfg.json = Some(it.next().ok_or("--json needs a path or '-'")?),
            other => return Err(format!("unknown option '{other}' (try --help)")),
        }
    }
    Ok(Cli::Run(cfg))
}

/// Data gathered while the terminal is in raw mode on the alternate screen.
struct Measured {
    winsize: WinSize,
    probe: Probe,
    benches: Vec<bench::BenchResult>,
    resized: bool,
    aborted: bool,
}

fn measure(term: &mut Term, cfg: &Config, mut ws: WinSize) -> Result<Measured, Box<dyn Error>> {
    let start = term.tty.winsize();
    let start = if start.cols == 0 { ws } else { start };
    if ws.cols == 0 || ws.rows == 0 {
        // Some ptys do not report a size; ask the terminal where the far corner is.
        term.send("\x1b[999;999H")?;
        if let Some((r, c)) = term.cpr(Duration::from_secs(1))? {
            ws.rows = r as u16;
            ws.cols = c as u16;
        }
    }
    if ws.cols < MIN_COLS || ws.rows < MIN_ROWS {
        return Err(format!(
            "terminal is {}x{}; at least {MIN_COLS}x{MIN_ROWS} is required",
            ws.cols, ws.rows
        )
        .into());
    }

    let env = EnvInfo::collect();
    let probe = probe::run(term, &env)?;

    if cfg.visual && !term.aborted() {
        visual::show(term, usize::from(ws.cols))?;
    }

    let mut benches = Vec::new();
    if cfg.bench && !term.aborted() {
        let plan = Plan {
            duration: cfg.duration,
            cols: usize::from(cfg.size.0.min(ws.cols)),
            rows: usize::from(cfg.size.1.min(ws.rows)),
            screen_rows: usize::from(ws.rows),
            can_sync: probe.cpr_ok,
            sync_2026: probe.has("sync_output"),
            kitty_graphics: probe.has("kitty_graphics"),
            sixel: probe.has("sixel"),
        };
        // Terminals differ in their default, and clustering changes the cost of Unicode text.
        let grapheme_mode = probe.has("grapheme_mode");
        if grapheme_mode {
            term.send("\x1b[?2027h")?;
        }
        let results = bench::run_all(term, &plan, cfg.runs);
        if grapheme_mode && !probe.grapheme_mode_set {
            term.send("\x1b[?2027l")?;
        }
        benches = results?;
    }
    let end = term.tty.winsize();
    // A pty that reports no size cannot tell us whether it changed.
    let resized = end.cols != 0 && (end.cols, end.rows) != (start.cols, start.rows);
    Ok(Measured {
        resized,
        winsize: ws,
        probe,
        benches,
        aborted: term.aborted(),
    })
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    let cfg = match parse_args(std::env::args().skip(1))? {
        Cli::Exit(text) => {
            print!("{text}");
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Run(cfg) => cfg,
    };

    let mut tty = Tty::open()
        .map_err(|e| format!("cannot open the terminal ({e}); run tpb inside a terminal"))?;
    let tty_name = tty.name.clone();
    let termios = tty.termios_info();
    let winsize = tty.winsize();
    let env = EnvInfo::collect();

    tty.enter_raw()?;
    let mut term = Term::new(tty);
    term.send("\x1b[?1049h\x1b[?25l\x1b[0m\x1b[2J\x1b[H")?;
    let measured = measure(&mut term, &cfg, winsize);
    drop(term); // leaves the alternate screen and restores the line discipline
    let m = measured?;

    let report = Report {
        env,
        tty_name,
        termios,
        winsize: m.winsize,
        probe: m.probe,
        benches: m.benches,
        bench_seconds: cfg.duration.as_secs_f64(),
        runs: cfg.runs,
        workload: cfg.size,
        resized: m.resized,
        aborted: m.aborted,
        timestamp: report::timestamp_now(),
    };

    let opts = render::Options {
        plain: cfg.plain,
        stdout_tty: io::stdout().is_terminal(),
    };
    match cfg.json.as_deref() {
        Some("-") => println!(
            "{}",
            serde_json::to_string_pretty(&report::render_json(&report))?
        ),
        Some(path) => {
            fs::write(
                path,
                serde_json::to_string_pretty(&report::render_json(&report))? + "\n",
            )
            .map_err(|e| io::Error::new(e.kind(), format!("cannot write {path}: {e}")))?;
            tty::with_ansi_stdout(|| print!("{}", render::render(&report, opts)));
            eprintln!("JSON written to {path}");
        }
        None => tty::with_ansi_stdout(|| print!("{}", render::render(&report, opts))),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("tpb: {e}");
            ExitCode::FAILURE
        }
    }
}
