//! Terminal reply parsing and query/response helpers built on [`Tty`].

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use crate::tty::Tty;

/// A single item decoded from the terminal's input stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// `ESC [ prefix params inter final`.
    Csi {
        prefix: String,
        params: String,
        inter: String,
        fin: char,
    },
    /// `ESC P ... ST`; payload excludes the introducer and terminator.
    Dcs(String),
    /// `ESC ] ... (BEL | ST)`.
    Osc(String),
    /// `ESC _ ... ST`.
    Apc(String),
    /// Any other byte (typed keys and so on).
    Key(u8),
}

impl Reply {
    /// Numeric parameters of a CSI reply, splitting on `;` and `:`.
    pub fn nums(&self) -> Vec<Option<u32>> {
        match self {
            Self::Csi { params, .. } => split_nums(params),
            _ => Vec::new(),
        }
    }

    /// True for a Primary Device Attributes reply (`CSI ? ... c`).
    pub fn is_da1(&self) -> bool {
        matches!(self, Self::Csi { prefix, fin: 'c', .. } if prefix == "?")
    }
}

/// Splits `1;2:3` style parameter strings into numbers.
pub fn split_nums(params: &str) -> Vec<Option<u32>> {
    if params.is_empty() {
        return Vec::new();
    }
    params
        .split([';', ':'])
        .map(|p| p.parse::<u32>().ok())
        .collect()
}

/// Parses as many complete items as possible; returns them with the bytes consumed.
///
/// An incomplete trailing escape sequence is left unconsumed.
pub fn parse(buf: &[u8]) -> (Vec<Reply>, usize) {
    let mut out = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        if buf[i] != 0x1b {
            out.push(Reply::Key(buf[i]));
            i += 1;
            continue;
        }
        let Some(&intro) = buf.get(i + 1) else { break };
        match intro {
            b'[' => match parse_csi(&buf[i + 2..]) {
                Csi::Done(reply, len) => {
                    out.push(reply);
                    i += 2 + len;
                }
                Csi::Incomplete => break,
                Csi::Bad(len) => i += 2 + len,
            },
            b'P' | b']' | b'_' | b'^' | b'X' => match find_string_end(&buf[i + 2..]) {
                Some((end, term_len)) => {
                    let body = String::from_utf8_lossy(&buf[i + 2..i + 2 + end]).into_owned();
                    out.push(match intro {
                        b'P' => Reply::Dcs(body),
                        b']' => Reply::Osc(body),
                        b'_' => Reply::Apc(body),
                        _ => Reply::Key(0),
                    });
                    i += 2 + end + term_len;
                }
                None => break,
            },
            _ => {
                out.push(Reply::Key(0x1b));
                i += 1;
            }
        }
    }
    (out, i)
}

enum Csi {
    Done(Reply, usize),
    Incomplete,
    Bad(usize),
}

fn parse_csi(buf: &[u8]) -> Csi {
    let mut j = 0;
    while j < buf.len() && (0x3c..=0x3f).contains(&buf[j]) {
        j += 1;
    }
    let prefix_end = j;
    while j < buf.len() && (0x30..=0x3b).contains(&buf[j]) {
        j += 1;
    }
    let params_end = j;
    while j < buf.len() && (0x20..=0x2f).contains(&buf[j]) {
        j += 1;
    }
    let inter_end = j;
    let Some(&fin) = buf.get(j) else {
        return Csi::Incomplete;
    };
    if !(0x40..=0x7e).contains(&fin) {
        return Csi::Bad(j.max(1));
    }
    let text = |a: usize, b: usize| String::from_utf8_lossy(&buf[a..b]).into_owned();
    Csi::Done(
        Reply::Csi {
            prefix: text(0, prefix_end),
            params: text(prefix_end, params_end),
            inter: text(params_end, inter_end),
            fin: fin as char,
        },
        j + 1,
    )
}

/// Returns `(body_len, terminator_len)` of a string sequence body.
fn find_string_end(buf: &[u8]) -> Option<(usize, usize)> {
    for (k, &b) in buf.iter().enumerate() {
        if b == 0x07 {
            return Some((k, 1));
        }
        if b == 0x1b {
            return match buf.get(k + 1) {
                Some(b'\\') => Some((k, 2)),
                Some(_) => Some((k, 0)),
                None => None,
            };
        }
    }
    None
}

/// Replies collected by [`Term::query`].
#[derive(Debug, Default)]
pub struct Batch {
    pub replies: Vec<Reply>,
    /// Whether the DA1 sentinel arrived before the timeout.
    pub complete: bool,
}

/// A terminal we can send escape sequences to and read replies from.
#[derive(Debug)]
pub struct Term {
    pub tty: Tty,
    queue: VecDeque<Reply>,
    aborted: bool,
    key_presses: u64,
}

impl Term {
    pub fn new(tty: Tty) -> Self {
        Self {
            tty,
            queue: VecDeque::new(),
            aborted: false,
            key_presses: 0,
        }
    }

    /// Whether the user pressed `q` or Ctrl-C.
    pub fn aborted(&self) -> bool {
        self.aborted
    }

    /// Blocks until the user presses a key (or aborts).
    ///
    /// # Errors
    ///
    /// Propagates read failures.
    pub fn wait_key(&mut self) -> io::Result<()> {
        let before = self.key_presses;
        while self.key_presses == before && !self.aborted {
            self.pump(Duration::from_millis(100))?;
        }
        Ok(())
    }

    /// Writes raw bytes to the terminal.
    ///
    /// # Errors
    ///
    /// Propagates write failures (for example the terminal window closing).
    pub fn send(&mut self, data: impl AsRef<[u8]>) -> io::Result<()> {
        self.tty.write_all(data.as_ref())
    }

    /// Reads for up to `timeout` and decodes whatever arrived.
    ///
    /// # Errors
    ///
    /// Propagates read failures.
    pub fn pump(&mut self, timeout: Duration) -> io::Result<()> {
        self.tty.read_timeout(timeout)?;
        let (replies, used) = parse(&self.tty.inbuf);
        self.tty.inbuf.drain(..used);
        for r in replies {
            match r {
                Reply::Key(3 | b'q') => self.aborted = true,
                Reply::Key(_) => self.key_presses += 1,
                other => self.queue.push_back(other),
            }
        }
        Ok(())
    }

    /// Non-blocking check for a user abort request.
    ///
    /// # Errors
    ///
    /// Propagates read failures.
    pub fn poll_abort(&mut self) -> io::Result<bool> {
        self.pump(Duration::ZERO)?;
        Ok(self.aborted)
    }

    /// Waits for the first reply satisfying `pred`, removing it from the queue.
    ///
    /// # Errors
    ///
    /// Propagates read failures.
    pub fn wait_for(
        &mut self,
        timeout: Duration,
        pred: impl Fn(&Reply) -> bool,
    ) -> io::Result<Option<Reply>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self.queue.iter().position(&pred) {
                return Ok(self.queue.remove(pos));
            }
            let now = Instant::now();
            if now >= deadline || self.aborted {
                return Ok(None);
            }
            self.pump(deadline - now)?;
        }
    }

    /// Asks for the cursor position (`CSI 6n`) and waits for the answer.
    ///
    /// Returns `(row, col)`, 1-based, or `None` on timeout.
    ///
    /// # Errors
    ///
    /// Propagates I/O failures.
    pub fn cpr(&mut self, timeout: Duration) -> io::Result<Option<(u32, u32)>> {
        // Drop stale replies so a late answer to an earlier request cannot satisfy this one.
        self.pump(Duration::ZERO)?;
        self.queue.clear();
        self.send("\x1b[6n")?;
        self.wait_cpr(timeout)
    }

    /// Waits for a cursor position report that was requested earlier.
    ///
    /// # Errors
    ///
    /// Propagates I/O failures.
    pub fn wait_cpr(&mut self, timeout: Duration) -> io::Result<Option<(u32, u32)>> {
        let reply = self.wait_for(timeout, |r| {
            matches!(r, Reply::Csi { prefix, fin: 'R', inter, params }
                if prefix.is_empty() && inter.is_empty() && params.matches(';').count() == 1)
        })?;
        Ok(reply.and_then(|r| match r.nums().as_slice() {
            [Some(row), Some(col)] => Some((*row, *col)),
            _ => None,
        }))
    }

    /// Sends `queries` followed by a DA1 sentinel and collects everything up to it.
    ///
    /// Terminals answer in order, so DA1 arriving means all supported queries
    /// have been answered; unsupported ones simply produce no reply.
    ///
    /// # Errors
    ///
    /// Propagates I/O failures.
    pub fn query(&mut self, queries: &str, timeout: Duration) -> io::Result<Batch> {
        self.queue.clear();
        self.send(format!("{queries}\x1b[c"))?;
        let deadline = Instant::now() + timeout;
        let mut batch = Batch::default();
        loop {
            while let Some(r) = self.queue.pop_front() {
                let done = r.is_da1();
                batch.replies.push(r);
                if done {
                    batch.complete = true;
                    break;
                }
            }
            if batch.complete {
                // Some terminals answer slow queries after DA1 (Terminal.app drops
                // OSC 4 replies otherwise); keep reading until the stream goes quiet.
                for _ in 0..10 {
                    let before = self.queue.len();
                    self.pump(Duration::from_millis(30))?;
                    if self.queue.len() == before {
                        break;
                    }
                }
                batch.replies.extend(self.queue.drain(..));
                return Ok(batch);
            }
            let now = Instant::now();
            if now >= deadline || self.aborted {
                return Ok(batch);
            }
            self.pump(deadline - now)?;
        }
    }

    /// Restores terminal modes this tool may have changed.
    fn reset_modes(&mut self) {
        let _ =
            self.send("\x1b[0m\x1b[r\x1b[?6l\x1b[?7h\x1b[?2026l\x1b[?2027l\x1b[?25h\x1b[?1049l");
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        self.reset_modes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpr_and_da1() {
        let input = b"\x1b[12;34R\x1b[?64;4;52c";
        let (r, used) = parse(input);
        assert_eq!(used, input.len());
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].nums(), vec![Some(12), Some(34)]);
        assert!(r[1].is_da1());
    }

    #[test]
    fn parses_string_sequences() {
        let (r, used) =
            parse(b"\x1bP>|kitty(0.40)\x1b\\\x1b]11;rgb:0000/0000/0000\x07\x1b_Gi=31;OK\x1b\\");
        assert_eq!(r.len(), 3);
        assert_eq!(r[0], Reply::Dcs(">|kitty(0.40)".into()));
        assert_eq!(r[1], Reply::Osc("11;rgb:0000/0000/0000".into()));
        assert_eq!(r[2], Reply::Apc("Gi=31;OK".into()));
        assert!(used > 0);
    }

    #[test]
    fn leaves_incomplete_tail() {
        let (r, used) = parse(b"a\x1b[1;");
        assert_eq!(r, vec![Reply::Key(b'a')]);
        assert_eq!(used, 1);
    }

    #[test]
    fn decrqm_reply_fields() {
        let (r, _) = parse(b"\x1b[?2026;2$y");
        let Reply::Csi {
            prefix, inter, fin, ..
        } = &r[0]
        else {
            panic!("not csi")
        };
        assert_eq!((prefix.as_str(), inter.as_str(), *fin), ("?", "$", 'y'));
        assert_eq!(r[0].nums(), vec![Some(2026), Some(2)]);
    }
}
