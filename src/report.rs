//! Human-readable and JSON rendering of the collected results.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bench::BenchResult;
use crate::env::EnvInfo;
use crate::probe::{Probe, Status};
use crate::tty::{TermiosInfo, WinSize};

/// Everything `tpb` learned in one run.
#[derive(Debug)]
pub struct Report {
    pub env: EnvInfo,
    pub tty_name: String,
    /// `None` on Windows, which has no line discipline.
    pub termios: Option<TermiosInfo>,
    pub winsize: WinSize,
    pub probe: Probe,
    pub benches: Vec<BenchResult>,
    pub bench_seconds: f64,
    pub runs: usize,
    /// Requested workload size; it is cut down when the window is smaller.
    pub workload: (u16, u16),
    /// The window changed size while tpb was running.
    pub resized: bool,
    pub aborted: bool,
    pub timestamp: String,
}

/// A rung on the compatibility ladder from teletype to kitty.
struct Tier {
    name: &'static str,
    summary: &'static str,
    ids: &'static [&'static str],
    need: usize,
}

const TIERS: &[Tier] = &[
    Tier {
        name: "Teletype",
        summary: "printable text, CR/LF/BS/TAB",
        ids: &["bs_cr_lf", "ht"],
        need: 2,
    },
    Tier {
        name: "VT100 / ANSI",
        summary: "cursor addressing, scroll regions, save/restore, wrap, origin mode",
        ids: &[
            "cup",
            "cursor_moves",
            "cha_vpa",
            "cnl_cpl",
            "ind_ri",
            "decsc",
            "decstbm",
            "decom",
            "autowrap",
            "tabstops",
        ],
        need: 10,
    },
    Tier {
        name: "xterm / VT220+",
        summary: "256 colours, SGR mouse, bracketed paste, focus events, REP, CHT/CBT",
        ids: &[
            "pal256",
            "mouse_sgr",
            "bracketed_paste",
            "focus_events",
            "rep",
            "cht_cbt",
        ],
        need: 6,
    },
    Tier {
        name: "Modern",
        summary: "true colour, styled underlines, sync output, hyperlinks, grapheme clusters",
        ids: &[
            "truecolor",
            "curly_underline",
            "sync_output",
            "osc8",
            "w_zwj",
        ],
        need: 5,
    },
    Tier {
        name: "Inline graphics",
        summary: "at least one of sixel / kitty graphics / iTerm2 images",
        ids: &["sixel", "kitty_graphics", "iterm2_proto"],
        need: 1,
    },
    Tier {
        name: "Kitty-class",
        summary: "kitty keyboard + graphics + notifications + pointer shapes + text sizing",
        ids: &[
            "kitty_keyboard",
            "kitty_graphics",
            "kitty_notify",
            "kitty_pointer",
            "text_sizing",
        ],
        need: 5,
    },
];

/// Result of evaluating one tier.
pub struct TierResult {
    pub name: &'static str,
    pub summary: &'static str,
    pub passed: usize,
    /// Items that could not be verified either way.
    pub unknown: usize,
    pub total: usize,
    pub need: usize,
}

impl TierResult {
    pub fn ok(&self) -> bool {
        self.passed >= self.need
    }
}

pub fn evaluate_tiers(probe: &Probe) -> Vec<TierResult> {
    TIERS
        .iter()
        .map(|t| TierResult {
            name: t.name,
            summary: t.summary,
            passed: t.ids.iter().filter(|id| probe.has(id)).count(),
            unknown: t
                .ids
                .iter()
                .filter(|id| {
                    probe
                        .feature(id)
                        .is_none_or(|f| f.status == Status::Unknown)
                })
                .count(),
            total: t.ids.len(),
            need: t.need,
        })
        .collect()
}

/// Formats a rate with an SI-style suffix.
pub fn fmt_rate(v: f64) -> String {
    if v >= 1e9 {
        format!("{:.2}G", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.2}M", v / 1e6)
    } else if v >= 1e4 {
        format!("{:.1}k", v / 1e3)
    } else if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

/// Renders the JSON report.
pub fn render_json(r: &Report) -> Value {
    let tiers = evaluate_tiers(&r.probe);
    let id = &r.probe.identity;
    let c = &r.probe.colors;
    json!({
        "tool": { "name": "tpbench", "version": env!("CARGO_PKG_VERSION") },
        "timestamp": r.timestamp,
        "aborted": r.aborted,
        "environment": {
            "os": r.env.os,
            "arch": r.env.arch,
            "multiplexer": r.env.multiplexer(),
            "ssh": r.env.over_ssh(),
            "variables": r.env.vars.iter().map(|v| (v.name.to_string(), json!(v.value))).collect::<serde_json::Map<_, _>>(),
        },
        "tty": {
            "name": r.tty_name,
            "cols": r.winsize.cols,
            "rows": r.winsize.rows,
            "xpixel": r.winsize.xpixel,
            "ypixel": r.winsize.ypixel,
            "termios": r.termios.as_ref().map(|t| json!({
                "ispeed": t.ispeed,
                "ospeed": t.ospeed,
                "csize": t.csize_bits,
                "icanon": t.icanon,
                "echo": t.echo,
                "isig": t.isig,
                "opost": t.opost,
                "onlcr": t.onlcr,
                "iutf8": t.iutf8,
            })),
        },
        "identity": {
            "responsive": r.probe.responsive,
            "cpr_ok": r.probe.cpr_ok,
            "xtversion": id.xtversion,
            "da1": id.da1,
            "da2": id.da2,
            "da3": id.da3,
            "terminfo_caps": id.xtgettcap,
            "text_area_px": id.text_area_px,
            "cell_px": id.cell_px,
            "sixel_color_registers": id.sixel_color_registers,
            "kitty_keyboard_flags": id.kitty_keyboard_flags,
            "default_fg": id.default_fg,
            "default_bg": id.default_bg,
        },
        "tiers": tiers.iter().map(|t| json!({
            "name": t.name, "summary": t.summary, "passed": t.passed, "unverifiable": t.unknown,
            "total": t.total, "need": t.need, "ok": t.ok(),
        })).collect::<Vec<_>>(),
        "colors": {
            "verdict": c.verdict,
            "max_colors": c.max_colors,
            "basis": c.basis,
            "colorterm": c.colorterm,
            "term_hint": c.term_hint,
            "terminfo_colors": c.tcap_colors,
            "terminfo_rgb": c.tcap_rgb,
            "osc4_palette_replies": c.palette_replies,
            "decrqss_truecolor": c.truecolor_decrqss,
            "palette": c.palette,
        },
        "features": r.probe.features.iter().map(|f| json!({
            "id": f.id, "group": f.group, "name": f.name,
            "status": f.status.as_str(), "detail": f.detail,
        })).collect::<Vec<_>>(),
        "workload": {
            "cols": r.workload.0.min(r.winsize.cols),
            "rows": r.workload.1.min(r.winsize.rows),
            "requested_cols": r.workload.0,
            "requested_rows": r.workload.1,
            "runs": r.runs,
            "seconds_per_test": r.bench_seconds,
            "resized_during_run": r.resized,
        },
        "benchmarks": r.benches.iter().map(|b| json!({
            "id": b.id,
            "title": b.title,
            "skipped": b.skipped,
            "synced": b.synced,
            "bytes": b.bytes,
            "seconds": b.secs,
            "note": b.note,
            "metrics": b.metrics.iter().map(|m| json!({
                "label": m.label, "value": m.value, "min": m.min, "max": m.max, "unit": m.unit,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_epoch(secs)
}

fn format_epoch(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_formatting() {
        assert_eq!(format_epoch(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_epoch(1_000_000_000), "2001-09-09T01:46:40Z");
        assert_eq!(format_epoch(1_782_950_400), "2026-07-02T00:00:00Z");
    }

    #[test]
    fn rate_formatting() {
        assert_eq!(fmt_rate(12.345), "12.35");
        assert_eq!(fmt_rate(250.0), "250");
        assert_eq!(fmt_rate(25_000.0), "25.0k");
        assert_eq!(fmt_rate(3_500_000.0), "3.50M");
    }
}
