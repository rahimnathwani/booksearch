//! Terminal graphics-capability probe that keeps the user's keystrokes.
//!
//! `Picker::from_query_stdio` reads raw stdin until the terminal answers and throws away
//! every byte that isn't part of a reply, so anything typed while the index loads or the
//! terminal answers is lost. Each byte read also restarts its timeout, and when the
//! terminal never replies its reader thread stays blocked on stdin and eats the next key.
//!
//! This probe sends the same queries, separates replies from user input as bytes arrive,
//! and hands the input back as key events. Reading polls with a fixed deadline, so nothing
//! is left blocked on stdin.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_image::picker::{Picker, ProtocolType};
use std::{env, time::Duration};

const ESC: u8 = 0x1b;

/// Same budget as ratatui-image, but measured from when the query is sent rather than
/// restarted by every byte the user types.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub fn in_tmux() -> bool {
    env::var("TERM").is_ok_and(|t| t.starts_with("tmux"))
        || env::var("TERM_PROGRAM").is_ok_and(|t| t == "tmux")
}

/// The query ratatui-image sends: kitty graphics, primary device attributes (sixel),
/// cell size in pixels, then a status report that every terminal answers last.
pub fn query(is_tmux: bool) -> String {
    let (start, esc, end) = if is_tmux {
        ("\x1bPtmux;", "\x1b\x1b", "\x1b\\")
    } else {
        ("", "\x1b", "")
    };
    // WezTerm and Konsole answer these but implement them badly; ratatui-image skips them.
    let skip_graphics = ["WEZTERM_EXECUTABLE", "KONSOLE_VERSION"]
        .iter()
        .any(|v| env::var(v).is_ok_and(|s| !s.is_empty()));
    let mut q = String::from(start);
    if !skip_graphics {
        q.push_str(&format!(
            "{esc}_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA{esc}\\{esc}[c"
        ));
    }
    q.push_str(&format!("{esc}[16t{esc}[5n{end}"));
    q
}

/// Length of the escape sequence at the start of `s` (which begins with ESC), or `None`
/// if it is still incomplete. ESC followed by anything that doesn't start a sequence
/// counts as a lone ESC.
fn seq_len(s: &[u8]) -> Option<usize> {
    match *s.get(1)? {
        b'[' => s
            .iter()
            .skip(2)
            .position(|b| (0x40..=0x7e).contains(b))
            .map(|p| p + 3),
        b'O' => (s.len() >= 3).then_some(3),
        // APC, DCS and OSC strings end with ST (ESC \); OSC may also end with BEL.
        b'_' | b'P' | b']' => {
            let st = s
                .windows(2)
                .skip(1)
                .position(|w| w == [ESC, b'\\'])
                .map(|p| p + 3);
            let bel = if s[1] == b']' {
                s.iter().position(|&b| b == 0x07).map(|p| p + 1)
            } else {
                None
            };
            match (st, bel) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }
        _ => Some(1),
    }
}

#[derive(Default)]
pub struct Probe {
    /// An escape sequence split across reads.
    pending: Vec<u8>,
    kitty: bool,
    sixel: bool,
    cell: Option<(u16, u16)>,
    /// The status report arrived; every reply comes before it.
    pub done: bool,
}

impl Probe {
    /// Consume bytes read from the terminal; returns the ones that are user input.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(bytes);
        let mut user = Vec::new();
        let mut i = 0;
        while i < buf.len() {
            if self.done {
                user.extend_from_slice(&buf[i..]);
                break;
            }
            if buf[i] != ESC {
                user.push(buf[i]);
                i += 1;
                continue;
            }
            let Some(n) = seq_len(&buf[i..]) else {
                self.pending = buf[i..].to_vec();
                break;
            };
            let seq = &buf[i..i + n];
            if !self.reply(seq) {
                user.extend_from_slice(seq);
            }
            i += n;
        }
        user
    }

    /// Bytes still held back when probing ends belong to the user (e.g. a lone Esc).
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    /// Record `seq` if it answers one of our queries.
    fn reply(&mut self, seq: &[u8]) -> bool {
        if seq.starts_with(b"\x1b_Gi=31;") {
            self.kitty |= seq == b"\x1b_Gi=31;OK\x1b\\";
            return true;
        }
        let Some(body) = seq.strip_prefix(b"\x1b[") else {
            return false;
        };
        let (params, fin) = body.split_at(body.len() - 1);
        match (fin[0], params) {
            (b'n', b"0") => {
                self.done = true;
                true
            }
            (b'c', p) if p.starts_with(b"?") => {
                self.sixel |= p[1..].split(|&b| b == b';').any(|x| x == b"4");
                true
            }
            (b't', p) => {
                let parts: Vec<&[u8]> = p.split(|&b| b == b';').collect();
                let [b"6", h, w] = parts[..] else {
                    return false;
                };
                let num = |x: &[u8]| std::str::from_utf8(x).ok()?.parse::<u16>().ok();
                if let (Some(h), Some(w)) = (num(h), num(w)) {
                    self.cell = (w > 0 && h > 0).then_some((w, h));
                }
                true
            }
            _ => false,
        }
    }

    /// Mirrors `Picker::from_query_stdio`'s decision: no answer or no known cell size means
    /// halfblocks; otherwise a protocol the terminal reported beats env-var guesses.
    pub fn picker(&self) -> Picker {
        if !self.done {
            return Picker::halfblocks();
        }
        let Some(font) = self.cell.or_else(font_size_fallback) else {
            return Picker::halfblocks();
        };
        // Deprecated only in favour of from_query_stdio, which is what this replaces.
        #[allow(deprecated)]
        let mut p = Picker::from_fontsize(font);
        if self.kitty {
            p.set_protocol_type(ProtocolType::Kitty);
        } else if self.sixel {
            p.set_protocol_type(ProtocolType::Sixel);
        }
        p
    }
}

fn font_size_fallback() -> Option<(u16, u16)> {
    let ws = crossterm::terminal::window_size().ok()?;
    (ws.width > 0 && ws.height > 0 && ws.columns > 0 && ws.rows > 0)
        .then(|| (ws.width / ws.columns, ws.height / ws.rows))
}

fn utf8_width(lead: u8) -> usize {
    match lead {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

fn special_key(seq: &[u8]) -> Option<KeyCode> {
    Some(match seq {
        b"\x1b[A" | b"\x1bOA" => KeyCode::Up,
        b"\x1b[B" | b"\x1bOB" => KeyCode::Down,
        b"\x1b[C" | b"\x1bOC" => KeyCode::Right,
        b"\x1b[D" | b"\x1bOD" => KeyCode::Left,
        b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" | b"\x1b[7~" => KeyCode::Home,
        b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" | b"\x1b[8~" => KeyCode::End,
        b"\x1b[5~" => KeyCode::PageUp,
        b"\x1b[6~" => KeyCode::PageDown,
        _ => return None,
    })
}

fn control_key(b: u8) -> Option<KeyEvent> {
    let plain = |c| Some(KeyEvent::new(c, KeyModifiers::NONE));
    match b {
        b'\r' | b'\n' => plain(KeyCode::Enter),
        0x7f | 0x08 => plain(KeyCode::Backspace),
        b'\t' => plain(KeyCode::Tab),
        0x01..=0x1a => Some(KeyEvent::new(
            KeyCode::Char((b'a' + b - 1) as char),
            KeyModifiers::CONTROL,
        )),
        _ => None,
    }
}

/// Decode raw terminal input into key events, draining what was consumed. An incomplete
/// trailing sequence or UTF-8 char stays in `buf` unless `at_end`, when it is resolved
/// (a trailing ESC is the Esc key) or dropped.
pub fn decode_keys(buf: &mut Vec<u8>, at_end: bool) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let b = buf[i];
        if b == ESC {
            match buf.get(i + 1) {
                None if at_end => {
                    out.push(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                    i += 1;
                }
                None => break,
                Some(b'[' | b'O') => match seq_len(&buf[i..]) {
                    Some(n) => {
                        if let Some(code) = special_key(&buf[i..i + n]) {
                            out.push(KeyEvent::new(code, KeyModifiers::NONE));
                        }
                        i += n;
                    }
                    None if at_end => i = buf.len(),
                    None => break,
                },
                // ESC + key is Alt+key, which the app ignores.
                Some(&next) => i += 1 + utf8_width(next),
            }
            continue;
        }
        if b < 0x20 || b == 0x7f {
            out.extend(control_key(b));
            i += 1;
            continue;
        }
        let w = utf8_width(b);
        if i + w > buf.len() {
            if at_end {
                i = buf.len();
            }
            break;
        }
        if let Some(c) = std::str::from_utf8(&buf[i..i + w])
            .ok()
            .and_then(|s| s.chars().next())
        {
            out.push(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        i += w;
    }
    buf.drain(..i.min(buf.len()));
    out
}

/// Wait up to `timeout` for input on stdin and read what is available, without std's
/// buffering (crossterm reads the same fd afterwards). `Ok(None)` means no input yet.
#[cfg(unix)]
pub fn read_stdin(timeout: Duration) -> std::io::Result<Option<Vec<u8>>> {
    let mut fds = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid pollfd, count 1.
    let r = unsafe { libc::poll(&mut fds, 1, ms) };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::Interrupted {
            Ok(None)
        } else {
            Err(e)
        };
    }
    if r == 0 {
        return Ok(None);
    }
    let mut buf = [0u8; 4096];
    // SAFETY: buf is valid for buf.len() bytes.
    let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "stdin closed",
        ));
    }
    Ok(Some(buf[..n as usize].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(keys: &[KeyEvent]) -> String {
        keys.iter()
            .map(|k| match k.code {
                KeyCode::Char(c) if k.modifiers.is_empty() => c.to_string(),
                KeyCode::Char(c) => format!("<C-{c}>"),
                other => format!("<{other:?}>"),
            })
            .collect()
    }

    #[test]
    fn separates_replies_from_typing() {
        let mut p = Probe::default();
        let mut user = p.feed(b"du\x1b_Gi=31;OK\x1b\\n\x1b[?62;4;22c\x1b[6;18;9te\x1b[0n mo");
        assert!(p.done && p.kitty && p.sixel);
        assert_eq!(p.cell, Some((9, 18)));
        assert_eq!(chars(&decode_keys(&mut user, true)), "dune mo");
    }

    #[test]
    fn reply_split_across_reads() {
        let mut p = Probe::default();
        let mut user = p.feed(b"a\x1b_Gi=31;O");
        user.extend(p.feed(b"K\x1b"));
        user.extend(p.feed(b"\\b\x1b["));
        assert!(p.kitty && !p.done);
        user.extend(p.feed(b"0nc"));
        assert!(p.done);
        assert_eq!(chars(&decode_keys(&mut user, true)), "abc");
    }

    #[test]
    fn no_reply_keeps_everything_and_falls_back() {
        let mut p = Probe::default();
        let mut user = p.feed("héllo\x7f\x1b[B\x15".as_bytes());
        user.extend(p.finish());
        assert!(!p.done);
        assert_eq!(
            chars(&decode_keys(&mut user, true)),
            "héllo<Backspace><Down><C-u>"
        );
        assert_eq!(p.picker().protocol_type(), ProtocolType::Halfblocks);
    }

    #[test]
    fn lone_esc_waits_then_resolves() {
        let mut p = Probe::default();
        let mut user = p.feed(b"x\x1b");
        assert_eq!(chars(&decode_keys(&mut user, false)), "x");
        user.extend(p.finish());
        assert_eq!(chars(&decode_keys(&mut user, true)), "<Esc>");
    }

    #[test]
    fn alt_keys_and_partial_utf8() {
        let mut buf = b"\x1bq\x03".to_vec();
        buf.extend_from_slice(&"é".as_bytes()[..1]);
        assert_eq!(chars(&decode_keys(&mut buf, false)), "<C-c>");
        assert_eq!(buf.len(), 1); // half of é kept for the next read
        buf.push("é".as_bytes()[1]);
        assert_eq!(chars(&decode_keys(&mut buf, false)), "é");
    }

    #[test]
    fn tmux_query_is_wrapped() {
        let q = query(true);
        assert!(q.starts_with("\x1bPtmux;\x1b\x1b"));
        assert!(q.ends_with("\x1b\x1b[5n\x1b\\"));
        assert!(query(false).ends_with("\x1b[16t\x1b[5n"));
    }
}
