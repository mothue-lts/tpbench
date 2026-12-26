//! Raw access to the controlling terminal (`/dev/tty`, or the console on Windows).
//!
//! All terminal I/O bypasses stdout so that it can be redirected
//! (for example `tpb --json - > result.json`) without disturbing the measurement.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{Tty, with_ansi_stdout};
#[cfg(windows)]
pub use windows::{Tty, with_ansi_stdout};

/// Terminal geometry in cells and, where known, pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct WinSize {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

/// Snapshot of the line-discipline settings the pty had when `tpb` started.
#[derive(Debug, Clone, Default)]
#[cfg_attr(windows, allow(dead_code))] // never built there
pub struct TermiosInfo {
    pub ispeed: u64,
    pub ospeed: u64,
    pub iutf8: bool,
    pub opost: bool,
    pub onlcr: bool,
    pub icanon: bool,
    pub echo: bool,
    pub isig: bool,
    pub csize_bits: u8,
}
