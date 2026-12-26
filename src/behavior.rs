//! Behavioural probes: emit a sequence, then check where the cursor ended up.
//!
//! A terminal that implements a sequence leaves the cursor in a predictable cell.
//! One that ignores or misparses it does not. The cursor position report (CPR) is
//! the only feedback channel that every ANSI-ish terminal provides.

use std::io;
use std::time::Duration;

use crate::probe::{Feature, Status};
use crate::term::Term;

const CPR_TIMEOUT: Duration = Duration::from_millis(800);
const RESET: &str = "\x1b[0m\x1b[r\x1b[?6l\x1b[?7h";

struct Case {
    id: &'static str,
    group: &'static str,
    name: &'static str,
    seq: String,
    /// Expected row; `None` means "do not care".
    row: Option<u32>,
    col: u32,
    /// Retry with grapheme clustering (DECSET 2027) when the first attempt fails.
    retry_2027: bool,
}

impl Case {
    fn new(
        id: &'static str,
        group: &'static str,
        name: &'static str,
        seq: impl Into<String>,
        row: u32,
        col: u32,
    ) -> Self {
        Self {
            id,
            group,
            name,
            seq: seq.into(),
            row: Some(row),
            col,
            retry_2027: false,
        }
    }

    /// A text-width case: prints `text` at the top-left and expects `width` columns advance.
    fn width(
        id: &'static str,
        name: &'static str,
        text: &str,
        width: u32,
        retry_2027: bool,
    ) -> Self {
        Self {
            id,
            group: "Unicode",
            name,
            seq: text.to_string(),
            row: Some(1),
            col: 1 + width,
            retry_2027,
        }
    }
}

fn cases(cols: u32) -> Vec<Case> {
    let mut v = vec![
        Case::new(
            "bs_cr_lf",
            "Teletype",
            "BS / CR / LF control characters",
            "\x1b[5;5Hab\x08\n\r",
            6,
            1,
        ),
        Case::new("ht", "Teletype", "Horizontal tab (HT)", "\x1b[1;1H\t", 1, 9),
        Case::new(
            "cup",
            "VT100",
            "Cursor positioning (CUP)",
            "\x1b[5;10H",
            5,
            10,
        ),
        Case::new(
            "cursor_moves",
            "VT100",
            "Relative cursor moves (CUU/CUD/CUF/CUB)",
            "\x1b[10;10H\x1b[2A\x1b[3C\x1b[1B\x1b[4D",
            9,
            9,
        ),
        Case::new(
            "cha_vpa",
            "VT100",
            "Absolute column/row (CHA, VPA)",
            "\x1b[3;3H\x1b[20G\x1b[7d",
            7,
            20,
        ),
        Case::new(
            "cnl_cpl",
            "VT100",
            "Next/previous line (CNL, CPL)",
            "\x1b[10;10H\x1b[2E\x1b[1F",
            11,
            1,
        ),
        Case::new(
            "ind_ri",
            "VT100",
            "IND / NEL / RI",
            "\x1b[5;5H\x1bD\x1bE\x1bM",
            6,
            1,
        ),
        Case::new(
            "decsc",
            "VT100",
            "Save/restore cursor (DECSC/DECRC)",
            "\x1b[4;4H\x1b7\x1b[10;10H\x1b8",
            4,
            4,
        ),
        Case::new(
            "scosc",
            "VT100",
            "Save/restore cursor (CSI s / CSI u)",
            "\x1b[4;4H\x1b[s\x1b[10;10H\x1b[u",
            4,
            4,
        ),
        Case::new(
            "decstbm",
            "VT100",
            "Scroll region (DECSTBM)",
            "\x1b[3;5r\x1b[5;1H\n",
            5,
            1,
        ),
        Case::new(
            "decom",
            "VT100",
            "Origin mode (DECOM)",
            "\x1b[3;10r\x1b[?6h\x1b[99;1H",
            8,
            1,
        ),
        Case::new(
            "autowrap",
            "VT100",
            "Auto-wrap at right margin (DECAWM)",
            format!("\x1b[3;{cols}Hab"),
            4,
            2,
        ),
        Case::new(
            "rep",
            "xterm",
            "Repeat character (REP)",
            "\x1b[2;1Ha\x1b[4b",
            2,
            6,
        ),
        Case::new(
            "cht_cbt",
            "xterm",
            "Tab forward/back (CHT, CBT)",
            "\x1b[1;1H\x1b[2I\x1b[1Z",
            1,
            9,
        ),
    ];
    v.extend([
        Case::width("w_ascii", "ASCII narrow", "abc", 3, false),
        Case::width("w_cjk", "East Asian wide (CJK)", "全角", 4, false),
        Case::width("w_emoji", "Wide emoji (U+1F600)", "\u{1F600}", 2, false),
        Case::width(
            "w_combining",
            "Combining mark (e + U+0301)",
            "e\u{301}",
            1,
            false,
        ),
        Case::width(
            "w_vs16",
            "VS16 emoji presentation (U+2764 U+FE0F)",
            "\u{2764}\u{fe0f}",
            2,
            true,
        ),
        Case::width(
            "w_zwj",
            "ZWJ emoji sequence (family)",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            2,
            true,
        ),
        Case::width(
            "w_flag",
            "Regional-indicator flag (JP)",
            "\u{1F1EF}\u{1F1F5}",
            2,
            true,
        ),
        Case::width(
            "w_skin",
            "Skin-tone modifier",
            "\u{1F44D}\u{1F3FD}",
            2,
            true,
        ),
        Case::width(
            "w_hangul",
            "Hangul jamo syllable cluster",
            "\u{1100}\u{1161}\u{11a8}",
            2,
            true,
        ),
    ]);
    v.push(Case::new(
        "osc8",
        "Output",
        "Hyperlinks (OSC 8) parse cleanly",
        "\x1b[1;1H\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
        1,
        5,
    ));
    v.push(Case::new(
        "text_sizing",
        "Kitty",
        "Text sizing protocol (OSC 66, explicit width)",
        "\x1b[1;1H\x1b]66;w=3;x\x1b\\",
        1,
        4,
    ));
    v
}

fn run_once(term: &mut Term, seq: &str) -> io::Result<Option<(u32, u32)>> {
    term.send(format!("{RESET}\x1b[2J\x1b[1;1H{seq}"))?;
    let pos = term.cpr(CPR_TIMEOUT)?;
    term.send(RESET)?;
    Ok(pos)
}

fn matches(case: &Case, pos: (u32, u32)) -> bool {
    case.row.is_none_or(|r| r == pos.0) && pos.1 == case.col
}

fn describe(case: &Case, pos: Option<(u32, u32)>) -> String {
    match pos {
        None => "no cursor position reply".into(),
        Some((r, c)) => match case.row {
            Some(er) => format!("cursor at {r};{c}, expected {er};{}", case.col),
            None => format!("cursor col {c}, expected {}", case.col),
        },
    }
}

/// Re-creates default tab stops (every 8 columns) after the tab-stop experiment.
fn restore_tabs(term: &mut Term, cols: u32) -> io::Result<()> {
    let mut s = String::from("\x1b[3g");
    let mut c = 9;
    while c <= cols {
        s.push_str(&format!("\x1b[1;{c}H\x1bH"));
        c += 8;
    }
    s.push_str("\x1b[1;1H");
    term.send(s)
}

/// Runs the behavioural test suite.
///
/// `grapheme_mode` says whether DECRQM reported mode 2027, enabling a retry for
/// grapheme-cluster cases with the mode switched on.
///
/// # Errors
///
/// Propagates terminal I/O failures.
pub fn run(term: &mut Term, grapheme_mode: bool) -> io::Result<Vec<Feature>> {
    // Measure real width using a far-away cursor position.
    term.send("\x1b[999;999H")?;
    let size = term.cpr(CPR_TIMEOUT)?;
    let cols = size.map_or(80, |(_, c)| c).max(20);

    let mut out = Vec::new();
    // Tab-stop experiment (HTS/TBC): cannot be expressed as a plain Case.
    let tabs = run_once(term, "\x1b[3g\x1b[1;5H\x1bH\x1b[1;1H\t")?;
    restore_tabs(term, cols)?;
    out.push(Feature::new(
        "tabstops",
        "VT100",
        "Programmable tab stops (HTS/TBC)",
        status_of(tabs, Some(1), 5),
        tabs.map_or("no cursor position reply".to_string(), |(r, c)| {
            format!("cursor at {r};{c}, expected 1;5")
        }),
    ));

    for case in cases(cols) {
        if term.aborted() {
            break;
        }
        let mut pos = run_once(term, &case.seq)?;
        let mut detail = describe(&case, pos);
        let mut ok = pos.is_some_and(|p| matches(&case, p));
        if !ok && case.retry_2027 && grapheme_mode {
            term.send("\x1b[?2027h")?;
            let retry = run_once(term, &case.seq)?;
            term.send("\x1b[?2027l")?;
            if retry.is_some_and(|p| matches(&case, p)) {
                ok = true;
                pos = retry;
                detail = "correct only after enabling mode 2027 (grapheme clustering)".into();
            }
        }
        // xterm.js honours origin mode but reports CPR in absolute rows: the region
        // bottom (10) instead of 8. Ignoring DECOM would land on the last screen row.
        if !ok && case.id == "decom" && pos == Some((10, 1)) {
            ok = true;
            detail = "origin mode works, but CPR reports absolute rows".into();
        }
        let status = match (ok, pos) {
            (true, _) => Status::Yes,
            (false, None) => Status::Unknown,
            (false, Some(_)) => Status::No,
        };
        if ok && detail.starts_with("cursor") {
            detail = "verified by cursor position".into();
        }
        out.push(Feature::new(case.id, case.group, case.name, status, detail));
    }
    term.send(format!("{RESET}\x1b[2J\x1b[1;1H"))?;
    Ok(out)
}

fn status_of(pos: Option<(u32, u32)>, row: Option<u32>, col: u32) -> Status {
    match pos {
        None => Status::Unknown,
        Some((r, c)) if row.is_none_or(|x| x == r) && c == col => Status::Yes,
        Some(_) => Status::No,
    }
}
