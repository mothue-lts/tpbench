//! Windows implementation on top of the console API (`CONIN$` / `CONOUT$`).

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::windows::io::AsRawHandle as _;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_FAILED};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS,
    ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    ENABLE_WRAP_AT_EOL_OUTPUT, FlushConsoleInputBuffer, GetConsoleMode, GetConsoleOutputCP,
    GetConsoleScreenBufferInfo, GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD,
    KEY_EVENT, ReadConsoleInputW, STD_OUTPUT_HANDLE, SetConsoleMode, SetConsoleOutputCP,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::{TermiosInfo, WinSize};

const CP_UTF8: u32 = 65001;

/// Turns a Win32 `BOOL` into a `Result` carrying the last OS error.
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn console_mode(h: HANDLE) -> io::Result<u32> {
    let mut mode = 0;
    // SAFETY: mode is a valid out-pointer; an invalid handle only yields an error.
    check(unsafe { GetConsoleMode(h, &mut mode) })?;
    Ok(mode)
}

fn set_console_mode(h: HANDLE, mode: u32) -> io::Result<()> {
    // SAFETY: takes no pointers; an invalid handle only yields an error.
    check(unsafe { SetConsoleMode(h, mode) })
}

/// Open handles on the attached console.
///
/// The original console modes and output code page are restored on drop.
#[derive(Debug)]
pub struct Tty {
    input: File,
    output: File,
    orig_in: u32,
    orig_out: u32,
    orig_cp: u32,
    raw: bool,
    /// First half of a UTF-16 surrogate pair whose second half has not arrived.
    high_surrogate: Option<u16>,
    pub name: String,
    /// Bytes read from the terminal that have not yet been parsed.
    pub inbuf: Vec<u8>,
    /// Total number of bytes written since the tty was opened.
    pub bytes_out: u64,
}

impl Tty {
    /// Opens the console and records its current modes.
    ///
    /// # Errors
    ///
    /// Fails when the process has no console.
    pub fn open() -> io::Result<Self> {
        // The mode calls need read and write access on both handles.
        let open = |name| OpenOptions::new().read(true).write(true).open(name);
        let input = open("CONIN$")?;
        let output = open("CONOUT$")?;
        Ok(Self {
            orig_in: console_mode(input.as_raw_handle())?,
            orig_out: console_mode(output.as_raw_handle())?,
            // SAFETY: no preconditions.
            orig_cp: unsafe { GetConsoleOutputCP() },
            input,
            output,
            raw: false,
            high_surrogate: None,
            name: String::from("CONIN$/CONOUT$"),
            inbuf: Vec::new(),
            bytes_out: 0,
        })
    }

    /// Switches the console to raw, UTF-8, escape-sequence mode.
    ///
    /// # Errors
    ///
    /// Returns the OS error if the console does not support escape sequences.
    pub fn enter_raw(&mut self) -> io::Result<()> {
        self.raw = true; // so that a partial failure is rolled back too
        // Line editing, echo, Ctrl-C handling and mouse selection (which pauses output) are off.
        set_console_mode(
            self.input.as_raw_handle(),
            ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT,
        )
        // DISABLE_NEWLINE_AUTO_RETURN keeps LF from implying CR, like OPOST off on Unix.
        .and_then(|()| {
            set_console_mode(
                self.output.as_raw_handle(),
                ENABLE_PROCESSED_OUTPUT
                    | ENABLE_WRAP_AT_EOL_OUTPUT
                    | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    | DISABLE_NEWLINE_AUTO_RETURN,
            )
        })
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("console lacks escape sequence support, Windows 10 or later needed ({e})"),
            )
        })?;
        // SAFETY: no preconditions.
        check(unsafe { SetConsoleOutputCP(CP_UTF8) })
    }

    /// Restores the settings captured by [`Tty::open`].
    pub fn restore(&mut self) {
        if self.raw {
            // SAFETY: the handle is open; unread replies must not reach the shell.
            unsafe { FlushConsoleInputBuffer(self.input.as_raw_handle()) };
            let _ = set_console_mode(self.input.as_raw_handle(), self.orig_in);
            let _ = set_console_mode(self.output.as_raw_handle(), self.orig_out);
            // SAFETY: no preconditions.
            unsafe { SetConsoleOutputCP(self.orig_cp) };
            self.raw = false;
        }
    }

    /// The Windows console has no line discipline to report.
    pub fn termios_info(&self) -> Option<TermiosInfo> {
        None
    }

    /// Current window size in cells; the console does not report pixels.
    pub fn winsize(&self) -> WinSize {
        // SAFETY: the struct is plain data, so zeroed is a valid value.
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open and info is a valid out-pointer.
        if unsafe { GetConsoleScreenBufferInfo(self.output.as_raw_handle(), &mut info) } == 0 {
            return WinSize::default();
        }
        // dwSize includes the scrollback, so use the visible window.
        let w = info.srWindow;
        let span = |a: i16, b: i16| u16::try_from(i32::from(b) - i32::from(a) + 1).unwrap_or(0);
        WinSize {
            cols: span(w.Left, w.Right),
            rows: span(w.Top, w.Bottom),
            xpixel: 0,
            ypixel: 0,
        }
    }

    /// Writes all of `data`.
    ///
    /// Replies queue up in the console's input buffer, so unlike on Unix there is
    /// no need to drain them while writing.
    ///
    /// # Errors
    ///
    /// Returns the OS error if the write fails.
    pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.bytes_out += data.len() as u64;
        self.output.write_all(data)
    }

    /// Waits up to `timeout` for input and appends whatever arrives to `inbuf`.
    ///
    /// Returns the number of bytes read (0 on timeout). Events that carry no text
    /// (key releases, focus, resize) do not end the wait.
    ///
    /// # Errors
    ///
    /// Returns the OS error if waiting or reading fails.
    pub fn read_timeout(&mut self, timeout: Duration) -> io::Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            // Round up, or the last fraction of a millisecond would busy-loop.
            let ms = u32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(u32::MAX - 1);
            // SAFETY: the handle is open.
            if unsafe { WaitForSingleObject(self.input.as_raw_handle(), ms) } == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            let n = self.read_available()?;
            if n > 0 || Instant::now() >= deadline {
                return Ok(n);
            }
        }
    }

    fn read_available(&mut self) -> io::Result<usize> {
        let handle = self.input.as_raw_handle();
        let before = self.inbuf.len();
        // SAFETY: INPUT_RECORD is plain data, so zeroed is a valid value.
        let mut records: [INPUT_RECORD; 256] = unsafe { std::mem::zeroed() };
        loop {
            let mut pending = 0;
            // SAFETY: the handle is open and pending is a valid out-pointer.
            check(unsafe { GetNumberOfConsoleInputEvents(handle, &mut pending) })?;
            if pending == 0 {
                return Ok(self.inbuf.len() - before);
            }
            let mut read = 0;
            // SAFETY: records is writable for the given length. Events are pending, so
            // this does not block.
            check(unsafe {
                ReadConsoleInputW(
                    handle,
                    records.as_mut_ptr(),
                    records.len() as u32,
                    &mut read,
                )
            })?;
            for record in &records[..read as usize] {
                if u32::from(record.EventType) != KEY_EVENT {
                    continue;
                }
                // SAFETY: EventType says the KeyEvent member is the active one.
                let key = unsafe { record.Event.KeyEvent };
                // SAFETY: both members of the character union are plain integers.
                let unit = unsafe { key.uChar.UnicodeChar };
                if key.bKeyDown == 0 || unit == 0 {
                    continue;
                }
                // The console merges equal consecutive characters into one event.
                for _ in 0..key.wRepeatCount.max(1) {
                    self.push_utf16(unit);
                }
            }
        }
    }

    /// Appends one UTF-16 code unit to `inbuf` as UTF-8.
    fn push_utf16(&mut self, unit: u16) {
        if (0xd800..0xdc00).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        }
        let units = self.high_surrogate.take().into_iter().chain([unit]);
        for c in char::decode_utf16(units) {
            let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
            self.inbuf
                .extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Runs `print` with escape sequences enabled on stdout, if stdout is a console.
///
/// The report is printed after [`Tty`] has restored the console, where escape
/// sequences may be off and would show up as text.
pub fn with_ansi_stdout<R>(print: impl FnOnce() -> R) -> R {
    // SAFETY: no preconditions; the handle is only used while stdout is alive.
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let orig = console_mode(handle).ok();
    if let Some(mode) = orig {
        let _ = set_console_mode(
            handle,
            mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        );
    }
    let result = print();
    if let Some(mode) = orig {
        let _ = io::stdout().flush();
        let _ = set_console_mode(handle, mode);
    }
    result
}
