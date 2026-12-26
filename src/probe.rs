//! Capability probing: what does this terminal answer to, and what does it understand?
//!
//! Two techniques are used. *Query probes* send an escape sequence the terminal can
//! answer (DA1, DECRQM, XTVERSION, kitty queries, ...). *Behaviour probes*
//! (see [`crate::behavior`]) emit a sequence and verify its effect on the cursor via CPR.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io;
use std::time::Duration;

use crate::behavior;
use crate::env::EnvInfo;
use crate::term::{Batch, Reply, Term};

/// Outcome of a single capability check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Yes,
    No,
    Unknown,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
        }
    }
}

/// One row in the capability matrix.
#[derive(Debug, Clone)]
pub struct Feature {
    pub id: &'static str,
    pub group: &'static str,
    pub name: String,
    pub status: Status,
    pub detail: String,
}

impl Feature {
    pub fn new(
        id: &'static str,
        group: &'static str,
        name: impl Into<String>,
        status: Status,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            id,
            group,
            name: name.into(),
            status,
            detail: detail.into(),
        }
    }
}

/// What the terminal says about itself.
#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub xtversion: Option<String>,
    pub da1: Option<Vec<u32>>,
    pub da2: Option<Vec<u32>>,
    pub da3: Option<String>,
    pub xtgettcap: BTreeMap<String, String>,
    pub text_area_px: Option<(u32, u32)>,
    pub cell_px: Option<(u32, u32)>,
    pub sixel_color_registers: Option<u32>,
    pub kitty_keyboard_flags: Option<u32>,
    pub default_fg: Option<String>,
    pub default_bg: Option<String>,
    pub cursor_color: Option<String>,
}

/// Colour capability findings.
#[derive(Debug, Clone, Default)]
pub struct ColorInfo {
    pub colorterm: Option<String>,
    pub term_hint: &'static str,
    pub tcap_colors: Option<u32>,
    pub tcap_rgb: bool,
    /// Number of palette entries (of 256) the terminal reported via OSC 4.
    pub palette_replies: usize,
    /// `Some(true)` when DECRQSS echoed a 24-bit SGR back.
    pub truecolor_decrqss: Option<bool>,
    pub verdict: String,
    pub max_colors: u64,
    /// `"verified"` when a terminal reply proves it, otherwise `"claimed"`.
    pub basis: &'static str,
    pub palette: Vec<Option<String>>,
}

/// Everything learned by [`run`].
#[derive(Debug, Clone, Default)]
pub struct Probe {
    /// False when the terminal never answered the DA1 sentinel.
    pub responsive: bool,
    /// Whether cursor position reports work (needed to time benchmarks).
    pub cpr_ok: bool,
    pub identity: Identity,
    pub colors: ColorInfo,
    pub features: Vec<Feature>,
    /// Whether grapheme clustering (mode 2027) was already on when tpb started.
    pub grapheme_mode_set: bool,
}

impl Probe {
    /// Finds a feature by id.
    pub fn feature(&self, id: &str) -> Option<&Feature> {
        self.features.iter().find(|f| f.id == id)
    }

    /// Whether the feature exists and is supported.
    pub fn has(&self, id: &str) -> bool {
        self.feature(id).is_some_and(|f| f.status == Status::Yes)
    }
}

/// Display order of feature groups, roughly from oldest to newest.
const GROUP_ORDER: &[&str] = &[
    "Queries", "Teletype", "VT100", "xterm", "Input", "Output", "Colour", "Unicode", "Graphics",
    "Kitty",
];

/// DECRQM modes worth reporting: `(mode, feature id, group, name)`.
const MODES: &[(u32, &str, &str, &str)] = &[
    (1000, "mouse_x11", "Input", "Mouse tracking, X11 (1000)"),
    (
        1002,
        "mouse_drag",
        "Input",
        "Mouse button-event tracking (1002)",
    ),
    (
        1003,
        "mouse_any",
        "Input",
        "Mouse any-event tracking (1003)",
    ),
    (1006, "mouse_sgr", "Input", "Mouse SGR encoding (1006)"),
    (
        1016,
        "mouse_pixel",
        "Input",
        "Mouse SGR-pixel coordinates (1016)",
    ),
    (1004, "focus_events", "Input", "Focus in/out events (1004)"),
    (2004, "bracketed_paste", "Input", "Bracketed paste (2004)"),
    (
        2048,
        "inband_resize",
        "Input",
        "In-band resize notifications (2048)",
    ),
    (9001, "win32_input", "Input", "Win32 input mode (9001)"),
    (1049, "alt_screen", "Output", "Alternate screen (1049)"),
    (2026, "sync_output", "Output", "Synchronized output (2026)"),
    (
        2027,
        "grapheme_mode",
        "Output",
        "Grapheme clustering mode (2027)",
    ),
    (
        2031,
        "scheme_notify",
        "Output",
        "Colour-scheme change notifications (2031)",
    ),
    (
        1070,
        "sixel_private_palette",
        "Graphics",
        "Sixel private colour registers (1070)",
    ),
    (
        8452,
        "sixel_cursor_right",
        "Graphics",
        "Sixel cursor placement right of image (8452)",
    ),
];

/// Hex-encodes a string for XTGETTCAP.
fn hex(s: &str) -> String {
    s.bytes().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02X}");
        acc
    })
}

fn unhex(s: &str) -> Option<String> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect();
    bytes.map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Raw digest of a query batch.
#[derive(Default)]
struct Raw {
    modes: HashMap<u32, u32>,
    decrqss: Vec<String>,
    kitty_gfx: Option<String>,
    notification: Option<String>,
    pointer: Option<String>,
    iterm_cell_size: Option<String>,
    color_scheme: Option<u32>,
    id: Identity,
}

fn digest(replies: &[Reply]) -> Raw {
    let mut raw = Raw::default();
    for r in replies {
        match r {
            Reply::Csi {
                prefix,
                inter,
                fin,
                params,
            } => digest_csi(&mut raw, r, prefix, inter, *fin, params),
            Reply::Dcs(s) => digest_dcs(&mut raw, s),
            Reply::Apc(s) => {
                if let Some(rest) = s.strip_prefix('G') {
                    raw.kitty_gfx = Some(rest.to_string());
                }
            }
            Reply::Osc(s) => digest_osc(&mut raw, s),
            Reply::Key(_) => {}
        }
    }
    raw
}

fn digest_csi(raw: &mut Raw, r: &Reply, prefix: &str, inter: &str, fin: char, params: &str) {
    let nums: Vec<u32> = r.nums().into_iter().flatten().collect();
    match (prefix, inter, fin) {
        ("?", "", 'c') => raw.id.da1 = Some(nums),
        (">", "", 'c') => raw.id.da2 = Some(nums),
        ("?", "$", 'y') => {
            if let [mode, value] = nums.as_slice() {
                raw.modes.insert(*mode, *value);
            }
        }
        ("?", "", 'u') => raw.id.kitty_keyboard_flags = nums.first().copied().or(Some(0)),
        ("?", "", 'n') if params.starts_with("997") => {
            raw.color_scheme = nums.get(1).copied();
        }
        ("?", "", 'S') => {
            if let [1, 0, n, ..] = nums.as_slice() {
                raw.id.sixel_color_registers = Some(*n);
            }
        }
        ("", "", 't') => match nums.as_slice() {
            [4, h, w] => raw.id.text_area_px = Some((*w, *h)),
            [6, h, w] => raw.id.cell_px = Some((*w, *h)),
            _ => {}
        },
        _ => {}
    }
}

fn digest_dcs(raw: &mut Raw, s: &str) {
    if let Some(v) = s.strip_prefix(">|") {
        raw.id.xtversion = Some(v.to_string());
    } else if let Some(v) = s.strip_prefix("!|") {
        raw.id.da3 = Some(v.to_string());
    } else if let Some(v) = s.strip_prefix("1$r") {
        raw.decrqss.push(v.to_string());
    } else if s.starts_with("0$r") {
        raw.decrqss.push(String::new());
    } else if let Some(v) = s.strip_prefix("1+r") {
        for pair in v.split(';') {
            let (k, val) = pair.split_once('=').unwrap_or((pair, ""));
            if let (Some(k), Some(val)) = (unhex(k), unhex(val)) {
                raw.id.xtgettcap.insert(k, val);
            }
        }
    }
}

fn digest_osc(raw: &mut Raw, s: &str) {
    let Some((code, rest)) = s.split_once(';') else {
        return;
    };
    match code {
        "10" => raw.id.default_fg = Some(rest.to_string()),
        "11" => raw.id.default_bg = Some(rest.to_string()),
        "12" => raw.id.cursor_color = Some(rest.to_string()),
        "22" => raw.pointer = Some(rest.to_string()),
        "99" => raw.notification = Some(rest.to_string()),
        "1337" if rest.starts_with("ReportCellSize") => {
            raw.iterm_cell_size = Some(rest.to_string());
        }
        _ => {}
    }
}

/// Names for the attributes advertised in DA1.
pub fn da1_attribute(n: u32) -> &'static str {
    match n {
        1 => "132-columns",
        2 => "printer",
        3 => "ReGIS",
        4 => "sixel",
        6 => "selective-erase",
        7 => "soft-fonts",
        8 => "user-defined-keys",
        9 => "national-charsets",
        15 => "technical-charset",
        16 => "locator",
        17 => "terminal-state",
        18 => "windowing",
        21 => "horizontal-scroll",
        22 => "ansi-color",
        23 => "greek",
        28 => "rectangular-editing",
        29 => "ansi-text-locator",
        52 => "clipboard(OSC 52)",
        _ => "",
    }
}

/// Human description of the DA1 conformance level (first parameter).
pub fn da1_level(n: u32) -> &'static str {
    match n {
        1 => "VT101/VT100 class",
        6 => "VT102",
        12 => "VT125",
        62 => "VT220 class",
        63 => "VT320 class",
        64 => "VT420 class",
        65 => "VT520+ class",
        _ => "unknown level",
    }
}

fn mode_status(raw: &Raw, decrqm_works: bool, mode: u32) -> (Status, String) {
    match raw.modes.get(&mode) {
        Some(1) => (Status::Yes, "supported, currently set".into()),
        Some(2) => (Status::Yes, "supported, currently reset".into()),
        Some(3) => (Status::Yes, "permanently set".into()),
        Some(4) => (Status::No, "permanently reset".into()),
        Some(_) => (Status::No, "mode not recognised".into()),
        None if decrqm_works => (Status::No, "no DECRQM reply for this mode".into()),
        None => (Status::Unknown, "terminal does not implement DECRQM".into()),
    }
}

/// Builds the one-shot query string sent to the terminal.
fn main_queries() -> String {
    let mut q = String::new();
    q.push_str("\x1b[>0q"); // XTVERSION
    q.push_str("\x1b[>c"); // DA2
    q.push_str("\x1b[=c"); // DA3
    for (mode, ..) in MODES {
        let _ = write!(q, "\x1b[?{mode}$p");
    }
    q.push_str("\x1b[?u"); // kitty keyboard flags
    q.push_str("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"); // kitty graphics query
    q.push_str("\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\");
    // DECRQSS: set an attribute, ask the terminal to report its SGR state, reset.
    q.push_str("\x1b[38;2;1;2;3m\x1bP$qm\x1b\\\x1b[0m");
    q.push_str("\x1b[4:3m\x1bP$qm\x1b\\\x1b[0m");
    q.push_str("\x1b[58;2;1;2;3m\x1bP$qm\x1b\\\x1b[0m");
    for cap in ["TN", "Co", "RGB"] {
        let _ = write!(q, "\x1bP+q{}\x1b\\", hex(cap));
    }
    q.push_str("\x1b[14t\x1b[16t");
    q.push_str("\x1b[?1;1;0S");
    q.push_str("\x1b[?996n");
    q.push_str("\x1b]99;i=tpb:p=?;\x1b\\");
    q.push_str("\x1b]22;?__current__\x1b\\");
    q.push_str("\x1b]1337;ReportCellSize\x1b\\");
    q
}

/// Asks for all 256 palette entries via OSC 4, in small batches to avoid flooding input.
fn probe_palette(term: &mut Term) -> io::Result<Vec<Option<String>>> {
    let mut palette = vec![None; 256];
    for start in (0..256).step_by(32) {
        let mut q = String::new();
        for i in start..start + 32 {
            let _ = write!(q, "\x1b]4;{i};?\x1b\\");
        }
        let batch = term.query(&q, Duration::from_millis(800))?;
        for r in &batch.replies {
            if let Reply::Osc(s) = r
                && let Some(rest) = s.strip_prefix("4;")
                && let Some((idx, color)) = rest.split_once(';')
                && let Ok(idx) = idx.parse::<usize>()
                && idx < 256
            {
                palette[idx] = Some(color.to_string());
            }
        }
        if !batch.complete {
            break;
        }
    }
    Ok(palette)
}

fn truecolor_from_decrqss(decrqss: &[String]) -> Option<bool> {
    if decrqss.is_empty() {
        return None;
    }
    Some(
        decrqss
            .iter()
            .any(|s| s.contains("38:2") || s.contains("38;2")),
    )
}

fn assess_colors(
    env: &EnvInfo,
    id: &Identity,
    palette: Vec<Option<String>>,
    tc: Option<bool>,
) -> ColorInfo {
    let term = env.get("TERM").unwrap_or("");
    let colorterm = env.get("COLORTERM").map(str::to_string);
    let claims_direct = colorterm
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("truecolor") || c.eq_ignore_ascii_case("24bit"))
        || term.contains("direct");
    let tcap_colors = id.xtgettcap.get("Co").and_then(|v| v.parse().ok());
    let tcap_rgb = id.xtgettcap.contains_key("RGB");
    let term_hint = if term.contains("direct") {
        "direct"
    } else if term.contains("256color") {
        "256color"
    } else if term.is_empty() || term == "dumb" {
        "none"
    } else {
        "plain"
    };
    let palette_replies = palette.iter().flatten().count();

    let (max_colors, basis, verdict) = if tc == Some(true) {
        (1 << 24, "verified", "24-bit true colour (16,777,216)")
    } else if tcap_rgb {
        (
            1 << 24,
            "verified",
            "24-bit true colour (16,777,216) per XTGETTCAP RGB",
        )
    } else if claims_direct && tc != Some(false) {
        (
            1 << 24,
            "claimed",
            "24-bit true colour (16,777,216), claimed via COLORTERM/TERM only",
        )
    } else if palette_replies >= 256 || tcap_colors.is_some_and(|c| c >= 256) {
        (256, "verified", "256 colours")
    } else if term_hint == "256color" {
        (256, "claimed", "256 colours, claimed via TERM only")
    } else if palette_replies >= 16 || tcap_colors.is_some_and(|c| c >= 16) {
        (16, "verified", "16 colours")
    } else if cfg!(windows) && term.is_empty() && tc != Some(false) {
        // TERM is normally unset on Windows, so its absence says nothing. Every console
        // with escape sequence support since Windows 10 1703 takes 24-bit SGR.
        (
            1 << 24,
            "claimed",
            "24-bit true colour (16,777,216), assumed from the Windows console",
        )
    } else if term_hint == "none" {
        (2, "claimed", "monochrome (TERM unset or dumb)")
    } else {
        (8, "claimed", "8/16 colours (nothing better detected)")
    };

    ColorInfo {
        colorterm,
        term_hint,
        tcap_colors,
        tcap_rgb,
        palette_replies,
        truecolor_decrqss: tc,
        verdict: verdict.to_string(),
        max_colors,
        basis,
        palette,
    }
}

/// Runs all probes.
///
/// # Errors
///
/// Propagates terminal I/O failures.
pub fn run(term: &mut Term, env: &EnvInfo) -> io::Result<Probe> {
    let batch: Batch = term.query(&main_queries(), Duration::from_millis(2000))?;
    let responsive = batch.complete;
    let raw = digest(&batch.replies);
    let decrqm_works = !raw.modes.is_empty();

    let palette = if responsive {
        probe_palette(term)?
    } else {
        vec![None; 256]
    };
    let tc = truecolor_from_decrqss(&raw.decrqss);
    let colors = assess_colors(env, &raw.id, palette, tc);

    let mut features = Vec::new();
    identity_features(&mut features, &raw, responsive, decrqm_works);

    for &(mode, id, group, name) in MODES {
        let (status, detail) = mode_status(&raw, decrqm_works, mode);
        features.push(Feature::new(id, group, name, status, detail));
    }

    color_features(&mut features, &raw, &colors);
    graphics_and_kitty_features(&mut features, &raw);
    features.push(Feature::new(
        "clipboard",
        "Output",
        "Clipboard access (OSC 52)",
        match &raw.id.da1 {
            Some(a) if a.contains(&52) => Status::Yes,
            Some(_) => Status::Unknown,
            None => Status::Unknown,
        },
        "advertised in DA1 attribute 52; not otherwise verifiable",
    ));

    let cpr_ok = responsive || term.cpr(Duration::from_millis(600))?.is_some();
    if cpr_ok {
        let g2027 = features
            .iter()
            .any(|f| f.id == "grapheme_mode" && f.status == Status::Yes);
        features.extend(behavior::run(term, g2027)?);
    }

    features.sort_by_key(|f| {
        GROUP_ORDER
            .iter()
            .position(|g| *g == f.group)
            .unwrap_or(usize::MAX)
    });
    Ok(Probe {
        responsive,
        cpr_ok,
        identity: raw.id,
        colors,
        features,
        grapheme_mode_set: matches!(raw.modes.get(&2027), Some(1 | 3)),
    })
}

fn identity_features(out: &mut Vec<Feature>, raw: &Raw, responsive: bool, decrqm_works: bool) {
    let yn = |b: bool| if b { Status::Yes } else { Status::No };
    let id = &raw.id;
    let da1_detail = id.da1.as_ref().map_or_else(
        || String::from("no reply"),
        |a| {
            let mut s = a
                .first()
                .map(|&n| da1_level(n).to_string())
                .unwrap_or_default();
            let names: Vec<&str> = a
                .iter()
                .skip(1)
                .map(|&n| da1_attribute(n))
                .filter(|n| !n.is_empty())
                .collect();
            if !names.is_empty() {
                let _ = write!(s, " + {}", names.join(", "));
            }
            s
        },
    );
    out.push(Feature::new(
        "da1",
        "Queries",
        "Primary device attributes (DA1)",
        yn(responsive),
        da1_detail,
    ));
    out.push(Feature::new(
        "da2",
        "Queries",
        "Secondary device attributes (DA2)",
        yn(id.da2.is_some()),
        id.da2.as_ref().map_or(String::new(), |v| format!("{v:?}")),
    ));
    out.push(Feature::new(
        "xtversion",
        "Queries",
        "Terminal name/version (XTVERSION)",
        yn(id.xtversion.is_some()),
        id.xtversion.clone().unwrap_or_default(),
    ));
    out.push(Feature::new(
        "decrqm",
        "Queries",
        "Mode reports (DECRQM)",
        yn(decrqm_works),
        format!("{} modes answered", raw.modes.len()),
    ));
    out.push(Feature::new(
        "decrqss",
        "Queries",
        "Setting reports (DECRQSS)",
        yn(!raw.decrqss.is_empty()),
        raw.decrqss.join(" | "),
    ));
    out.push(Feature::new(
        "xtgettcap",
        "Queries",
        "Termcap queries (XTGETTCAP)",
        yn(!id.xtgettcap.is_empty()),
        id.xtgettcap
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" "),
    ));
    out.push(Feature::new(
        "pixel_size",
        "Queries",
        "Pixel geometry reports (XTWINOPS 14t/16t)",
        yn(id.text_area_px.is_some() || id.cell_px.is_some()),
        format!("text area {:?}, cell {:?}", id.text_area_px, id.cell_px),
    ));
}

fn color_features(out: &mut Vec<Feature>, raw: &Raw, c: &ColorInfo) {
    let yn = |b: bool| if b { Status::Yes } else { Status::No };
    let tc_status = match (c.truecolor_decrqss, c.basis, c.max_colors >= 1 << 24) {
        (Some(true), ..) => Status::Yes,
        (Some(false), ..) => Status::No,
        (None, _, true) => Status::Yes,
        (None, ..) => Status::No,
    };
    out.push(Feature::new(
        "truecolor",
        "Colour",
        "24-bit true colour (SGR 38;2 / 48;2)",
        tc_status,
        format!("{} ({})", c.verdict, c.basis),
    ));
    let pal = if c.palette_replies >= 256 || c.max_colors >= 256 {
        Status::Yes
    } else {
        Status::No
    };
    out.push(Feature::new(
        "pal256",
        "Colour",
        "256-colour palette (SGR 38;5 / 48;5)",
        pal,
        format!("OSC 4 reported {}/256 entries", c.palette_replies),
    ));
    out.push(Feature::new(
        "osc_color_query",
        "Colour",
        "Default colour queries (OSC 10/11)",
        yn(raw.id.default_fg.is_some() || raw.id.default_bg.is_some()),
        format!(
            "fg {} bg {}",
            raw.id.default_fg.as_deref().unwrap_or("-"),
            raw.id.default_bg.as_deref().unwrap_or("-")
        ),
    ));
    let dec = !raw.decrqss.is_empty();
    let dstat = |hit: bool| {
        if hit {
            Status::Yes
        } else if dec {
            Status::No
        } else {
            Status::Unknown
        }
    };
    out.push(Feature::new(
        "curly_underline",
        "Colour",
        "Styled underlines (SGR 4:3 curly)",
        dstat(raw.decrqss.iter().any(|s| s.contains("4:3"))),
        "verified through DECRQSS echo",
    ));
    out.push(Feature::new(
        "underline_color",
        "Colour",
        "Underline colour (SGR 58)",
        // Some terminals (Ghostty) support SGR 58 but omit it from DECRQSS replies,
        // so a missing echo proves nothing.
        if raw
            .decrqss
            .iter()
            .any(|s| s.contains("58:2") || s.contains("58;2"))
        {
            Status::Yes
        } else {
            Status::Unknown
        },
        "echoed by DECRQSS if supported; many terminals omit SGR 58 from the reply, so absence is inconclusive",
    ));
    out.push(Feature::new(
        "scheme_report",
        "Colour",
        "Colour-scheme query (CSI ? 996 n)",
        yn(raw.color_scheme.is_some()),
        match raw.color_scheme {
            Some(1) => "dark",
            Some(2) => "light",
            Some(_) => "reported",
            None => "no reply",
        },
    ));
}

fn graphics_and_kitty_features(out: &mut Vec<Feature>, raw: &Raw) {
    let yn = |b: bool| if b { Status::Yes } else { Status::No };
    let id = &raw.id;
    let sixel = match &id.da1 {
        Some(a) => yn(a.contains(&4)),
        None => Status::Unknown,
    };
    out.push(Feature::new(
        "sixel",
        "Graphics",
        "Sixel graphics",
        sixel,
        id.sixel_color_registers.map_or_else(
            || {
                if sixel == Status::Yes {
                    "advertised in DA1 attribute 4".to_string()
                } else {
                    "not advertised in DA1 (attribute 4 absent)".to_string()
                }
            },
            |n| format!("{n} colour registers"),
        ),
    ));
    out.push(Feature::new(
        "kitty_graphics",
        "Graphics",
        "Kitty graphics protocol",
        yn(raw.kitty_gfx.is_some()),
        raw.kitty_gfx
            .clone()
            .unwrap_or_else(|| "no reply to APC G query".into()),
    ));
    out.push(Feature::new(
        "iterm2_proto",
        "Graphics",
        "iTerm2 proprietary protocol (OSC 1337)",
        yn(raw.iterm_cell_size.is_some()),
        raw.iterm_cell_size
            .clone()
            .unwrap_or_else(|| "no ReportCellSize reply".into()),
    ));
    out.push(Feature::new(
        "kitty_keyboard",
        "Kitty",
        "Kitty keyboard protocol (CSI ? u)",
        yn(id.kitty_keyboard_flags.is_some()),
        id.kitty_keyboard_flags
            .map_or(String::from("no reply"), |f| format!("current flags {f}")),
    ));
    out.push(Feature::new(
        "kitty_notify",
        "Kitty",
        "Kitty desktop notifications (OSC 99)",
        yn(raw.notification.is_some()),
        raw.notification
            .clone()
            .unwrap_or_else(|| "no reply".into()),
    ));
    out.push(Feature::new(
        "kitty_pointer",
        "Kitty",
        "Kitty pointer shapes (OSC 22)",
        yn(raw.pointer.is_some()),
        raw.pointer.clone().unwrap_or_else(|| "no reply".into()),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{parse, split_nums};

    #[test]
    fn hex_roundtrip() {
        assert_eq!(hex("TN"), "544E");
        assert_eq!(unhex("544E").as_deref(), Some("TN"));
    }

    #[test]
    fn digests_kitty_style_batch() {
        let input = b"\x1bP>|kitty(0.40.0)\x1b\\\x1b[?2026;2$y\x1b[?2027;1$y\x1b[?0u\x1b_Gi=31;OK\x1b\\\x1b[?62;4c";
        let (replies, _) = parse(input);
        let raw = digest(&replies);
        assert_eq!(raw.id.xtversion.as_deref(), Some("kitty(0.40.0)"));
        assert_eq!(raw.modes.get(&2026), Some(&2));
        assert_eq!(raw.id.kitty_keyboard_flags, Some(0));
        assert_eq!(raw.kitty_gfx.as_deref(), Some("i=31;OK"));
        assert_eq!(raw.id.da1, Some(vec![62, 4]));
    }

    #[test]
    fn decrqss_truecolor_detection() {
        assert_eq!(
            truecolor_from_decrqss(&["0;38:2::1:2:3m".into()]),
            Some(true)
        );
        assert_eq!(
            truecolor_from_decrqss(&["0;38;2;1;2;3m".into()]),
            Some(true)
        );
        assert_eq!(truecolor_from_decrqss(&["0;38;5;16m".into()]), Some(false));
        assert_eq!(truecolor_from_decrqss(&[]), None);
    }

    #[test]
    fn split_nums_handles_colons() {
        assert_eq!(
            split_nums("38:2::1"),
            vec![Some(38), Some(2), None, Some(1)]
        );
    }
}
