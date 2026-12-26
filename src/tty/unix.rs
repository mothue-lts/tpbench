//! Unix implementation on top of `/dev/tty` and termios.

use std::ffi::CStr;
use std::io;
use std::os::fd::RawFd;
use std::time::Duration;

use super::{TermiosInfo, WinSize};

/// An open, non-blocking handle on the controlling terminal.
///
/// The original `termios` is restored on drop.
#[derive(Debug)]
pub struct Tty {
    fd: RawFd,
    orig: libc::termios,
    raw: bool,
    pub name: String,
    /// Bytes read from the terminal that have not yet been parsed.
    pub inbuf: Vec<u8>,
    /// Total number of bytes written since the tty was opened.
    pub bytes_out: u64,
}

impl Tty {
    /// Opens `/dev/tty` and records the current line settings.
    ///
    /// # Errors
    ///
    /// Fails when the process has no controlling terminal.
    pub fn open() -> io::Result<Self> {
        // SAFETY: the path is a valid NUL-terminated string.
        let fd = unsafe { libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: zeroed termios is a valid out-parameter for tcgetattr.
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd is a valid open descriptor and orig is a valid pointer.
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            let err = io::Error::last_os_error();
            // SAFETY: fd was opened above and is not used afterwards.
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(Self {
            fd,
            orig,
            raw: false,
            name: tty_name(fd),
            inbuf: Vec::new(),
            bytes_out: 0,
        })
    }

    /// Switches the line discipline to raw mode.
    ///
    /// # Errors
    ///
    /// Returns the OS error if `tcsetattr` fails.
    pub fn enter_raw(&mut self) -> io::Result<()> {
        let mut t = self.orig;
        // SAFETY: t is a valid termios value.
        unsafe { libc::cfmakeraw(&mut t) };
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 0;
        // SAFETY: fd is valid; t is initialised.
        if unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.raw = true;
        Ok(())
    }

    /// Restores the settings captured by [`Tty::open`].
    pub fn restore(&mut self) {
        if self.raw {
            // SAFETY: fd is valid; orig was filled by tcgetattr.
            unsafe { libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.orig) };
            self.raw = false;
        }
    }

    /// Line settings recorded at start-up.
    pub fn termios_info(&self) -> Option<TermiosInfo> {
        let t = &self.orig;
        // SAFETY: t is a valid termios.
        let (ispeed, ospeed) = unsafe { (libc::cfgetispeed(t), libc::cfgetospeed(t)) };
        let csize_bits = match t.c_cflag & libc::CSIZE {
            libc::CS5 => 5,
            libc::CS6 => 6,
            libc::CS7 => 7,
            _ => 8,
        };
        // speed_t is u32 on Linux but u64 on macOS, so the conversion is needed on some targets.
        #[allow(clippy::useless_conversion)]
        let info = TermiosInfo {
            ispeed: u64::from(ispeed),
            ospeed: u64::from(ospeed),
            iutf8: t.c_iflag & libc::IUTF8 != 0,
            opost: t.c_oflag & libc::OPOST != 0,
            onlcr: t.c_oflag & libc::ONLCR != 0,
            icanon: t.c_lflag & libc::ICANON != 0,
            echo: t.c_lflag & libc::ECHO != 0,
            isig: t.c_lflag & libc::ISIG != 0,
            csize_bits,
        };
        Some(info)
    }

    /// Current window size in cells and pixels.
    pub fn winsize(&self) -> WinSize {
        // SAFETY: zeroed winsize is a valid out-parameter.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: fd is valid and ws is a valid pointer for TIOCGWINSZ.
        let rc = unsafe { libc::ioctl(self.fd, libc::TIOCGWINSZ, &mut ws) };
        if rc != 0 {
            return WinSize::default();
        }
        WinSize {
            cols: ws.ws_col,
            rows: ws.ws_row,
            xpixel: ws.ws_xpixel,
            ypixel: ws.ws_ypixel,
        }
    }

    /// Writes all of `data`, draining any terminal replies while the pty is full.
    ///
    /// Draining input while blocked on output prevents the classic deadlock where
    /// both sides wait for the other's buffer to empty.
    ///
    /// # Errors
    ///
    /// Returns the OS error for any failure other than `EINTR`/`EAGAIN`.
    pub fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
        self.bytes_out += data.len() as u64;
        while !data.is_empty() {
            // SAFETY: data is a valid readable slice of the given length.
            let n = unsafe { libc::write(self.fd, data.as_ptr().cast(), data.len()) };
            if n >= 0 {
                data = &data[n as usize..];
                continue;
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => {
                    if self.wait(true, true, Duration::from_millis(250))? {
                        self.read_available()?;
                    }
                }
                _ => return Err(err),
            }
        }
        Ok(())
    }

    /// Waits up to `timeout` for input and appends whatever arrives to `inbuf`.
    ///
    /// Returns the number of bytes read (0 on timeout).
    ///
    /// # Errors
    ///
    /// Returns the OS error if polling or reading fails.
    pub fn read_timeout(&mut self, timeout: Duration) -> io::Result<usize> {
        if !self.wait(true, false, timeout)? {
            return Ok(0);
        }
        self.read_available()
    }

    fn read_available(&mut self) -> io::Result<usize> {
        let mut total = 0;
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: buf is a valid writable buffer of the given length.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                self.inbuf.extend_from_slice(&buf[..n as usize]);
                total += n as usize;
                continue;
            }
            if n == 0 {
                return Ok(total);
            }
            let err = io::Error::last_os_error();
            return match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => Ok(total),
                _ => Err(err),
            };
        }
    }

    /// Waits for readiness with `select(2)`.
    ///
    /// `poll(2)` is avoided on purpose: macOS reports `POLLNVAL` for `/dev/tty`.
    fn wait(&self, read: bool, write: bool, timeout: Duration) -> io::Result<bool> {
        // SAFETY: fd_set is plain data; zeroing then FD_ZERO is the documented init.
        let mut rset: libc::fd_set = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let mut wset: libc::fd_set = unsafe { std::mem::zeroed() };
        // SAFETY: both sets are valid and fd is below FD_SETSIZE for any ordinary process.
        unsafe {
            libc::FD_ZERO(&mut rset);
            libc::FD_ZERO(&mut wset);
            if read {
                libc::FD_SET(self.fd, &mut rset);
            }
            if write {
                libc::FD_SET(self.fd, &mut wset);
            }
        }
        let mut tv = libc::timeval {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_usec: libc::suseconds_t::from(timeout.subsec_micros() as i32),
        };
        // SAFETY: all pointers are valid for the duration of the call.
        let rc = unsafe {
            libc::select(
                self.fd + 1,
                if read {
                    &mut rset
                } else {
                    std::ptr::null_mut()
                },
                if write {
                    &mut wset
                } else {
                    std::ptr::null_mut()
                },
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        // SAFETY: the set was initialised above.
        Ok(read && unsafe { libc::FD_ISSET(self.fd, &rset) })
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        self.restore();
        // SAFETY: fd is owned by this struct and closed exactly once.
        unsafe { libc::close(self.fd) };
    }
}

fn tty_name(fd: RawFd) -> String {
    // SAFETY: ttyname returns a pointer to a static buffer or null.
    let p = unsafe { libc::ttyname(fd) };
    if p.is_null() {
        return String::from("(unknown)");
    }
    // SAFETY: p is non-null and NUL-terminated per ttyname's contract.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Runs `print`; Unix terminals need no preparation for escape sequences.
pub fn with_ansi_stdout<R>(print: impl FnOnce() -> R) -> R {
    print()
}
